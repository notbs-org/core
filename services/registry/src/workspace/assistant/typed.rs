//! Typed read tools the owners publish. Registry asks each configured owner for the tools the
//! caller may run (`GET /v1/assistant/tools`), offers them to the model and to the exact
//! questions, runs them with the caller's own credentials, and keeps each conversation's last
//! result so a follow-up ("the cheapest", "only those in stock") can narrow it.
use super::super::{
    attention,
    owner::{Owner, Owners},
};
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::{CATALOG_PATH, Catalog, Column, ColumnType, Spec, Table, tool_path};
use nabs_identity::Scope;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use uuid::Uuid;

const OWNERS: [Owner; 5] = [
    Owner::MasterData,
    Owner::Manufacturing,
    Owner::Inventory,
    Owner::Sales,
    Owner::Procurement,
];
const MAX_TOOLS: usize = 32;
const MAX_ROWS: usize = 100;
/// A conversation's last result is kept this long after it was produced.
const REMEMBER: Duration = Duration::from_secs(30 * 60);
const MAX_CONVERSATIONS: usize = 1000;

/// Who answers a tool: an owning service over HTTP, or Registry itself.
#[derive(Clone)]
pub(in crate::workspace) enum Source {
    Owner(Owner),
    Registry(super::local::Tool),
}

impl Source {
    pub(super) fn service(&self) -> &'static str {
        match self {
            Self::Owner(owner) => owner.service(),
            Self::Registry(_) => "registry",
        }
    }
}

/// One tool an owner offers to this caller.
#[derive(Clone)]
pub(in crate::workspace) struct Offered {
    pub(super) source: Source,
    pub(in crate::workspace) spec: Spec,
}

/// The tools the configured owners offer to the caller, each name once. An owner that does
/// not answer, or answers without a catalog, offers none: the assistant still works without it.
pub(in crate::workspace) async fn discover(
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
) -> Vec<Offered> {
    let mut offered: Vec<Offered> = Vec::new();
    for owner in OWNERS.into_iter().filter(|owner| owners.serves(*owner)) {
        let Ok(Some(data)) = owners.get(owner, CATALOG_PATH, scope, bearer).await else {
            continue;
        };
        let Ok(catalog) = serde_json::from_value::<Catalog>(data) else {
            continue;
        };
        for spec in catalog.tools {
            // These names also drive exact reads and record selection. Only their owner
            // can supply the corresponding facts.
            if matches!(
                spec.name.as_str(),
                "article_search"
                    | "open_quotations"
                    | "overdue_orders"
                    | "orders_to_bill"
                    | "open_supplier_invoices"
                    | "supplier_invoices_to_check"
            ) && !matches!(
                (owner, spec.name.as_str(), spec.permission.as_str()),
                (
                    Owner::MasterData,
                    "article_search",
                    "master-data.article.read"
                ) | (Owner::Sales, "open_quotations", "sales.quotation.read")
                    | (
                        Owner::Sales,
                        "overdue_orders" | "orders_to_bill",
                        "sales.order.read"
                    )
                    | (
                        Owner::Procurement,
                        "open_supplier_invoices" | "supplier_invoices_to_check",
                        "procurement.supplier-invoice.read"
                    )
            ) {
                continue;
            }
            if spec.valid()
                && spec.name != attention::TOOL
                && offered.len() < MAX_TOOLS
                && !offered.iter().any(|known| known.spec.name == spec.name)
            {
                offered.push(Offered {
                    source: Source::Owner(owner),
                    spec,
                });
            }
        }
    }
    offered
}

pub(super) fn find<'a>(offered: &'a [Offered], name: &str) -> Option<&'a Offered> {
    offered.iter().find(|tool| tool.spec.name == name)
}

/// Run one tool with checked arguments. The owner checks the permission again; its table must
/// have the declared kind and columns.
pub(super) async fn run(
    owners: &Owners,
    tool: &Offered,
    arguments: &Value,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Table, StatusCode> {
    find_and_run(owners, tool, arguments, scope, bearer)
        .await?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

/// Like [`run`]; `None` when the owner has no record the arguments name.
pub(super) async fn find_and_run(
    owners: &Owners,
    tool: &Offered,
    arguments: &Value,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Option<Table>, StatusCode> {
    let arguments = tool
        .spec
        .arguments(arguments)
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    let mut table = match &tool.source {
        Source::Owner(owner) => {
            let Some(data) = owners
                .ask(
                    *owner,
                    &tool_path(&tool.spec.name),
                    &Value::Object(arguments),
                    scope,
                    bearer,
                )
                .await?
            else {
                return Ok(None);
            };
            serde_json::from_value::<Table>(data).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        }
        Source::Registry(local) => {
            local
                .run(&tool.spec, arguments, scope, owners, bearer)
                .await?
        }
    };
    if table.kind != tool.spec.kind
        // Every list has its own columns.
        || (table.columns != tool.spec.columns && table.query.tool != super::records::TOOL)
        || table.query.tool != tool.spec.name
        || table.rows.len() > MAX_ROWS
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if matches!(
        table.query.tool.as_str(),
        "delivered_instances" | "service_cases"
    ) {
        name_customers(&mut table, owners, scope, bearer).await;
    }
    table.query.service = Some(tool.source.service().to_owned());
    Ok(Some(table))
}

/// The rows of a record the question names ("SI-2026-4712") come before all others.
pub(super) fn named_first(table: &mut Table, question: &str) {
    let named: Vec<&str> = question
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| word.len() > 3 && word.bytes().any(|b| b.is_ascii_digit()))
        .collect();
    table.rows.sort_by_key(|row| {
        !row.values()
            .filter_map(Value::as_str)
            .any(|cell| named.iter().any(|word| word.eq_ignore_ascii_case(cell)))
    });
}

/// Inventory knows the customer of a delivery by ID only; Master data has the name and number. Without the
/// right to read partners the ID stays.
async fn name_customers(table: &mut Table, owners: &Owners, scope: Scope, bearer: &HeaderValue) {
    let mut names: HashMap<String, Option<(String, String)>> = HashMap::new();
    for row in &mut table.rows {
        let Some(id) = row.get("customer_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(id) = Uuid::parse_str(id).ok().map(|id| id.to_string()) else {
            continue;
        };
        if !names.contains_key(&id) {
            let path = format!("/v1/partners/{id}");
            let partner = owners.get(Owner::MasterData, &path, scope, bearer).await;
            let name = partner.ok().flatten().and_then(|partner| {
                let text = |key: &str| partner[key].as_str().map(str::to_owned);
                Some((text("name")?, text("code")?))
            });
            names.insert(id.clone(), name);
        }
        if let Some(Some((name, code))) = names.get(&id) {
            row.insert("customer".into(), name.clone().into());
            row.insert("customer_code".into(), code.clone().into());
        }
    }
    if names.values().any(Option::is_some) {
        table
            .columns
            .insert(1, Column::new("customer", "Customer", ColumnType::Text));
        table.columns.insert(
            2,
            Column::new("customer_code", "Customer code", ColumnType::Text),
        );
    }
}

/// The model's description of one tool: name, arguments and what it returns. A brief one
/// leaves out argument descriptions and columns, for a model with a small context.
pub(super) fn describe(tool: &Offered, brief: bool) -> String {
    let parameters: Vec<String> = tool
        .spec
        .parameters
        .iter()
        .map(|param| {
            let kind = serde_json::to_value(param.kind)
                .ok()
                .and_then(|kind| kind.as_str().map(str::to_owned))
                .unwrap_or_default();
            let mut text = format!("{} ({kind}", param.name);
            if param.required {
                text.push_str(", required");
            }
            if let Some(maximum) = param.maximum {
                text.push_str(&format!(", 1..{maximum}"));
            }
            if !param.choices.is_empty() {
                text.push_str(": ");
                text.push_str(&param.choices.join("|"));
            }
            text.push(')');
            if !brief {
                text.push_str(": ");
                text.push_str(&param.description);
            }
            text
        })
        .collect();
    let columns: Vec<&str> = tool
        .spec
        .columns
        .iter()
        .map(|column| column.key.as_str())
        .collect();
    if brief {
        return format!(
            "{}: {} Arguments: {}.",
            tool.spec.name,
            tool.spec.description,
            if parameters.is_empty() {
                "none".to_owned()
            } else {
                parameters.join("; ")
            },
        );
    }
    format!(
        "{} ({}): {} Arguments: {}. Returns a table of {} rows with {}.",
        tool.spec.name,
        tool.source.service(),
        tool.spec.description,
        if parameters.is_empty() {
            "none".to_owned()
        } else {
            parameters.join("; ")
        },
        tool.spec.kind,
        columns.join(", ")
    )
}

/// What the assistant can do for this caller, for a question it could not answer.
#[derive(Serialize)]
pub(in crate::workspace) struct Capability {
    tool: String,
    service: &'static str,
    description: String,
}

pub(in crate::workspace) fn capabilities(offered: &[Offered]) -> Vec<Capability> {
    offered
        .iter()
        .map(|tool| Capability {
            tool: tool.spec.name.clone(),
            service: tool.source.service(),
            description: tool.spec.description.clone(),
        })
        .collect()
}

/// The last result of each conversation, kept in memory for follow-up questions. A restart
/// forgets them; the person then asks the first question again.
#[derive(Default)]
pub(in crate::workspace) struct Memory(Mutex<HashMap<[Uuid; 4], (Instant, Table)>>);

impl Memory {
    pub(in crate::workspace) fn remember(&self, scope: Scope, session: Uuid, table: Table) {
        if session.is_nil() {
            return;
        }
        let Ok(mut kept) = self.0.lock() else {
            return;
        };
        let key = [scope.tenant, scope.organization, scope.actor, session];
        // Today's counts must be read afresh. Forget only this scoped conversation.
        if table.query.tool == attention::TOOL {
            kept.remove(&key);
            return;
        }
        let now = Instant::now();
        kept.retain(|_, (at, _)| now.duration_since(*at) < REMEMBER);
        if kept.len() >= MAX_CONVERSATIONS
            && let Some(oldest) = kept
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(key, _)| *key)
        {
            kept.remove(&oldest);
        }
        kept.insert(key, (now, table));
    }

    pub(in crate::workspace) fn recall(&self, scope: Scope, session: Uuid) -> Option<Table> {
        if session.is_nil() {
            return None;
        }
        let kept = self.0.lock().ok()?;
        kept.get(&[scope.tenant, scope.organization, scope.actor, session])
            .filter(|(at, _)| at.elapsed() < REMEMBER)
            .map(|(_, table)| table.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nabs_assistant_tools::{Column, ColumnType, Query};
    use serde_json::Map;

    fn table(tool: &str) -> Table {
        Table {
            kind: "article".into(),
            columns: vec![Column::new("sku", "SKU", ColumnType::Text)],
            rows: Vec::new(),
            total: 0,
            sums: Vec::new(),
            query: Query {
                service: None,
                tool: tool.into(),
                arguments: Map::new(),
            },
        }
    }

    #[test]
    fn each_conversation_keeps_its_own_last_result() {
        let memory = Memory::default();
        let session = Uuid::from_u128(3);
        let alice = Scope {
            actor: Uuid::from_u128(1),
            tenant: Uuid::from_u128(4),
            organization: Uuid::from_u128(5),
        };
        let bob = Scope {
            actor: Uuid::from_u128(2),
            ..alice
        };
        memory.remember(alice, session, table("article_search"));
        memory.remember(alice, session, table("bom_where_used"));
        assert_eq!(
            memory.recall(alice, session).map(|t| t.query.tool),
            Some("bom_where_used".into())
        );
        // Another person never sees it, and without a conversation nothing is kept.
        assert!(memory.recall(bob, session).is_none());
        assert!(
            memory
                .recall(
                    Scope {
                        organization: Uuid::from_u128(6),
                        ..alice
                    },
                    session
                )
                .is_none()
        );
        assert!(
            memory
                .recall(
                    Scope {
                        tenant: Uuid::from_u128(7),
                        ..alice
                    },
                    session
                )
                .is_none()
        );
        memory.remember(alice, Uuid::nil(), table("article_prices"));
        assert!(memory.recall(alice, Uuid::nil()).is_none());
        // A follow-up after Today must use neither stale counts nor the earlier article set.
        let other_company = Scope {
            organization: Uuid::from_u128(6),
            ..alice
        };
        memory.remember(other_company, session, table("article_prices"));
        memory.remember(alice, session, table(attention::TOOL));
        assert!(memory.recall(alice, session).is_none());
        assert_eq!(
            memory.recall(other_company, session).map(|t| t.query.tool),
            Some("article_prices".into())
        );
    }
}
