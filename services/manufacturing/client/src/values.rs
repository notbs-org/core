use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{fmt, num::NonZeroU64};

/// Finished products and assemblies are whole eaches only.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Unit {
    #[serde(rename = "EA")]
    Each,
}

/// A positive whole-EA quantity encoded as a decimal JSON string.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WholeEa(NonZeroU64);

impl WholeEa {
    pub const fn new(pieces: NonZeroU64) -> Self {
        Self(pieces)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for WholeEa {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Serialize for WholeEa {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for WholeEa {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.starts_with('0') || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(de::Error::custom("expected a positive whole-EA quantity"));
        }
        text.parse().map(Self).map_err(de::Error::custom)
    }
}
