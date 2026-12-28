//! What the material a Sales order used has cost, and what was ordered for it on top. Inventory
//! says what was used and when. Used pieces count at the prices of this order's own purchase
//! orders first; pieces beyond those came from stock and count at the price agreed on the latest
//! purchase order before they were used, else at the article's purchase price. Once the supplier
//! billed a line, what was billed counts instead of what was agreed.
use super::Amount;
use nabs_values::{Money, Rounding, UnitPrice, ValueError, line_net};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

/// Inventory's answer.
#[derive(Deserialize)]
pub(crate) struct UsedMaterial {
    pub order_id: Uuid,
    pub lines: Vec<UsedLine>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct UsedLine {
    pub sku: String,
    pub quantity: Amount,
    pub last_used_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Source {
    pub id: Uuid,
    pub number: String,
}

/// The line of a purchase order a price comes from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Agreed {
    pub order: Source,
    pub line_id: Uuid,
}

/// The price a part from stock counts at; without a purchase order it is the article's.
#[derive(Clone)]
pub(crate) struct Price {
    pub name: String,
    pub unit_price: Option<UnitPrice>,
    pub agreed: Option<Agreed>,
}

/// A line of a purchase order raised for this Sales order, oldest first.
#[derive(Clone)]
pub(crate) struct Bought {
    /// None for a text line, a service bought for the order.
    pub sku: Option<String>,
    pub name: String,
    pub quantity: Amount,
    pub unit_price: UnitPrice,
    pub agreed: Agreed,
    /// Somebody bought it for the order: it counts at once, there is nothing to wait for.
    pub stated: bool,
}

/// What the supplier billed per purchase order line.
pub(crate) type Billed = HashMap<Uuid, UnitPrice>;

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct MaterialCost {
    pub sales_order_id: Uuid,
    /// One entry per article and price; an article can have several.
    pub parts: Vec<Entry>,
    /// Bought for the order without an article, such as freight or work by others.
    pub services: Vec<Entry>,
    /// The used parts. Absent as long as nothing was used, a part has no price or the
    /// currencies differ; the other sums likewise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_total: Option<Money>,
    /// All parts, those still on order included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub services_total: Option<Money>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EntryState {
    Used,
    /// Bought for the order and not used yet.
    Ordered,
    Service,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Entry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    pub name: String,
    pub quantity: Amount,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit_price: Option<UnitPrice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purchase_order: Option<Source>,
    pub state: EntryState,
    /// The price is what the supplier billed.
    pub invoiced: bool,
}

/// The used pieces no purchase order of this order covers: they came from stock.
pub(crate) fn from_stock(used: &[UsedLine], bought: &[Bought]) -> Vec<UsedLine> {
    used.iter()
        .filter_map(|line| {
            let own: i64 = bought
                .iter()
                .filter(|own| own.sku.as_ref() == Some(&line.sku))
                .map(|own| own.quantity.only(line.quantity.1).0)
                .sum();
            (line.quantity.0 > own).then(|| UsedLine {
                quantity: Amount(line.quantity.0 - own, line.quantity.1),
                ..line.clone()
            })
        })
        .collect()
}

fn entry(
    (sku, name): (Option<&str>, &str),
    quantity: Amount,
    (unit_price, agreed): (Option<&UnitPrice>, Option<&Agreed>),
    state: EntryState,
    billed: &Billed,
) -> Result<Entry, ValueError> {
    let bill = agreed.and_then(|agreed| billed.get(&agreed.line_id));
    let counted = quantity.quantity()?;
    // A price for another unit says nothing about this quantity.
    let (unit_price, net) = bill
        .or(unit_price)
        .and_then(|price| {
            let net = line_net(&counted, price, Rounding::COMMERCIAL).ok()?;
            Some((price.clone(), net))
        })
        .unzip();
    Ok(Entry {
        sku: sku.map(str::to_owned),
        name: name.to_owned(),
        quantity,
        unit_price,
        net,
        purchase_order: agreed.map(|agreed| agreed.order.clone()),
        state,
        invoiced: bill.is_some(),
    })
}

fn sum<'a>(entries: impl Iterator<Item = &'a Entry>) -> Result<Option<Money>, ValueError> {
    let nets: Option<Vec<&Money>> = entries.map(|entry| entry.net.as_ref()).collect();
    nets.and_then(|nets| Some((nets.first()?.currency(), nets)))
        .filter(|(currency, nets)| nets.iter().all(|net| net.currency() == *currency))
        .map(|(currency, nets)| Money::sum(currency, nets))
        .transpose()
}

pub(crate) fn material_cost(
    sales_order_id: Uuid,
    used: &[UsedLine],
    bought: &[Bought],
    stock: &HashMap<String, Price>,
    billed: &Billed,
) -> Result<MaterialCost, ValueError> {
    let mut left: BTreeMap<&str, Amount> = used
        .iter()
        .map(|line| (line.sku.as_str(), line.quantity))
        .collect();
    let (mut parts, mut services) = (Vec::new(), Vec::new());
    for line in bought {
        let price = (Some(&line.unit_price), Some(&line.agreed));
        let Some(sku) = line.sku.as_deref() else {
            let names = (None, line.name.as_str());
            services.push(entry(
                names,
                line.quantity,
                price,
                EntryState::Service,
                billed,
            )?);
            continue;
        };
        let unit = line.quantity.1;
        let open = left.get(sku).copied().unwrap_or(Amount(0, unit));
        let taken = open.only(unit).0.min(line.quantity.0);
        for (steps, state) in [
            (taken, EntryState::Used),
            (
                line.quantity.0 - taken,
                if line.stated {
                    EntryState::Used
                } else {
                    EntryState::Ordered
                },
            ),
        ] {
            if steps > 0 {
                let names = (Some(sku), line.name.as_str());
                parts.push(entry(names, Amount(steps, unit), price, state, billed)?);
            }
        }
        left.insert(sku, open.less(Amount(taken, unit)));
    }
    for (sku, open) in left.into_iter().filter(|(_, open)| open.0 > 0) {
        let price = stock.get(sku);
        let names = (Some(sku), price.map_or(sku, |price| price.name.as_str()));
        let price = (
            price.and_then(|price| price.unit_price.as_ref()),
            price.and_then(|price| price.agreed.as_ref()),
        );
        parts.push(entry(names, open, price, EntryState::Used, billed)?);
    }
    parts.sort_by(|a, b| a.sku.cmp(&b.sku));
    Ok(MaterialCost {
        sales_order_id,
        used_total: sum(parts.iter().filter(|part| part.state == EntryState::Used))?,
        total: sum(parts.iter())?,
        services_total: sum(services.iter())?,
        parts,
        services,
    })
}

#[cfg(test)]
mod tests {
    use super::super::pieces;
    use super::*;
    use serde_json::json;

    fn price(amount: &str, currency: &str, per: &str) -> UnitPrice {
        serde_json::from_value(
            json!({"amount": amount, "currency": currency, "per": {"value": per, "unit": "EA"}}),
        )
        .unwrap()
    }

    fn used() -> Vec<UsedLine> {
        [("BOLT", 40), ("MOTOR", 2)]
            .map(|(sku, count)| UsedLine {
                sku: sku.into(),
                quantity: pieces(count),
                last_used_at: "2026-12-01T00:00:00Z".into(),
            })
            .to_vec()
    }

    fn agreed(line: u128) -> Agreed {
        Agreed {
            order: Source {
                id: Uuid::from_u128(9),
                number: "PO-00000009".into(),
            },
            line_id: Uuid::from_u128(line),
        }
    }

    fn cost(
        prices: &[(&str, Option<UnitPrice>)],
        bought: &[Bought],
        billed: &Billed,
    ) -> MaterialCost {
        let prices = prices
            .iter()
            .map(|(sku, unit_price)| {
                let price = Price {
                    name: format!("Synthetic {sku}"),
                    unit_price: unit_price.clone(),
                    agreed: None,
                };
                ((*sku).to_owned(), price)
            })
            .collect();
        material_cost(Uuid::from_u128(1), &used(), bought, &prices, billed).unwrap()
    }

    fn amounts(entries: &[Entry]) -> Vec<(EntryState, i64, String, bool)> {
        entries
            .iter()
            .map(|e| (e.state, e.quantity.0, e.net.unwrap().amount(), e.invoiced))
            .collect()
    }

    #[test]
    fn parts_from_stock_are_rounded_once_and_added_up() {
        let bolt = ("BOLT", Some(price("12.34", "EUR", "100")));
        let motor = ("MOTOR", Some(price("410.5", "EUR", "1")));
        let all = cost(&[bolt, motor.clone()], &[], &Billed::new());
        assert_eq!(
            amounts(&all.parts),
            [
                (EntryState::Used, 40, "4.94".into(), false),
                (EntryState::Used, 2, "821.00".into(), false)
            ]
        );
        assert_eq!(all.used_total.unwrap().amount(), "825.94");
        // No sum while a price is missing or the currencies differ.
        let unknown = cost(std::slice::from_ref(&motor), &[], &Billed::new());
        assert_eq!((unknown.parts[0].net, unknown.used_total), (None, None));
        let mixed = [motor, ("BOLT", Some(price("12.34", "USD", "100")))];
        assert_eq!(cost(&mixed, &[], &Billed::new()).used_total, None);
    }

    #[test]
    fn what_was_bought_for_the_order_counts_first_and_as_billed() {
        let line = |sku: Option<&str>, count, amount, id| Bought {
            sku: sku.map(Into::into),
            name: sku.unwrap_or("Freight").into(),
            quantity: pieces(count),
            unit_price: price(amount, "EUR", "1"),
            stated: false,
            agreed: agreed(id),
        };
        let bought = [
            line(Some("MOTOR"), 3, "400", 1),
            line(Some("BOLT"), 30, "0.1", 2),
            line(None, 1, "80", 3),
        ];
        let stock = from_stock(&used(), &bought);
        assert_eq!(stock.len(), 1);
        assert_eq!((stock[0].sku.as_str(), stock[0].quantity.0), ("BOLT", 10));
        let billed = Billed::from([(Uuid::from_u128(1), price("1260", "EUR", "3"))]);
        let all = cost(
            &[("BOLT", Some(price("0.2", "EUR", "1")))],
            &bought,
            &billed,
        );
        assert_eq!(
            amounts(&all.parts),
            [
                (EntryState::Used, 30, "3.00".into(), false),
                (EntryState::Used, 10, "2.00".into(), false),
                (EntryState::Used, 2, "840.00".into(), true),
                (EntryState::Ordered, 1, "420.00".into(), true),
            ]
        );
        assert_eq!(all.used_total.unwrap().amount(), "845.00");
        assert_eq!(all.total.unwrap().amount(), "1265.00");
        assert_eq!(all.services_total.unwrap().amount(), "80.00");
    }
}
