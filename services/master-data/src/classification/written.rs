//! A class and its attributes as a person writes them, `Nennleistung: 2 kW`, turned into the next
//! assignment of an Article. Only classes and attributes that exist are used: whatever does not
//! fit is answered with what there is.
use super::{
    model::{Assignment, Attribute, Class, FacetKind, Nominal, SlotReason, Value},
    repository::{
        AttributeVisibility, CURRENT_ASSIGNMENTS, CURRENT_CLASSES, Record, collection, definitions,
        list, records,
    },
};
use crate::{
    domain::Scope,
    store::{InsertError, Store},
};
use mongodb::error::Result as Stored;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// The marker that takes a value away, as in every other column.
const CLEAR: &str = "-";
/// At most this many names in an answer.
const NAMED: usize = 30;

/// One attribute before and after; nothing before for a new value, nothing after for a cleared one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Change {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) after: Option<String>,
}

/// The next assignment of one Article.
pub(crate) struct Planned {
    revision: i32,
    assignment: Assignment,
    /// The class the Article has afterwards, and whether it has none yet.
    pub(crate) class: String,
    pub(crate) classed: bool,
    pub(crate) attributes: Vec<Change>,
}

/// The current classes, their attributes, and what the Articles in question carry.
pub(crate) struct Classes {
    classes: Vec<Record<Class>>,
    attributes: BTreeMap<Uuid, Record<Attribute>>,
    assigned: BTreeMap<Uuid, Record<Assignment>>,
    /// The codes of the company's own units.
    units: Vec<String>,
}

pub(crate) async fn load(
    store: &Store,
    scope: Scope,
    articles: impl Iterator<Item = Uuid>,
    units: &[String],
) -> Stored<Classes> {
    let current = collection::<Class>(store.database(), CURRENT_CLASSES);
    let mut classes = Vec::new();
    let mut after = None;
    loop {
        let (page, next) =
            list(&current, scope, None, after, 200, AttributeVisibility::ALL).await?;
        classes.extend(page);
        after = next;
        if after.is_none() {
            break;
        }
    }
    let ids = classes.iter().flat_map(|class| class.body.attribute_ids());
    let attributes = definitions(store, scope, ids).await?;
    let current = collection::<Assignment>(store.database(), CURRENT_ASSIGNMENTS);
    let assigned = records(&current, scope, articles).await?;
    Ok(Classes {
        classes,
        attributes,
        assigned,
        units: units.to_vec(),
    })
}

pub(super) fn same(left: &str, right: &str) -> bool {
    left.trim().to_lowercase() == right.trim().to_lowercase()
}

impl<T> Record<T> {
    /// Whether a person means this one: its name, or a label or synonym in German or English.
    pub(super) fn is_called(&self, name: &str, said: &str) -> bool {
        same(name, said) || self.localizations.terms().any(|term| same(term, said))
    }
}

/// `name: value` pairs, one per line or separated by `;`. A part without a colon goes on with the
/// value before it.
fn pairs(text: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for part in text.split(['\n', ';']).map(str::trim) {
        match (part.split_once(':'), pairs.last_mut()) {
            _ if part.is_empty() => {}
            (Some((name, value)), _) => pairs.push((name.trim().into(), value.trim().into())),
            (None, Some((_, value))) => {
                value.push_str("; ");
                value.push_str(part);
            }
            (None, None) => pairs.push((part.into(), String::new())),
        }
    }
    pairs
}

impl Attribute {
    /// What a value of it looks like.
    pub(super) fn hint(&self) -> String {
        match self.facet_kind() {
            FacetKind::Text => "text".into(),
            FacetKind::Integer => "whole number".into(),
            FacetKind::Boolean => "yes or no".into(),
            FacetKind::Decimal(unit) => unit.into(),
            FacetKind::Enum(values) | FacetKind::MultiSelect(values) => values.join(" | "),
        }
    }

    /// The value as text states it, in the unit of the attribute.
    fn read(&self, text: &str, units: &[String]) -> Option<Nominal> {
        let choice = |choices: &[String], said: &str| {
            choices.iter().find(|choice| same(choice, said)).cloned()
        };
        match self.facet_kind() {
            FacetKind::Text => Some(Nominal::Text { value: text.into() }),
            FacetKind::Integer => {
                let value = crate::imports::decimal(text)?.parse().ok()?;
                Some(Nominal::Integer { value })
            }
            FacetKind::Boolean => match text.to_lowercase().as_str() {
                "ja" | "yes" | "true" | "wahr" => Some(Nominal::Boolean { value: true }),
                "nein" | "no" | "false" | "falsch" => Some(Nominal::Boolean { value: false }),
                _ => None,
            },
            FacetKind::Decimal(unit) => {
                let end = text
                    .find(|sign: char| !sign.is_ascii_digit() && !".,".contains(sign))
                    .unwrap_or(text.len());
                let (number, said) = (&text[..end], text[end..].trim());
                let fits = said.is_empty()
                    || same(said, unit)
                    || crate::imports::unit(said, units).as_deref() == Some(unit);
                fits.then(|| {
                    Some(Nominal::Decimal {
                        value: crate::imports::decimal(number)?,
                        unit: unit.into(),
                    })
                })?
            }
            FacetKind::Enum(values) => choice(values, text).map(|value| Nominal::Enum { value }),
            FacetKind::MultiSelect(ids) => {
                let mut values = text
                    .split(',')
                    .map(|said| choice(ids, said))
                    .collect::<Option<Vec<_>>>()?;
                values.sort_unstable();
                Some(Nominal::MultiSelect { values })
            }
        }
    }
}

impl Classes {
    fn names(&self) -> String {
        let mut names: Vec<&str> = self.classes.iter().map(|c| c.body.name.as_str()).collect();
        names.sort_unstable();
        let more = if names.len() > NAMED { ", …" } else { "" };
        names.truncate(NAMED);
        format!("{}{more}", names.join(", "))
    }

    fn class(&self, said: &str) -> Result<&Record<Class>, String> {
        let mut fitting = self
            .classes
            .iter()
            .filter(|class| class.is_called(&class.body.name, said));
        match (fitting.next(), fitting.next()) {
            (Some(class), None) => Ok(class),
            (None, _) if self.classes.is_empty() => {
                Err("class: there are no classes yet; create one in the master data under article classes (permission Define classifications)".to_owned())
            }
            (None, _) => Err(format!(
                "class: {said} is not a class; there are: {}",
                self.names()
            )),
            _ => Err(format!("class: several classes are called {said}")),
        }
    }

    /// The attributes of a class with what their values look like.
    fn described(&self, class: &Class) -> String {
        class
            .attribute_ids()
            .filter_map(|id| self.attributes.get(&id))
            .map(|attribute| format!("{} ({})", attribute.body.name, attribute.body.hint()))
            .collect::<Vec<_>>()
            .join("; ")
    }

    fn name(&self, id: Uuid) -> &str {
        self.attributes
            .get(&id)
            .map_or("", |attribute| attribute.body.name.as_str())
    }

    /// What the row changes at the Article; `None` when it says nothing new.
    pub(crate) fn plan(
        &self,
        article: Option<Uuid>,
        class: Option<&str>,
        attributes: Option<&str>,
    ) -> Result<Option<Planned>, Vec<String>> {
        let before = article.and_then(|id| self.assigned.get(&id));
        let class = match (class, before) {
            (Some(said), _) => self.class(said).map_err(|error| vec![error])?,
            (None, _) if attributes.is_none() => return Ok(None),
            (None, Some(before)) => self
                .classes
                .iter()
                .find(|class| class.id == before.body.class_id)
                .ok_or_else(|| vec!["class: the class of this Article is gone".to_owned()])?,
            (None, None) => {
                return Err(vec![format!(
                    "class: name the class these attributes belong to; there are: {}",
                    self.names()
                )]);
            }
        };
        if before.is_some_and(|before| before.body.class_id != class.id) {
            return Err(vec![
                "class: the Article already has another class, and that stays".to_owned(),
            ]);
        }
        let mut errors = Vec::new();
        let slots: Vec<Uuid> = class.body.attribute_ids().collect();
        let mut values: BTreeMap<Uuid, Nominal> = before
            .into_iter()
            .flat_map(|before| &before.body.values)
            .filter(|value| slots.contains(&value.attribute_id))
            .map(|value| (value.attribute_id, value.nominal.clone()))
            .collect();
        let old = values.clone();
        for (name, text) in pairs(attributes.unwrap_or_default()) {
            let known = slots
                .iter()
                .filter_map(|id| self.attributes.get(id))
                .find(|attribute| attribute.is_called(&attribute.body.name, &name));
            let Some(attribute) = known else {
                errors.push(format!(
                    "attributes: {name} is not an attribute of {}; it has: {}",
                    class.body.name,
                    self.described(&class.body)
                ));
                continue;
            };
            if text == CLEAR {
                values.remove(&attribute.id);
                continue;
            }
            match attribute.body.read(&text, &self.units) {
                Some(nominal) => {
                    values.insert(attribute.id, nominal);
                }
                None => errors.push(format!(
                    "attributes: {text} does not fit {} ({})",
                    attribute.body.name,
                    attribute.body.hint()
                )),
            }
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        let assignment = Assignment {
            class_id: class.id,
            class_revision: class.revision,
            values: values
                .iter()
                .map(|(&attribute_id, nominal)| Value {
                    attribute_id,
                    nominal: nominal.clone(),
                })
                .collect(),
        };
        let definition = |id: &Uuid| self.attributes.get(id).map(|record| &record.body);
        if let Err(error) = assignment.validate_values(&class.body, definition) {
            let name = self.name(error.attribute_id);
            return Err(vec![match error.reason {
                SlotReason::RequiredMissing => {
                    format!("attributes: {} needs a value for {name}", class.body.name)
                }
                reason => format!("attributes: {name}: {}", reason.detail()),
            }]);
        }
        let attributes: Vec<Change> = slots
            .iter()
            .filter(|id| old.get(id) != values.get(id))
            .map(|id| Change {
                name: self.name(*id).to_owned(),
                before: old.get(id).map(ToString::to_string),
                after: values.get(id).map(ToString::to_string),
            })
            .collect();
        if before.is_some() && attributes.is_empty() {
            return Ok(None);
        }
        Ok(Some(Planned {
            revision: before.map_or(0, |before| before.revision) + 1,
            assignment,
            class: class.body.name.clone(),
            classed: before.is_none(),
            attributes,
        }))
    }
}

/// The classes by name, each with its attributes and what their values look like, and which of
/// them every article needs.
pub(crate) async fn overview(store: &Store, scope: Scope) -> Stored<Vec<[String; 3]>> {
    let known = load(store, scope, std::iter::empty(), &[]).await?;
    let mut classes: Vec<_> = known
        .classes
        .iter()
        .map(|class| {
            let needed = class.body.slots().filter(|(_, required)| *required);
            let needed: Vec<&str> = needed.map(|(id, _)| known.name(id)).collect();
            [
                class.body.name.clone(),
                known.described(&class.body),
                needed.join("; "),
            ]
        })
        .collect();
    classes.sort_unstable();
    Ok(classes)
}

/// The class and the attributes of these Articles as the import reads them back.
pub(crate) async fn described(
    store: &Store,
    scope: Scope,
    articles: impl Iterator<Item = Uuid>,
) -> Stored<BTreeMap<Uuid, (String, String)>> {
    let known = load(store, scope, articles, &[]).await?;
    let mut described = BTreeMap::new();
    for (id, assigned) in &known.assigned {
        let class = known
            .classes
            .iter()
            .find(|c| c.id == assigned.body.class_id);
        let Some(class) = class else { continue };
        // In the order of the class, as the Article's page shows them.
        let values: BTreeMap<_, _> = assigned.body.written().collect();
        let attributes: Vec<String> = class
            .body
            .attribute_ids()
            .filter_map(|id| Some(format!("{}: {}", known.name(id), values.get(&id)?)))
            .collect();
        described.insert(*id, (class.body.name.clone(), attributes.join("; ")));
    }
    Ok(described)
}

/// Appends the assignment; a conflict when the Article was classified meanwhile.
pub(crate) async fn save(
    store: &Store,
    scope: Scope,
    article: Uuid,
    planned: Planned,
) -> Result<(), InsertError> {
    super::store_assignment(store, scope, article, planned.revision, planned.assignment)
        .await
        .map(drop)
}
