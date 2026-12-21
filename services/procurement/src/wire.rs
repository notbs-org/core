//! Shapes on the wire: canonical identifiers, article codes, JSON objects and draft status.
use serde::{Deserialize, Deserializer, Serialize, de};
use std::{fmt, marker::PhantomData};
use uuid::Uuid;

pub(super) fn revision(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(super) fn canonical_uuid(value: &str) -> Option<Uuid> {
    Uuid::try_parse(value)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == value)
}

pub(super) mod canonical_id {
    use super::*;

    pub fn deserialize<'de, D: Deserializer<'de>>(input: D) -> Result<Uuid, D::Error> {
        canonical_uuid(&String::deserialize(input)?)
            .ok_or_else(|| de::Error::custom("expected a nonzero canonical UUID"))
    }

    pub use uuid::serde::hyphenated::serialize;
}

/// A saved, non-binding draft.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Status {
    Draft,
}

// Derived struct deserializers also accept positional arrays. Require objects
// without collecting into a JSON map first (which would erase duplicate fields).
pub(super) struct JsonObject<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for JsonObject<T> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for ObjectVisitor<T> {
            type Value = JsonObject<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map)).map(JsonObject)
            }
        }

        input.deserialize_map(ObjectVisitor(PhantomData))
    }
}
