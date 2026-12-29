//! Classes named together with the attributes they need, `Nennleistung (KW)`. An attribute the
//! company already has under that name is reused, a missing one is created with the class, all in
//! one transaction. Checking the same request first says what is new and what stands in the way.
use super::{
    DEFINE, READ, Rejection, Result, body,
    model::{Attribute, Class, Object},
    repository::{
        ATTRIBUTES, AttributeVisibility, CLASSES, CURRENT_CLASSES, Record, append_together,
        collection, list,
    },
    written::same,
};
use crate::{domain::Scope, store::Store};
use axum::{
    Extension, Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
};
use mongodb::Collection;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

/// Whoever defines classes by name learns which there are.
pub(super) const PERMISSIONS: [&str; 2] = [READ, DEFINE];
/// As many as a person still reads before confirming.
const MAX_CLASSES: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Wanted {
    classes: Vec<WantedClass>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WantedClass {
    name: String,
    attributes: Vec<WantedAttribute>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WantedAttribute {
    name: String,
    constraint: serde_json::Value,
    required: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    New,
    Known,
    /// The name is taken by something else.
    Differs,
    UnknownUnit,
}

#[derive(Serialize)]
pub(super) struct Planned {
    classes: Vec<PlannedClass>,
}

#[derive(Serialize)]
struct PlannedClass {
    name: String,
    status: Status,
    /// Once it is stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Uuid>,
    attributes: Vec<PlannedAttribute>,
}

#[derive(Serialize)]
struct PlannedAttribute {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Uuid>,
    /// As the company has it when the name is known.
    #[serde(flatten)]
    definition: Attribute,
    required: bool,
    status: Status,
}

/// What a request stores, and what it says about it.
struct Plan {
    said: Planned,
    attributes: Vec<Record<Attribute>>,
    classes: Vec<Record<Class>>,
}

async fn all<T: DeserializeOwned + Send + Sync>(
    target: &Collection<Record<T>>,
    scope: Scope,
) -> Result<Vec<Record<T>>> {
    let mut rows = Vec::new();
    let mut after = None;
    loop {
        let (page, next) = list(target, scope, None, after, 200, AttributeVisibility::ALL).await?;
        rows.extend(page);
        after = next;
        if after.is_none() {
            return Ok(rows);
        }
    }
}

fn plan(
    scope: Scope,
    wanted: Wanted,
    known: Vec<Record<Attribute>>,
    classes: &[Record<Class>],
    units: &[String],
) -> Result<Plan> {
    if !(1..=MAX_CLASSES).contains(&wanted.classes.len()) {
        return Err(Rejection::Invalid("Name 1–8 classes"));
    }
    let stored = known.len();
    let mut known = known;
    let mut plan = Plan {
        said: Planned {
            classes: Vec::new(),
        },
        attributes: Vec::new(),
        classes: Vec::new(),
    };
    for (index, WantedClass { name, attributes }) in wanted.classes.into_iter().enumerate() {
        let mut slots = Vec::new();
        let mut said = Vec::new();
        for WantedAttribute {
            name,
            constraint,
            required,
        } in attributes
        {
            let mut asked = Attribute::named(name, constraint)
                .ok_or(Rejection::Invalid("Invalid attribute constraint"))?;
            let unit = asked.unit().map(|unit| crate::imports::unit(unit, units));
            let without_unit = unit == Some(None);
            if let Some(Some(code)) = unit {
                asked.set_unit(code);
            }
            if !without_unit {
                asked.validate().map_err(Rejection::Invalid)?;
            }
            asked.normalize();
            let mut called = known
                .iter()
                .enumerate()
                .filter(|(_, record)| record.is_called(&record.body.name, &asked.name));
            let first = called.clone().next();
            let fitting = called.find(|(_, record)| record.body.serves(&asked));
            let (status, definition, id) = match (fitting, first) {
                (Some((place, record)), _) => {
                    slots.push((record.id, required));
                    let old = place < stored;
                    let status = if old { Status::Known } else { Status::New };
                    (status, record.body.clone(), old.then_some(record.id))
                }
                (None, Some((_, record))) => (Status::Differs, record.body.clone(), None),
                (None, None) if without_unit => (Status::UnknownUnit, asked, None),
                (None, None) => {
                    let id = Uuid::new_v4();
                    slots.push((id, required));
                    known.push(Record::new(scope, id, 1, asked.clone()));
                    (Status::New, asked, None)
                }
            };
            said.push(PlannedAttribute {
                id,
                definition,
                required,
                status,
            });
        }
        let whole = slots.len() == said.len();
        let class = Class::of(name, slots);
        if whole {
            class.validate().map_err(Rejection::Invalid)?;
        }
        let earlier = &plan.said.classes[..index];
        if earlier
            .iter()
            .any(|earlier| same(&earlier.name, &class.name))
        {
            return Err(Rejection::Invalid("Name every class once"));
        }
        let taken = classes
            .iter()
            .find(|record| record.is_called(&record.body.name, &class.name));
        // The same class again is this request arriving twice.
        let status = match taken {
            Some(record) if whole && record.body.slots().eq(class.slots()) => Status::Known,
            Some(_) => Status::Differs,
            None => Status::New,
        };
        plan.said.classes.push(PlannedClass {
            name: class.name.clone(),
            status,
            id: taken.map(|record| record.id),
            attributes: said,
        });
        if status == Status::New && whole {
            plan.classes
                .push(Record::new(scope, Uuid::new_v4(), 1, class));
        }
    }
    plan.attributes = known.split_off(stored);
    Ok(plan)
}

impl Planned {
    fn possible(&self) -> bool {
        self.classes.iter().all(|class| {
            class.status != Status::Differs
                && class
                    .attributes
                    .iter()
                    .all(|a| matches!(a.status, Status::New | Status::Known))
        })
    }
}

async fn planned(store: &Store, scope: Scope, wanted: Wanted) -> Result<Plan> {
    let known = all(&collection(store.database(), ATTRIBUTES), scope).await?;
    let classes = all(&collection(store.database(), CURRENT_CLASSES), scope).await?;
    let units = store.registered_unit_codes(scope, 500).await?;
    plan(scope, wanted, known, &classes, &units)
}

/// What creating them would do; nothing is stored.
pub(super) async fn check(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    command: std::result::Result<Json<Object<Wanted>>, JsonRejection>,
) -> Result<Json<Planned>> {
    Ok(Json(planned(&store, scope, body(command)?).await?.said))
}

pub(super) async fn create(
    State(store): State<Store>,
    Extension(scope): Extension<Scope>,
    command: std::result::Result<Json<Object<Wanted>>, JsonRejection>,
) -> Result<(StatusCode, Json<Planned>)> {
    let Plan {
        mut said,
        attributes,
        classes,
    } = planned(&store, scope, body(command)?).await?;
    if !said.possible() {
        return Err(Rejection::Conflict);
    }
    if classes.is_empty() {
        return Ok((StatusCode::OK, Json(said)));
    }
    append_together(
        &store,
        &attributes,
        ATTRIBUTES,
        &classes,
        (CLASSES, CURRENT_CLASSES),
    )
    .await?;
    let mut created = classes.iter();
    for class in &mut said.classes {
        if class.status == Status::New {
            let record = created.next();
            class.id = record.map(|record| record.id);
            let ids = record.into_iter().flat_map(|r| r.body.attribute_ids());
            for (attribute, id) in class.attributes.iter_mut().zip(ids) {
                attribute.id = Some(id);
            }
        }
    }
    Ok((StatusCode::CREATED, Json(said)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const SCOPE: Scope = Scope {
        tenant: Uuid::from_u128(1),
        organization: Uuid::from_u128(2),
        actor: Uuid::from_u128(3),
    };

    fn attribute(id: u128, name: &str, constraint: Value) -> Record<Attribute> {
        let attribute = Attribute::named(name.into(), constraint).unwrap();
        Record::new(SCOPE, Uuid::from_u128(id), 1, attribute)
    }

    fn planned(request: Value, classes: &[Record<Class>]) -> Result<Plan> {
        let known = vec![
            attribute(
                10,
                "Einsatzort",
                json!({"type": "enum", "allowed_values": ["Werk", "Kunde"]}),
            ),
            attribute(11, "Dauer", json!({"type": "decimal", "unit": "H"})),
        ];
        let wanted = serde_json::from_value(request).unwrap();
        plan(SCOPE, wanted, known, classes, &[])
    }

    #[test]
    fn a_class_reuses_what_there_is_and_brings_the_rest() {
        let request = json!({"classes": [
            {"name": "Inbetriebnahme", "attributes": [
                {"name": "einsatzort", "required": true,
                 "constraint": {"type": "enum", "allowed_values": ["Kunde"]}},
                {"name": "Dauer", "required": false,
                 "constraint": {"type": "decimal", "unit": "Stunde"}},
                {"name": "Nachweis", "required": false, "constraint": {"type": "boolean"}}]},
            {"name": "Wartung", "attributes": [
                {"name": "Nachweis", "required": true, "constraint": {"type": "boolean"}}]},
        ]});
        let plan = planned(request.clone(), &[]).unwrap_or_else(|_| panic!("not planned"));
        assert!(plan.said.possible());
        let said = serde_json::to_value(&plan.said).unwrap();
        let first = &said["classes"][0];
        assert_eq!(first["status"], "new");
        assert_eq!(first["attributes"][0]["status"], "known");
        assert_eq!(
            first["attributes"][0]["constraint"]["allowed_values"],
            json!(["Werk", "Kunde"])
        );
        assert_eq!(first["attributes"][1]["constraint"]["unit"], "H");
        assert_eq!(first["attributes"][2]["status"], "new");
        // Both classes share the one new attribute.
        assert_eq!(plan.attributes.len(), 1);
        assert_eq!(plan.classes.len(), 2);
        let shared = plan.classes[1].body.attribute_ids().next();
        assert_eq!(plan.classes[0].body.attribute_ids().last(), shared);

        // Sent again with nothing new in it, a stored class stands as it is.
        let again = json!({"classes": [{"name": "inbetriebnahme", "attributes": [
            {"name": "Dauer", "required": false, "constraint": {"type": "decimal", "unit": "H"}}]}]});
        let duration = Class::of("Inbetriebnahme".into(), vec![(Uuid::from_u128(11), false)]);
        let stored = [Record::new(SCOPE, Uuid::from_u128(20), 1, duration)];
        let plan = planned(again, &stored).unwrap_or_else(|_| panic!("not planned"));
        assert!(plan.said.possible() && plan.classes.is_empty());
        // With other attributes the name is taken.
        let plan = planned(request, &stored).unwrap_or_else(|_| panic!("not planned"));
        assert!(!plan.said.possible());
    }

    #[test]
    fn what_does_not_fit_is_named_and_not_stored() {
        let one = |attribute: Value| json!({"classes": [{"name": "W", "attributes": [attribute]}]});
        for (attribute, status) in [
            (
                json!({"name": "Dauer", "required": true, "constraint": {"type": "text"}}),
                "differs",
            ),
            (
                json!({"name": "Druck", "required": true,
                       "constraint": {"type": "decimal", "unit": "bar"}}),
                "unknown_unit",
            ),
        ] {
            let plan = planned(one(attribute), &[]).unwrap_or_else(|_| panic!("not planned"));
            assert!(!plan.said.possible());
            assert!(plan.attributes.is_empty() && plan.classes.is_empty());
            let said = serde_json::to_value(&plan.said).unwrap();
            assert_eq!(said["classes"][0]["attributes"][0]["status"], status);
        }
        for request in [
            json!({"classes": []}),
            json!({"classes": [{"name": "W", "attributes": []}]}),
            one(json!({"name": "X", "required": true, "constraint": {"type": "colour"}})),
        ] {
            assert!(planned(request, &[]).is_err());
        }
    }
}
