//! Scoped Rust client for Manufacturing BOM structure, requirements, stock runs and measured runs.

mod authoring;
mod client;
mod error;
mod measured_run;
mod preview;
mod read;
mod run;
mod stock_run;
mod values;

pub use authoring::*;
pub use client::{AsyncClient, Client, MAX_RESPONSE_BYTES, Method, Request};
pub use error::{Error, InputError, Issue, Problem, ProblemCode, Severity};
pub use measured_run::{
    KgQuantity, MeasuredDefinition, MeasuredItem, MeasuredMaterialActual, MeasuredMaterialPin,
    MeasuredMaterialRole, MeasuredRequirement, MeasuredRunActuals, MeasuredRunCompletion,
    Measurement, PlannedYield, ReleaseMeasuredDefinition,
};
pub use nabs_owner_http::{AsyncScopedTransport, Response, Scope, ScopedTransport};
pub use preview::{
    GROSS_REQUIREMENTS_PATH, GrossMaterial, GrossNode, GrossRequirements, GrossRequirementsDemand,
};
pub use read::*;
pub use run::{MeasuredPieces, RunConflict, RunError, RunWriteOutcome};
pub use stock_run::{StockRunActuals, StockRunCompletion, StockRunInput, StockRunUnitRolePin};
pub use values::{Unit, WholeEa};
