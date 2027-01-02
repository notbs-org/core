//! The assistant's read tools as a person's own program sees them over MCP: the same selection,
//! the same descriptions and the same runs. Commands ([`super::Kind`]) are another type and have
//! no way in here.
use super::{
    Context, Offered, Outcome, SeenIds, Tool, compare,
    process::{Language, Run},
    program, select,
    tools::{self, compact_to},
    typed::{self, Source},
};
use crate::workspace::{intent::Catalog, owner::Owners};
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::input_schema;
use nabs_identity::Scope;
use nabs_mcp::{Effect, Output, Refusal, Tool as Description};
use serde_json::{Map, Value, json};

/// The most a result may hold; larger ones lose rows or list entries and say so.
const MAX_DATA_BYTES: usize = 32 * 1024;

/// The tools a program may be offered. A new tool of an owner or of Registry stays inside until it
/// is named here, together with what the person agrees to: the consent text (platform), the
/// page "Own AI programs" (ui) and ADR 0010. Left out on purpose: reads about
/// colleagues (`active_users`), the installation's AI budget (`ai_spend`), whole tables as files
/// (`table_export`) and everything about
/// internal calculations, so that hours, costs, markup and margin stay in the house.
pub(super) const OFFERED: [&str; 46] = [
    // Articles, prices, stock and production
    "article_by_sku",
    "article_classes",
    "article_get",
    "article_prices",
    "article_search",
    "article_stock",
    "article_stock_detail",
    "bin_usage",
    "bom_components",
    "bom_plausibility",
    "bom_where_used",
    compare::TOOL,
    "delivered_instances",
    "instance_components",
    "kanban_points",
    "service_cases",
    "stock_age",
    // Partners
    "partner_file",
    "partner_get",
    "partner_search",
    // Quotations, orders and purchase orders
    "attention_today",
    "goods_received",
    "late_purchase_orders",
    "open_po_lines",
    "open_quotations",
    "order_availability",
    "order_history",
    "orders_at_risk",
    "orders_to_bill",
    "order_purchase_orders",
    "overdue_orders",
    "purchase_order_by_number",
    "quotation_lines",
    "supplier_reliability",
    "sales_order_by_number",
    "sales_order_stage",
    // Invoices, open items and revenue
    "invoice_export",
    "invoice_payments",
    "monthly_revenue",
    "open_invoices",
    "open_supplier_invoices",
    "overdue_invoices",
    "overdue_items",
    "supplier_invoices_to_check",
    "top_customers",
    // Documents
    "search_documents",
];

/// A program selects no warehouse, and its document searches stay with the keyword index: they
/// would otherwise go to the installation's embedding model and its budget.
const CONTEXT: Context = Context {
    warehouse: None,
    keywords_only: true,
};

/// One read tool a program may run for this person.
pub(in crate::workspace) struct Readable(Read);

enum Read {
    Typed(Offered),
    Record(Tool),
    Compare,
}

/// Of the read tools the assistant would offer to its model for the same person, those a
/// program may have.
pub(in crate::workspace) fn readable(
    typed: &[Offered],
    granted: &[Catalog],
    owners: &Owners,
) -> Vec<Readable> {
    let (typed, records) = select(typed, granted, &CONTEXT, owners);
    typed
        .into_iter()
        .map(Read::Typed)
        .chain(records.into_iter().map(Read::Record))
        .chain(granted.contains(&Catalog::Article).then_some(Read::Compare))
        .map(Readable)
        .filter(|tool| OFFERED.contains(&tool.name()))
        .collect()
}

impl Readable {
    fn name(&self) -> &str {
        match &self.0 {
            Read::Typed(tool) => &tool.spec.name,
            Read::Record(tool) => tool.name(),
            Read::Compare => compare::TOOL,
        }
    }

    pub(in crate::workspace) fn describe(&self) -> Description {
        match &self.0 {
            Read::Typed(tool) => Description {
                name: tool.spec.name.clone(),
                purpose: tool.spec.description.clone(),
                input: input_schema(&tool.spec.parameters),
                output: Some(tool.spec.output_schema()),
                permissions: vec![tool.spec.permission.clone()],
                effect: Effect::Read,
            },
            Read::Record(tool) => Description {
                name: tool.name().into(),
                purpose: tool.purpose().into(),
                input: input_schema(&tool.parameters()),
                output: None,
                permissions: tool
                    .catalog()
                    .permissions()
                    .iter()
                    .map(|permission| (*permission).to_owned())
                    .collect(),
                effect: Effect::Read,
            },
            Read::Compare => Description {
                name: compare::TOOL.into(),
                purpose: compare::PURPOSE.into(),
                input: program::parts_schema()
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                output: None,
                permissions: Catalog::Article
                    .permissions()
                    .iter()
                    .map(|permission| (*permission).to_owned())
                    .collect(),
                effect: Effect::Read,
            },
        }
    }

    /// Run it with the person's own credentials; the owner decides again.
    pub(in crate::workspace) async fn run(
        &self,
        owners: &Owners,
        arguments: Map<String, Value>,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Output, Refusal> {
        match &self.0 {
            Read::Typed(tool) => {
                let mut table =
                    typed::find_and_run(owners, tool, &Value::Object(arguments), scope, bearer)
                        .await
                        .map_err(|status| refused(status, &tool.source))?
                        .ok_or(Refusal::NotFound)?;
                loop {
                    let truncated = (table.rows.len() as u64) < table.total;
                    let data = serde_json::to_value(&table).map_err(|_| Refusal::Unavailable)?;
                    if data.to_string().len() <= MAX_DATA_BYTES || table.rows.is_empty() {
                        return Ok(Output { data, truncated });
                    }
                    table.rows.truncate(table.rows.len() / 2);
                }
            }
            Read::Compare => {
                let asked = compare::asked(&arguments).ok_or(Refusal::InvalidArguments)?;
                let mut run = Run::new(owners, &[], &[], scope, bearer, Language::English);
                let data =
                    compare::compare(&mut run, asked)
                        .await
                        .map_err(|status| match status {
                            StatusCode::FORBIDDEN => Refusal::Forbidden,
                            _ => Refusal::Unavailable,
                        })?;
                Ok(Output {
                    data,
                    truncated: false,
                })
            }
            Read::Record(tool) => {
                // A program keeps its own earlier results; the owner looks every ID up in the
                // verified scope, so an ID it names here gives nothing it could not read.
                let mut seen = SeenIds::default();
                arguments.values().for_each(|value| seen.record(value));
                let invocation = tools::validate(tool.name(), &arguments, &[*tool], &seen)
                    .map_err(|_| Refusal::InvalidArguments)?;
                let mut executed = tools::execute(&invocation, &CONTEXT, owners, scope, bearer)
                    .await
                    .map_err(|status| match status {
                        StatusCode::FORBIDDEN => Refusal::Forbidden,
                        _ => Refusal::Unavailable,
                    })?;
                match executed.outcome {
                    Outcome::Forbidden => return Err(Refusal::Forbidden),
                    Outcome::Rejected => return Err(Refusal::InvalidArguments),
                    Outcome::Found | Outcome::NoMatch | Outcome::NoEvidence => {}
                }
                if let (Tool::OrderAvailability, Some(record)) =
                    (tool, executed.data.as_object_mut())
                    && let Some(pending) = record.remove("blocked")
                {
                    // Not whether the order is at risk, which a program would read into the name.
                    record.insert("order_change_not_applied".into(), pending);
                }
                let (record, truncated) =
                    compact_to(&executed.data, &[50, 25, 12, 6, 3, 1], MAX_DATA_BYTES);
                Ok(Output {
                    data: json!({"outcome": executed.outcome, "record": record}),
                    truncated,
                })
            }
        }
    }
}

fn refused(status: StatusCode, source: &Source) -> Refusal {
    match status {
        StatusCode::FORBIDDEN => Refusal::Forbidden,
        StatusCode::NOT_FOUND => Refusal::NotFound,
        StatusCode::CONFLICT => Refusal::Ambiguous,
        StatusCode::UNPROCESSABLE_ENTITY | StatusCode::BAD_REQUEST => Refusal::InvalidArguments,
        status => {
            tracing::warn!(event = "mcp_owner_unavailable", service = source.service(), %status);
            Refusal::Unavailable
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nabs_assistant_tools::{ParamType, input_schema};

    fn owners() -> Owners {
        let address = |port| std::net::SocketAddr::from(([127, 0, 0, 1], port));
        Owners::new(
            address(1),
            address(2),
            Some(address(3)),
            Some(address(4)),
            Some(address(5)),
            Some(address(6)),
        )
        .unwrap()
    }

    const EVERYTHING: [Catalog; 7] = [
        Catalog::Article,
        Catalog::Partner,
        Catalog::SalesOrder,
        Catalog::OrderAvailability,
        Catalog::PurchaseOrders,
        Catalog::ArticleStock,
        Catalog::Documents,
    ];

    #[test]
    fn a_program_gets_the_reads_and_no_command() {
        let tools = readable(&[], &EVERYTHING, &owners());
        let described: Vec<Description> = tools.iter().map(Readable::describe).collect();
        let names: Vec<&str> = described.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names.len(), 14);
        for tool in &described {
            assert_eq!(tool.effect, Effect::Read);
            assert!(!tool.permissions.is_empty() && !tool.purpose.is_empty());
            assert!(!names.is_empty() && !tool.purpose.contains("}: "));
        }
        assert!(!names.iter().any(|name| name.starts_with("propose_")));
        // Reads that only prepare a command stay the assistant's.
        assert!(!names.contains(&Tool::PurchaseProposal.name()));
        // Without a right there is no tool.
        assert!(readable(&[], &[], &owners()).is_empty());
    }

    #[test]
    fn a_new_tool_is_not_exposed_by_accident() {
        let offered = |name: &str| Offered {
            source: Source::Owner(crate::workspace::owner::Owner::Sales),
            spec: nabs_assistant_tools::Spec {
                name: name.into(),
                description: "Synthetic.".into(),
                permission: "sales.order.read".into(),
                kind: "synthetic".into(),
                parameters: Vec::new(),
                columns: Vec::new(),
            },
        };
        let typed = [
            offered("open_quotations"),
            offered("brand_new_tool"),
            offered("active_users"),
            offered("ai_spend"),
            offered("table_export"),
        ];
        let names: Vec<String> = readable(&typed, &[], &owners())
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        assert_eq!(names, ["open_quotations"]);
    }

    #[test]
    fn internal_calculations_stay_inside_even_for_those_who_may_read_them() {
        // Sales offers these to a person with `sales.calculation.read`.
        let calculations = [
            "similar_calculations",
            "quotation_calculation",
            "calculation_changes",
        ]
        .map(|name| Offered {
            source: Source::Owner(crate::workspace::owner::Owner::Sales),
            spec: nabs_assistant_tools::Spec {
                name: name.into(),
                description: "Synthetic.".into(),
                permission: "sales.calculation.read".into(),
                kind: "calculation".into(),
                parameters: Vec::new(),
                columns: ["hours", "cost", "margin"]
                    .map(|key| {
                        nabs_assistant_tools::Column::new(
                            key,
                            key,
                            nabs_assistant_tools::ColumnType::Text,
                        )
                    })
                    .to_vec(),
            },
        });
        // The assistant gets them for this person, a program does not.
        let (inside, _) = select(&calculations, &EVERYTHING, &CONTEXT, &owners());
        assert_eq!(inside.len(), calculations.len());
        for tool in readable(&calculations, &EVERYTHING, &owners()) {
            let described = tool.describe();
            assert!(
                !described.name.contains("calculation"),
                "{}",
                described.name
            );
            assert!(
                !described
                    .permissions
                    .iter()
                    .any(|permission| permission.contains("calculation"))
            );
        }
        assert!(!OFFERED.iter().any(|name| name.contains("calculation")));
    }

    #[test]
    fn each_parameter_list_is_what_the_arguments_check_accepts() {
        let id = "00000000-0000-4000-8000-000000000001";
        for tool in Tool::ALL.into_iter().filter(|tool| tool.for_model()) {
            let parameters = tool.parameters();
            let mut arguments = Map::new();
            for parameter in &parameters {
                let named = format!("\"{}\"", parameter.name);
                assert!(tool.description().contains(&named), "{}", tool.name());
                let value = match parameter.kind {
                    ParamType::Id => json!(id),
                    ParamType::Integer => json!(5),
                    ParamType::Choice => json!(parameter.choices[0]),
                    _ if parameter.name.ends_with("order_number") => json!("42"),
                    _ => json!("servo"),
                };
                arguments.insert(parameter.name.clone(), value);
            }
            let quoted = tool.description().split_once("}: ").unwrap().0;
            assert_eq!(
                quoted.matches("\": ").count(),
                parameters
                    .iter()
                    .filter(|parameter| parameter.required)
                    .count(),
                "{}",
                tool.name()
            );
            let mut seen = SeenIds::default();
            seen.record(&json!(id));
            assert!(
                tools::validate(tool.name(), &arguments, &[tool], &seen).is_ok(),
                "{}",
                tool.name()
            );
            arguments.insert("tenant_id".into(), json!(id));
            assert!(tools::validate(tool.name(), &arguments, &[tool], &seen).is_err());
            assert!(input_schema(&parameters).contains_key("properties"));
        }
    }
}
