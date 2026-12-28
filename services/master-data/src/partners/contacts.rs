//! The people a company talks to at a customer or supplier. The first one is the main contact:
//! documents and mails go to them, so they are also the partner profile's `contact`.
use super::{Change, change_partner, problem};
use crate::store::Store;
use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    response::Response,
};
use mongodb::bson::{self, Document};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};

pub(crate) const MAX_CONTACTS: usize = 20;
/// What fits on one line of a document.
const MAX_LINE: usize = 120;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Contact {
    pub(crate) name: String,
    /// What they do there: "Purchasing", "Site manager".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) phone: Option<String>,
}

fn is_address(text: &str) -> bool {
    text.split_once('@').is_some_and(|(name, domain)| {
        !name.is_empty()
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
            && !domain.contains('@')
    }) && !text.contains(|c: char| c.is_whitespace() || c.is_control() || "<>,;\"()".contains(c))
}

impl Contact {
    /// The contact as documents print it: "Erika Muster <erika@example.com>".
    pub(crate) fn line(&self) -> String {
        match &self.email {
            Some(email) if *email == self.name => email.clone(),
            Some(email) => format!("{} <{email}>", self.name),
            None => self.name.clone(),
        }
    }

    /// The person in a contact that was typed or imported as one text.
    fn read(line: &str) -> Self {
        let words = || line.split([' ', '<', '>', ',', ';', '(', ')']);
        let email = words().find(|word| is_address(word)).map(str::to_owned);
        let name = match &email {
            Some(email) => line
                .replace(email.as_str(), "")
                .replace(['<', '>'], " ")
                .trim_matches([' ', ',', ';', '-', ':'])
                .to_owned(),
            None => line.trim().to_owned(),
        };
        Self {
            name: match &email {
                Some(email) if name.is_empty() => email.clone(),
                _ => name,
            },
            role: None,
            email,
            phone: None,
        }
    }

    fn same_person(&self, other: &Self) -> bool {
        match (&self.email, &other.email) {
            (Some(one), Some(two)) => one.eq_ignore_ascii_case(two),
            _ => self.name.to_lowercase() == other.name.to_lowercase(),
        }
    }

    fn cleaned(self) -> Option<Self> {
        let clean = |text: Option<String>| {
            text.map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
        };
        let contact = Self {
            name: self.name.trim().to_owned(),
            role: clean(self.role),
            email: clean(self.email),
            phone: clean(self.phone),
        };
        let phone = |text: &String| {
            text.chars().any(|c| c.is_ascii_digit())
                && text.chars().count() <= 40
                && !text.chars().any(char::is_control)
        };
        (super::text(&contact.name)
            && contact.role.as_deref().is_none_or(super::text)
            && contact.email.as_deref().is_none_or(is_address)
            && contact.phone.as_ref().is_none_or(phone)
            && contact.line().chars().count() <= MAX_LINE)
            .then_some(contact)
    }
}

/// The stored contacts with the profile's contact first. The profile also changes without this
/// list, by an import or another program; whom it names is the main contact.
pub(super) fn listed(stored: &[Contact], printed: Option<&str>) -> Vec<Contact> {
    let Some(printed) = printed else {
        return stored.to_vec();
    };
    if stored.first().is_some_and(|first| first.line() == printed) {
        return stored.to_vec();
    }
    let mut main = Contact::read(printed);
    let mut others = stored.to_vec();
    let named = main.name.to_lowercase();
    if let Some(at) = (others.iter().position(|known| known.same_person(&main))).or_else(|| {
        others
            .iter()
            .position(|known| known.name.to_lowercase() == named)
    }) {
        let known = others.remove(at);
        main.role = known.role;
        main.phone = known.phone;
        main.email = main.email.or(known.email);
    }
    others.insert(0, main);
    others
}

/// The contacts of a partner as stored in the database.
pub(crate) fn stored(partner: &Document) -> Vec<Contact> {
    let known: Vec<Contact> = partner
        .get("contacts")
        .and_then(|contacts| bson::from_bson(contacts.clone()).ok())
        .unwrap_or_default();
    let profile = partner.get_document("profile").ok();
    listed(
        &known,
        profile.and_then(|profile| profile.get_str("contact").ok()),
    )
}

/// What `kept` has once the contacts of a duplicate moved over; `None` when nothing is new.
pub(crate) fn joined(kept: Vec<Contact>, duplicate: Vec<Contact>) -> Option<Vec<Contact>> {
    let before = kept.len();
    let mut joined = kept;
    for contact in duplicate {
        if joined.len() < MAX_CONTACTS && !joined.iter().any(|known| known.same_person(&contact)) {
            joined.push(contact);
        }
    }
    (joined.len() > before).then_some(joined)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetContacts {
    expected_revision: u32,
    contacts: Vec<Contact>,
}

pub(crate) async fn set(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    Path(id): Path<String>,
    body: Result<Json<SetContacts>, JsonRejection>,
) -> Response {
    let Json(command) = match body {
        Ok(body) => body,
        Err(rejection) => return problem(rejection.status(), "Invalid JSON request"),
    };
    let contacts: Option<Vec<Contact>> =
        (command.contacts.into_iter().map(Contact::cleaned)).collect();
    let Some(contacts) = contacts.filter(|contacts| contacts.len() <= MAX_CONTACTS) else {
        return problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Each contact needs a name, and a valid e-mail address and phone number if given",
        );
    };
    change_partner(
        &store,
        scope,
        &id,
        command.expected_revision,
        Change::Contacts(contacts),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(name: &str, email: Option<&str>) -> Contact {
        Contact {
            name: name.into(),
            role: Some("Einkauf".into()),
            email: email.map(Into::into),
            phone: Some("+49 711 1234".into()),
        }
    }

    #[test]
    fn a_typed_contact_is_read_as_a_person() {
        for (typed, name, email) in [
            (
                "Erika Muster <erika@example.com>",
                "Erika Muster",
                Some("erika@example.com"),
            ),
            (
                "Erika Muster, erika@example.com",
                "Erika Muster",
                Some("erika@example.com"),
            ),
            (
                "erika@example.com",
                "erika@example.com",
                Some("erika@example.com"),
            ),
            ("Erika Muster", "Erika Muster", None),
        ] {
            let read = Contact::read(typed);
            assert_eq!((read.name.as_str(), read.email.as_deref()), (name, email));
        }
        assert_eq!(
            Contact::read("erika@example.com").line(),
            "erika@example.com"
        );
    }

    #[test]
    fn whom_the_profile_names_comes_first() {
        let erika = person("Erika Muster", Some("erika@example.com"));
        let max = person("Max Beispiel", None);
        let stored = [erika.clone(), max.clone()];
        assert_eq!(listed(&stored, None), stored);
        assert_eq!(listed(&stored, Some(&erika.line())), stored);
        // An import renamed the main contact: the phone number stays with the same address.
        let renamed = listed(&stored, Some("Erika Neu <Erika@example.com>"));
        assert_eq!((renamed.len(), renamed[0].name.as_str()), (2, "Erika Neu"));
        assert_eq!(renamed[0].phone, erika.phone);
        assert_eq!(
            listed(&stored, Some("Max Beispiel")),
            [max.clone(), erika.clone()]
        );
        let moved = listed(&stored, Some("Erika Muster <neu@example.com>"));
        assert_eq!((moved.len(), moved[0].phone.is_some()), (2, true));
        assert_eq!(listed(&[], Some("Anna Neu"))[0].name, "Anna Neu");
        assert_eq!(listed(&stored, Some("Anna Neu")).len(), 3);
    }

    #[test]
    fn a_duplicate_adds_only_people_who_are_new() {
        let erika = person("Erika Muster", Some("erika@example.com"));
        let max = person("Max Beispiel", None);
        assert_eq!(joined(vec![erika.clone()], vec![erika.clone()]), None);
        let both = joined(vec![erika.clone()], vec![max.clone(), erika.clone()]);
        assert_eq!(both, Some(vec![erika, max]));
    }

    #[test]
    fn a_contact_needs_a_name_and_usable_details() {
        assert!(
            person(" Erika ", Some(" erika@example.com "))
                .cleaned()
                .is_some()
        );
        assert!(person(" ", None).cleaned().is_none());
        assert!(person("Erika", Some("erika")).cleaned().is_none());
        assert!(
            person(&"x".repeat(110), Some("erika@example.com"))
                .cleaned()
                .is_none()
        );
        let mut wordy = person("Erika", None);
        wordy.phone = Some("call me".into());
        assert!(wordy.cleaned().is_none());
    }
}
