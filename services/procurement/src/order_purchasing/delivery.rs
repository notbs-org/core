//! When a quotation or an order can be delivered, from material only (no capacity).
//!
//! One fixed rule per line: the earliest day the whole quantity is there, either from what is
//! reserved and free in stock (today) and the open purchase orders (the supplier's confirmed
//! date, else the expected date), or by buying the rest new today (today plus the preferred
//! supplier's lead time). Received goods go to the orders already waiting for the article
//! first, so a new line queues behind them; an order line keeps its place in Inventory's queue.
//! Without a lead time the new purchase has no date, and the line date is unknown rather than
//! guessed. For a confirmed order the open purchase orders are the plan: a new purchase only
//! dates what no existing supply covers, so a supplier's later date shows instead of being
//! hidden by a purchase nobody placed.
//!
//! Pieces an open assembly order builds are not bought: they are there when the assembly order's
//! last component is there, plus the assembly lead time. The order date is the latest line date.
//! Computing it reads and reserves nothing.
use super::{Amount, Unit, pieces};
use crate::partners::Supplier;
use jiff::{ToSpan, civil::Date};
use serde::Serialize;
use uuid::Uuid;

/// Where existing supply of an article comes from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Origin {
    /// Free stock in the warehouse, there today.
    Stock,
    /// The open quantity of an issued purchase order line.
    PurchaseOrder {
        purchase_order_id: Uuid,
        purchase_order_number: Option<String>,
        confirmed: bool,
    },
}

/// Existing supply of an article: free stock first, then open purchase order lines by date.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Supply {
    pub date: Date,
    pub quantity: i64,
    pub origin: Origin,
}

/// Which date of a purchase order a figure uses.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DateBasis {
    /// The supplier's confirmed delivery date.
    Confirmed,
    /// Issue date plus lead time; the supplier has not confirmed yet.
    Expected,
}

/// Where the pieces of a line come from, each with its date.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub(crate) enum Source {
    /// Already reserved for this order line.
    Reserved { quantity: Amount, date: String },
    /// Free stock nobody has reserved.
    Stock { quantity: Amount, date: String },
    /// An issued purchase order not yet received.
    PurchaseOrder {
        quantity: Amount,
        date: String,
        date_basis: DateBasis,
        purchase_order_id: Uuid,
        purchase_order_number: Option<String>,
        /// The confirmed or expected day once it has passed: the goods are late, and `date` is
        /// today only because they cannot come earlier.
        #[serde(skip_serializing_if = "Option::is_none")]
        was_due: Option<String>,
    },
    /// A purchase not placed yet, if it were sent today.
    NewPurchase {
        quantity: Amount,
        date: String,
        supplier: Supplier,
        lead_time_days: u16,
    },
    /// Built by an open assembly order: its last component's day plus the assembly lead time.
    Assembly {
        quantity: Amount,
        date: String,
        assembly_order_id: Uuid,
        lead_time_days: u16,
        /// The day the last component is there.
        parts_date: String,
        /// That component, and the purchase order it comes on, if it does.
        latest_part: LatestPart,
    },
    /// Not started yet: the company builds it when its last part is there, from subassemblies
    /// and parts in stock, on order or bought today.
    Build {
        quantity: Amount,
        date: String,
        product_revision: String,
        lead_time_days: u16,
        /// The day the last direct part is there.
        parts_date: String,
        latest_part: LatestPart,
    },
}

impl Source {
    fn date(&self) -> &str {
        match self {
            Self::Reserved { date, .. }
            | Self::Stock { date, .. }
            | Self::PurchaseOrder { date, .. }
            | Self::NewPurchase { date, .. }
            | Self::Assembly { date, .. }
            | Self::Build { date, .. } => date,
        }
    }
}

/// The part of a build that is there last.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct LatestPart {
    pub sku: String,
    pub product_revision: Option<String>,
    pub purchase_order_id: Option<Uuid>,
    pub purchase_order_number: Option<String>,
    pub date_basis: Option<DateBasis>,
    /// Where it comes from when it is on no purchase order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supply: Option<PartSupply>,
    /// As for the purchase order source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub was_due: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PartSupply {
    /// The company builds it; the day is only what its parts allow.
    OwnBuild,
    /// Not ordered yet; the day counts from an order placed today.
    ToOrder,
    Stock,
}

/// Why a line has no date.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Undated {
    /// No article with this SKU in Master Data.
    UnknownArticle,
    /// The article has no preferred supplier, so no lead time.
    NoLeadTime,
    /// The preferred supplier is no longer a supplier of this company.
    SupplierUnavailable,
    /// A component of an assembly order for the line has no date.
    #[serde(rename = "component_undated")]
    Component,
    /// The company builds it, and a part it needs for that has no date.
    #[serde(rename = "parts_undated")]
    Parts,
}

/// What one line needs and what can serve it.
pub(crate) struct Demand<'a> {
    /// All figures are steps of this unit.
    pub unit: Unit,
    /// Already reserved for the line.
    pub reserved: i64,
    /// Still to be covered.
    pub need: i64,
    /// Pieces of the existing supply that earlier waiting demand takes first.
    pub ahead: i64,
    pub supply: &'a [Supply],
    /// The preferred supplier and its lead time, for buying new.
    pub purchase: Result<(&'a Supplier, u16), Undated>,
    /// Whether buying new may beat existing supply that covers the line: for a question, not
    /// for a confirmed order, whose open purchase orders are its plan.
    pub rebuy: bool,
}

/// The date of one line and the figures it is made of.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LineDate {
    pub date: Option<Date>,
    pub unknown: Option<Undated>,
    pub sources: Vec<Source>,
}

fn used(today: Date, supply: &Supply, quantity: Amount) -> Source {
    let date = supply.date.max(today).to_string();
    match &supply.origin {
        Origin::Stock => Source::Stock { quantity, date },
        Origin::PurchaseOrder {
            purchase_order_id,
            purchase_order_number,
            confirmed,
        } => Source::PurchaseOrder {
            quantity,
            date,
            date_basis: if *confirmed {
                DateBasis::Confirmed
            } else {
                DateBasis::Expected
            },
            purchase_order_id: *purchase_order_id,
            purchase_order_number: purchase_order_number.clone(),
            was_due: (supply.date < today).then(|| supply.date.to_string()),
        },
    }
}

/// The earliest day the whole line is there.
pub(crate) fn line_date(today: Date, demand: Demand<'_>) -> LineDate {
    let amount = |steps| Amount(steps, demand.unit);
    let mut sources = Vec::new();
    if demand.reserved > 0 {
        sources.push(Source::Reserved {
            quantity: amount(demand.reserved),
            date: today.to_string(),
        });
    }
    if demand.need <= 0 {
        return LineDate {
            date: Some(today),
            unknown: None,
            sources,
        };
    }
    // Existing supply, after the demand ahead has taken its share.
    let (mut skip, mut left) = (demand.ahead.max(0), demand.need);
    let mut taken: Vec<(&Supply, i64)> = Vec::new();
    for supply in demand.supply {
        let skipped = skip.min(supply.quantity);
        skip -= skipped;
        let take = (supply.quantity - skipped).min(left);
        if take > 0 {
            taken.push((supply, take));
            left -= take;
        }
        if left == 0 {
            break;
        }
    }
    let existing = (left == 0).then(|| {
        taken
            .iter()
            .map(|(supply, _)| supply.date.max(today))
            .max()
            .unwrap_or(today)
    });
    let from_stock: Vec<(&Supply, i64)> = taken
        .iter()
        .filter(|(supply, _)| supply.origin == Origin::Stock)
        .copied()
        .collect();
    let in_stock: i64 = from_stock.iter().map(|(_, quantity)| quantity).sum();
    let bought = demand.purchase.map(|(supplier, days)| {
        let date = today.checked_add(i64::from(days).days()).ok();
        (supplier, days, date)
    });
    match (existing, &bought) {
        (Some(date), Ok((_, _, Some(new)))) if demand.rebuy && date > *new => {}
        (Some(date), _) => {
            sources.extend(
                taken
                    .iter()
                    .map(|(supply, n)| used(today, supply, amount(*n))),
            );
            return LineDate {
                date: Some(date),
                unknown: None,
                sources,
            };
        }
        _ => {}
    }
    sources.extend(
        from_stock
            .iter()
            .map(|(supply, n)| used(today, supply, amount(*n))),
    );
    match bought {
        Ok((supplier, lead_time_days, Some(date))) => {
            sources.push(Source::NewPurchase {
                quantity: amount(demand.need - in_stock),
                date: date.to_string(),
                supplier: supplier.clone(),
                lead_time_days,
            });
            LineDate {
                date: Some(date),
                unknown: None,
                sources,
            }
        }
        Ok((_, _, None)) => LineDate {
            date: None,
            unknown: Some(Undated::NoLeadTime),
            sources,
        },
        Err(reason) => LineDate {
            date: None,
            unknown: Some(reason),
            sources,
        },
    }
}

/// When an assembly order builds `quantity` pieces: the day its last component is there (today
/// at the earliest) plus `lead_time_days`. `components` are its dated component lines.
pub(crate) fn assembly(
    today: Date,
    quantity: i64,
    assembly_order_id: Uuid,
    lead_time_days: u16,
    components: &[(&str, Option<&str>, &LineDate)],
) -> Result<Source, Undated> {
    // Of several parts on the same day, one whose purchase order is late explains the most.
    let late = |index: usize| {
        components[index].2.sources.iter().any(|source| {
            matches!(
                source,
                Source::PurchaseOrder {
                    was_due: Some(_),
                    ..
                }
            )
        })
    };
    let mut latest: Option<(Date, usize)> = None;
    for (index, (_, _, line)) in components.iter().enumerate() {
        let date = line.date.ok_or(Undated::Component)?;
        if latest
            .is_none_or(|(day, other)| date > day || date == day && late(index) && !late(other))
        {
            latest = Some((date, index));
        }
    }
    let parts_date = latest.map_or(today, |(date, _)| date.max(today));
    let date = parts_date
        .checked_add(i64::from(lead_time_days).days())
        .map_err(|_| Undated::Component)?;
    let latest_part = match latest.map(|(_, index)| components[index]) {
        Some((sku, product_revision, line)) => {
            // The source that comes last is the one that holds the component up; a build that
            // is only planned has none.
            let day = line.date.map(|date| date.to_string());
            let last = || {
                let day = day.as_deref();
                line.sources.iter().filter(move |s| Some(s.date()) == day)
            };
            let purchase = last().find_map(|source| match source {
                Source::PurchaseOrder {
                    date_basis,
                    purchase_order_id,
                    purchase_order_number,
                    was_due,
                    ..
                } => Some((
                    *date_basis,
                    *purchase_order_id,
                    purchase_order_number,
                    was_due,
                )),
                _ => None,
            });
            let supply = if purchase.is_some() {
                None
            } else if last().any(|source| matches!(source, Source::NewPurchase { .. })) {
                Some(PartSupply::ToOrder)
            } else if last()
                .any(|source| matches!(source, Source::Stock { .. } | Source::Reserved { .. }))
                || line.date <= Some(today)
            {
                Some(PartSupply::Stock)
            } else {
                Some(PartSupply::OwnBuild)
            };
            LatestPart {
                sku: sku.to_owned(),
                product_revision: product_revision.map(str::to_owned),
                purchase_order_id: purchase.map(|purchase| purchase.1),
                purchase_order_number: purchase.and_then(|purchase| purchase.2.clone()),
                date_basis: purchase.map(|purchase| purchase.0),
                supply,
                was_due: purchase.and_then(|purchase| purchase.3.clone()),
            }
        }
        None => LatestPart {
            sku: String::new(),
            product_revision: None,
            purchase_order_id: None,
            purchase_order_number: None,
            date_basis: None,
            supply: None,
            was_due: None,
        },
    };
    Ok(Source::Assembly {
        quantity: pieces(quantity),
        date: date.to_string(),
        assembly_order_id,
        lead_time_days,
        parts_date: parts_date.to_string(),
        latest_part,
    })
}

/// The date of the whole order: the latest line date, unknown if any line is unknown.
pub(crate) fn order_date(lines: &[LineDate]) -> Option<Date> {
    lines
        .iter()
        .map(|line| line.date)
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: Date = Date::constant(2026, 12, 15);

    fn supplier() -> Supplier {
        Supplier {
            id: Uuid::from_u128(1),
            code: "SUP-A".into(),
            name: "Synthetic Supplier A".into(),
        }
    }

    fn stock(quantity: i64) -> Supply {
        Supply {
            date: TODAY,
            quantity,
            origin: Origin::Stock,
        }
    }

    fn order(n: u128, date: Date, quantity: i64, confirmed: bool) -> Supply {
        Supply {
            date,
            quantity,
            origin: Origin::PurchaseOrder {
                purchase_order_id: Uuid::from_u128(n),
                purchase_order_number: Some(format!("PO-{n:08}")),
                confirmed,
            },
        }
    }

    fn date(
        need: i64,
        ahead: i64,
        supply: &[Supply],
        purchase: Result<(&Supplier, u16), Undated>,
    ) -> LineDate {
        line_date(
            TODAY,
            Demand {
                unit: Unit::count(),
                reserved: 0,
                need,
                ahead,
                supply,
                purchase,
                rebuy: true,
            },
        )
    }

    #[test]
    fn free_stock_delivers_today() {
        let supplier = supplier();
        let line = date(2, 0, &[stock(5)], Ok((&supplier, 14)));
        assert_eq!(line.date, Some(TODAY));
        assert_eq!(
            line.sources,
            [Source::Stock {
                quantity: pieces(2),
                date: "2026-12-15".into()
            }]
        );
    }

    #[test]
    fn an_open_purchase_order_beats_a_new_purchase_and_names_its_date_basis() {
        let supplier = supplier();
        let supply = [
            stock(1),
            order(7, Date::constant(2026, 12, 22), 3, true),
            order(8, Date::constant(2027, 1, 20), 5, false),
        ];
        // 1 from stock and 1 from the confirmed order on 22 December.
        let line = date(2, 0, &supply, Ok((&supplier, 14)));
        assert_eq!(line.date, Some(Date::constant(2026, 12, 22)));
        assert!(matches!(
            &line.sources[1],
            Source::PurchaseOrder { quantity: Amount(1, _), date_basis: DateBasis::Confirmed, purchase_order_number: Some(number), .. }
                if number == "PO-00000007"
        ));
        // Waiting orders take the first 4 pieces; buying new (29 December) is then earlier
        // than the unconfirmed order of 20 January, and stock is all spoken for.
        let line = date(2, 4, &supply, Ok((&supplier, 14)));
        assert_eq!(line.date, Some(Date::constant(2026, 12, 29)));
        assert_eq!(
            line.sources,
            [Source::NewPurchase {
                quantity: pieces(2),
                date: "2026-12-29".into(),
                supplier: supplier.clone(),
                lead_time_days: 14
            }]
        );
    }

    #[test]
    fn the_rest_is_bought_new_with_the_lead_time() {
        let supplier = supplier();
        let line = date(5, 0, &[stock(2)], Ok((&supplier, 10)));
        assert_eq!(line.date, Some(Date::constant(2026, 12, 25)));
        assert_eq!(line.sources.len(), 2);
        assert!(matches!(
            line.sources[1],
            Source::NewPurchase {
                quantity: Amount(3, _),
                ..
            }
        ));
    }

    #[test]
    fn without_a_lead_time_the_date_is_unknown_never_guessed() {
        let line = date(5, 0, &[stock(2)], Err(Undated::NoLeadTime));
        assert_eq!((line.date, line.unknown), (None, Some(Undated::NoLeadTime)));
        // Enough existing supply needs no lead time.
        let line = date(2, 0, &[stock(2)], Err(Undated::NoLeadTime));
        assert_eq!(line.date, Some(TODAY));
        let lines = [line, date(1, 0, &[], Err(Undated::UnknownArticle))];
        assert_eq!(order_date(&lines), None);
    }

    #[test]
    fn an_overdue_order_counts_from_today_and_the_order_date_is_the_latest_line() {
        let supplier = supplier();
        let late = [order(7, Date::constant(2026, 12, 1), 2, false)];
        let first = date(2, 0, &late, Ok((&supplier, 30)));
        assert_eq!(first.date, Some(TODAY));
        // It says since when it is late instead of passing today off as the supplier's date.
        assert!(matches!(
            &first.sources[..],
            [Source::PurchaseOrder { date, was_due: Some(due), .. }]
                if date == "2026-12-15" && due == "2026-12-01"
        ));
        let built = assembly(TODAY, 1, Uuid::nil(), 2, &[("SPR-MOTOR", None, &first)]);
        assert!(matches!(
            built,
            Ok(Source::Assembly { latest_part: LatestPart { was_due: Some(due), .. }, .. })
                if due == "2026-12-01"
        ));
        let reserved = line_date(
            TODAY,
            Demand {
                unit: Unit::count(),
                reserved: 3,
                need: 0,
                ahead: 0,
                supply: &[],
                purchase: Err(Undated::NoLeadTime),
                rebuy: true,
            },
        );
        assert_eq!(reserved.date, Some(TODAY));
        let second = date(1, 0, &[], Ok((&supplier, 3)));
        assert_eq!(
            order_date(&[first, reserved, second]),
            Some(Date::constant(2026, 12, 18))
        );
    }

    #[test]
    fn an_order_keeps_its_open_purchase_orders_instead_of_buying_again() {
        let supplier = supplier();
        // The supplier confirmed two days after the lead time; buying new would be earlier.
        let late = [order(7, Date::constant(2026, 12, 24), 1, true)];
        let demand = |rebuy| Demand {
            unit: Unit::count(),
            reserved: 0,
            need: 1,
            ahead: 0,
            supply: &late,
            purchase: Ok((&supplier, 7)),
            rebuy,
        };
        assert_eq!(
            line_date(TODAY, demand(true)).date,
            Some(Date::constant(2026, 12, 22))
        );
        let planned = line_date(TODAY, demand(false));
        assert_eq!(planned.date, Some(Date::constant(2026, 12, 24)));
        assert!(matches!(
            planned.sources[..],
            [Source::PurchaseOrder {
                date_basis: DateBasis::Confirmed,
                ..
            }]
        ));
        // What nothing covers is still bought new.
        let short = line_date(
            TODAY,
            Demand {
                need: 3,
                ..demand(false)
            },
        );
        assert_eq!(short.date, Some(Date::constant(2026, 12, 22)));
    }

    #[test]
    fn an_assembly_is_ready_the_lead_time_after_its_last_component() {
        let supplier = supplier();
        let motor = date(
            1,
            0,
            &[order(7, Date::constant(2026, 12, 24), 1, true)],
            Ok((&supplier, 30)),
        );
        let frame = date(1, 0, &[stock(1)], Ok((&supplier, 30)));
        let built = assembly(
            TODAY,
            2,
            Uuid::from_u128(40),
            2,
            &[
                ("SPR-FRAME", None, &frame),
                ("SPR-MOTOR", Some("A"), &motor),
            ],
        )
        .unwrap();
        assert_eq!(
            built,
            Source::Assembly {
                quantity: pieces(2),
                date: "2026-12-26".into(),
                assembly_order_id: Uuid::from_u128(40),
                lead_time_days: 2,
                parts_date: "2026-12-24".into(),
                latest_part: LatestPart {
                    sku: "SPR-MOTOR".into(),
                    product_revision: Some("A".into()),
                    purchase_order_id: Some(Uuid::from_u128(7)),
                    purchase_order_number: Some("PO-00000007".into()),
                    date_basis: Some(DateBasis::Confirmed),
                    supply: None,
                    was_due: None,
                },
            }
        );
        // Without a purchase order it says where the part comes from.
        let planned = LineDate {
            date: Some(Date::constant(2027, 1, 8)),
            unknown: None,
            sources: Vec::new(),
        };
        let bought = date(1, 0, &[], Ok((&supplier, 5)));
        for (line, supply) in [
            (&planned, PartSupply::OwnBuild),
            (&bought, PartSupply::ToOrder),
            (&frame, PartSupply::Stock),
        ] {
            let source = assembly(TODAY, 1, Uuid::from_u128(40), 2, &[("PART", None, line)]);
            let Ok(Source::Assembly { latest_part, .. }) = source else {
                unreachable!()
            };
            assert_eq!(
                (latest_part.purchase_order_id, latest_part.supply),
                (None, Some(supply))
            );
        }
        // Everything reserved: the lead time from today. A component without a date: no date.
        let Source::Assembly { date: ready, .. } = assembly(
            TODAY,
            1,
            Uuid::from_u128(40),
            2,
            &[("SPR-FRAME", None, &frame)],
        )
        .unwrap() else {
            unreachable!()
        };
        assert_eq!(ready, "2026-12-17");
        let undated = date(1, 0, &[], Err(Undated::NoLeadTime));
        assert_eq!(
            assembly(
                TODAY,
                1,
                Uuid::from_u128(40),
                2,
                &[("SPR-X", None, &undated)]
            ),
            Err(Undated::Component)
        );
    }
}
