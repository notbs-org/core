//! The company's own letterhead, as a proposal a person confirms: "Our address changed to
//! Beispielweg 5, 70173 Stuttgart", or "Use this logo" with a picture. Only that changes; the
//! rest of the company profile is sent as Master Data returned it.
use super::{
    actions::{Command, Kind, Prepared},
    process::{Language, Run, text},
    register::Attached,
};
use crate::workspace::owner::Owner;
use axum::http::StatusCode;
use serde_json::{Value, json};

const PROFILE: &str = "/v1/company-profile";

const FORMS: &[(&str, Language)] = &[
    ("our address changed to ", Language::English),
    ("our address is now ", Language::English),
    ("change our address to ", Language::English),
    ("unsere adresse ist jetzt ", Language::German),
    ("unsere adresse hat sich geändert: ", Language::German),
    ("ändere unsere adresse auf ", Language::German),
];

const LOGO_FORMS: &[(&str, Language)] = &[
    ("use this logo", Language::English),
    ("use this as our logo", Language::English),
    ("this is our new logo", Language::English),
    ("nimm dieses logo", Language::German),
    ("verwende dieses logo", Language::German),
    ("das ist unser neues logo", Language::German),
];

/// An address as written on one line: "Beispielweg 5, 70173 Stuttgart". The country stays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Address {
    street: String,
    postal_code: String,
    city: String,
}

impl Address {
    pub(super) fn parse(line: &str) -> Option<Self> {
        let (street, place) = line.rsplit_once(',')?;
        let (postal_code, city) = place.trim().split_once(' ')?;
        let printable = |part: &str| {
            (1..=120).contains(&part.chars().count()) && !part.chars().any(char::is_control)
        };
        let street = street.trim();
        ([street, postal_code, city].into_iter().all(printable)
            && postal_code.bytes().any(|b| b.is_ascii_digit()))
        .then(|| Self {
            street: street.to_owned(),
            postal_code: postal_code.to_owned(),
            city: city.to_owned(),
        })
    }
}

pub(super) fn recognize(original: &str, lower: &str) -> Option<(Command, Language)> {
    if let Some(language) = asks_for_logo(lower) {
        return Some((Command::CompanyLogo(None), language));
    }
    let (form, language) = FORMS.iter().find(|(form, _)| lower.starts_with(form))?;
    let address = Address::parse(original.get(form.len()..)?)?;
    Some((Command::CompanyAddress(address), *language))
}

/// "Use this logo", about the picture attached to the question.
pub(super) fn asks_for_logo(question: &str) -> Option<Language> {
    let question = question.trim().trim_end_matches(['.', '!']).to_lowercase();
    LOGO_FORMS
        .iter()
        .find(|(form, _)| question == *form)
        .map(|(_, language)| *language)
}

/// The company profile, or None with what to do first when there is none.
async fn profile(run: &mut Run<'_>) -> Result<Option<Value>, StatusCode> {
    let profile = run
        .owners
        .get(Owner::MasterData, PROFILE, run.scope, run.bearer)
        .await?;
    if profile.is_none() {
        run.say(
            "There is no company profile yet; set it up with the company's name first.".to_owned(),
            "Es gibt noch kein Firmenprofil; leg es zuerst mit dem Namen der Firma an.".to_owned(),
        );
    }
    Ok(profile)
}

pub(super) async fn prepare(run: &mut Run<'_>, address: Address) -> Result<(), StatusCode> {
    let Some(profile) = profile(run).await? else {
        return Ok(());
    };
    let previous = &profile["address"];
    let (Some(street), Some(postal_code), Some(city)) = (
        text(&previous["street"]),
        text(&previous["postal_code"]),
        text(&previous["city"]),
    ) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let old = format!("{street}, {postal_code} {city}");
    let new = format!(
        "{}, {} {}",
        address.street, address.postal_code, address.city
    );
    run.say(
        format!("Change the company address from {old} to {new}."),
        format!("Firmenadresse von {old} auf {new} ändern."),
    );
    run.say(
        "New documents show the new address; the rest of the company profile stays.".to_owned(),
        "Neue Belege zeigen die neue Adresse; der Rest des Firmenprofils bleibt.".to_owned(),
    );
    let address = json!({
        "street": address.street, "postal_code": address.postal_code, "city": address.city,
        "country": previous["country"],
    });
    let details = json!({"address": address, "previous_address": previous});
    run.prepared = Some(Prepared {
        kind: Kind::CompanyProfile,
        path: PROFILE.to_owned(),
        body: with(profile, "address", address).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        summary: String::new(),
        details,
    });
    Ok(())
}

pub(super) async fn prepare_logo(
    run: &mut Run<'_>,
    attached: Option<Attached>,
) -> Result<(), StatusCode> {
    let Some((attached, version)) =
        attached.and_then(|attached| attached.picture.map(|version| (attached, version)))
    else {
        run.say(
            "Attach the logo as a PNG, JPEG or SVG file and ask again.".to_owned(),
            "Häng das Logo als PNG-, JPEG- oder SVG-Datei an und frag noch einmal.".to_owned(),
        );
        return Ok(());
    };
    let Some(profile) = profile(run).await? else {
        return Ok(());
    };
    let file = &attached.file_name;
    run.say(
        format!("Use {file} as the company logo."),
        format!("{file} als Firmenlogo verwenden."),
    );
    run.say(
        "New documents show the new logo; the rest of the company profile stays.".to_owned(),
        "Neue Belege zeigen das neue Logo; der Rest des Firmenprofils bleibt.".to_owned(),
    );
    let logo = json!({"document_id": attached.source["id"], "version": version});
    run.prepared = Some(Prepared {
        kind: Kind::CompanyProfile,
        path: PROFILE.to_owned(),
        body: with(profile, "logo", logo.clone()).ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        summary: String::new(),
        details: json!({"logo": logo, "source": attached.source}),
    });
    Ok(())
}

/// The whole profile as Master Data takes it back, with one field changed.
fn with(profile: Value, field: &str, value: Value) -> Option<Value> {
    let Value::Object(mut body) = profile else {
        return None;
    };
    for read_only in ["id", "updated_at", "updated_by"] {
        body.remove(read_only);
    }
    let revision = body.remove("revision")?;
    body.insert("expected_revision".into(), revision);
    if let Some(logo) = body.get_mut("logo").filter(|logo| logo.is_object()) {
        *logo = json!({"document_id": logo["document_id"], "version": logo["version"]});
    }
    body.insert(field.into(), value);
    Some(Value::Object(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_a_logo_only_as_a_whole_sentence() {
        assert_eq!(asks_for_logo("Use this logo."), Some(Language::English));
        assert_eq!(asks_for_logo(" Nimm dieses Logo! "), Some(Language::German));
        assert_eq!(asks_for_logo("Use this logo for the customer"), None);
    }

    #[test]
    fn recognizes_a_whole_new_address_and_nothing_less() {
        let recognized = |text: &str| recognize(text, &text.to_lowercase());
        let address = |street: &str, postal_code: &str, city: &str| {
            Command::CompanyAddress(Address {
                street: street.into(),
                postal_code: postal_code.into(),
                city: city.into(),
            })
        };
        assert_eq!(
            recognized("Our address changed to Beispielweg 5, 70173 Stuttgart"),
            Some((
                address("Beispielweg 5", "70173", "Stuttgart"),
                Language::English
            ))
        );
        assert_eq!(
            recognized("Ändere unsere Adresse auf Hof 2, Beispielweg 5, 61231 Bad Nauheim"),
            Some((
                address("Hof 2, Beispielweg 5", "61231", "Bad Nauheim"),
                Language::German
            ))
        );
        for incomplete in [
            "Our address changed to Beispielweg 5",
            "Our address changed to Beispielweg 5, Stuttgart",
            "Our address changed to Beispielweg 5, Bad Nauheim",
            "Unsere Adresse ist jetzt Beispielweg 5, 70173",
        ] {
            assert_eq!(recognized(incomplete), None, "{incomplete}");
        }
    }
}
