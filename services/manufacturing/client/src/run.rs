use crate::{Error, client};
use nabs_owner_http::{ResponseWithMetadata, Uuid};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, de::DeserializeOwned};
use std::fmt;

pub(crate) const MAX_PIECES: u32 = 1_000_000;
pub(crate) const MAX_INPUTS: usize = 32;
pub(crate) const MAX_RESPONSE_BYTES: usize = 8 * 1024;

/// A real measurement, including zero, in whole EA. The owner decides
/// whether it matches the instructions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MeasuredPieces(u32);

impl MeasuredPieces {
    pub const fn new(pieces: u32) -> Option<Self> {
        if pieces <= MAX_PIECES {
            Some(Self(pieces))
        } else {
            None
        }
    }

    pub const fn get(self) -> u32 {
        self.0
    }
}

impl Serialize for MeasuredPieces {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for MeasuredPieces {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse()
            .ok()
            .and_then(Self::new)
            .filter(|value| value.get().to_string() == text)
            .ok_or_else(|| de::Error::custom("expected a canonical whole-EA measurement"))
    }
}

pub(crate) fn run_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
    let text = String::deserialize(deserializer)?;
    Uuid::try_parse(&text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
        .ok_or_else(|| de::Error::custom("expected a canonical nonzero run identifier"))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunWriteOutcome<R> {
    Created(R),
    Replayed(R),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum RunConflict {
    BomChanged,
    StockRunAlreadyCompleted,
    MeasuredRecordExists,
    #[serde(other)]
    Other,
}

#[non_exhaustive]
pub enum RunError<E> {
    /// The request was invalid locally or the owner returned a definite rejection.
    Request(Error<E>),
    Conflict(Option<RunConflict>),
    /// The write may have committed; reconcile using the scoped readback.
    Uncertain(Error<E>),
}

impl<E> fmt::Display for RunError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(error) => fmt::Display::fmt(error, formatter),
            Self::Conflict(_) => {
                formatter.write_str("Manufacturing run conflicts with saved state")
            }
            Self::Uncertain(error) => write!(
                formatter,
                "Manufacturing run write outcome uncertain: {error}"
            ),
        }
    }
}

impl<E> fmt::Debug for RunError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl<E> std::error::Error for RunError<E> {}

pub(crate) fn decode<R: DeserializeOwned, E>(
    response: ResponseWithMetadata,
    matches: impl FnOnce(&R) -> bool,
) -> Result<R, Error<E>> {
    decode_bounded(response, MAX_RESPONSE_BYTES, matches)
}

pub(crate) fn decode_bounded<R: DeserializeOwned, E>(
    response: ResponseWithMetadata,
    max_bytes: usize,
    matches: impl FnOnce(&R) -> bool,
) -> Result<R, Error<E>> {
    if response.response.body.len() > max_bytes {
        return Err(Error::ResponseTooLarge);
    }
    response
        .metadata
        .require_json()
        .and_then(|()| response.metadata.require_no_store())
        .map_err(|_| Error::InvalidResponse)?;
    client::decode_read(response.response, matches)
}
