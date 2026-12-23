//! How long an article really took to arrive, from its fully received purchase order lines.
//!
//! One fixed rule: the days from issuing the order to the day the line was complete, over the
//! latest deliveries; the usual time is their median. Computing it writes nothing.
use crate::partners::Supplier;
use serde::Serialize;
use uuid::Uuid;

/// The latest deliveries that count, so that an old habit of a supplier fades.
const LATEST: usize = 20;

/// One order line of the article that arrived in full.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Delivery {
    pub purchase_order_id: Uuid,
    pub purchase_order_number: String,
    pub supplier: Supplier,
    pub issued_on: String,
    pub received_on: String,
    pub days: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct DeliveryTimes {
    pub sku: String,
    /// None as long as nothing arrived in full.
    pub usual_days: Option<i32>,
    pub shortest_days: Option<i32>,
    pub longest_days: Option<i32>,
    /// What the figures count, the latest first.
    pub deliveries: Vec<Delivery>,
}

pub(crate) fn delivery_times(sku: String, mut deliveries: Vec<Delivery>) -> DeliveryTimes {
    deliveries.sort_by(|a, b| (&b.received_on, &b.issued_on).cmp(&(&a.received_on, &a.issued_on)));
    deliveries.truncate(LATEST);
    let mut days: Vec<i32> = deliveries.iter().map(|delivery| delivery.days).collect();
    days.sort_unstable();
    let middle = days.len() / 2;
    let usual_days = match (
        middle.checked_sub(1).and_then(|i| days.get(i)),
        days.get(middle),
    ) {
        // Half a day late is late: round up.
        (Some(below), Some(above)) if days.len().is_multiple_of(2) => Some((below + above + 1) / 2),
        (_, middle) => middle.copied(),
    };
    DeliveryTimes {
        sku,
        usual_days,
        shortest_days: days.first().copied(),
        longest_days: days.last().copied(),
        deliveries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::order_purchasing::tests::supplier;
    use jiff::{ToSpan, civil::date};

    fn delivery(month: i8, days: i32) -> Delivery {
        let issued_on = date(2026, month, 1);
        Delivery {
            purchase_order_id: Uuid::from_u128(1),
            purchase_order_number: "PO-00000042".into(),
            supplier: supplier(5, "SUP-A"),
            issued_on: issued_on.to_string(),
            received_on: (issued_on + days.days()).to_string(),
            days,
        }
    }

    #[test]
    fn the_usual_time_is_the_median_of_the_latest_deliveries() {
        let of = |days: &[i32]| {
            let all = (1..).zip(days).map(|(month, days)| delivery(month, *days));
            delivery_times("BOLT-8".into(), all.collect())
        };
        let none = of(&[]);
        assert_eq!(
            (none.usual_days, none.shortest_days, none.longest_days),
            (None, None, None)
        );
        assert_eq!(of(&[7]).usual_days, Some(7));
        assert_eq!(of(&[4, 9]).usual_days, Some(7));
        let three = of(&[12, 3, 40]);
        assert_eq!(
            (three.shortest_days, three.usual_days, three.longest_days),
            (Some(3), Some(12), Some(40))
        );
        assert_eq!(three.deliveries[0].days, 40);
        let mut many = vec![delivery(1, 90)];
        many.extend(vec![delivery(6, 5); LATEST]);
        assert_eq!(delivery_times("BOLT-8".into(), many).longest_days, Some(5));
    }
}
