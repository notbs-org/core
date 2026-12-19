use super::{
    AsyncClient, Error, InputError, KgQuantity, MICRO, MeasuredDefinition, MeasuredMaterialPin,
    MeasuredMaterialRole, Method, Request, ResponseWithMetadata, RunError, RunWriteOutcome, Scope,
    definition_path, format_decimal, measured_request, parse_decimal,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::future::Future;

/// Exact, dimensionless ratio of good output mass to gross input mass.
/// On the wire this is a canonical decimal string in `(0, 1]`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlannedYield(u128);

impl PlannedYield {
    pub fn parse(value: &str) -> Result<Self, InputError> {
        parse_decimal(value)
            .filter(|value| (1..=MICRO).contains(value))
            .map(Self)
            .ok_or(InputError::PlannedYield)
    }

    pub fn millionths(self) -> u128 {
        self.0
    }
}

impl Serialize for PlannedYield {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&format_decimal(self.0))
    }
}

impl<'de> Deserialize<'de> for PlannedYield {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(|_| serde::de::Error::custom("invalid exact planned yield"))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PlannedYieldBody {
    planned_yield: PlannedYield,
}

#[derive(Serialize)]
struct TargetOutput {
    target_output: KgQuantity,
}

/// Gross demand for the single, frozen direct input of a measured definition.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredRequirement {
    pub definition_sku: String,
    pub definition_revision: String,
    pub planned_yield: PlannedYield,
    pub target_output: KgQuantity,
    pub input: MeasuredMaterialPin,
    pub gross_input: KgQuantity,
    pub rounded_up: bool,
}

impl MeasuredRequirement {
    fn matches(&self, definition: &MeasuredDefinition, target: KgQuantity) -> bool {
        let mut inputs = definition
            .materials
            .iter()
            .filter(|pin| pin.role == MeasuredMaterialRole::Input);
        let (Some(input), None) = (inputs.next(), inputs.next()) else {
            return false;
        };
        // The validated definition supplies a positive increment. Target and
        // increment are < 10^24 microunits; scaling by millionths fits in u128.
        // Take the ceiling before any truncation to microunits.
        let step = input.stock_increment.microunits();
        let numerator = target.microunits() * MICRO;
        let denominator = self.planned_yield.millionths() * step;
        let gross = numerator.div_ceil(denominator) * step;
        self.definition_sku == definition.sku
            && self.definition_revision == definition.revision
            && self.target_output == target
            && self.input == *input
            && self.gross_input.microunits() == gross
            && self.rounded_up != numerator.is_multiple_of(denominator)
    }
}

impl<T, M, F, E> AsyncClient<T, M>
where
    T: Fn(Scope, Request<M>, usize) -> F,
    M: From<Method>,
    F: Future<Output = Result<ResponseWithMetadata, E>>,
{
    /// Set an immutable yield on an existing, single-input definition. Requires
    /// `manufacturing.measured-run.read` and `manufacturing.measured-run.release`.
    ///
    /// There is no yield GET. On an uncertain result, deliberately replay this
    /// PUT with the same definition revision, yield, verified actor and scope.
    /// A preview can show the configured yield but does not confirm the writer.
    pub async fn set_measured_planned_yield(
        &self,
        sku: &str,
        revision: &str,
        planned_yield: PlannedYield,
    ) -> Result<RunWriteOutcome<PlannedYield>, RunError<E>> {
        let path = definition_path(sku, revision).map_err(RunError::Request)?;
        let intent = PlannedYieldBody { planned_yield };
        let request = measured_request(
            self.transport.scope(),
            Method::Put,
            format!("{path}/planned-yield"),
            Some(&intent),
        )
        .map_err(RunError::Request)?;
        match self
            .write_measured(request, |saved: &PlannedYieldBody| {
                saved.planned_yield == planned_yield
            })
            .await?
        {
            RunWriteOutcome::Created(saved) => Ok(RunWriteOutcome::Created(saved.planned_yield)),
            RunWriteOutcome::Replayed(saved) => Ok(RunWriteOutcome::Replayed(saved.planned_yield)),
        }
    }

    /// Preview gross direct KG input with `manufacturing.measured-run.read`.
    /// Pass the immutable definition obtained in the same scope so the reply
    /// can be checked against its frozen pins. This POST is read-only.
    pub async fn preview_measured_requirements(
        &self,
        definition: &MeasuredDefinition,
        target_output: KgQuantity,
    ) -> Result<MeasuredRequirement, Error<E>> {
        let (sku, revision) = (&definition.sku, &definition.revision);
        let path = definition_path(sku, revision)?;
        if !definition.valid_for(sku, revision) {
            return Err(Error::InvalidInput(InputError::MeasuredDefinition));
        }
        let good = definition
            .materials
            .iter()
            .find(|pin| pin.role == MeasuredMaterialRole::GoodOutput)
            .ok_or(Error::InvalidInput(InputError::MeasuredDefinition))?;
        if target_output.microunits() == 0 || !target_output.is_on_increment(good.stock_increment) {
            return Err(Error::InvalidInput(InputError::Quantity));
        }
        let request = measured_request(
            self.transport.scope(),
            Method::Post,
            format!("{path}/requirements:preview"),
            Some(&TargetOutput { target_output }),
        )?;
        self.read_measured(request, |result: &MeasuredRequirement| {
            result.matches(definition, target_output)
        })
        .await
    }
}
