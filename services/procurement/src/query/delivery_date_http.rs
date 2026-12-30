//! When a quotation or a Sales order can be delivered (#685). A read: it reserves, orders and
//! stores nothing. The rule is in `order_purchasing::delivery`; this joins its inputs from the
//! owners: Inventory's stock and waiting lines, this service's purchase orders with their
//! confirmed dates, and the preferred supplier's lead time from Master Data.
use super::{
    Api, LOOKUP_TIMEOUT, before, bounded,
    material_needs_http::{self, Calculated, Used},
    order_purchasing_http::{bearer, body, id, reader, today},
};
use crate::{
    Scope,
    order_purchasing::{
        Amount, ArticleFacts, OrderState, Part, Unit,
        delivery::{
            Demand, LineDate, Origin, Source, Supply, Undated, assembly, line_date, order_date,
        },
        owners::{self, ArticleStock},
    },
    partners::Supplier,
    wire::revision,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    routing::{get, post},
};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tokio::time::Instant;
use uuid::Uuid;

const MAX_LINES: usize = 50;
const BODY_LIMIT: usize = 8 * 1024;

pub(super) fn routes() -> Router<Api> {
    Router::new()
        .route(
            "/v1/procurement/delivery-date-proposal",
            post(propose_for_lines).layer(DefaultBodyLimit::max(BODY_LIMIT)),
        )
        .route(
            "/v1/procurement/sales-orders/{order_id}/delivery-date-proposal",
            get(propose_for_order),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    lines: Vec<AskedLine>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AskedLine {
    sku: String,
    #[serde(default)]
    product_revision: Option<String>,
    quantity: Amount,
}

/// One line to date: how much is reserved already, how much is still needed, and where the
/// line stands among the order lines waiting for the same article.
struct Wanted {
    line_id: Option<Uuid>,
    part: Part,
    /// All figures are steps of this unit.
    unit: Unit,
    reserved: i64,
    need: i64,
    /// `None`: a new line, behind everything that waits already.
    queued: Option<(Uuid, Uuid)>,
    /// Pieces open assembly orders build for the line; they are not bought.
    assembled: i64,
    /// The order's own purchase orders cover the line, some of them drafts: somebody chose to buy
    /// it.
    drafted: bool,
    /// A component line: the assembly order it feeds and the line that builds.
    component_of: Option<(Uuid, Uuid)>,
    /// Built from its bill of materials, also if a supplier could deliver it.
    built_first: bool,
}

impl Wanted {
    /// What still has to come from stock or a supplier. Reserved pieces are here, and pieces in
    /// assembly are dated by their components.
    fn bought(&self) -> i64 {
        self.need - self.assembled
    }
}

#[derive(Serialize)]
struct LineView {
    #[serde(skip_serializing_if = "Option::is_none")]
    line_id: Option<Uuid>,
    sku: String,
    product_revision: Option<String>,
    name: Option<String>,
    quantity: Amount,
    delivery_date: Option<String>,
    unknown: Option<Undated>,
    sources: Vec<Source>,
    /// A component line: the assembly order it feeds.
    #[serde(skip_serializing_if = "Option::is_none")]
    assembly_order_id: Option<Uuid>,
    /// The company builds the article: the parts that are missing for it, neither in stock nor
    /// ordered; a draft purchase order is not an order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing_parts: Vec<MissingPart>,
}

/// A bought part that is missing for a build, and why it has no date, if it has none.
#[derive(Serialize)]
struct MissingPart {
    sku: String,
    product_revision: Option<String>,
    name: String,
    missing: Amount,
    unknown: Option<Undated>,
}

#[derive(Serialize)]
struct Proposed {
    today: String,
    /// The latest line date; `null` if any line has no date.
    delivery_date: Option<String>,
    lines: Vec<LineView>,
}

#[derive(Serialize)]
struct OrderProposed {
    sales_order_id: Uuid,
    sales_revision: Option<i64>,
    blocked: bool,
    #[serde(flatten)]
    proposed: Proposed,
}

async fn propose_for_lines(
    State(api): State<Api>,
    request: Request,
) -> Result<Json<Proposed>, StatusCode> {
    let headers = request.headers().clone();
    let scope = reader(&api, &headers, true)?;
    let bearer = bearer(&headers)?;
    let ask: Ask = body(&api, request).await?;
    if !(1..=MAX_LINES).contains(&ask.lines.len())
        || ask.lines.iter().any(|line| {
            !nabs_article_code::is_valid(&line.sku)
                || line.quantity.0 == 0
                || line
                    .product_revision
                    .as_deref()
                    .is_some_and(|value| !revision(value))
        })
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let wanted = ask
        .lines
        .into_iter()
        .map(|line| Wanted {
            line_id: None,
            part: Part {
                offered_version: None,
                sku: line.sku,
                product_revision: line.product_revision,
            },
            unit: line.quantity.1,
            reserved: 0,
            need: line.quantity.0,
            queued: None,
            assembled: 0,
            drafted: false,
            component_of: None,
            built_first: true,
        })
        .collect();
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        Ok(Json(
            propose(&api, &bearer, scope, wanted, true, deadline).await?,
        ))
    })
    .await
}

async fn propose_for_order(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(order_id): Path<String>,
) -> Result<Json<OrderProposed>, StatusCode> {
    let scope = reader(&api, &headers, true)?;
    let order_id = id(&order_id)?;
    let bearer = bearer(&headers)?;
    let deadline = Instant::now() + LOOKUP_TIMEOUT;
    bounded(&api.operations.clone(), deadline, async move {
        let coverage = api.inventory.coverage(&bearer, scope, order_id).await?;
        if coverage.state == OrderState::Cancelled {
            return Err(StatusCode::CONFLICT);
        }
        before(deadline)?;
        let own = api.order_purchases.on_order(scope, order_id).await?;
        let wanted = coverage
            .lines
            .iter()
            .map(|line| {
                let part = Part {
                    offered_version: line.offered_version.clone(),
                    sku: line.sku.clone(),
                    product_revision: line.product_revision.clone(),
                };
                let assembled = line.in_assembly.0.min(line.outstanding.0);
                let unit = line.needed.1;
                let covered = own.get(&part).copied().unwrap_or_default().only(unit);
                Wanted {
                    line_id: Some(line.line_id),
                    part,
                    unit,
                    reserved: line.reserved.0,
                    need: line.outstanding.0,
                    queued: Some((order_id, line.line_id)),
                    assembled,
                    drafted: covered.drafted.0 > 0
                        && covered.total().0 >= line.outstanding.0 - assembled,
                    component_of: line.assembly_order_id.zip(line.assembly_line_id),
                    built_first: line.built_first(),
                }
            })
            .collect();
        let proposed = propose(&api, &bearer, scope, wanted, false, deadline).await?;
        Ok(Json(OrderProposed {
            sales_order_id: order_id,
            sales_revision: coverage.sales_revision,
            blocked: coverage.blocked,
            proposed,
        }))
    })
    .await
}

fn date(value: &str) -> Result<Date, StatusCode> {
    value.parse().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

/// Free stock, then the open purchase order lines by due date: the date this service has for
/// the line (confirmed, else expected), else the expected date Inventory knows.
fn supply_of(
    stock: Option<&ArticleStock>,
    due: &HashMap<(Uuid, Uuid), (String, bool)>,
    today: Date,
) -> Result<Vec<Supply>, StatusCode> {
    let Some(stock) = stock else {
        return Ok(Vec::new());
    };
    let free: i64 = stock.warehouses.iter().map(|w| w.available.0).sum();
    let mut orders = Vec::new();
    for receipt in stock.warehouses.iter().flat_map(|w| &w.purchase_orders) {
        if receipt.open.0 == 0 {
            continue;
        }
        let (when, confirmed) = match due.get(&(receipt.purchase_order_id, receipt.line_id)) {
            Some((when, confirmed)) => (date(when)?, *confirmed),
            None => match &receipt.expected_date {
                Some(when) => (date(when)?, false),
                // Nobody knows when it comes; it cannot promise a date.
                None => continue,
            },
        };
        orders.push(Supply {
            date: when,
            quantity: receipt.open.0,
            origin: Origin::PurchaseOrder {
                purchase_order_id: receipt.purchase_order_id,
                purchase_order_number: receipt.purchase_order_number.clone(),
                confirmed,
            },
        });
    }
    orders.sort_by_key(|supply| {
        let Origin::PurchaseOrder {
            purchase_order_id, ..
        } = &supply.origin
        else {
            return (supply.date, Uuid::nil());
        };
        (supply.date, *purchase_order_id)
    });
    let mut supply = Vec::with_capacity(orders.len() + 1);
    if free > 0 {
        supply.push(Supply {
            date: today,
            quantity: free,
            origin: Origin::Stock,
        });
    }
    supply.extend(orders);
    Ok(supply)
}

/// What the lines waiting before this one still need. A new line waits behind all of them.
fn waiting_ahead(stock: Option<&ArticleStock>, queued: Option<(Uuid, Uuid)>) -> i64 {
    let Some(stock) = stock else {
        return 0;
    };
    if let Some((order_id, line_id)) = queued {
        for warehouse in &stock.warehouses {
            if let Some(position) = warehouse
                .orders
                .iter()
                .position(|line| (line.sales_order_id, line.line_id) == (order_id, line_id))
            {
                return warehouse.orders[..position]
                    .iter()
                    .map(|line| line.outstanding.0)
                    .sum();
            }
        }
    }
    stock
        .warehouses
        .iter()
        .flat_map(|w| &w.orders)
        .filter(|line| {
            queued.is_none_or(|(order, id)| (line.sales_order_id, line.line_id) != (order, id))
        })
        .map(|line| line.outstanding.0)
        .sum()
}

/// How many assembly orders the line at `index` feeds one after the other.
fn depth(wanted: &[Wanted], index: usize) -> usize {
    std::iter::successors(wanted.get(index), |line| {
        let (_, builds) = line.component_of?;
        wanted.iter().find(|other| other.line_id == Some(builds))
    })
    .take(wanted.len())
    .count()
}

/// The assembly sources of the line at `index`: one per open assembly order that builds it,
/// dated by that order's component lines.
fn assembled_date(
    today: Date,
    lead_time_days: u16,
    wanted: &[Wanted],
    dates: &[LineDate],
    index: usize,
) -> Result<Vec<Source>, Undated> {
    let line = &wanted[index];
    let mut orders: Vec<Uuid> = wanted
        .iter()
        .filter_map(|other| other.component_of)
        .filter(|(_, builds)| Some(*builds) == line.line_id)
        .map(|(order, _)| order)
        .collect();
    orders.sort_unstable();
    orders.dedup();
    // Without component lines nothing is known about the assembly yet.
    if orders.is_empty() {
        return Err(Undated::Component);
    }
    let count = i64::try_from(orders.len()).map_err(|_| Undated::Component)?;
    let mut left = line.assembled;
    let mut sources = Vec::with_capacity(orders.len());
    for (n, order) in orders.iter().enumerate() {
        let components: Vec<(&str, Option<&str>, &LineDate)> = wanted
            .iter()
            .zip(dates)
            .filter(|(other, _)| other.component_of.map(|(id, _)| id) == Some(*order))
            .map(|(other, date)| {
                (
                    other.part.sku.as_str(),
                    other.part.product_revision.as_deref(),
                    date,
                )
            })
            .collect();
        // Coverage does not split the open pieces by assembly order; the last takes the rest.
        let share = if n + 1 == orders.len() {
            left
        } else {
            line.assembled / count
        };
        left -= share;
        sources.push(assembly(today, share, *order, lead_time_days, &components)?);
    }
    Ok(sources)
}

/// The build of `quantity` pieces the company has not started: its source with the date, or the
/// reason why it has none, and the parts it is short of. What it uses is added to `used`.
async fn build_date(
    api: &Api,
    bearer: &HeaderValue,
    scope: Scope,
    (sku, product_revision, quantity): (&str, &str, i64),
    (rebuy, used): (bool, &mut Used),
    deadline: Instant,
) -> Result<(Result<Source, Undated>, Vec<MissingPart>), StatusCode> {
    let today = today();
    let lead_time_days = api.assembly_lead_time_days;
    let build = (sku, product_revision, quantity);
    let Calculated { needs, stocks, .. } =
        // A draft promises nothing: its pieces are still to be ordered or built.
        material_needs_http::calculate(api, bearer, scope, build, used, false, deadline).await?;
    before(deadline)?;
    let skus: Vec<String> = needs
        .purchases
        .iter()
        .map(|need| need.part.sku.clone())
        .collect();
    let facts = owners::articles(bearer, scope, skus.into_iter()).await?;
    before(deadline)?;
    let partners: Vec<Uuid> = facts
        .values()
        .flatten()
        .filter_map(|facts| facts.preferred_supplier.as_ref())
        .map(|supplier| supplier.partner_id)
        .collect();
    let suppliers = owners::suppliers(bearer, scope, partners.into_iter()).await?;
    before(deadline)?;
    let due = due_dates(api, scope, &stocks).await?;
    let dated = |part: &Part, Amount(need, unit), purchase| {
        let stock = owners::counted_in(&stocks, part, unit);
        let supply = supply_of(stock, &due, today)?;
        Ok::<_, StatusCode>(line_date(
            today,
            Demand {
                unit,
                reserved: 0,
                need,
                ahead: waiting_ahead(stock, None) + used.get(part).copied().unwrap_or_default(),
                supply: &supply,
                purchase,
                rebuy,
            },
        ))
    };
    let mut missing = Vec::new();
    let mut days: HashMap<Part, LineDate> = HashMap::new();
    for need in &needs.purchases {
        let article = facts.get(&need.part.sku).and_then(Option::as_ref);
        let day = dated(&need.part, need.needed, purchase_of(article, &suppliers))?;
        if need.missing.0 > 0 {
            missing.push(MissingPart {
                sku: need.part.sku.clone(),
                product_revision: need.part.product_revision.clone(),
                name: need.name.clone(),
                missing: need.missing,
                unknown: day.unknown,
            });
        }
        days.insert(need.part.clone(), day);
    }
    let mut last = Err(Undated::Parts);
    for build in &needs.builds {
        let mut parts = Vec::with_capacity(build.parts.len());
        for need in &build.parts {
            let mut day = match days.get(&need.part) {
                Some(day) => day.clone(),
                None => LineDate {
                    date: Some(today),
                    unknown: None,
                    sources: Vec::new(),
                },
            };
            if need.built && need.on_order.0 > 0 {
                let ordered = dated(
                    &need.part,
                    Amount(need.in_stock.0 + need.on_order.0, need.needed.1),
                    Err(Undated::NoLeadTime),
                )?;
                day.date = day.date.zip(ordered.date).map(|(a, b)| a.max(b));
                day.sources.extend(ordered.sources);
            }
            parts.push((
                need.part.sku.as_str(),
                need.part.product_revision.as_deref(),
                day,
            ));
        }
        let parts: Vec<_> = parts.iter().map(|(a, b, day)| (*a, *b, day)).collect();
        last = assembly(today, build.quantity.0, Uuid::nil(), lead_time_days, &parts)
            .map_err(|_| Undated::Parts);
        // What this build goes into waits for it.
        let date = match &last {
            Ok(Source::Assembly { date, .. }) => date.parse().ok(),
            _ => None,
        };
        days.insert(
            build.part.clone(),
            LineDate {
                date,
                unknown: date.is_none().then_some(Undated::Parts),
                sources: Vec::new(),
            },
        );
    }
    let built = needs.builds.iter().flat_map(|build| &build.parts);
    for need in needs.purchases.iter().chain(built.filter(|n| n.built)) {
        *used.entry(need.part.clone()).or_default() += need.needed.0 - need.missing.0;
    }
    let source = last.map(|source| match source {
        Source::Assembly {
            quantity,
            date,
            lead_time_days,
            parts_date,
            latest_part,
            ..
        } => Source::Build {
            quantity,
            date,
            product_revision: product_revision.to_owned(),
            lead_time_days,
            parts_date,
            latest_part,
        },
        other => other,
    });
    Ok((source, missing))
}

/// The supplier and lead time an article is bought with today.
fn purchase_of<'a>(
    article: Option<&ArticleFacts>,
    suppliers: &'a HashMap<Uuid, Supplier>,
) -> Result<(&'a Supplier, u16), Undated> {
    let preferred = article
        .ok_or(Undated::UnknownArticle)?
        .preferred_supplier
        .as_ref()
        .ok_or(Undated::NoLeadTime)?;
    suppliers
        .get(&preferred.partner_id)
        .map(|supplier| (supplier, preferred.lead_time_days))
        .ok_or(Undated::SupplierUnavailable)
}

/// The dates this service has for the purchase orders that bring these stocks.
async fn due_dates(
    api: &Api,
    scope: Scope,
    stocks: &HashMap<Part, Option<ArticleStock>>,
) -> Result<HashMap<(Uuid, Uuid), (String, bool)>, StatusCode> {
    let mut ids: Vec<Uuid> = stocks
        .values()
        .flatten()
        .flat_map(|stock| &stock.warehouses)
        .flat_map(|w| &w.purchase_orders)
        .map(|receipt| receipt.purchase_order_id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    api.order_purchases
        .due_dates(scope, &ids)
        .await
        .map_err(StatusCode::from)
}

async fn propose(
    api: &Api,
    bearer: &HeaderValue,
    scope: Scope,
    wanted: Vec<Wanted>,
    any_revision: bool,
    deadline: Instant,
) -> Result<Proposed, StatusCode> {
    let today = today();
    let lead_time_days = api.assembly_lead_time_days;
    let mut parts: Vec<Part> = wanted.iter().map(|line| line.part.clone()).collect();
    parts.sort();
    parts.dedup();
    let mut skus: Vec<String> = parts.iter().map(|part| part.sku.clone()).collect();
    skus.dedup();
    // Only a line that waits for something needs the stock and the supplier of its article.
    let waiting: HashSet<&Part> = (wanted.iter())
        .filter(|line| line.bought() > 0)
        .map(|line| &line.part)
        .collect();
    parts.retain(|part| waiting.contains(part));
    let (stocks, facts) = tokio::join!(
        owners::article_stocks(
            &api.inventory,
            bearer,
            scope,
            parts.iter().cloned(),
            any_revision,
        ),
        owners::articles(bearer, scope, skus.into_iter()),
    );
    let (stocks, mut facts) = (stocks?, facts?);
    let mut skus: Vec<String> = parts.iter().map(|part| part.sku.clone()).collect();
    skus.dedup();
    before(deadline)?;
    // The purchase proposal makes the same choice.
    let own: Vec<String> = wanted
        .iter()
        .filter(|line| line.built_first && line.bought() > 0)
        .map(|line| line.part.sku.clone())
        .collect();
    let built = api
        .manufacturing
        .mark_assembled(bearer, scope, &mut facts, &skus, &own)
        .await?;
    before(deadline)?;
    let suppliers = owners::suppliers(
        bearer,
        scope,
        skus.iter()
            .filter_map(|sku| facts.get(sku)?.as_ref()?.preferred_supplier.as_ref())
            .map(|supplier| supplier.partner_id),
    )
    .await?;
    before(deadline)?;
    let due = due_dates(api, scope, &stocks).await?;
    let mut supplies = HashMap::new();
    for part in &parts {
        let stock = stocks.get(part).and_then(Option::as_ref);
        supplies.insert(part.clone(), supply_of(stock, &due, today)?);
    }
    // Earlier new lines of the same article in this question come first.
    let mut asked_before: HashMap<Part, i64> = HashMap::new();
    let mut dates = Vec::with_capacity(wanted.len());
    let mut lines = Vec::with_capacity(wanted.len());
    let mut assembled = Vec::new();
    let mut used = Used::new();
    // A question may buy anew where that is earlier; an order keeps its purchase orders.
    let rebuy = any_revision;
    for line in &wanted {
        let stock = owners::counted_in(&stocks, &line.part, line.unit);
        let mut ahead = waiting_ahead(stock, line.queued);
        if line.queued.is_none() {
            let before = asked_before.entry(line.part.clone()).or_default();
            ahead += *before;
            *before += line.need;
        }
        let article = facts.get(&line.part.sku).and_then(Option::as_ref);
        let purchase = purchase_of(article, &suppliers);
        // Pieces in assembly are dated by their components below.
        let bought = line.bought();
        let builds = built
            .get(&line.part.sku)
            .filter(|_| !line.drafted)
            .and_then(|revisions| owners::building(&line.part, revisions));
        let purchase = if bought > 0 && builds.is_none() {
            purchase
        } else {
            Err(Undated::NoLeadTime)
        };
        let mut dated = line_date(
            today,
            Demand {
                unit: line.unit,
                reserved: line.reserved,
                need: bought,
                ahead,
                supply: supplies
                    .get(&line.part)
                    .filter(|_| stock.is_some())
                    .map_or(&[][..], Vec::as_slice),
                purchase,
                rebuy,
            },
        );
        let mut missing_parts = Vec::new();
        if let Some(revision) = builds.filter(|_| dated.unknown.is_some()) {
            let in_stock: i64 = dated
                .sources
                .iter()
                .map(|source| match source {
                    Source::Stock { quantity, .. } => quantity.0,
                    _ => 0,
                })
                .sum();
            let build = (line.part.sku.as_str(), revision.as_str(), bought - in_stock);
            match build_date(api, bearer, scope, build, (rebuy, &mut used), deadline).await {
                Ok((source, missing)) => {
                    missing_parts = missing;
                    match source {
                        Ok(source) => {
                            if let Source::Build { date, .. } = &source {
                                dated.date = date.parse().ok();
                            }
                            dated.unknown = None;
                            dated.sources.push(source);
                        }
                        Err(reason) => dated.unknown = Some(reason),
                    }
                }
                // Someone who may not read the structure sees that the parts decide.
                Err(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) => {
                    dated.unknown = Some(Undated::Parts);
                }
                Err(status) => return Err(status),
            }
            before(deadline)?;
        }
        if line.assembled > 0 {
            assembled.push(dates.len());
        }
        lines.push(LineView {
            line_id: line.line_id,
            name: article.map(|article| article.name.clone()),
            sku: line.part.sku.clone(),
            product_revision: line.part.product_revision.clone(),
            quantity: Amount(line.reserved + line.need, line.unit),
            delivery_date: dated.date.map(|date| date.to_string()),
            unknown: dated.unknown,
            sources: dated.sources.clone(),
            assembly_order_id: line.component_of.map(|(order, _)| order),
            missing_parts,
        });
        dates.push(dated);
    }
    // An assembly built beforehand is dated before what it goes into.
    assembled.sort_by_key(|index| std::cmp::Reverse(depth(&wanted, *index)));
    for index in assembled {
        let built = assembled_date(today, lead_time_days, &wanted, &dates, index);
        let (line, view) = (&mut dates[index], &mut lines[index]);
        match built {
            Ok(sources) => {
                for source in sources {
                    let ready = match &source {
                        Source::Assembly { date: ready, .. } => ready.parse::<Date>().ok(),
                        _ => None,
                    };
                    line.date = line.date.zip(ready).map(|(date, ready)| date.max(ready));
                    line.sources.push(source);
                }
            }
            Err(reason) => {
                line.date = None;
                line.unknown = Some(reason);
            }
        }
        view.delivery_date = line.date.map(|date| date.to_string());
        view.unknown = line.unknown;
        view.sources.clone_from(&line.sources);
    }
    Ok(Proposed {
        today: today.to_string(),
        delivery_date: order_date(&dates).map(|date| date.to_string()),
        lines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_purchasing::{
        owners::{ExpectedReceipt, WaitingLine, WarehouseStock},
        pieces,
    };

    fn stock() -> ArticleStock {
        let waiting = |n: u128, outstanding| WaitingLine {
            sales_order_id: Uuid::from_u128(n),
            line_id: Uuid::from_u128(n + 100),
            outstanding: pieces(outstanding),
        };
        let receipt = |n: u128, expected: Option<&str>, open| ExpectedReceipt {
            purchase_order_id: Uuid::from_u128(n),
            purchase_order_number: Some(format!("PO-{n:08}")),
            line_id: Uuid::from_u128(n + 100),
            expected_date: expected.map(str::to_owned),
            open: pieces(open),
        };
        ArticleStock {
            sku: "MB-GUIDE".into(),
            product_revision: None,
            warehouses: vec![WarehouseStock {
                versions: Vec::new(),
                available: pieces(1),
                orders: vec![waiting(1, 2), waiting(2, 3)],
                purchase_orders: vec![
                    receipt(7, Some("2027-01-20"), 4),
                    receipt(8, Some("2027-01-02"), 2),
                    receipt(9, None, 5),
                    receipt(10, Some("2027-01-01"), 0),
                ],
            }],
        }
    }

    #[test]
    fn supply_is_free_stock_then_purchase_orders_by_their_due_date() {
        let today = Date::constant(2026, 12, 15);
        let due = HashMap::from([(
            (Uuid::from_u128(7), Uuid::from_u128(107)),
            ("2026-12-28".to_owned(), true),
        )]);
        let supply = supply_of(Some(&stock()), &due, today).unwrap();
        let dated: Vec<_> = supply
            .iter()
            .map(|supply| (supply.date.to_string(), supply.quantity))
            .collect();
        // The confirmed date replaces Inventory's expected date; an order without any date
        // and a fully received line promise nothing.
        assert_eq!(
            dated,
            [
                ("2026-12-15".to_owned(), 1),
                ("2026-12-28".to_owned(), 4),
                ("2027-01-02".to_owned(), 2)
            ]
        );
        assert!(supply_of(None, &due, today).unwrap().is_empty());
    }

    #[test]
    fn a_new_line_waits_behind_every_waiting_line_and_an_order_line_keeps_its_place() {
        let stock = stock();
        assert_eq!(waiting_ahead(Some(&stock), None), 5);
        let second = Some((Uuid::from_u128(2), Uuid::from_u128(102)));
        assert_eq!(waiting_ahead(Some(&stock), second), 2);
        let first = Some((Uuid::from_u128(1), Uuid::from_u128(101)));
        assert_eq!(waiting_ahead(Some(&stock), first), 0);
        assert_eq!(waiting_ahead(None, None), 0);
    }

    #[test]
    fn an_assembled_line_waits_for_the_last_component_of_its_assembly_order() {
        let today = Date::constant(2026, 12, 15);
        let part = |sku: &str| Part {
            sku: sku.into(),
            product_revision: None,
            offered_version: None,
        };
        let (machine, order) = (Uuid::from_u128(1), Uuid::from_u128(40));
        let wanted = |sku: &str, line: u128, assembled, component_of| Wanted {
            line_id: Some(Uuid::from_u128(line)),
            part: part(sku),
            unit: Unit::count(),
            reserved: 0,
            need: 2,
            queued: None,
            assembled,
            drafted: false,
            component_of,
            built_first: component_of.is_none(),
        };
        let lines = [
            wanted("MCH-1", 1, 2, None),
            wanted("SPR-MOTOR", 2, 0, Some((order, machine))),
            wanted("SPR-FRAME", 3, 0, Some((order, machine))),
        ];
        let dated = |date: Option<Date>| LineDate {
            date,
            unknown: None,
            sources: Vec::new(),
        };
        let dates = [
            dated(Some(today)),
            dated(Some(Date::constant(2026, 12, 24))),
            dated(Some(today)),
        ];
        let sources = assembled_date(today, 2, &lines, &dates, 0).unwrap();
        // A part that is itself in assembly is dated first.
        assert!(depth(&lines, 1) > depth(&lines, 0));
        assert!(matches!(
            &sources[..],
            [Source::Assembly { date, parts_date, assembly_order_id, latest_part, .. }]
                if date == "2026-12-26" && parts_date == "2026-12-24"
                    && *assembly_order_id == order && latest_part.sku == "SPR-MOTOR"
        ));
        // A machine line without component lines cannot be dated yet.
        assert_eq!(
            assembled_date(today, 2, &lines[..1], &dates[..1], 0),
            Err(Undated::Component)
        );
    }
}
