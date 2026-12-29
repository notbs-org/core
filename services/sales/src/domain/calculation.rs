//! The internal calculation behind a quotation: packages with their cost lines, costs of the
//! whole project, and the way from cost to price. A package becomes one line of the offer; what
//! is below it (hours, cost, markup, margin) never leaves the calculation.
//!
//! Every amount is exact cents. A total is computed once from the sums and then split over the
//! packages by largest remainder, so the parts always add up to the total they come from:
//!
//! 1. A cost line is `quantity × rate`, rounded once, half-up. Material counts at cost, labour at
//!    its charge rate, other costs at their amount.
//! 2. The material markup is a percentage of all material, split by material.
//! 3. The costs of the whole project are split over the packages by their hours, or by their
//!    value. Without any hours the value decides, without any value every package gets the same.
//! 4. The reserve is a percentage of the subtotal, split by the subtotals.
//! 5. Each package is rounded to the nearest multiple of the rounding step (half-up; a package
//!    worth something never becomes free). A step of 0 leaves the cents as they are. A package of
//!    several pieces of an article is rounded per piece, so the price of one piece is exact.
use super::{
    EACH, FLAT_RATE, HOURS, offer::valid_price, valid_product_revision, valid_sku, valid_title,
    version::ChangeKind,
};
use nabs_values::{
    Currency, Decimal, FormattedText, Money, Quantity, Rounding, UnitPrice, line_net, percent_of,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Sales rule: a calculation has at most as many packages as an offer has lines.
const MAX_PACKAGES: usize = super::MAX_LINES;
const MAX_COSTS: usize = 50;
/// All cost lines together, so a calculation stays a document a person can read.
const MAX_ALL_COSTS: usize = 400;
/// Several pieces of one article in a package; the costs are those of all of them.
const MAX_PIECES: u32 = 10_000;
/// One cost line is worth at most EUR 1,000,000,000, far below where the sums could overflow.
const MAX_LINE_CENTS: i128 = 100_000_000_000;
/// A cost line counts at most 1,000,000 of its unit.
const MAX_QUANTITY: i128 = 1_000_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Allocation {
    #[default]
    Hours,
    Value,
    /// Only as the basis that was used: neither hours nor value tell the packages apart.
    Equal,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    /// Percent on all material, 0 to 1000.
    pub material_markup_percent: Decimal,
    /// Percent on the subtotal, 0 to 100.
    pub reserve_percent: Decimal,
    /// Each package price is a multiple of this amount; 0 keeps the cents.
    pub rounding_step: Money,
    /// How the costs of the whole project are split over the packages.
    #[serde(default)]
    pub allocation: Allocation,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CostKind {
    /// An article or a bill of materials at its purchase price.
    Material,
    /// Hours (or a flat rate) of a service: its purchase price is the cost rate, its sales
    /// price the charge rate.
    Labour,
    /// Anything else in EUR: travel, freight, a permit.
    Other,
}

/// One internal cost line as the person writes it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CostInput {
    /// Kept by the client: a known line keeps the prices it was calculated with.
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub kind: CostKind,
    /// Required without an article; else it replaces the article's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    /// With an article: the cost of this bill of materials instead of the article's price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bom_revision: Option<String>,
    /// Absent for other costs, and as long as nobody knows it: the line is then a reminder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Quantity>,
    /// Overrides the cost per unit: the purchase price of material, the cost rate of labour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_rate: Option<UnitPrice>,
    /// Overrides the charge rate of labour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_rate: Option<UnitPrice>,
    /// The amount of other costs; absent as long as nobody knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<Money>,
    /// Where an estimate comes from, for the colleagues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackageInput {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    /// What the customer reads as the line's name.
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<FormattedText>,
    /// The article the package is sold as; without one it is a flat rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    /// How many of the article; its costs are those of all of them.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub pieces: u32,
    #[serde(default)]
    pub costs: Vec<CostInput>,
}

fn one() -> u32 {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde asks for a reference
fn is_one(pieces: &u32) -> bool {
    *pieces == 1
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CalculationInput {
    pub settings: Settings,
    #[serde(default)]
    pub packages: Vec<PackageInput>,
    /// Costs of the whole project, split over the packages.
    #[serde(default)]
    pub shared: Vec<CostInput>,
}

/// The facts a cost line was calculated with, as their owners had them at `taken_at`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Source {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_rate: Option<UnitPrice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_rate: Option<UnitPrice>,
    /// The bill of materials is not released yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    /// Parts of the bill of materials nobody has set a supplier for.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub without_supplier: u32,
    /// Parts of the bill of materials without a purchase price.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub without_price: u32,
    pub taken_at: String,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

/// What a cost line asks its owners for: SKU and bill of materials.
pub(crate) type Reference = (String, Option<String>);

impl CostInput {
    pub(crate) fn reference(&self) -> Option<Reference> {
        Some((self.sku.clone()?, self.bom_revision.clone()))
    }

    fn valid(&self) -> bool {
        let rate = |rate: &Option<UnitPrice>, sold: bool| {
            rate.as_ref().is_none_or(|rate| {
                let unit = self.quantity.as_ref().map(|quantity| &quantity.unit);
                !rate.amount.is_negative()
                    && rate.currency == Currency::EUR
                    && Some(&rate.per.unit) == unit
                    && (!sold || valid_price(rate))
            })
        };
        let quantity = self.quantity.as_ref().is_none_or(|quantity| {
            quantity.value.is_positive()
                && Decimal::new(MAX_QUANTITY, 0).is_ok_and(|max| quantity.value <= max)
                && match self.kind {
                    CostKind::Material if self.bom_revision.is_some() => {
                        quantity.unit.as_str() == EACH && quantity.value.scale() == 0
                    }
                    CostKind::Material => ![HOURS, FLAT_RATE].contains(&quantity.unit.as_str()),
                    CostKind::Labour => match quantity.unit.as_str() {
                        HOURS => quantity.value.scale() <= 2,
                        FLAT_RATE => quantity.value.scale() == 0,
                        _ => false,
                    },
                    CostKind::Other => false,
                }
        });
        let shape = match self.kind {
            CostKind::Material => quantity && self.charge_rate.is_none() && self.amount.is_none(),
            CostKind::Labour => quantity && self.bom_revision.is_none() && self.amount.is_none(),
            CostKind::Other => {
                self.sku.is_none()
                    && self.quantity.is_none()
                    && self.cost_rate.is_none()
                    && self.charge_rate.is_none()
                    && self.amount.as_ref().is_none_or(|amount| {
                        amount.currency() == Currency::EUR && amount.minor_units() >= 0
                    })
            }
        };
        !self.id.is_nil()
            && shape
            && self.title.as_deref().is_none_or(valid_title)
            && (self.sku.is_some() || self.title.is_some())
            && self.sku.as_deref().is_none_or(valid_sku)
            && self
                .bom_revision
                .as_deref()
                .is_none_or(valid_product_revision)
            && (self.bom_revision.is_none() || self.sku.is_some())
            && self.note.as_deref().is_none_or(|note| {
                (1..=200).contains(&note.chars().count()) && !note.chars().any(char::is_control)
            })
            && rate(&self.cost_rate, false)
            && rate(&self.charge_rate, true)
    }

    /// Hours of labour, in hundredths; a flat rate has none.
    pub(crate) fn hours(&self) -> i128 {
        hundredths(self.kind, self.quantity.as_ref())
    }
}

/// Hours of labour, in hundredths; anything else has none.
pub(crate) fn hundredths(kind: CostKind, quantity: Option<&Quantity>) -> i128 {
    quantity
        .filter(|quantity| kind == CostKind::Labour && quantity.unit.as_str() == HOURS)
        .map_or(0, |quantity| {
            quantity.value.units() * 10i128.pow(2 - u32::from(quantity.value.scale().min(2)))
        })
}

/// A cost line that is work by the hour.
pub(crate) struct HoursLine {
    pub id: Uuid,
    pub name: String,
    pub package: Option<String>,
    pub sku: Option<String>,
    /// In hundredths.
    pub hours: i128,
}

impl CalculationInput {
    pub(crate) fn costs(&self) -> impl Iterator<Item = &CostInput> {
        self.packages
            .iter()
            .flat_map(|package| &package.costs)
            .chain(&self.shared)
    }

    pub(crate) fn valid(&self) -> bool {
        let percent = |percent: &Decimal, max: i128| {
            !percent.is_negative()
                && percent.scale() <= 2
                && Decimal::new(max, 0).is_ok_and(|max| *percent <= max)
        };
        let mut ids = HashSet::new();
        percent(&self.settings.material_markup_percent, 1000)
            && percent(&self.settings.reserve_percent, 100)
            && self.settings.rounding_step.currency() == Currency::EUR
            && (0..=100_000_000).contains(&self.settings.rounding_step.minor_units())
            && self.settings.allocation != Allocation::Equal
            && self.packages.len() <= MAX_PACKAGES
            && self.shared.len() <= MAX_COSTS
            && self.costs().count() <= MAX_ALL_COSTS
            && self.packages.iter().all(|package| {
                !package.id.is_nil()
                    && ids.insert(package.id)
                    && valid_title(&package.title)
                    && package.sku.as_deref().is_none_or(valid_sku)
                    && (1..=MAX_PIECES).contains(&package.pieces)
                    && (package.pieces == 1 || package.sku.is_some())
                    && package.costs.len() <= MAX_COSTS
            })
            && self.costs().all(|cost| ids.insert(cost.id) && cost.valid())
    }

    /// The same content under new IDs, for another quotation.
    fn renewed(mut self) -> (Self, HashMap<Uuid, Uuid>) {
        let mut ids = HashMap::new();
        let mut renew = |id: &mut Uuid| {
            let new = Uuid::new_v4();
            ids.insert(*id, new);
            *id = new;
        };
        for package in &mut self.packages {
            renew(&mut package.id);
            package
                .costs
                .iter_mut()
                .for_each(|cost| renew(&mut cost.id));
        }
        self.shared.iter_mut().for_each(|cost| renew(&mut cost.id));
        (self, ids)
    }
}

/// A cost line with the facts it uses and what they come to.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Cost {
    #[serde(flatten)]
    pub input: CostInput,
    /// The title, else the article's name.
    pub name: String,
    /// Absent for a line without an article.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// What it costs; absent when no cost is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Money>,
    /// What it counts for in the price before markup and reserve; absent when not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Money>,
}

/// From cost to price, for a package or all of them.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Figures {
    pub material: Money,
    pub markup: Money,
    /// Hours at two decimals at most.
    pub hours: Decimal,
    pub labour: Money,
    pub other: Money,
    /// The part of the project's costs; for the total, all of them.
    pub shared: Money,
    pub subtotal: Money,
    pub reserve: Money,
    pub before_rounding: Money,
    pub price: Money,
    /// Absent as long as a cost is missing; then there is no margin either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<Money>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin: Option<Money>,
    /// The margin in percent of the price, one decimal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub margin_percent: Option<Decimal>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Package {
    #[serde(with = "uuid::serde::hyphenated")]
    pub id: Uuid,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<FormattedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub pieces: u32,
    pub costs: Vec<Cost>,
    pub figures: Figures,
}

/// What a line lacks to be calculated completely.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Missing {
    /// No hours or amount of material yet: the price is too low.
    Quantity,
    /// No purchase price or cost rate: there is no margin.
    Cost,
    /// No charge rate, or no price for material: the price is too low.
    Price,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct Gap {
    #[serde(with = "uuid::serde::hyphenated")]
    pub cost_id: Uuid,
    pub name: String,
    pub missing: Missing,
}

/// A calculated state: the input, the facts it used and every figure.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Calculation {
    pub settings: Settings,
    pub packages: Vec<Package>,
    pub shared: Vec<Cost>,
    pub figures: Figures,
    /// How the project's costs were split in the end.
    pub allocated_by: Allocation,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<Gap>,
}

/// Splits `total` in proportion to `weights` by largest remainder: the parts add up to it
/// exactly. Equal parts when nothing weighs anything.
fn split(total: i128, weights: &[i128]) -> Vec<i128> {
    if weights.is_empty() {
        return Vec::new();
    }
    let sum: i128 = weights.iter().sum();
    let equal = vec![1; weights.len()];
    let (weights, sum) = if sum == 0 {
        (equal.as_slice(), weights.len() as i128)
    } else {
        (weights, sum)
    };
    let mut parts: Vec<i128> = weights.iter().map(|w| total * w / sum).collect();
    let mut order: Vec<usize> = (0..weights.len()).collect();
    // The largest cut-off fraction first; the first package among equals.
    order.sort_by_key(|&index| std::cmp::Reverse(total * weights[index] % sum));
    let left = total - parts.iter().sum::<i128>();
    for index in order.into_iter().take(usize::try_from(left).unwrap_or(0)) {
        parts[index] += 1;
    }
    parts
}

fn rounded(amount: i128, step: i128) -> i128 {
    if step == 0 || amount == 0 {
        return amount;
    }
    ((2 * amount + step) / (2 * step) * step).max(step)
}

fn eur(cents: i128) -> Option<Money> {
    Money::from_minor(cents, Currency::EUR).ok()
}

/// The sums of some cost lines, in cents. `None` where a cost is not known.
#[derive(Clone, Copy)]
struct Sums {
    material: i128,
    labour: i128,
    other: i128,
    hours: i128,
    cost: Option<i128>,
}

fn sums<'a>(costs: impl IntoIterator<Item = &'a Cost>) -> Sums {
    let mut sums = Sums {
        material: 0,
        labour: 0,
        other: 0,
        hours: 0,
        cost: Some(0),
    };
    for line in costs {
        let value = line.value.map_or(0, |value| value.minor_units());
        match line.input.kind {
            CostKind::Material => sums.material += value,
            CostKind::Labour => sums.labour += value,
            CostKind::Other => sums.other += value,
        }
        sums.hours += line.input.hours();
        sums.cost = sums
            .cost
            .zip(line.cost)
            .map(|(sum, cost)| sum + cost.minor_units());
    }
    sums
}

/// The margin in percent of the price, one decimal, rounded half away from zero.
pub(crate) fn margin_percent(margin: i128, price: i128) -> Option<Decimal> {
    if price <= 0 {
        return None;
    }
    let share = (2 * margin.abs() * 1000 + price) / (2 * price) * margin.signum();
    Decimal::new(share, 1).ok()
}

fn figures(own: Sums, markup: i128, shared: i128, reserve: i128, price: i128) -> Option<Figures> {
    let subtotal = own.material + markup + own.labour + own.other + shared;
    let margin = own.cost.map(|cost| price - cost);
    Some(Figures {
        material: eur(own.material)?,
        markup: eur(markup)?,
        hours: Decimal::new(own.hours, 2).ok()?,
        labour: eur(own.labour)?,
        other: eur(own.other)?,
        shared: eur(shared)?,
        subtotal: eur(subtotal)?,
        reserve: eur(reserve)?,
        before_rounding: eur(subtotal + reserve)?,
        price: eur(price)?,
        cost: match own.cost {
            Some(cost) => Some(eur(cost)?),
            None => None,
        },
        margin: match margin {
            Some(margin) => Some(eur(margin)?),
            None => None,
        },
        margin_percent: margin.and_then(|margin| margin_percent(margin, price)),
    })
}

/// The line with its article's facts, its cost and its value.
fn costed(input: &CostInput, sources: &HashMap<Uuid, Source>) -> Cost {
    let source = sources
        .get(&input.id)
        .filter(|_| input.sku.is_some())
        .cloned();
    let at = |rate: Option<&UnitPrice>| {
        line_net(input.quantity.as_ref()?, rate?, Rounding::COMMERCIAL).ok()
    };
    let pick = |own: &Option<UnitPrice>, found: Option<&UnitPrice>| own.as_ref().or(found).cloned();
    let cost_rate = pick(
        &input.cost_rate,
        source.as_ref().and_then(|source| source.cost_rate.as_ref()),
    );
    let charge_rate = pick(
        &input.charge_rate,
        source
            .as_ref()
            .and_then(|source| source.charge_rate.as_ref()),
    );
    let cost = match input.kind {
        CostKind::Other => input.amount,
        _ => at(cost_rate.as_ref()),
    };
    Cost {
        name: input
            .title
            .clone()
            .or_else(|| source.as_ref().map(|source| source.name.clone()))
            .or_else(|| input.sku.clone())
            .unwrap_or_default(),
        cost,
        value: match input.kind {
            CostKind::Labour => at(charge_rate.as_ref()),
            _ => cost,
        },
        source,
        input: input.clone(),
    }
}

impl Calculation {
    /// `None` when a line is worth more than a calculation can hold.
    pub(crate) fn new(input: &CalculationInput, sources: &HashMap<Uuid, Source>) -> Option<Self> {
        let shared: Vec<Cost> = input.shared.iter().map(|c| costed(c, sources)).collect();
        let packages: Vec<Vec<Cost>> = input
            .packages
            .iter()
            .map(|package| package.costs.iter().map(|c| costed(c, sources)).collect())
            .collect();
        let huge = |amount: Option<Money>| {
            amount.is_some_and(|amount| amount.minor_units() > MAX_LINE_CENTS)
        };
        if packages
            .iter()
            .flatten()
            .chain(&shared)
            .any(|line| huge(line.cost) || huge(line.value))
        {
            return None;
        }
        let own: Vec<Sums> = packages.iter().map(sums).collect();
        let project = sums(&shared);
        let all = sums(packages.iter().flatten().chain(&shared));
        let percent = |cents: i128, percent: &Decimal| {
            Some(
                percent_of(&eur(cents)?, percent, Rounding::COMMERCIAL)
                    .ok()?
                    .minor_units(),
            )
        };

        // The markup of all material, then the part of the project's own material in it.
        let markup = percent(all.material, &input.settings.material_markup_percent)?;
        let material: Vec<i128> = own
            .iter()
            .chain([&project])
            .map(|sums| sums.material)
            .collect();
        let mut markups = split(markup, &material);
        let project_markup = markups.pop()?;

        let hours: Vec<i128> = own.iter().map(|sums| sums.hours).collect();
        let values: Vec<i128> = own
            .iter()
            .zip(&markups)
            .map(|(sums, markup)| sums.material + markup + sums.labour + sums.other)
            .collect();
        let weighs = |weights: &[i128]| weights.iter().any(|weight| *weight > 0);
        let (allocated_by, weights) = match input.settings.allocation {
            Allocation::Hours if weighs(&hours) => (Allocation::Hours, &hours),
            _ if weighs(&values) => (Allocation::Value, &values),
            _ => (Allocation::Equal, &values),
        };
        let project_value = project.material + project_markup + project.labour + project.other;
        let shares = split(project_value, weights);
        let subtotals: Vec<i128> = values.iter().zip(&shares).map(|(v, s)| v + s).collect();
        // Without a package the project's costs are nobody's price yet, but they are there.
        let subtotal = subtotals.iter().sum::<i128>().max(project_value);
        let reserve = percent(subtotal, &input.settings.reserve_percent)?;
        let reserves = split(reserve, &subtotals);

        let project_costs = project.cost.map(|cost| split(cost, weights));
        let step = input.settings.rounding_step.minor_units();
        let mut price = 0;
        let mut done = Vec::with_capacity(packages.len());
        for (index, (package, costs)) in input.packages.iter().zip(packages).enumerate() {
            let own = Sums {
                cost: own[index]
                    .cost
                    .zip(project_costs.as_ref())
                    .map(|(cost, shared)| cost + shared[index]),
                ..own[index]
            };
            let step = match i128::from(package.pieces) {
                1 => step,
                pieces => step.max(1) * pieces,
            };
            let rounded = rounded(subtotals[index] + reserves[index], step);
            price += rounded;
            done.push(Package {
                id: package.id,
                title: package.title.clone(),
                text: package.text.clone(),
                sku: package.sku.clone(),
                pieces: package.pieces,
                costs,
                figures: figures(own, markups[index], shares[index], reserves[index], rounded)?,
            });
        }
        let mut total = figures(all, markup, 0, reserve, price)?;
        total.shared = eur(project_value)?;

        let gaps = done
            .iter()
            .flat_map(|package| &package.costs)
            .chain(&shared)
            .filter_map(|line| {
                let open = line.input.quantity.is_none() && line.input.kind != CostKind::Other;
                let missing = match (&line.value, &line.cost) {
                    _ if open => Missing::Quantity,
                    (None, _) => Missing::Price,
                    (_, None) => Missing::Cost,
                    _ => return None,
                };
                Some(Gap {
                    cost_id: line.input.id,
                    name: line.name.clone(),
                    missing,
                })
            })
            .collect();
        Some(Self {
            settings: input.settings.clone(),
            packages: done,
            shared,
            figures: total,
            allocated_by,
            gaps,
        })
    }

    pub(crate) fn costs(&self) -> impl Iterator<Item = &Cost> {
        self.packages
            .iter()
            .flat_map(|package| &package.costs)
            .chain(&self.shared)
    }

    /// The state its lines come to with other facts, such as today's purchase prices.
    pub(crate) fn with_sources(&self, sources: &HashMap<Uuid, Source>) -> Option<Self> {
        Self::new(&self.input(), sources)
    }

    /// The same calculation under new IDs, for another quotation. It keeps the prices it was
    /// made with until somebody recalculates it.
    pub(crate) fn renewed(&self) -> Option<Self> {
        let (input, ids) = self.input().renewed();
        let sources = self.sources();
        let sources = sources
            .into_iter()
            .filter_map(|(id, source)| Some((*ids.get(&id)?, source)))
            .collect();
        Self::new(&input, &sources)
    }

    /// The input this state was calculated from.
    pub(crate) fn input(&self) -> CalculationInput {
        let costs = |costs: &[Cost]| costs.iter().map(|cost| cost.input.clone()).collect();
        CalculationInput {
            settings: self.settings.clone(),
            packages: self
                .packages
                .iter()
                .map(|package| PackageInput {
                    id: package.id,
                    title: package.title.clone(),
                    text: package.text.clone(),
                    sku: package.sku.clone(),
                    pieces: package.pieces,
                    costs: costs(&package.costs),
                })
                .collect(),
            shared: costs(&self.shared),
        }
    }

    /// The facts the lines were calculated with, by line.
    pub(crate) fn sources(&self) -> HashMap<Uuid, Source> {
        self.costs()
            .filter_map(|cost| Some((cost.input.id, cost.source.clone()?)))
            .collect()
    }

    /// Whether every package has a price to offer.
    pub(crate) fn offerable(&self) -> bool {
        !self.packages.is_empty()
            && self.gaps.iter().all(|gap| gap.missing == Missing::Cost)
            && self
                .packages
                .iter()
                .all(|package| package.figures.price.minor_units() > 0)
    }
}

/// What a cost line comes to on one side of a comparison.
#[derive(Debug, Serialize)]
pub(crate) struct CostSide {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Quantity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<Money>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Money>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CostChange {
    #[serde(with = "uuid::serde::hyphenated")]
    pub cost_id: Uuid,
    /// The package the line belongs to; absent for costs of the whole project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub name: String,
    pub kind: ChangeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<CostSide>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<CostSide>,
}

#[derive(Debug, Serialize)]
pub(crate) struct SettingsChange {
    pub before: Settings,
    pub after: Settings,
}

/// Why a price moved: the cost lines and settings that differ, and what that comes to.
#[derive(Debug, Serialize)]
pub(crate) struct CalculationChanges {
    pub costs: Vec<CostChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<SettingsChange>,
    pub before: Figures,
    pub after: Figures,
}

/// The cost lines by ID, with the title of their package.
fn lines(calculation: &Calculation) -> impl Iterator<Item = (Option<&str>, &Cost)> {
    let packages = calculation.packages.iter();
    packages
        .flat_map(|package| {
            let title = Some(package.title.as_str());
            package.costs.iter().map(move |cost| (title, cost))
        })
        .chain(calculation.shared.iter().map(|cost| (None, cost)))
}

pub(crate) fn changes(before: &Calculation, after: &Calculation) -> CalculationChanges {
    let side = |cost: &Cost| CostSide {
        quantity: cost.input.quantity.clone(),
        cost: cost.cost,
        value: cost.value,
    };
    let old: HashMap<Uuid, &Cost> = lines(before).map(|(_, c)| (c.input.id, c)).collect();
    let kept: HashSet<Uuid> = lines(after).map(|(_, c)| c.input.id).collect();
    let mut costs: Vec<CostChange> = lines(after)
        .filter_map(|(package, cost)| {
            let was = old.get(&cost.input.id);
            if was.is_some_and(|was| {
                (was.cost, was.value, &was.input.quantity)
                    == (cost.cost, cost.value, &cost.input.quantity)
            }) {
                return None;
            }
            Some(CostChange {
                cost_id: cost.input.id,
                package: package.map(str::to_owned),
                name: cost.name.clone(),
                kind: if was.is_some() {
                    ChangeKind::Changed
                } else {
                    ChangeKind::Added
                },
                before: was.map(|was| side(was)),
                after: Some(side(cost)),
            })
        })
        .collect();
    costs.extend(
        lines(before)
            .filter(|(_, cost)| !kept.contains(&cost.input.id))
            .map(|(package, cost)| CostChange {
                cost_id: cost.input.id,
                package: package.map(str::to_owned),
                name: cost.name.clone(),
                kind: ChangeKind::Removed,
                before: Some(side(cost)),
                after: None,
            }),
    );
    CalculationChanges {
        costs,
        settings: (before.settings != after.settings).then(|| SettingsChange {
            before: before.settings.clone(),
            after: after.settings.clone(),
        }),
        before: before.figures.clone(),
        after: after.figures.clone(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn id(number: u128) -> Uuid {
        Uuid::from_u128(number)
    }

    fn rate(amount: &str, unit: &str) -> Value {
        json!({"amount": amount, "currency": "EUR", "per": {"value": "1", "unit": unit}})
    }

    fn eur(amount: &str) -> Value {
        json!({"amount": amount, "currency": "EUR"})
    }

    fn material(number: u128, amount: &str) -> Value {
        json!({"id": id(number), "kind": "material", "title": "Material",
               "quantity": {"value": "1", "unit": "EA"}, "cost_rate": rate(amount, "EA")})
    }

    fn labour(number: u128, hours: &str) -> Value {
        json!({"id": id(number), "kind": "labour", "title": "Work",
               "quantity": {"value": hours, "unit": "H"},
               "cost_rate": rate("75", "H"), "charge_rate": rate("110", "H")})
    }

    fn other(number: u128, amount: &str) -> Value {
        json!({"id": id(number), "kind": "other", "title": "Travel", "amount": eur(amount)})
    }

    fn settings(markup: &str, reserve: &str, step: &str, allocation: &str) -> Value {
        json!({"material_markup_percent": markup, "reserve_percent": reserve,
               "rounding_step": eur(step), "allocation": allocation})
    }

    fn package(number: u128, costs: Vec<Value>) -> Value {
        json!({"id": id(number), "title": format!("Package {number}"), "costs": costs})
    }

    fn input(settings: Value, packages: Vec<Value>, shared: Vec<Value>) -> CalculationInput {
        let input = json!({"settings": settings, "packages": packages, "shared": shared});
        let input: CalculationInput = serde_json::from_value(input).unwrap();
        assert!(input.valid());
        input
    }

    fn calculate(input: &CalculationInput) -> Calculation {
        let calculation = Calculation::new(input, &HashMap::new()).unwrap();
        adds_up(&calculation);
        // Stored and read again, it is the same calculation.
        let stored = serde_json::to_value(&calculation).unwrap();
        let read: Calculation = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(&read).unwrap(), stored);
        assert_eq!(&read.input(), input);
        calculation
    }

    /// Whatever is split over the packages adds up to exactly what was split.
    fn adds_up(calculation: &Calculation) {
        let sum = |pick: fn(&Figures) -> i128| -> i128 {
            let packages = calculation.packages.iter();
            packages.map(|package| pick(&package.figures)).sum()
        };
        let total = &calculation.figures;
        if calculation.packages.is_empty() {
            return;
        }
        assert_eq!(sum(|f| f.shared.minor_units()), total.shared.minor_units());
        assert_eq!(
            sum(|f| f.reserve.minor_units()),
            total.reserve.minor_units()
        );
        assert_eq!(
            sum(|f| f.subtotal.minor_units()),
            total.subtotal.minor_units()
        );
        assert_eq!(
            sum(|f| f.before_rounding.minor_units()),
            total.before_rounding.minor_units()
        );
        assert_eq!(sum(|f| f.price.minor_units()), total.price.minor_units());
        if let Some(cost) = total.cost {
            assert_eq!(sum(|f| f.cost.unwrap().minor_units()), cost.minor_units());
        }
    }

    fn prices(calculation: &Calculation) -> Vec<String> {
        let packages = calculation.packages.iter();
        packages.map(|p| p.figures.price.amount()).collect()
    }

    /// The approved example: loading a machine with a robot, five packages.
    pub(crate) fn reference() -> CalculationInput {
        let packages = [
            ("34050", "84"),
            ("11400", "80"),
            ("2000", "48"),
            ("3790", "68"),
            ("6760", "124"),
        ]
        .iter()
        .zip(1..)
        .map(|((amount, hours), n)| {
            package(n, vec![material(10 * n, amount), labour(10 * n + 1, hours)])
        })
        .collect();
        input(
            settings("15", "5", "100.00", "hours"),
            packages,
            vec![labour(100, "172"), other(101, "1055.00")],
        )
    }

    #[test]
    fn matches_the_approved_example() {
        let calculation = calculate(&reference());
        assert_eq!(
            prices(&calculation),
            ["55200.00", "27200.00", "10500.00", "16000.00", "28900.00"]
        );
        let total = &calculation.figures;
        assert_eq!(total.price.amount(), "137800.00");
        assert_eq!(total.before_rounding.amount(), "137670.75");
        assert_eq!(total.material.amount(), "58000.00");
        assert_eq!(total.markup.amount(), "8700.00");
        assert_eq!(
            (total.hours.to_string(), total.labour.amount()),
            ("576".into(), "63360.00".into())
        );
        assert_eq!(total.other.amount(), "1055.00");
        assert_eq!(total.subtotal.amount(), "131115.00");
        assert_eq!(total.reserve.amount(), "6555.75");
        assert_eq!(total.shared.amount(), "19975.00");
        let shares: Vec<_> = calculation
            .packages
            .iter()
            .map(|p| p.figures.shared.amount())
            .collect();
        assert_eq!(
            shares,
            ["4153.22", "3955.44", "2373.27", "3362.13", "6130.94"]
        );
        // 58,000 of material, 576 hours at 75 and 1,055 of travel.
        assert_eq!(total.cost.unwrap().amount(), "102255.00");
        assert_eq!(total.margin.unwrap().amount(), "35545.00");
        assert_eq!(total.margin_percent.unwrap().to_string(), "25.8");
        assert_eq!(calculation.allocated_by, Allocation::Hours);
        assert!(calculation.gaps.is_empty() && calculation.offerable());
    }

    #[test]
    fn without_hours_the_value_decides_and_without_value_everyone_gets_the_same() {
        let by_value = calculate(&input(
            settings("10", "0", "0.00", "hours"),
            vec![
                package(1, vec![material(10, "300")]),
                package(2, vec![material(11, "100")]),
            ],
            vec![other(20, "100.01")],
        ));
        assert_eq!(by_value.allocated_by, Allocation::Value);
        // 330 : 110 → 75.0075 and 25.0025; the cent left goes to the larger rest.
        assert_eq!(prices(&by_value), ["405.01", "135.00"]);
        let equal = calculate(&input(
            settings("0", "0", "0.00", "value"),
            vec![package(1, vec![]), package(2, vec![]), package(3, vec![])],
            vec![other(20, "0.02")],
        ));
        assert_eq!(equal.allocated_by, Allocation::Equal);
        assert_eq!(prices(&equal), ["0.01", "0.01", "0.00"]);
        assert!(!equal.offerable(), "a package for nothing is no offer");
        // Hours in one package only: it carries the project alone.
        let one = calculate(&input(
            settings("0", "0", "0.00", "hours"),
            vec![
                package(1, vec![material(10, "1")]),
                package(2, vec![labour(11, "0.01")]),
            ],
            vec![other(20, "99.99")],
        ));
        assert_eq!(prices(&one), ["1.00", "101.09"]);
    }

    #[test]
    fn a_single_package_carries_everything_and_step_zero_keeps_the_cents() {
        let mut reference = reference();
        reference.packages.truncate(1);
        reference.settings.rounding_step = Money::parse("0.00", "EUR").unwrap();
        let single = calculate(&reference);
        // (34050 × 1.15 + 84 × 110 + 19975) × 1.05
        assert_eq!(prices(&single), ["71791.13"]);
        assert_eq!(single.figures.before_rounding.amount(), "71791.13");
        assert_eq!(single.packages[0].figures.shared.amount(), "19975.00");
    }

    #[test]
    fn several_pieces_have_an_exact_price_each() {
        let three = |step: &str| {
            let mut three = package(1, vec![other(2, "1000.00")]);
            three["sku"] = json!("MCH-1001");
            three["pieces"] = json!(3);
            let input = input(settings("0", "0", step, "hours"), vec![three], vec![]);
            prices(&calculate(&input)).remove(0)
        };
        // 333.33 each; at steps of 100 it is 300 each.
        assert_eq!(three("0.00"), "999.99");
        assert_eq!(three("100.00"), "900.00");
        let mut flat = reference();
        flat.packages[0].pieces = 2;
        assert!(!flat.valid());
    }

    #[test]
    fn tiny_amounts_are_split_to_the_cent_and_never_rounded_to_nothing() {
        let tiny = |step: &str| {
            calculate(&input(
                settings("15", "5", step, "hours"),
                (1..=7)
                    .map(|n| package(n, vec![labour(10 + n, "0.01")]))
                    .collect(),
                vec![other(30, "0.10"), material(31, "0.01")],
            ))
        };
        let exact = tiny("0.00");
        assert_eq!(exact.figures.shared.amount(), "0.11");
        let mut shares: Vec<_> = exact
            .packages
            .iter()
            .map(|p| p.figures.shared.minor_units())
            .collect();
        shares.sort_unstable();
        assert_eq!(shares, [1, 1, 1, 2, 2, 2, 2]);
        // Seven packages worth about a euro each stay at one step, not at zero.
        assert_eq!(prices(&tiny("100.00")), vec!["100.00"; 7]);
        assert_eq!(
            [0, 2, 3, 5, 7, 8].map(|cents| rounded(cents, 5)),
            [0, 5, 5, 5, 5, 10]
        );
        assert_eq!(
            [4999, 5000, 14999, 15000].map(|cents| rounded(cents, 10000)),
            [10000, 10000, 10000, 20000]
        );
    }

    #[test]
    fn splits_exactly_whatever_the_weights() {
        for (total, weights) in [
            (100, vec![1, 1, 1]),
            (1, vec![0, 0]),
            (0, vec![5, 7]),
            (99_999_999_999, vec![1, 99_999_999_999, 3]),
            (7, vec![0, 3, 0, 4]),
        ] {
            let parts = split(total, &weights);
            assert_eq!(parts.iter().sum::<i128>(), total, "{weights:?}");
            assert!(parts.iter().all(|part| *part >= 0));
            if weights.iter().any(|weight| *weight > 0) {
                assert!(
                    parts
                        .iter()
                        .zip(&weights)
                        .all(|(part, weight)| *weight > 0 || *part == 0)
                );
            }
        }
        assert_eq!(split(100, &[1, 1, 1]), [34, 33, 33]);
        assert!(split(5, &[]).is_empty());
    }

    #[test]
    fn a_missing_cost_rate_leaves_the_price_and_takes_the_margin() {
        let mut work = labour(11, "10");
        work["title"] = Value::Null;
        work["sku"] = "SRV-1".into();
        for rate in ["cost_rate", "charge_rate"] {
            work.as_object_mut().unwrap().remove(rate);
        }
        work.as_object_mut().unwrap().remove("title");
        let input = input(
            settings("0", "0", "0.00", "hours"),
            vec![package(1, vec![work, material(12, "50")])],
            vec![],
        );
        let source = |cost: Option<&str>, charge: Option<&str>| {
            let source = Source {
                name: "Commissioning".into(),
                cost_rate: cost.map(|amount| serde_json::from_value(rate(amount, "H")).unwrap()),
                charge_rate: charge
                    .map(|amount| serde_json::from_value(rate(amount, "H")).unwrap()),
                draft: false,
                without_supplier: 0,
                without_price: 0,
                taken_at: "2026-12-21T10:00:00Z".into(),
            };
            Calculation::new(&input, &HashMap::from([(id(11), source)])).unwrap()
        };
        let known = source(Some("70"), Some("100"));
        assert_eq!(known.figures.margin.unwrap().amount(), "300.00");
        assert_eq!(known.packages[0].costs[0].name, "Commissioning");
        let without_cost = source(None, Some("100"));
        assert_eq!(without_cost.figures.price.amount(), "1050.00");
        assert_eq!(
            (without_cost.figures.cost, without_cost.figures.margin),
            (None, None)
        );
        assert_eq!(without_cost.gaps[0].missing, Missing::Cost);
        assert!(without_cost.offerable());
        let without_price = source(Some("70"), None);
        assert_eq!(without_price.gaps[0].missing, Missing::Price);
        assert!(!without_price.offerable());
        // A line somebody still has to fill in keeps the offer back, too.
        let mut open = reference();
        open.packages[0].costs[1].quantity = None;
        open.packages[0].costs[1].cost_rate = None;
        open.packages[0].costs[1].charge_rate = None;
        assert!(open.valid());
        let open = Calculation::new(&open, &HashMap::new()).unwrap();
        assert_eq!(
            (open.gaps.len(), open.gaps[0].missing),
            (1, Missing::Quantity)
        );
        assert!(open.figures.margin.is_none() && !open.offerable());
    }

    #[test]
    fn refuses_lines_that_say_nothing_or_too_much() {
        let accepts = |cost: Value| {
            let input = json!({"settings": settings("0", "0", "0.00", "hours"),
                               "packages": [package(1, vec![cost])]});
            serde_json::from_value::<CalculationInput>(input).is_ok_and(|input| input.valid())
        };
        assert!(
            accepts(material(2, "1.5")) && accepts(labour(2, "1.25")) && accepts(other(2, "0.00"))
        );
        let with = |mut cost: Value, key: &str, value: Value| {
            cost[key] = value;
            cost
        };
        for refused in [
            with(labour(2, "1.255"), "note", "x".into()),
            with(
                labour(2, "1"),
                "quantity",
                json!({"value": "1", "unit": "EA"}),
            ),
            with(labour(2, "1"), "amount", eur("1.00")),
            with(material(2, "1"), "charge_rate", rate("1", "EA")),
            with(material(2, "1"), "cost_rate", rate("1", "KG")),
            with(material(2, "1"), "bom_revision", "A".into()),
            with(material(2, "-1"), "note", "x".into()),
            with(other(2, "-1.00"), "note", "x".into()),
            with(other(2, "1.00"), "sku", "A-1".into()),
            with(other(2, "1.00"), "title", " padded".into()),
            with(other(1, "1.00"), "note", "same ID as the package".into()),
        ] {
            assert!(!accepts(refused.clone()), "{refused}");
        }
        let huge = with(
            material(2, "999999999999"),
            "quantity",
            json!({"value": "9", "unit": "EA"}),
        );
        let huge: CalculationInput = serde_json::from_value(
            json!({"settings": settings("0", "0", "0.00", "hours"), "packages": [package(1, vec![huge])]}),
        )
        .unwrap();
        assert!(Calculation::new(&huge, &HashMap::new()).is_none());
    }
}
