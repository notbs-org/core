use crate::{
    AsyncClient, Error, InputError, MeasuredPieces, ProblemCode, RunConflict, RunError,
    RunWriteOutcome, Scope, Unit, WholeEa, client,
    run::{MAX_INPUTS, MAX_PIECES, MAX_RESPONSE_BYTES, decode, run_id},
};
use nabs_owner_http::{Method, Request, ResponseWithMetadata, Uuid};
use serde::{Deserialize, Serialize};
use std::{future::Future, num::NonZeroU64};

/// Measured whole-EA actuals against one released authored BOM. The warehouse
/// and bin identify the intended posting position; recording never posts stock.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StockRunActuals {
    pub sku: String,
    pub revision: String,
    pub bom_version: NonZeroU64,
    #[serde(deserialize_with = "run_id")]
    pub warehouse_id: Uuid,
    #[serde(deserialize_with = "run_id")]
    pub location_id: Uuid,
    pub unit: Unit,
    pub planned_output: WholeEa,
    pub good_output: WholeEa,
    /// Explicit good-output variance in EA, including zero.
    pub unexplained_shortfall: MeasuredPieces,
    pub inputs: Vec<StockRunInput>,
    /// The released article version that was built; needed once the article has several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub article_version_id: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StockRunInput {
    pub sku: String,
    /// A raw leaf retains explicit null; a stocked intermediate keeps its exact revision.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub revision: Option<String>,
    pub quantity: WholeEa,
}

/// Immutable Manufacturing evidence, independent of Inventory posting.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StockRunCompletion {
    #[serde(deserialize_with = "run_id")]
    pub run_id: Uuid,
    #[serde(deserialize_with = "run_id")]
    pub tenant_id: Uuid,
    #[serde(deserialize_with = "run_id")]
    pub organization_id: Uuid,
    #[serde(deserialize_with = "run_id")]
    pub recorded_by: Uuid,
    /// When the run was recorded; older releases did not keep it.
    #[serde(default)]
    pub recorded_at: Option<String>,
    #[serde(flatten)]
    pub actuals: StockRunActuals,
    /// Sorted direct input pins followed by the output pin.
    pub unit_role_pins: Vec<StockRunUnitRolePin>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StockRunUnitRolePin {
    pub sku: String,
    #[serde(deserialize_with = "run_id")]
    pub article_id: Uuid,
    pub unit_roles_revision: i32,
}

impl StockRunActuals {
    fn validate(&self) -> Result<(), InputError> {
        client::check_sku(&self.sku)?;
        client::check_revision(&self.revision)?;
        if i64::try_from(self.bom_version.get()).is_err() {
            return Err(InputError::BomVersion);
        }
        if self.warehouse_id.is_nil() || self.location_id.is_nil() {
            return Err(InputError::StockRunLocation);
        }
        let planned = self.planned_output.get();
        if planned > u64::from(MAX_PIECES)
            || planned.checked_sub(self.good_output.get())
                != Some(u64::from(self.unexplained_shortfall.get()))
        {
            return Err(InputError::Quantity);
        }
        if !(1..=MAX_INPUTS).contains(&self.inputs.len())
            || !self.inputs.windows(2).all(|pair| pair[0].sku < pair[1].sku)
            || self.inputs.iter().any(|input| {
                input.sku == self.sku
                    || client::check_sku(&input.sku).is_err()
                    || input
                        .revision
                        .as_deref()
                        .is_some_and(|pin| client::check_revision(pin).is_err())
                    || input.quantity.get() > u64::from(MAX_PIECES)
            })
        {
            return Err(InputError::RunInputs);
        }
        Ok(())
    }
}

impl StockRunCompletion {
    fn valid_for(&self, run: Uuid, scope: Scope) -> bool {
        self.run_id == run
            && self.tenant_id == scope.tenant_id
            && self.organization_id == scope.organization_id
            && self.actuals.validate().is_ok()
            && self.unit_role_pins.len() == self.actuals.inputs.len() + 1
            && self
                .unit_role_pins
                .iter()
                .zip(
                    self.actuals
                        .inputs
                        .iter()
                        .map(|input| &input.sku)
                        .chain(std::iter::once(&self.actuals.sku)),
                )
                .all(|(pin, sku)| pin.sku == *sku && pin.unit_roles_revision >= 0)
    }
}

impl<T, M, F, E> AsyncClient<T, M>
where
    T: Fn(Scope, Request<M>, usize) -> F,
    M: From<Method>,
    F: Future<Output = Result<ResponseWithMetadata, E>>,
{
    /// Read completion in the verified scope with `manufacturing.stock-run.read`.
    pub async fn stock_run_completion(&self, run: Uuid) -> Result<StockRunCompletion, Error<E>> {
        let scope = self.transport.scope();
        let request = completion_request(scope, Method::Get, run, None)?;
        let reply = self
            .transport
            .send(request, MAX_RESPONSE_BYTES)
            .await
            .map_err(Error::Transport)?;
        if reply.response.status != 200 {
            return Err(completion_error(&reply));
        }
        decode(reply, |saved: &StockRunCompletion| {
            saved.valid_for(run, scope)
        })
    }

    /// Record once. The owner requires completion and read grants, and on the
    /// first completion also verifies Master Data unit roles under the caller.
    /// On uncertainty, read by run ID; deliberate replay keeps the original
    /// run ID, actuals, verified actor and scope.
    pub async fn record_stock_run_completion(
        &self,
        run: Uuid,
        actuals: &StockRunActuals,
    ) -> Result<RunWriteOutcome<StockRunCompletion>, RunError<E>> {
        if !(1..=MAX_INPUTS).contains(&actuals.inputs.len()) {
            return Err(RunError::Request(Error::InvalidInput(
                InputError::RunInputs,
            )));
        }
        let mut actuals = actuals.clone();
        actuals.inputs.sort_unstable_by(|a, b| a.sku.cmp(&b.sku));
        actuals
            .validate()
            .map_err(|error| RunError::Request(Error::InvalidInput(error)))?;
        let scope = self.transport.scope();
        let request = completion_request(scope, Method::Post, run, Some(&actuals))
            .map_err(RunError::Request)?;
        let reply = self
            .transport
            .send(request, MAX_RESPONSE_BYTES)
            .await
            .map_err(|error| RunError::Uncertain(Error::Transport(error)))?;
        let matches =
            |saved: &StockRunCompletion| saved.valid_for(run, scope) && saved.actuals == actuals;
        match reply.response.status {
            200 => decode(reply, matches).map(RunWriteOutcome::Replayed),
            201 => decode(reply, matches).map(RunWriteOutcome::Created),
            409 => {
                // Standalone runs use Manufacturing's HTTP problem documents.
                let code = match completion_error::<E>(&reply) {
                    Error::Conflict(Some(problem)) => Some(match problem.code {
                        ProblemCode::Other(code) if code == "bom_changed" => {
                            RunConflict::BomChanged
                        }
                        ProblemCode::Other(code) if code == "stock_run_already_completed" => {
                            RunConflict::StockRunAlreadyCompleted
                        }
                        _ => RunConflict::Other,
                    }),
                    _ => None,
                };
                return Err(RunError::Conflict(code));
            }
            400 | 401 | 403 | 404 | 413 | 415 | 422 => {
                return Err(RunError::Request(completion_error(&reply)));
            }
            _ => Err(completion_error(&reply)),
        }
        .map_err(RunError::Uncertain)
    }
}

fn completion_request<M: From<Method>, E>(
    scope: Scope,
    method: Method,
    run: Uuid,
    actuals: Option<&StockRunActuals>,
) -> Result<Request<M>, Error<E>> {
    client::check_scope(scope)?;
    if run.is_nil() {
        return Err(Error::InvalidInput(InputError::RunId));
    }
    Request::encode(
        method,
        format!("/v1/manufacturing/stock-runs/{run}/completion"),
        actuals,
    )
    .map(|request| request.with_method(method.into()))
    .map_err(|_| Error::Encode)
}

fn completion_error<E>(reply: &ResponseWithMetadata) -> Error<E> {
    if reply.response.body.len() > MAX_RESPONSE_BYTES {
        return Error::ResponseTooLarge;
    }
    Error::from_response(&reply.response)
}
