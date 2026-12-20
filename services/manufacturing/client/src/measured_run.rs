//! Manufacturing's v2 measured-material contract, also referenced by Inventory v2.

use crate::{
    AsyncClient, Error, InputError, ProblemCode, RunConflict, RunError, RunWriteOutcome, Scope,
    client::{check_revision, check_scope, check_sku},
    run::{decode_bounded, run_id},
};
use nabs_owner_http::{Method, Request, ResponseWithMetadata, Uuid};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use std::{collections::HashSet, future::Future};

mod planning;
pub use planning::{MeasuredRequirement, PlannedYield};

const MAX_INPUTS: usize = 16;
const MAX_RESIDUES: usize = 8;
const MAX_REPLY_BYTES: usize = 32 * 1024;
const MICRO: u128 = 1_000_000;

/// Nonnegative exact kilograms, serialized as `{"value":"…","unit":"KG"}`.
/// The contract allows up to 18 whole digits and six fractional digits.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct KgQuantity(u128);

impl KgQuantity {
    pub fn from_microunits(value: u128) -> Result<Self, InputError> {
        (value < 10_u128.pow(24))
            .then_some(Self(value))
            .ok_or(InputError::Quantity)
    }

    pub fn microunits(self) -> u128 {
        self.0
    }

    /// Parse the canonical decimal string, without conversion or rounding.
    pub fn parse(value: &str) -> Result<Self, InputError> {
        parse_decimal(value).map(Self).ok_or(InputError::Quantity)
    }

    pub fn is_on_increment(self, increment: Self) -> bool {
        increment.0 > 0 && self.0.is_multiple_of(increment.0)
    }
}

fn parse_decimal(value: &str) -> Option<u128> {
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() && !fraction.ends_with('0') => {
            (whole, fraction)
        }
        Some(_) => return None,
        None => (value, ""),
    };
    if !(1..=18).contains(&whole.len())
        || (whole != "0" && whole.starts_with('0'))
        || fraction.len() > 6
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    format!("{whole}{fraction:0<6}").parse().ok()
}

fn format_decimal(microunits: u128) -> String {
    let whole = microunits / MICRO;
    let fraction = microunits % MICRO;
    if fraction == 0 {
        whole.to_string()
    } else {
        format!("{whole}.{fraction:06}")
            .trim_end_matches('0')
            .to_owned()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WireQuantity {
    value: String,
    unit: Kilogram,
}

#[derive(Deserialize, Serialize)]
enum Kilogram {
    #[serde(rename = "KG")]
    Kg,
}

impl Serialize for KgQuantity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WireQuantity {
            value: format_decimal(self.0),
            unit: Kilogram::Kg,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for KgQuantity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = WireQuantity::deserialize(deserializer)?;
        Self::parse(&wire.value).map_err(|_| serde::de::Error::custom("invalid exact KG quantity"))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredItem {
    pub sku: String,
    /// Null identifies unversioned stock. A revision identifies an exact good output.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub revision: Option<String>,
}

impl MeasuredItem {
    pub fn validate(&self) -> Result<(), InputError> {
        check_sku(&self.sku)?;
        if let Some(revision) = &self.revision {
            check_revision(revision)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MeasuredMaterialRole {
    Input,
    GoodOutput,
    StockableResidue,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredMaterialPin {
    pub item: MeasuredItem,
    pub role: MeasuredMaterialRole,
    #[serde(deserialize_with = "run_id")]
    pub article_id: Uuid,
    pub unit_roles_revision: i32,
    pub stock_increment: KgQuantity,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseMeasuredDefinition {
    pub inputs: Vec<MeasuredItem>,
    pub stockable_residues: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredDefinition {
    pub sku: String,
    pub revision: String,
    #[serde(deserialize_with = "run_id")]
    pub released_by: Uuid,
    pub materials: Vec<MeasuredMaterialPin>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Measurement {
    pub item: MeasuredItem,
    pub quantity: KgQuantity,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredRunActuals {
    pub definition_sku: String,
    pub definition_revision: String,
    #[serde(deserialize_with = "run_id")]
    pub warehouse_id: Uuid,
    pub inputs: Vec<Measurement>,
    pub good_output: KgQuantity,
    pub stockable_residues: Vec<Measurement>,
    /// Explicit nonnegative difference; it has no stock identity.
    pub unexplained_variance: KgQuantity,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredMaterialActual {
    pub pin: MeasuredMaterialPin,
    pub quantity: KgQuantity,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredRunCompletion {
    #[serde(deserialize_with = "run_id")]
    pub run_id: Uuid,
    #[serde(deserialize_with = "run_id")]
    pub tenant_id: Uuid,
    #[serde(deserialize_with = "run_id")]
    pub organization_id: Uuid,
    #[serde(deserialize_with = "run_id")]
    pub warehouse_id: Uuid,
    #[serde(deserialize_with = "run_id")]
    pub recorded_by: Uuid,
    pub definition_sku: String,
    pub definition_revision: String,
    pub materials: Vec<MeasuredMaterialActual>,
    pub unexplained_variance: KgQuantity,
}

impl ReleaseMeasuredDefinition {
    fn validate(&self, good_sku: &str) -> Result<(), InputError> {
        let mut skus = HashSet::from([good_sku]);
        if !(1..=MAX_INPUTS).contains(&self.inputs.len())
            || self.stockable_residues.len() > MAX_RESIDUES
            || self
                .inputs
                .iter()
                .any(|item| item.validate().is_err() || !skus.insert(&item.sku))
            || self
                .stockable_residues
                .iter()
                .any(|sku| check_sku(sku).is_err() || !skus.insert(sku))
        {
            return Err(InputError::MeasuredMaterials);
        }
        Ok(())
    }

    fn matches(&self, pins: &[MeasuredMaterialPin]) -> bool {
        self.inputs.len() + self.stockable_residues.len() + 1 == pins.len()
            && pins.iter().all(|pin| match pin.role {
                MeasuredMaterialRole::Input => self.inputs.contains(&pin.item),
                MeasuredMaterialRole::GoodOutput => true,
                MeasuredMaterialRole::StockableResidue => {
                    self.stockable_residues.contains(&pin.item.sku)
                }
            })
    }
}

impl MeasuredDefinition {
    fn valid_for(&self, sku: &str, revision: &str) -> bool {
        self.sku == sku
            && self.revision == revision
            && !self.released_by.is_nil()
            && valid_pins(sku, revision, self.materials.iter())
    }
}

impl MeasuredRunActuals {
    fn pinned_materials(
        &self,
        definition: &MeasuredDefinition,
    ) -> Result<Vec<MeasuredMaterialActual>, InputError> {
        if self.warehouse_id.is_nil() {
            return Err(InputError::MeasuredWarehouse);
        }
        if !definition.valid_for(&self.definition_sku, &self.definition_revision) {
            return Err(InputError::MeasuredDefinition);
        }
        // Check the counts per role before resolving identities. With distinct
        // pins, finding every item also excludes duplicate actuals.
        let input_count = definition
            .materials
            .iter()
            .filter(|pin| pin.role == MeasuredMaterialRole::Input)
            .count();
        if self.inputs.len() != input_count
            || self.stockable_residues.len() != definition.materials.len() - input_count - 1
        {
            return Err(InputError::MeasuredMaterials);
        }
        definition
            .materials
            .iter()
            .map(|pin| {
                let measurements = match pin.role {
                    MeasuredMaterialRole::Input => &self.inputs,
                    MeasuredMaterialRole::StockableResidue => &self.stockable_residues,
                    MeasuredMaterialRole::GoodOutput => {
                        return Ok(MeasuredMaterialActual {
                            pin: pin.clone(),
                            quantity: self.good_output,
                        });
                    }
                };
                let measurement = measurements
                    .iter()
                    .find(|measurement| measurement.item == pin.item)
                    .ok_or(InputError::MeasuredMaterials)?;
                Ok(MeasuredMaterialActual {
                    pin: pin.clone(),
                    quantity: measurement.quantity,
                })
            })
            .collect()
    }
}

impl MeasuredMaterialActual {
    /// Check the pinned identities, exact increments and explicit mass balance
    /// shared by Manufacturing completions and Inventory posting evidence.
    pub fn reconciles<'a>(
        sku: &str,
        revision: &str,
        materials: impl ExactSizeIterator<Item = &'a Self> + Clone,
        variance: KgQuantity,
    ) -> bool {
        if !valid_pins(sku, revision, materials.clone().map(|line| &line.pin)) {
            return false;
        }
        let (mut inputs, mut outputs) = (0_u128, 0_u128);
        for line in materials {
            let amount = line.quantity.microunits();
            if amount == 0 || !line.quantity.is_on_increment(line.pin.stock_increment) {
                return false;
            }
            // At most 25 quantities of less than 10^24 microunits.
            if line.pin.role == MeasuredMaterialRole::Input {
                inputs += amount;
            } else {
                outputs += amount;
            }
        }
        inputs.checked_sub(outputs) == Some(variance.microunits())
    }
}

impl MeasuredRunCompletion {
    fn valid_for(&self, run: Uuid, scope: Scope) -> bool {
        self.run_id == run
            && self.tenant_id == scope.tenant_id
            && self.organization_id == scope.organization_id
            && MeasuredMaterialActual::reconciles(
                &self.definition_sku,
                &self.definition_revision,
                self.materials.iter(),
                self.unexplained_variance,
            )
    }
}

fn valid_pins<'a>(
    sku: &str,
    revision: &str,
    pins: impl ExactSizeIterator<Item = &'a MeasuredMaterialPin>,
) -> bool {
    if !(2..=MAX_INPUTS + 1 + MAX_RESIDUES).contains(&pins.len())
        || check_sku(sku).is_err()
        || check_revision(revision).is_err()
    {
        return false;
    }
    let mut skus = HashSet::new();
    let (mut inputs, mut good, mut residues) = (0, 0, 0);
    for pin in pins {
        if pin.item.validate().is_err()
            || !skus.insert(&pin.item.sku)
            || pin.article_id.is_nil()
            || pin.unit_roles_revision < 1
            || pin.stock_increment.microunits() == 0
        {
            return false;
        }
        match pin.role {
            MeasuredMaterialRole::Input => inputs += 1,
            MeasuredMaterialRole::GoodOutput
                if pin.item.sku == sku && pin.item.revision.as_deref() == Some(revision) =>
            {
                good += 1;
            }
            MeasuredMaterialRole::StockableResidue if pin.item.revision.is_none() => residues += 1,
            _ => return false,
        }
    }
    (1..=MAX_INPUTS).contains(&inputs) && good == 1 && residues <= MAX_RESIDUES
}

impl<T, M, F, E> AsyncClient<T, M>
where
    T: Fn(Scope, Request<M>, usize) -> F,
    M: From<Method>,
    F: Future<Output = Result<ResponseWithMetadata, E>>,
{
    /// Read the immutable definition using `manufacturing.measured-run.read`.
    pub async fn measured_definition(
        &self,
        sku: &str,
        revision: &str,
    ) -> Result<MeasuredDefinition, Error<E>> {
        let request = measured_request(
            self.transport.scope(),
            Method::Get,
            definition_path(sku, revision)?,
            None::<&()>,
        )?;
        self.read_measured(request, |saved: &MeasuredDefinition| {
            saved.valid_for(sku, revision)
        })
        .await
    }

    /// Release once with the measured-run read and release grants. First release
    /// also requires the caller's Article and unit-role read grants in Master Data.
    /// On uncertainty, read the exact revision; retain the body, actor and scope
    /// for a deliberate replay at that revision.
    pub async fn release_measured_definition(
        &self,
        sku: &str,
        revision: &str,
        intent: &ReleaseMeasuredDefinition,
    ) -> Result<RunWriteOutcome<MeasuredDefinition>, RunError<E>> {
        let path = definition_path(sku, revision).map_err(RunError::Request)?;
        intent
            .validate(sku)
            .map_err(|error| RunError::Request(Error::InvalidInput(error)))?;
        let request = measured_request(self.transport.scope(), Method::Put, path, Some(intent))
            .map_err(RunError::Request)?;
        self.write_measured(request, |saved: &MeasuredDefinition| {
            saved.valid_for(sku, revision) && intent.matches(&saved.materials)
        })
        .await
    }

    /// Read immutable measurements by run ID using `manufacturing.measured-run.read`.
    pub async fn measured_run_completion(
        &self,
        run: Uuid,
    ) -> Result<MeasuredRunCompletion, Error<E>> {
        let scope = self.transport.scope();
        let request = measured_request(scope, Method::Get, completion_path(run)?, None::<&()>)?;
        self.read_measured(request, |saved: &MeasuredRunCompletion| {
            saved.valid_for(run, scope)
        })
        .await
    }

    /// Record once using the measured-run read and complete grants. Pass the
    /// released definition from the same scope to check the exact frozen pins.
    /// On uncertainty, read by run ID. A deliberate replay retains the same
    /// run ID, measurements, verified actor and scope.
    pub async fn record_measured_run_completion(
        &self,
        run: Uuid,
        definition: &MeasuredDefinition,
        actuals: &MeasuredRunActuals,
    ) -> Result<RunWriteOutcome<MeasuredRunCompletion>, RunError<E>> {
        let scope = self.transport.scope();
        let path = completion_path(run).map_err(RunError::Request)?;
        let expected = actuals
            .pinned_materials(definition)
            .map_err(|error| RunError::Request(Error::InvalidInput(error)))?;
        if !MeasuredMaterialActual::reconciles(
            &definition.sku,
            &definition.revision,
            expected.iter(),
            actuals.unexplained_variance,
        ) {
            return Err(RunError::Request(Error::InvalidInput(InputError::Quantity)));
        }
        let request = measured_request(scope, Method::Post, path, Some(actuals))
            .map_err(RunError::Request)?;
        self.write_measured(request, |saved: &MeasuredRunCompletion| {
            saved.valid_for(run, scope)
                && saved.definition_sku == definition.sku
                && saved.definition_revision == definition.revision
                && saved.warehouse_id == actuals.warehouse_id
                && saved.unexplained_variance == actuals.unexplained_variance
                && saved.materials.len() == expected.len()
                && saved.materials.iter().all(|line| expected.contains(line))
        })
        .await
    }

    async fn read_measured<R: DeserializeOwned>(
        &self,
        request: Request<M>,
        matches: impl FnOnce(&R) -> bool,
    ) -> Result<R, Error<E>> {
        let reply = self
            .transport
            .send(request, MAX_REPLY_BYTES)
            .await
            .map_err(Error::Transport)?;
        if reply.response.status != 200 {
            return Err(measured_error(&reply));
        }
        decode_bounded(reply, MAX_REPLY_BYTES, matches)
    }

    async fn write_measured<R: DeserializeOwned>(
        &self,
        request: Request<M>,
        matches: impl FnOnce(&R) -> bool,
    ) -> Result<RunWriteOutcome<R>, RunError<E>> {
        let reply = self
            .transport
            .send(request, MAX_REPLY_BYTES)
            .await
            .map_err(|error| RunError::Uncertain(Error::Transport(error)))?;
        match reply.response.status {
            200 => decode_bounded(reply, MAX_REPLY_BYTES, matches).map(RunWriteOutcome::Replayed),
            201 => decode_bounded(reply, MAX_REPLY_BYTES, matches).map(RunWriteOutcome::Created),
            409 => match measured_error(&reply) {
                Error::Conflict(problem) => {
                    let code = problem.map(|problem| match problem.code {
                        ProblemCode::Other(code) if code == "measured_record_exists" => {
                            RunConflict::MeasuredRecordExists
                        }
                        _ => RunConflict::Other,
                    });
                    return Err(RunError::Conflict(code));
                }
                error => Err(error),
            },
            400 | 401 | 403 | 404 | 413 | 415 | 422 => {
                return Err(RunError::Request(measured_error(&reply)));
            }
            _ => Err(measured_error(&reply)),
        }
        .map_err(RunError::Uncertain)
    }
}

fn definition_path<E>(sku: &str, revision: &str) -> Result<String, Error<E>> {
    check_sku(sku).map_err(Error::InvalidInput)?;
    check_revision(revision).map_err(Error::InvalidInput)?;
    Ok(format!(
        "/v1/manufacturing/measured-definitions/{sku}/{revision}"
    ))
}

fn completion_path<E>(run: Uuid) -> Result<String, Error<E>> {
    if run.is_nil() {
        return Err(Error::InvalidInput(InputError::RunId));
    }
    Ok(format!("/v1/manufacturing/measured-runs/{run}/completion"))
}

fn measured_request<M: From<Method>, E>(
    scope: Scope,
    method: Method,
    path: String,
    payload: Option<&impl Serialize>,
) -> Result<Request<M>, Error<E>> {
    check_scope(scope)?;
    Request::encode(method, path, payload)
        .map(|request| request.with_method(method.into()))
        .map_err(|_| Error::Encode)
}

fn measured_error<E>(reply: &ResponseWithMetadata) -> Error<E> {
    if reply.response.body.len() > MAX_REPLY_BYTES {
        return Error::ResponseTooLarge;
    }
    Error::from_response(&reply.response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_kilograms_round_trip_and_reject_other_units_or_noncanonical_amounts() {
        for value in ["0", "0.000001", "70", "94.75", "999999999999999999.999999"] {
            let kg = KgQuantity::parse(value).unwrap();
            let wire = json!({"value": value, "unit": "KG"});
            assert_eq!(serde_json::to_value(kg).unwrap(), wire);
            assert_eq!(serde_json::from_value::<KgQuantity>(wire).unwrap(), kg);
            assert_eq!(KgQuantity::from_microunits(kg.microunits()).unwrap(), kg);
        }
        assert!(KgQuantity::from_microunits(10_u128.pow(24)).is_err());
        for wire in [
            json!({"value": "70", "unit": "EA"}),
            json!({"value": 70, "unit": "KG"}),
            json!({"value": "070", "unit": "KG"}),
            json!({"value": "70.0", "unit": "KG"}),
            json!({"value": "-0", "unit": "KG"}),
            json!({"value": "0.0000001", "unit": "KG"}),
            json!({"value": "1000000000000000000", "unit": "KG"}),
        ] {
            assert!(serde_json::from_value::<KgQuantity>(wire).is_err());
        }
    }
}
