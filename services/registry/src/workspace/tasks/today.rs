//! "Heute": the same open items as the task list, seen from one role's viewpoint and sorted by
//! business impact. A managing director sees the exceptions of every area, a buyer the
//! purchasing work, the warehouse the goods coming in and going out. Nothing is stored; the
//! default view follows the person's roles and they may switch.
use super::{Gathered, Workspace, gather, may, now, sources};
use crate::access::MANAGE;
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
};
use nabs_record_file::{RecordRef, Severity, task::WorkItem};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};
use time::{Date, format_description::well_known::Iso8601};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum View {
    /// Exceptions only: blocked and late orders, money overdue, today's deliveries.
    Management,
    Sales,
    Purchasing,
    /// Only where the company keeps goods in stock.
    Warehouse,
    /// Only where the company assembles to order.
    Production,
}

const ALL: [View; 5] = [
    View::Management,
    View::Sales,
    View::Purchasing,
    View::Warehouse,
    View::Production,
];

impl View {
    /// The read that makes the viewpoint useful.
    fn read(self) -> &'static str {
        match self {
            Self::Management | Self::Sales => "sales.order.read",
            Self::Purchasing => "procurement.purchase-order.read",
            Self::Warehouse => "inventory.purchase-receipt.read",
            Self::Production => "manufacturing.assembly-order.read",
        }
    }

    /// Whether an item belongs to this viewpoint. The person's own proposals show everywhere.
    fn shows(self, item: &WorkItem) -> bool {
        let kind = item.kind.as_str();
        if [
            sources::PROPOSAL.id,
            sources::ASSISTANT_REQUEST.id,
            sources::NOTE_REMINDER.id,
        ]
        .contains(&kind)
        {
            return true;
        }
        match self {
            Self::Management => {
                matches!(
                    kind,
                    "sales-order-blocked"
                        | "sales-order-at-risk"
                        | "purchase-order-overdue"
                        | "sales-invoice-overdue"
                        | "supplier-invoice-overdue"
                        | "sales-order-ship"
                ) || (matches!(kind, "supplier-invoice-check" | "service-case")
                    && item.severity != Severity::Info)
            }
            Self::Sales => {
                matches!(
                    kind,
                    "sales-order-at-risk"
                        | "sales-order-blocked"
                        | "quotation-follow-up"
                        | "quotation-convert"
                        | "quotation-issue"
                        | "quotation-customer"
                        | "sales-order-confirm"
                        | "sales-invoice-overdue"
                        | "recurring-invoice-due"
                        | "partner-duplicate"
                        | "service-case"
                ) || (kind == "mail-new" && item.area == "sales")
            }
            Self::Purchasing => {
                matches!(
                    kind,
                    "purchase-order-unconfirmed"
                        | "purchase-order-overdue"
                        | "supplier-confirmation-mail"
                        | "reorder"
                        | "sales-order-blocked"
                        | "supplier-invoice-check"
                        | "supplier-invoice-overdue"
                        | "article-duplicate"
                ) || (kind == "mail-new" && item.area == "purchasing")
            }
            Self::Warehouse => matches!(
                kind,
                "goods-receipt-expected"
                    | "sales-order-ship"
                    | "assembly-order-complete"
                    | "service-case"
            ),
            Self::Production => kind == "assembly-order-complete",
        }
    }
}

/// What it costs the company if the step waits: a customer who does not get the goods first,
/// then money (overdue invoices), then promises at risk, then routine. Overdue days and a due
/// date today or tomorrow raise it, so the order is by impact, not by date only.
pub(super) fn impact(item: &WorkItem, today: &str) -> u32 {
    let base: u32 = match item.kind.as_str() {
        // Nobody hears of a customer or supplier who writes until this works again.
        "mailbox-failing" => 950,
        "sales-order-blocked" => 900,
        // The person asked for it themselves, for this day.
        "note-reminder" => 850,
        "sales-invoice-overdue" => 800,
        "purchase-order-overdue" => 750,
        "sales-order-at-risk" => 700,
        "sales-order-ship" => 650,
        "supplier-invoice-overdue" => 600,
        // A machine that stands still at the customer.
        "service-case" => 580,
        "goods-receipt-expected" => 550,
        "quotation-convert" => 520,
        "recurring-invoice-due" => 510,
        "sales-order-confirm" => 500,
        "supplier-confirmation-mail" => 480,
        "purchase-order-unconfirmed" => 450,
        "assembly-order-complete" => 420,
        "quotation-follow-up" => 400,
        "reorder" => 380,
        "supplier-invoice-check" => 350,
        "quotation-issue" | "quotation-customer" => 300,
        "mail-new" => 250,
        _ => 200,
    };
    let severity = match item.severity {
        Severity::Problem => 60,
        Severity::Warning => 30,
        Severity::Info => 0,
    };
    let urgency = match (item.due.as_deref().and_then(day), day(today)) {
        (Some(due), Some(today)) => {
            let late = (today - due).whole_days();
            if late > 0 {
                // Up to five days late counts; beyond that it is late either way, and lateness
                // alone never lifts an item above the next kind.
                40 + u32::try_from(late.min(5)).unwrap_or(5) * 8
            } else if late == 0 {
                40
            } else if late >= -2 {
                20
            } else {
                0
            }
        }
        _ => 0,
    };
    base + severity + urgency
}

fn day(value: &str) -> Option<Date> {
    Date::parse(value.get(..10)?, &Iso8601::DATE).ok()
}

/// One item of a view: the work item, who took it over and its impact.
#[derive(Serialize)]
struct Shown {
    #[serde(flatten)]
    item: WorkItem,
    impact: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::workspace) struct TodayQuery {
    view: Option<View>,
}

/// The default viewpoint: the person's predefined role, else what they may do.
fn default_view(gathered: &Gathered, offered: &[View], allowed: impl Fn(&str) -> bool) -> View {
    let roles: Vec<&str> = gathered
        .company
        .as_ref()
        .and_then(|company| {
            company
                .members
                .iter()
                .find(|member| member.subject == gathered.scope.actor)
        })
        .map(|member| member.roles.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let by_role = [
        ("administrator", View::Management),
        ("purchasing", View::Purchasing),
        ("sales", View::Sales),
        ("warehouse", View::Warehouse),
    ];
    let by_permission = [
        (MANAGE, View::Management),
        (
            "procurement.purchase-order.confirmation.write",
            View::Purchasing,
        ),
        ("sales.order.confirm", View::Sales),
        ("inventory.purchase-receipt.post", View::Warehouse),
        ("manufacturing.assembly-order.complete", View::Production),
    ];
    by_role
        .iter()
        .find(|(role, view)| roles.contains(role) && offered.contains(view))
        .or_else(|| {
            by_permission
                .iter()
                .find(|(permission, view)| allowed(permission) && offered.contains(view))
        })
        .map(|(_, view)| *view)
        .or_else(|| offered.first().copied())
        .unwrap_or(View::Management)
}

/// Whether the company assembles to order (Manufacturing's switch and a released bill of
/// materials); without an answer the viewpoint stays out.
async fn assembles(workspace: &Workspace, headers: &HeaderMap, gathered: &Gathered) -> bool {
    let Ok(bearer) = super::bearer(headers) else {
        return false;
    };
    match sources::read(
        &workspace.owners,
        crate::workspace::owner::Owner::Manufacturing,
        "/v1/manufacturing/settings",
        gathered.scope,
        &bearer,
    )
    .await
    {
        Ok(settings) => {
            settings.get("assembly").and_then(Value::as_bool) == Some(true)
                && settings.get("released_boms").and_then(Value::as_bool) == Some(true)
        }
        Err(_) => false,
    }
}

/// The viewpoints of what the person may read, without the parts the company does without.
fn offered(allowed: impl Fn(&str) -> bool, production: bool, warehouse: bool) -> Vec<View> {
    ALL.into_iter()
        .filter(|view| allowed(view.read()))
        .filter(|view| match view {
            View::Production => production,
            View::Warehouse => warehouse,
            _ => true,
        })
        .collect()
}

/// The items of one viewpoint, the most important first.
struct Viewed {
    view: View,
    default: View,
    offered: Vec<View>,
    items: Vec<Shown>,
    incomplete: Vec<&'static str>,
}

/// `GET /v1/workspace/today?view=…`
pub(in crate::workspace) async fn today(
    State(workspace): State<Arc<Workspace>>,
    headers: HeaderMap,
    query: Result<Query<TodayQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<Value>, StatusCode> {
    let Query(query) = query.map_err(|_| StatusCode::BAD_REQUEST)?;
    let _slot = super::slot(&workspace).await?;
    let viewed = viewed(&workspace, &headers, query.view).await?;
    Ok(Json(json!({
        "view": viewed.view,
        "default": viewed.default,
        "views": viewed.offered,
        "items": viewed.items,
        "incomplete": viewed.incomplete,
    })))
}

/// "Was steht heute an?": the person's own start page as an answer, the most important first,
/// with the records it names.
pub(in crate::workspace) async fn told(
    workspace: &Workspace,
    headers: &HeaderMap,
    german: bool,
) -> Result<(String, Vec<RecordRef>), StatusCode> {
    const TOLD: usize = 5;
    let _slot = super::slot(workspace).await?;
    let viewed = viewed(workspace, headers, None).await?;
    let mut records: Vec<RecordRef> = Vec::new();
    let mut lines = Vec::new();
    // An order can be blocked and at risk; the first says enough.
    for item in viewed.items.iter().map(|shown| &shown.item) {
        if records.contains(&item.record) {
            continue;
        }
        records.push(item.record.clone());
        lines.push(line(item, german));
    }
    let more = lines.len().saturating_sub(TOLD);
    records.truncate(TOLD);
    lines.truncate(TOLD);
    let mut text = match (lines.len(), german) {
        (0, true) => "Heute steht nichts Dringendes an.".to_owned(),
        (0, false) => "Nothing urgent today.".to_owned(),
        (_, true) => format!(
            "Das steht heute an, das Wichtigste zuerst:\n{}",
            numbered(&lines)
        ),
        (_, false) => format!("For today, most important first:\n{}", numbered(&lines)),
    };
    if more > 0 {
        text.push_str(&if german {
            format!("\nDazu {more} weitere auf der Startseite.")
        } else {
            format!("\nAnd {more} more on the start page.")
        });
    }
    if !viewed.incomplete.is_empty() {
        text.push_str(if german {
            "\nEinen Teil konnte ich gerade nicht lesen, es kann also mehr anstehen."
        } else {
            "\nI could not read everything just now, so there may be more."
        });
    }
    Ok((text, records))
}

fn numbered(lines: &[String]) -> String {
    lines
        .iter()
        .enumerate()
        .map(|(at, line)| format!("{}. {line}", at + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The item in one line, worded as on the start page.
fn line(item: &WorkItem, german: bool) -> String {
    if !german {
        return item.title.text.clone();
    }
    let template = match item.kind.as_str() {
        "mail-new" => "Neue Mail: {subject}",
        "mailbox-failing" => "Es kommen keine Mails an: {mailbox}",
        "article-duplicate" => "Mögliche Artikel-Dublette: {left} und {right}",
        "partner-duplicate" => "Mögliche Partner-Dublette: {left} und {right}",
        "assistant-request" => "Deine Mail an den Assistenten: {subject}",
        "note-reminder" => "Wiedervorlage {partner}: {note}",
        "quotation-issue" => "Angebot für {customer} fertigstellen und senden",
        "quotation-customer" => "Kunden für Angebot „{subject}“ wählen",
        "quotation-convert" => "Angebot {quotation} wurde angenommen: Auftrag anlegen",
        "sales-order-confirm" => "Auftrag von {customer} bestätigen",
        "sales-order-blocked" => "Auftrag {order} für {customer} ist blockiert",
        "sales-order-at-risk" => "Auftrag {order} für {customer} ist gefährdet",
        "purchase-order-unconfirmed" => {
            "Bestellung {purchase_order} ist von {supplier} nicht bestätigt"
        }
        "purchase-order-overdue" => "Bestellung {purchase_order} bei {supplier} ist überfällig",
        "goods-receipt-expected" => "Ware erwartet: Bestellung {purchase_order} von {supplier}",
        "supplier-invoice-check" => "Rechnung {invoice} von {supplier} prüfen",
        "supplier-invoice-overdue" => "Rechnung {invoice} von {supplier} ist zur Zahlung fällig",
        "sales-invoice-overdue" => "Rechnung {invoice} an {customer} ist überfällig",
        "recurring-invoice-due" => "Rechnung {title} an {customer} stellen",
        "quotation-follow-up" => "Bei {customer} zu Angebot {quotation} nachfassen",
        "sales-order-ship" => "Auftrag {order} an {customer} liefern",
        "supplier-confirmation-mail" => "Bestätigung von {from} übernehmen: {subject}",
        "reorder" => "{article} nachbestellen: unter Mindestbestand",
        "assembly-order-complete" => "{article} für Auftrag {order} montieren ({assembly_order})",
        "service-case" => "{case}: {problem} ({unit})",
        _ => return item.title.text.clone(),
    };
    let mut text = template.to_owned();
    for (name, value) in &item.title.params {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

/// One cause, one entry: an overdue purchase order that holds up a customer order is named there
/// already. Purchasing keeps it as work of its own.
fn bundle(items: &mut Vec<Shown>) {
    let named: BTreeSet<_> = items
        .iter()
        .filter(|shown| shown.item.kind.starts_with("sales-order-"))
        .flat_map(|shown| shown.item.refs.iter().map(|record| record.id))
        .collect();
    items.retain(|shown| {
        shown.item.kind != "purchase-order-overdue" || !named.contains(&shown.item.record.id)
    });
}

async fn viewed(
    workspace: &Workspace,
    headers: &HeaderMap,
    asked: Option<View>,
) -> Result<Viewed, StatusCode> {
    let gathered = gather(workspace, headers, true).await?;
    let allowed = |permission: &str| may(workspace, headers, permission);
    let production =
        allowed(View::Production.read()) && { assembles(workspace, headers, &gathered).await };
    let warehouse = match workspace.owners.time() {
        Some(store) => store.warehouse(gathered.scope).await?,
        None => true,
    };
    let offered = offered(allowed, production, warehouse);
    if offered.is_empty() {
        return Err(StatusCode::FORBIDDEN);
    }
    let default = default_view(&gathered, &offered, allowed);
    let view = asked.unwrap_or(default);
    if !offered.contains(&view) {
        return Err(StatusCode::FORBIDDEN);
    }
    let today = now()?.today;
    let mut items: Vec<Shown> = gathered
        .open
        .into_iter()
        .filter(|open| view.shows(&open.item))
        .map(|open| {
            let mut item = open.item;
            item.taken_over_by = gathered.taken.get(&item.id).cloned().filter(|taker| {
                taker
                    .id
                    .parse()
                    .is_ok_and(|person| !gathered.absent.contains_key(&person))
            });
            Shown {
                impact: impact(&item, &today),
                item,
            }
        })
        .collect();
    if view == View::Management {
        bundle(&mut items);
    }
    items.sort_by(|a, b| {
        (
            std::cmp::Reverse(a.impact),
            a.item.due.is_none(),
            &a.item.due,
            &a.item.id,
        )
            .cmp(&(
                std::cmp::Reverse(b.impact),
                b.item.due.is_none(),
                &b.item.due,
                &b.item.id,
            ))
    });
    Ok(Viewed {
        view,
        default,
        offered,
        items,
        incomplete: gathered.incomplete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nabs_record_file::{RecordRef, Title};
    use uuid::Uuid;

    fn item(kind: &str, severity: Severity, due: Option<&str>) -> WorkItem {
        WorkItem {
            id: format!("{kind}:{}", Uuid::from_u128(1)),
            kind: kind.to_owned(),
            record: RecordRef::new("sales-order", Uuid::from_u128(1), None),
            area: "sales".to_owned(),
            title: Title {
                key: format!("task.{kind}"),
                params: Default::default(),
                text: String::new(),
            },
            detail: None,
            refs: Vec::new(),
            due: due.map(str::to_owned),
            severity,
            taken_over_by: None,
            since: None,
            derived_at: "2026-12-21T08:00:00Z".to_owned(),
        }
    }

    #[test]
    fn impact_ranks_a_blocked_customer_before_a_late_date_alone() {
        let today = "2026-12-21";
        let blocked = item("sales-order-blocked", Severity::Problem, Some("2027-02-15"));
        let invoice = item(
            "sales-invoice-overdue",
            Severity::Problem,
            Some("2026-12-01"),
        );
        let unconfirmed = item("purchase-order-unconfirmed", Severity::Warning, Some(today));
        let draft = item("quotation-issue", Severity::Info, None);
        assert!(impact(&blocked, today) > impact(&invoice, today));
        assert!(impact(&invoice, today) > impact(&unconfirmed, today));
        assert!(impact(&unconfirmed, today) > impact(&draft, today));
        // Five days late counts more than two; more than five counts the same.
        let late = |due| {
            impact(
                &item("purchase-order-overdue", Severity::Problem, Some(due)),
                today,
            )
        };
        assert!(late("2026-12-16") > late("2026-12-19"));
        assert_eq!(late("2026-11-01"), late("2026-12-16"));
    }

    #[test]
    fn a_company_without_a_warehouse_or_assembly_gets_no_viewpoint_for_it() {
        let own = |production, warehouse| {
            offered(
                |read| read != "procurement.purchase-order.read",
                production,
                warehouse,
            )
        };
        let all = [
            View::Management,
            View::Sales,
            View::Warehouse,
            View::Production,
        ];
        assert_eq!(own(true, true), all);
        assert_eq!(own(false, true), all[..3]);
        assert_eq!(own(false, false), all[..2]);
    }

    #[test]
    fn a_late_purchase_order_shows_with_the_order_it_holds_up() {
        let shown = |item| Shown { impact: 0, item };
        let mut late = item("purchase-order-overdue", Severity::Warning, None);
        late.record.id = Uuid::from_u128(8);
        let mut other = item("purchase-order-overdue", Severity::Warning, None);
        other.record.id = Uuid::from_u128(9);
        let mut order = item("sales-order-at-risk", Severity::Warning, None);
        order.refs = vec![late.record.clone()];
        let mut items = vec![shown(late), shown(other), shown(order)];
        bundle(&mut items);
        let kinds: Vec<_> = items
            .iter()
            .map(|shown| (shown.item.kind.as_str(), shown.item.record.id.as_u128()))
            .collect();
        assert_eq!(kinds.len(), 2);
        assert_eq!(kinds[0], ("purchase-order-overdue", 9));
        assert_eq!(kinds[1].0, "sales-order-at-risk");
    }

    #[test]
    fn management_sees_exceptions_only() {
        let view = View::Management;
        assert!(view.shows(&item("sales-order-blocked", Severity::Problem, None)));
        assert!(view.shows(&item("sales-order-ship", Severity::Info, None)));
        assert!(!view.shows(&item("quotation-issue", Severity::Info, None)));
        assert!(!view.shows(&item("supplier-invoice-check", Severity::Info, None)));
        assert!(view.shows(&item("supplier-invoice-check", Severity::Warning, None)));
        assert!(View::Sales.shows(&item("recurring-invoice-due", Severity::Info, None)));
        assert!(!view.shows(&item("recurring-invoice-due", Severity::Info, None)));
        assert!(View::Purchasing.shows(&item("reorder", Severity::Info, None)));
        assert!(!View::Warehouse.shows(&item("reorder", Severity::Info, None)));
        assert!(View::Warehouse.shows(&item("goods-receipt-expected", Severity::Info, None)));
    }
}
