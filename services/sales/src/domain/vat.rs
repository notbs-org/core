//! VAT out of amounts that include it. The gross amount stays fixed: per VAT rate,
//! `VAT = gross × rate / (100 + rate)`, rounded once, half-up, and `net = gross − VAT`.
use nabs_values::{Currency, Decimal, Money, UnitPrice};
use std::collections::BTreeMap;

/// Amounts of one document taken apart, in cents.
pub(super) struct Split {
    /// The net of each line, in order; per rate they add up to the taxable amount.
    pub nets: Vec<i128>,
    /// Rate, taxable amount and VAT, ascending by rate.
    pub taxes: Vec<(Decimal, i128, i128)>,
}

/// `n / d` for `n >= 0` and `d > 0`, rounded half-up.
pub(super) fn half_up(n: i128, d: i128) -> Option<i128> {
    Some(n.checked_mul(2)?.checked_add(d)? / (2 * d))
}

/// The VAT inside `gross` cents, at a rate that is not negative.
pub(super) fn included(gross: i128, percent: &Decimal) -> Option<i128> {
    let hundred = 100 * 10i128.pow(u32::from(percent.scale()));
    half_up(
        gross.checked_mul(percent.units())?,
        hundred + percent.units(),
    )
}

/// Takes the VAT out of lines of a rate and a gross amount in cents, none negative. `before` is
/// what earlier documents about the same lines took per rate: rounding the sum up to each
/// document leaves no cent of VAT over.
pub(super) fn split(lines: &[(Decimal, i128)], before: &BTreeMap<Decimal, i128>) -> Option<Split> {
    let mut groups = BTreeMap::<Decimal, i128>::new();
    for (percent, gross) in lines {
        *groups.entry(*percent).or_default() += gross;
    }
    let mut taxes = Vec::new();
    // Per rate: gross and taxable amount, then what the lines so far took of each.
    let mut shares = BTreeMap::new();
    for (percent, gross) in groups {
        let earlier = before.get(&percent).copied().unwrap_or(0);
        let vat = included(earlier + gross, &percent)? - included(earlier, &percent)?;
        taxes.push((percent, gross - vat, vat));
        shares.insert(percent, (gross, gross - vat, 0, 0));
    }
    // Rounding the sum up to each line, not each line, leaves no cent over.
    let nets = lines
        .iter()
        .map(|(percent, amount)| {
            let (gross, taxable, seen, given) = shares.get_mut(percent)?;
            *seen += amount;
            let upto = if *gross == 0 {
                0
            } else {
                half_up(taxable.checked_mul(*seen)?, *gross)?
            };
            let net = upto - *given;
            *given = upto;
            Some(net)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Split { nets, taxes })
}

/// A gross price without its VAT, to the cent or as exact as the price itself.
pub(crate) fn net_price(price: &UnitPrice, percent: &Decimal) -> Option<UnitPrice> {
    let digits = u32::from(price.amount.scale()).max(2);
    let units = price
        .amount
        .units()
        .checked_mul(10i128.pow(digits - u32::from(price.amount.scale())))?;
    let hundred = 100 * 10i128.pow(u32::from(percent.scale()));
    let net = half_up(units.checked_mul(hundred)?, hundred + percent.units())?;
    UnitPrice::new(
        Decimal::new(net, u8::try_from(digits).ok()?).ok()?,
        price.currency,
        price.per.clone(),
    )
    .ok()
}

/// The net of gross lines after their document discount: rate and amount per line in cents,
/// and the total of the document they add up to.
pub(super) fn net_total(lines: &[(Decimal, i128)], subtotal: i128, total: i128) -> Option<Money> {
    // Each line bears its share of the discount, as on the invoice that bills everything.
    let (mut seen, mut given) = (0, 0);
    let discounted = lines
        .iter()
        .map(|(percent, amount)| {
            seen += amount;
            let upto = if subtotal == 0 {
                0
            } else {
                half_up(total.checked_mul(seen)?, subtotal)?
            };
            let share = upto - given;
            given = upto;
            Some((*percent, share))
        })
        .collect::<Option<Vec<_>>>()?;
    let net = split(&discounted, &BTreeMap::new())?.nets.iter().sum();
    Money::from_minor(net, Currency::EUR).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(lines: &[(Decimal, i128)]) -> Option<Split> {
        super::split(lines, &BTreeMap::new())
    }
    use nabs_values::Quantity;

    fn rate(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn the_gross_amount_stays_and_the_lines_add_up() {
        let book = split(&[(rate("7"), 1490)]).unwrap();
        assert_eq!(book.taxes, [(rate("7"), 1393, 97)]);
        assert_eq!(book.nets, [1393]);
        // Three books of 14.90 on their own lines, a pen at 19 %, a gift and a free rate.
        let mixed = split(&[
            (rate("7"), 1490),
            (rate("19"), 249),
            (rate("7"), 1490),
            (rate("7"), 1490),
            (rate("7"), 0),
            (rate("0"), 500),
        ])
        .unwrap();
        assert_eq!(
            mixed.taxes,
            [
                (rate("0"), 500, 0),
                (rate("7"), 4178, 292),
                (rate("19"), 209, 40)
            ]
        );
        assert_eq!(mixed.nets.iter().sum::<i128>(), 500 + 4178 + 209);
        assert_eq!(mixed.nets[0] + mixed.nets[2] + mixed.nets[3], 4178);
        assert_eq!((mixed.nets[1], mixed.nets[4]), (209, 0));
        assert_eq!(split(&[(rate("7.5"), 0)]).unwrap().nets, [0]);
        assert!(split(&[(rate("7"), i128::MAX)]).is_none());
    }

    #[test]
    fn a_price_loses_its_vat_once_rounded() {
        let price = |amount: &str| {
            UnitPrice::new(
                rate(amount),
                Currency::EUR,
                Quantity::parse("100", "EA").unwrap(),
            )
            .unwrap()
        };
        for (gross, net) in [("14.9", "13.93"), ("119", "100"), ("0.123456", "0.115379")] {
            let percent = if gross == "119" { "19" } else { "7" };
            let found = net_price(&price(gross), &rate(percent)).unwrap();
            assert_eq!(found.amount, rate(net), "{gross}");
            assert_eq!(found.per, price(gross).per);
        }
    }
}
