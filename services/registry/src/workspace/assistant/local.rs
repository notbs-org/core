//! Registry's typed reads: today's work, the access directory, the budget ledger, and what is
//! overdue or to export across Sales and Procurement.
use super::{
    correction, export,
    invoices::{self, Sides},
    partner, records, stage,
    typed::{Offered, Source},
};
use crate::{
    access::{self, Access},
    workspace::{
        attention,
        model::Configuration,
        owner::{Owner, Owners},
        usage::Ledger,
    },
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use nabs_assistant_tools::{Column, ColumnType, Param, ParamType, Spec, Table, money};
use nabs_identity::{Auth, Scope};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// Read the workspace's AI model settings and spend.
const MODEL_ADMIN: &str = "registry.workspace-model.admin";

fn attention_today() -> Spec {
    Spec {
        name: attention::TOOL.into(),
        description: "What needs attention today in purchasing: open purchase orders overdue \
                      or without supplier confirmation. The counts may overlap."
            .into(),
        permission: attention::READ.into(),
        kind: attention::TOOL.into(),
        parameters: Vec::new(),
        columns: vec![
            Column::new(
                "overdue_purchase_orders",
                "Overdue purchase orders",
                ColumnType::Number,
            ),
            Column::new(
                "unconfirmed_purchase_orders",
                "Awaiting supplier confirmation",
                ColumnType::Number,
            ),
        ],
    }
}

fn active_users() -> Spec {
    Spec {
        name: "active_users".into(),
        description: "How many people use the workspace and who they are: name, user name, \
                      roles and last sign-in. Disabled users only when asked for."
            .into(),
        permission: access::MANAGE.into(),
        kind: "user".into(),
        parameters: vec![
            Param::new(
                "include_disabled",
                ParamType::Boolean,
                "Also list users who may not sign in",
            ),
            Param::new(
                "limit",
                ParamType::Integer,
                "At most this many rows (default 50)",
            )
            .maximum(100),
        ],
        columns: vec![
            Column::new("name", "Name", ColumnType::Text),
            Column::new("username", "User name", ColumnType::Text),
            Column::new("roles", "Roles", ColumnType::Text),
            Column::new("last_sign_in", "Last sign-in", ColumnType::Date),
            Column::new("status", "Status", ColumnType::Text),
        ],
    }
}

fn ai_spend() -> Spec {
    Spec {
        name: "ai_spend".into(),
        description: "What the AI has cost this calendar month (UTC): spent, still reserved for \
                      running calls, the monthly limit and what is left. Earlier months are not \
                      kept."
            .into(),
        permission: MODEL_ADMIN.into(),
        kind: "ai_spend".into(),
        parameters: Vec::new(),
        columns: vec![
            Column::new("month", "Month", ColumnType::Text),
            Column::new("spent", "Spent", ColumnType::Money),
            Column::new("reserved", "Reserved", ColumnType::Money),
            Column::new("limit", "Monthly limit", ColumnType::Money),
            Column::new("available", "Available", ColumnType::Money),
        ],
    }
}

/// What Registry's own tools read.
pub(in crate::workspace) struct Local {
    auth: Auth,
    access: Option<Arc<Access>>,
    model: Option<Arc<Configuration>>,
}

/// One of Registry's own tools with what it reads.
#[derive(Clone)]
pub(in crate::workspace) enum Tool {
    AttentionToday,
    ActiveUsers(Arc<Access>),
    AiSpend(Arc<Ledger>, Option<u64>),
    /// Reads only the sides the caller may read; each owner checks again.
    OverdueItems(Sides),
    InvoiceExport(Sides),
    /// A list or record as a file.
    TableExport,
    /// One customer's or supplier's file.
    PartnerFile,
    /// Any list of the business.
    Records,
    OrdersAtRisk,
    /// What a stock count would change.
    StockCount,
}

impl Local {
    pub(in crate::workspace) fn new(
        auth: Auth,
        access: Option<Arc<Access>>,
        model: Option<Arc<Configuration>>,
    ) -> Self {
        Self {
            auth,
            access,
            model,
        }
    }

    /// The tools the caller may run: each needs its data source and the caller's permission.
    pub(in crate::workspace) fn offer(&self, headers: &HeaderMap, owners: &Owners) -> Vec<Offered> {
        let mut offered = Vec::new();
        if owners.serves(Owner::Procurement) {
            offered.push((attention_today(), Tool::AttentionToday));
        }
        offered.push((partner::spec(), Tool::PartnerFile));
        if let Some(access) = &self.access {
            offered.push((active_users(), Tool::ActiveUsers(Arc::clone(access))));
        }
        if let Some((ledger, limit)) = self.model.as_ref().and_then(|model| model.spend_ledger()) {
            offered.push((ai_spend(), Tool::AiSpend(ledger, limit)));
        }
        let may = |permission: &str| self.auth.authorize(headers, permission).is_ok();
        if let Some(sides) = Sides::granted(owners, may, false) {
            offered.push((invoices::overdue_spec(sides), Tool::OverdueItems(sides)));
        }
        if let Some(sides) = Sides::granted(owners, may, true) {
            offered.push((invoices::export_spec(sides), Tool::InvoiceExport(sides)));
        }
        if let Some(spec) = records::spec(owners, may) {
            offered.push((spec, Tool::Records));
        }
        if owners.serves(Owner::Sales) {
            offered.push((stage::at_risk_spec(), Tool::OrdersAtRisk));
        }
        if owners.serves(Owner::Inventory) && owners.serves(Owner::Sales) {
            offered.push((correction::spec(), Tool::StockCount));
        }
        if let Some(spec) = export::spec(owners, may) {
            offered.push((spec, Tool::TableExport));
        }
        offered
            .into_iter()
            .filter(|(spec, _)| self.auth.authorize(headers, &spec.permission).is_ok())
            .map(|(spec, tool)| Offered {
                source: Source::Registry(tool),
                spec,
            })
            .collect()
    }
}

/// A row without its empty cells.
fn row(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(cells) => cells.into_iter().filter(|(_, v)| !v.is_null()).collect(),
        _ => Map::new(),
    }
}

fn eur(micro_eur: u64) -> Value {
    money(
        &format!("{}.{:06}", micro_eur / 1_000_000, micro_eur % 1_000_000),
        "EUR",
    )
}

impl Tool {
    pub(super) async fn run(
        &self,
        spec: &Spec,
        arguments: Map<String, Value>,
        scope: Scope,
        owners: &Owners,
        bearer: &HeaderValue,
    ) -> Result<Table, StatusCode> {
        match self {
            Self::AttentionToday => {
                let counts = attention::read(owners, scope, bearer).await?;
                let cells = row(json!({
                    "overdue_purchase_orders": counts.overdue,
                    "unconfirmed_purchase_orders": counts.unconfirmed,
                }));
                Ok(Table::new(spec, arguments, vec![cells], 1))
            }
            Self::ActiveUsers(access) => {
                let users = access
                    .users(scope)
                    .await
                    .map_err(|refusal| refusal.status)?;
                let disabled = arguments.get("include_disabled") == Some(&Value::Bool(true));
                let limit = arguments.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
                let users: Vec<_> = users
                    .into_iter()
                    .filter(|user| disabled || user.enabled)
                    .collect();
                let total = users.len() as u64;
                let rows = users
                    .into_iter()
                    .take(limit)
                    .map(|user| {
                        let name = [user.first_name, user.last_name]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" ");
                        row(json!({
                            "name": (!name.is_empty()).then_some(name),
                            "username": user.username,
                            "roles": user.roles.into_iter().collect::<Vec<_>>().join(", "),
                            "last_sign_in": user.last_sign_in.and_then(|at| at.get(..10).map(str::to_owned)),
                            "status": if user.enabled { "active" } else { "disabled" },
                        }))
                    })
                    .collect();
                Ok(Table::new(spec, arguments, rows, total))
            }
            Self::AiSpend(ledger, limit) => {
                let balance = ledger
                    .monthly_balance()
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                let rows = vec![row(json!({
                    "month": balance.month,
                    "spent": eur(balance.spent),
                    "reserved": eur(balance.reserved),
                    "limit": limit.map(eur),
                    "available": eur(balance.available),
                }))];
                Ok(Table::new(spec, arguments, rows, 1))
            }
            Self::OverdueItems(sides) => {
                invoices::overdue(spec, arguments, *sides, owners, scope, bearer).await
            }
            Self::InvoiceExport(sides) => {
                invoices::export(spec, arguments, *sides, owners, scope, bearer).await
            }
            Self::TableExport => export::run(spec, arguments, scope, owners, bearer).await,
            Self::Records => records::run(spec, arguments, scope, owners, bearer).await,
            Self::OrdersAtRisk => stage::at_risk(spec, arguments, scope, owners, bearer).await,
            Self::StockCount => correction::run(spec, arguments, scope, owners, bearer).await,
            Self::PartnerFile => partner::run(spec, arguments, scope, owners, bearer).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_is_valid() {
        assert!(attention_today().valid());
        assert!(active_users().valid());
        assert!(ai_spend().valid());
        assert!(stage::at_risk_spec().valid());
        assert!(correction::spec().valid());
    }

    #[test]
    fn spend_is_exact_euro() {
        assert_eq!(
            eur(1_234_567),
            json!({"amount": "1.234567", "currency": "EUR"})
        );
    }
}
