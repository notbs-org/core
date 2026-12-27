//! Buying what a Sales order is missing.
//!
//! The machine builder buys finished parts: the SKU of an order line is what gets bought, with
//! no bill of materials. A machine line is bought in as a whole from the machine's preferred
//! supplier. Inventory says what each line needs and what is reserved for it; Procurement adds
//! what is already on its own purchase orders for the order, so `missing` never counts a part
//! twice. The proposal groups the missing parts by each article's preferred supplier (Master
//! Data) into one purchase order per supplier and currency. Computing it writes nothing; drafts
//! are created only by an explicit command.
//!
//! Stock is bought the same way without a Sales order: an article with a minimum stock that
//! falls below it is reordered up to the minimum, and a person can state a purchase order line
//! by line, including text lines that are no article and never stocked.
pub(super) mod delivery;
pub(super) mod delivery_times;
pub(super) mod document;
pub(super) mod events;
pub(super) mod material_cost;
pub(super) mod needs;
pub(super) mod owners;
pub(super) mod price_history;
pub(super) mod store;

use crate::{partners::Supplier, wire::canonical_id};
use jiff::{ToSpan, civil::Date};
use nabs_values::{Currency, Money, Quantity, Rounding, UnitPrice, line_net};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

/// Whole pieces in the configured count unit. On the wire an `nabs-values` Quantity.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Pieces(pub i64);

/// Bound on any single quantity handled here; far above any real order.
const MAX_PIECES: i64 = 1_000_000_000;

impl Pieces {
    pub(super) fn quantity(self) -> Result<Quantity, nabs_values::ValueError> {
        Quantity::parse(&self.0.to_string(), procurement::values::count_unit())
    }

    pub(super) fn checked_add(self, other: Self) -> Option<Self> {
        self.0
            .checked_add(other.0)
            .filter(|n| *n <= MAX_PIECES)
            .map(Self)
    }

    /// `self - other`, but never below zero.
    pub(super) fn less(self, other: Self) -> Self {
        Self((self.0 - other.0).max(0))
    }
}

impl Serialize for Pieces {
    fn serialize<S: Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            value: String,
            unit: &'a str,
        }
        Wire {
            value: self.0.to_string(),
            unit: procurement::values::count_unit(),
        }
        .serialize(output)
    }
}

impl<'de> Deserialize<'de> for Pieces {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let quantity = Quantity::deserialize(input)?;
        Self::counted(&quantity)
            .ok_or_else(|| de::Error::custom("expected whole pieces in the count unit"))
    }
}

impl Pieces {
    /// Whole, non-negative pieces in the count unit, if the quantity is that.
    pub(super) fn counted(quantity: &Quantity) -> Option<Self> {
        if quantity.unit.as_str() != procurement::values::count_unit()
            || quantity.value.scale() != 0
            || quantity.value.is_negative()
        {
            return None;
        }
        i64::try_from(quantity.value.units())
            .ok()
            .filter(|n| *n <= MAX_PIECES)
            .map(Self)
    }
}

/// A part of an order: what is bought, identified as Sales and Inventory identify it.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(super) struct Part {
    pub sku: String,
    pub product_revision: Option<String>,
    /// What Sales promised, distinct from the release a supplier will deliver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offered_version: Option<ArticleVersion>,
}

/// One line of Inventory's stock coverage of a Sales order.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(super) struct CoverageLine {
    #[serde(with = "canonical_id")]
    pub line_id: Uuid,
    pub sku: String,
    pub product_revision: Option<String>,
    pub offered_version: Option<ArticleVersion>,
    pub needed: Pieces,
    pub reserved: Pieces,
    pub outstanding: Pieces,
    pub in_stock: Option<Pieces>,
    pub available: Pieces,
    /// Pieces open assembly orders build for the line: assembled, not bought.
    #[serde(default)]
    pub in_assembly: Pieces,
    /// A component line: the assembly order it feeds and the Sales order line that builds.
    #[serde(default)]
    pub assembly_order_id: Option<Uuid>,
    #[serde(default)]
    pub assembly_line_id: Option<Uuid>,
    /// A component the company builds itself.
    #[serde(default)]
    pub assembled: bool,
}

impl CoverageLine {
    /// What an order sells is built from its bill of materials, and so is a component that is an
    /// assembly itself, also if a supplier could deliver it.
    pub(super) fn built_first(&self) -> bool {
        self.assembly_order_id.is_none() || self.assembled || self.product_revision.is_some()
    }
}

/// Inventory's stock coverage of a Sales order.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(super) struct Coverage {
    #[serde(with = "canonical_id")]
    pub order_id: Uuid,
    pub state: OrderState,
    pub sales_revision: Option<i64>,
    pub blocked: bool,
    pub lines: Vec<CoverageLine>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OrderState {
    Active,
    Cancelled,
}

/// What open purchase orders already cover of a part. A draft is not ordered yet.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct OnOrder {
    /// On draft purchase orders that are not sent yet.
    pub drafted: Pieces,
    /// On issued purchase orders and not received yet.
    pub ordered: Pieces,
}

impl OnOrder {
    pub(super) fn total(self) -> Pieces {
        Pieces(self.drafted.0 + self.ordered.0)
    }
}

#[derive(Debug, Serialize, PartialEq)]
pub(super) struct Availability {
    pub sales_order_id: Uuid,
    pub order_state: OrderState,
    pub sales_revision: Option<i64>,
    /// Inventory has a later order change it could not apply yet; the numbers are from before it.
    pub blocked: bool,
    pub parts: Vec<PartAvailability>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub(super) struct PartAvailability {
    #[serde(flatten)]
    pub part: Part,
    pub line_ids: Vec<Uuid>,
    pub needed: Pieces,
    /// Physical stock in the warehouse; `null` where Inventory does not track it.
    pub in_stock: Option<Pieces>,
    /// Stock nobody has reserved yet.
    pub available: Pieces,
    /// Reserved for this order.
    pub reserved: Pieces,
    /// Built by open assembly orders of this order instead of bought.
    pub in_assembly: Pieces,
    pub drafted: Pieces,
    pub ordered: Pieces,
    /// See [`CoverageLine::built_first`].
    #[serde(skip)]
    pub built_first: bool,
    /// Needed, minus reserved, in assembly, drafted and ordered for this order; never negative.
    pub missing: Pieces,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Inconsistent;

/// Joins Inventory's coverage with this order's open purchase quantities, one row per part.
pub(super) fn availability(
    coverage: &Coverage,
    on_order: &HashMap<Part, OnOrder>,
) -> Result<Availability, Inconsistent> {
    let mut parts: BTreeMap<Part, (usize, PartAvailability)> = BTreeMap::new();
    for (index, line) in coverage.lines.iter().enumerate() {
        if line.reserved.checked_add(line.outstanding) != Some(line.needed) {
            return Err(Inconsistent);
        }
        let part = Part {
            sku: line.sku.clone(),
            product_revision: line.product_revision.clone(),
            offered_version: line.offered_version.clone(),
        };
        if part
            .offered_version
            .as_ref()
            .is_some_and(|v| !owners::valid_label(&v.label))
        {
            return Err(Inconsistent);
        }
        let entry = parts.entry(part.clone()).or_insert_with(|| {
            (
                index,
                PartAvailability {
                    part,
                    line_ids: Vec::new(),
                    needed: Pieces(0),
                    in_stock: line.in_stock,
                    available: line.available,
                    reserved: Pieces(0),
                    in_assembly: Pieces(0),
                    drafted: Pieces(0),
                    ordered: Pieces(0),
                    built_first: false,
                    missing: Pieces(0),
                },
            )
        });
        let row = &mut entry.1;
        row.line_ids.push(line.line_id);
        row.built_first |= line.built_first();
        row.needed = row.needed.checked_add(line.needed).ok_or(Inconsistent)?;
        row.reserved = row
            .reserved
            .checked_add(line.reserved)
            .ok_or(Inconsistent)?;
        row.in_assembly = row
            .in_assembly
            .checked_add(line.in_assembly)
            .ok_or(Inconsistent)?;
    }
    let mut rows: Vec<_> = parts.into_values().collect();
    // Keep the order of the Sales lines.
    rows.sort_by_key(|(index, _)| *index);
    let parts = rows
        .into_iter()
        .map(|(_, mut row)| {
            let open = on_order.get(&row.part).copied().unwrap_or_default();
            row.drafted = open.drafted;
            row.ordered = open.ordered;
            row.missing = row
                .needed
                .less(row.reserved)
                .less(row.in_assembly)
                .less(open.drafted)
                .less(open.ordered);
            row
        })
        .collect();
    Ok(Availability {
        sales_order_id: coverage.order_id,
        order_state: coverage.state,
        sales_revision: coverage.sales_revision,
        blocked: coverage.blocked,
        parts,
    })
}

/// The commercial facts of an article as Master Data publishes them.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ArticleFacts {
    /// Master Data's ID of the article.
    pub article_id: Uuid,
    pub name: String,
    pub discontinued: bool,
    /// The article's current released version, which new purchase order lines order; none
    /// where Master Data does not name one yet.
    pub version: Option<ArticleVersion>,
    pub purchase_price: Option<UnitPrice>,
    /// Quantity breaks of the purchase price, ascending; only those Procurement can use.
    pub purchase_price_breaks: Vec<PriceBreak>,
    /// The caller may not see purchase prices; Master Data left the price out.
    pub price_withheld: bool,
    pub preferred_supplier: Option<PreferredSupplier>,
    pub minimum_stock: Option<Pieces>,
    /// The company builds it from a released bill of materials instead of buying it.
    pub assembled: bool,
    /// The unit it is bought in, when that is not the piece.
    pub purchase_unit: Option<PurchaseUnit>,
}

/// The unit an article is bought in, such as a carton of 100 pieces.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PurchaseUnit {
    pub unit: String,
    pub pieces: Pieces,
    /// Only whole multiples of this many units can be ordered.
    pub increment: i64,
}

/// A line's quantity in the article's purchase unit.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Packed {
    /// Whole purchase units, such as 1 carton.
    pub quantity: Quantity,
    pub pieces_per_unit: Pieces,
    /// What was needed before it was rounded up to whole purchase units.
    pub needed: Pieces,
}

impl PurchaseUnit {
    /// The whole purchase units that cover `needed`, and their pieces.
    fn cover(&self, needed: Pieces) -> Option<(Pieces, Packed)> {
        let step = self.pieces.0.checked_mul(self.increment)?;
        let units = Pieces((needed.0 + step - 1) / step * self.increment);
        let pieces = Pieces(units.0.checked_mul(self.pieces.0)?);
        let quantity = Quantity::parse(&units.0.to_string(), &self.unit).ok()?;
        (pieces.0 <= MAX_PIECES).then_some((
            pieces,
            Packed {
                quantity,
                pieces_per_unit: self.pieces,
                needed,
            },
        ))
    }
}

/// From `from` on (pieces in the price's unit), `price` applies (#803).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(super) struct PriceBreak {
    pub from: Quantity,
    pub price: UnitPrice,
}

/// A higher quantity break that makes the line cheaper overall: buying `from` at `unit_price`
/// costs `net`, less than the line as proposed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct CheaperBreak {
    pub from: Quantity,
    pub unit_price: UnitPrice,
    pub net: Money,
}

impl ArticleFacts {
    /// The purchase price for `quantity`: that of the highest break it reaches, with the
    /// break's start, else the single price.
    fn price_for(&self, quantity: &Quantity) -> Option<(UnitPrice, Option<Quantity>)> {
        let single = self.purchase_price.clone()?;
        Some(
            self.purchase_price_breaks
                .iter()
                .rev()
                .find(|step| {
                    step.from.unit == quantity.unit && step.from.value.cmp(&quantity.value).is_le()
                })
                .map_or((single, None), |step| {
                    (step.price.clone(), Some(step.from.clone()))
                }),
        )
    }

    /// The higher break that costs least overall when bought at its quantity, if that is less
    /// than `net` for `quantity`.
    fn cheaper_break(&self, quantity: &Quantity, net: &Money) -> Option<CheaperBreak> {
        self.purchase_price_breaks
            .iter()
            .filter(|step| {
                step.from.unit == quantity.unit && step.from.value.cmp(&quantity.value).is_gt()
            })
            .filter_map(|step| {
                let total = line_net(&step.from, &step.price, Rounding::COMMERCIAL).ok()?;
                (total.currency() == net.currency() && total.minor_units() < net.minor_units())
                    .then(|| CheaperBreak {
                        from: step.from.clone(),
                        unit_price: step.price.clone(),
                        net: total,
                    })
            })
            .min_by_key(|cheaper| cheaper.net.minor_units())
    }
}

/// The exact article version a purchase order line orders (#753), with the label it prints.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct ArticleVersion {
    #[serde(with = "canonical_id")]
    pub article_id: Uuid,
    #[serde(with = "canonical_id")]
    pub version_id: Uuid,
    /// `v1.1`.
    pub label: String,
}

impl ArticleVersion {
    fn covers(&self, minimum: Option<&Self>) -> bool {
        let Some((major, minor)) = owners::numbers(&self.label) else {
            return false;
        };
        let Some(minimum) = minimum else {
            return major == 1;
        };
        self == minimum
            || (self.article_id == minimum.article_id
                && self.version_id != minimum.version_id
                && owners::numbers(&minimum.label).is_some_and(|(m, n)| major == m && minor > n))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(super) struct PreferredSupplier {
    #[serde(with = "canonical_id")]
    pub partner_id: Uuid,
    pub lead_time_days: u16,
    /// The supplier's own number for the article (#686).
    #[serde(default)]
    pub supplier_article_number: Option<String>,
}

/// Why a missing part is not on a proposed purchase order.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Unresolved {
    UnknownArticle,
    Discontinued,
    /// The company builds it itself; it needs an assembly order.
    Assembled,
    IncompatibleVersion,
    NoPreferredSupplier,
    SupplierUnavailable,
    NoPurchasePrice,
    /// The caller may not see purchase prices, so nothing can be priced for them.
    PurchasePriceWithheld,
    PriceUnitMismatch,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct UnresolvedPart {
    #[serde(flatten)]
    pub part: Part,
    pub name: Option<String>,
    pub missing: Pieces,
    pub reason: Unresolved,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct ProposedLine {
    /// None for a text line: bought, but not an article and never stocked.
    #[serde(flatten)]
    pub part: Option<Part>,
    pub name: String,
    pub quantity: Pieces,
    pub unit_price: UnitPrice,
    pub net: Money,
    pub lead_time_days: u16,
    /// The supplier's article number, kept as it was when the line was proposed (#686).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supplier_article_number: Option<String>,
    /// The article version ordered: the current released one when the line was proposed. Lines
    /// from before versions existed have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub article_version: Option<ArticleVersion>,
    /// Where the price came from the article's quantity break: the quantity it starts at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_break_from: Option<Quantity>,
    /// A higher quantity break that would make this line cheaper overall, as a hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cheaper_break: Option<CheaperBreak>,
    /// The quantity in the article's purchase unit, which a proposal rounds up to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packed: Option<Packed>,
}

#[cfg(test)]
impl ProposedLine {
    /// The article's SKU; empty for a text line.
    pub(super) fn sku(&self) -> &str {
        self.part.as_ref().map_or("", |part| part.sku.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct ProposedOrder {
    pub supplier: Supplier,
    pub currency: Currency,
    /// When the goods are expected if the order is sent today: today plus the longest lead time.
    pub expected_date: String,
    pub total: Money,
    pub lines: Vec<ProposedLine>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(super) struct Proposal {
    pub sales_order_id: Uuid,
    pub sales_revision: Option<i64>,
    pub purchase_orders: Vec<ProposedOrder>,
    /// Missing parts that cannot be proposed yet, with the reason. Never dropped silently.
    pub unresolved: Vec<UnresolvedPart>,
}

/// The day goods ordered on `today` with this lead time arrive.
pub(super) fn expected_date(today: Date, lead_time_days: u16) -> Option<Date> {
    today.checked_add(i64::from(lead_time_days).days()).ok()
}

pub(super) fn order_total(currency: Currency, lines: &[ProposedLine]) -> Option<Money> {
    Money::sum(currency, lines.iter().map(|line| &line.net)).ok()
}

/// Groups the missing parts into one purchase order per preferred supplier and currency.
pub(super) fn propose(
    availability: &Availability,
    facts: &HashMap<String, Option<ArticleFacts>>,
    suppliers: &HashMap<Uuid, Supplier>,
    today: Date,
) -> Result<Proposal, Inconsistent> {
    let (purchase_orders, unresolved) = group(
        Purpose::SalesOrder,
        availability
            .parts
            .iter()
            .filter(|row| row.missing.0 > 0)
            .map(|row| (&row.part, row.missing)),
        facts,
        suppliers,
        today,
    )?;
    Ok(Proposal {
        sales_order_id: availability.sales_order_id,
        sales_revision: availability.sales_revision,
        purchase_orders,
        unresolved,
    })
}

#[derive(Clone, Copy)]
enum Purpose {
    SalesOrder,
    Stock,
}

/// Groups what is to be bought into one purchase order per preferred supplier and currency, or
/// several where that would be more lines than one can have.
/// `facts` has an entry for every SKU (`None` = no such article); `suppliers` has the suppliers
/// that Master Data still confirms as suppliers of this company.
fn group<'a>(
    purpose: Purpose,
    wanted: impl Iterator<Item = (&'a Part, Pieces)>,
    facts: &HashMap<String, Option<ArticleFacts>>,
    suppliers: &HashMap<Uuid, Supplier>,
    today: Date,
) -> Result<(Vec<ProposedOrder>, Vec<UnresolvedPart>), Inconsistent> {
    let mut groups: BTreeMap<(String, Uuid, Currency), Vec<ProposedLine>> = BTreeMap::new();
    let mut unresolved = Vec::new();
    for (part, missing) in wanted {
        let article = facts.get(&part.sku).ok_or(Inconsistent)?.as_ref();
        let mut skip = |reason| {
            unresolved.push(UnresolvedPart {
                part: part.clone(),
                name: article.map(|facts| facts.name.clone()),
                missing,
                reason,
            })
        };
        let Some(article) = article else {
            skip(Unresolved::UnknownArticle);
            continue;
        };
        if article.discontinued {
            skip(Unresolved::Discontinued);
            continue;
        }
        if article.assembled {
            skip(Unresolved::Assembled);
            continue;
        }
        // The supplier and price belong to the current release. Never reuse
        // them to quote an older major when the new one cannot fulfil the order.
        if matches!(purpose, Purpose::SalesOrder)
            && !match &article.version {
                Some(version) => version.covers(part.offered_version.as_ref()),
                None => part.offered_version.is_none(),
            }
        {
            skip(Unresolved::IncompatibleVersion);
            continue;
        }
        let Some(preferred) = &article.preferred_supplier else {
            skip(Unresolved::NoPreferredSupplier);
            continue;
        };
        let Some(supplier) = suppliers.get(&preferred.partner_id) else {
            skip(Unresolved::SupplierUnavailable);
            continue;
        };
        let (ordered, packed) = article
            .purchase_unit
            .as_ref()
            .and_then(|unit| unit.cover(missing))
            .map_or((missing, None), |(pieces, packed)| (pieces, Some(packed)));
        let quantity = ordered.quantity().map_err(|_| Inconsistent)?;
        let Some((price, price_break_from)) = article.price_for(&quantity) else {
            skip(if article.price_withheld {
                Unresolved::PurchasePriceWithheld
            } else {
                Unresolved::NoPurchasePrice
            });
            continue;
        };
        let Ok(net) = line_net(&quantity, &price, Rounding::COMMERCIAL) else {
            skip(Unresolved::PriceUnitMismatch);
            continue;
        };
        let cheaper_break = article.cheaper_break(&quantity, &net);
        groups
            .entry((supplier.code.clone(), supplier.id, price.currency))
            .or_default()
            .push(ProposedLine {
                part: Some(part.clone()),
                name: article.name.clone(),
                quantity: ordered,
                unit_price: price,
                net,
                lead_time_days: preferred.lead_time_days,
                supplier_article_number: preferred.supplier_article_number.clone(),
                article_version: article.version.clone(),
                price_break_from,
                cheaper_break,
                packed,
            });
    }
    let mut purchase_orders = Vec::with_capacity(groups.len());
    for ((_, supplier_id, currency), lines) in groups {
        let supplier = suppliers.get(&supplier_id).ok_or(Inconsistent)?;
        for lines in lines.chunks(events::MAX_LINES) {
            let proposed = order(supplier.clone(), currency, lines.to_vec(), today);
            purchase_orders.push(proposed.ok_or(Inconsistent)?);
        }
    }
    Ok((purchase_orders, unresolved))
}

/// A purchase order of these lines, expected today plus the longest lead time.
fn order(
    supplier: Supplier,
    currency: Currency,
    lines: Vec<ProposedLine>,
    today: Date,
) -> Option<ProposedOrder> {
    let lead = lines.iter().map(|line| line.lead_time_days).max();
    Some(ProposedOrder {
        supplier,
        currency,
        expected_date: expected_date(today, lead.unwrap_or(0))?.to_string(),
        total: order_total(currency, &lines)?,
        lines,
    })
}

/// An article with a minimum stock and what Inventory and the open purchase orders say about it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StockLevel {
    pub part: Part,
    pub minimum_stock: Pieces,
    /// Free stock in the warehouses.
    pub available: Pieces,
    /// Still to come on purchase orders for any Sales order or for stock.
    pub coming: OnOrder,
    /// What waiting Sales order lines still need beyond their reservations.
    pub waiting: Pieces,
}

impl StockLevel {
    /// What brings the article up to its minimum stock again; `None` if it is not below it.
    pub(super) fn reorder(&self) -> Result<Option<Pieces>, Inconsistent> {
        let covered = self
            .available
            .checked_add(self.coming.total())
            .ok_or(Inconsistent)?;
        let wanted = self
            .minimum_stock
            .checked_add(self.waiting)
            .ok_or(Inconsistent)?;
        Ok((covered < wanted).then(|| wanted.less(covered)))
    }
}

/// An article whose free stock plus what is drafted and on order, less what waiting orders need, is below
/// its minimum stock.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct BelowMinimum {
    #[serde(flatten)]
    pub part: Part,
    /// Master Data's ID of the article, to open or link it.
    pub article_id: Option<Uuid>,
    pub name: String,
    pub minimum_stock: Pieces,
    pub available: Pieces,
    /// On draft purchase orders, not ordered yet; the drafts count, so nothing is proposed twice.
    pub drafted: Pieces,
    pub on_order: Pieces,
    pub waiting: Pieces,
    /// Up to the minimum stock again; the purchase order rounds up to whole purchase units.
    pub reorder: Pieces,
}

#[derive(Debug, PartialEq, Serialize)]
pub(super) struct Reorder {
    pub articles: Vec<BelowMinimum>,
    pub purchase_orders: Vec<ProposedOrder>,
    /// Articles below their minimum that cannot be proposed yet, with the reason.
    pub unresolved: Vec<UnresolvedPart>,
}

/// What to reorder: every article below its minimum stock, bought up to the minimum again from
/// its preferred supplier, one purchase order per supplier and currency. One number per article;
/// no lot sizes or planning runs.
pub(super) fn reorder(
    levels: &[StockLevel],
    facts: &HashMap<String, Option<ArticleFacts>>,
    suppliers: &HashMap<Uuid, Supplier>,
    today: Date,
) -> Result<Reorder, Inconsistent> {
    let mut articles = Vec::new();
    for level in levels {
        let Some(reorder) = level.reorder()? else {
            continue;
        };
        let known = facts.get(&level.part.sku).ok_or(Inconsistent)?.as_ref();
        articles.push(BelowMinimum {
            part: level.part.clone(),
            article_id: known.map(|facts| facts.article_id),
            name: known.map_or_else(|| level.part.sku.clone(), |facts| facts.name.clone()),
            minimum_stock: level.minimum_stock,
            available: level.available,
            drafted: level.coming.drafted,
            on_order: level.coming.ordered,
            waiting: level.waiting,
            reorder,
        });
    }
    let (purchase_orders, unresolved) = group(
        Purpose::Stock,
        articles.iter().map(|row| (&row.part, row.reorder)),
        facts,
        suppliers,
        today,
    )?;
    Ok(Reorder {
        articles,
        purchase_orders,
        unresolved,
    })
}

/// Purchase orders for these missing parts, one per preferred supplier and currency.
pub(super) fn buy(
    missing: &[(Part, Pieces)],
    facts: &HashMap<String, Option<ArticleFacts>>,
    suppliers: &HashMap<Uuid, Supplier>,
    today: Date,
) -> Result<(Vec<ProposedOrder>, Vec<UnresolvedPart>), Inconsistent> {
    let wanted = missing.iter().map(|(part, pieces)| (part, *pieces));
    group(Purpose::Stock, wanted, facts, suppliers, today)
}

/// A line of a purchase order a person states: an article, or text without an article.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Wanted {
    /// Priced at the article's purchase price unless a price is given.
    Article {
        part: Part,
        quantity: Pieces,
        unit_price: Option<UnitPrice>,
    },
    /// Bought but never stocked, e.g. a tool.
    Text {
        text: String,
        quantity: Pieces,
        unit_price: UnitPrice,
    },
}

/// Why a stated purchase order cannot be drafted.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Refused {
    UnknownArticle(String),
    Discontinued(String),
    NoPurchasePrice(String),
    /// A price is not per piece.
    PriceUnit,
    /// The lines are priced in more than one currency.
    Currencies,
}

/// One purchase order from this supplier with exactly these lines. An article's lead time counts
/// when this supplier is its preferred supplier.
pub(super) fn stated(
    supplier: Supplier,
    wanted: &[Wanted],
    facts: &HashMap<String, Option<ArticleFacts>>,
    today: Date,
) -> Result<ProposedOrder, Refused> {
    let mut lines = Vec::with_capacity(wanted.len());
    for line in wanted {
        let mut breaks: Option<&ArticleFacts> = None;
        let (part, name, quantity, price, (lead, number), version) = match line {
            Wanted::Article {
                part,
                quantity,
                unit_price,
            } => {
                let article = facts
                    .get(&part.sku)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| Refused::UnknownArticle(part.sku.clone()))?;
                if article.discontinued {
                    return Err(Refused::Discontinued(part.sku.clone()));
                }
                let price = unit_price
                    .clone()
                    .or_else(|| article.purchase_price.clone())
                    .ok_or_else(|| Refused::NoPurchasePrice(part.sku.clone()))?;
                // Lead time, article number and quantity breaks belong to the preferred
                // supplier only; a stated price has no break.
                let preferred = article
                    .preferred_supplier
                    .as_ref()
                    .filter(|preferred| preferred.partner_id == supplier.id);
                if preferred.is_some() && unit_price.is_none() {
                    breaks = Some(article);
                }
                let lead = preferred.map_or((0, None), |preferred| {
                    (
                        preferred.lead_time_days,
                        preferred.supplier_article_number.clone(),
                    )
                });
                (
                    Some(part.clone()),
                    article.name.clone(),
                    *quantity,
                    price,
                    lead,
                    article.version.clone(),
                )
            }
            Wanted::Text {
                text,
                quantity,
                unit_price,
            } => (
                None,
                text.clone(),
                *quantity,
                unit_price.clone(),
                (0, None),
                None,
            ),
        };
        let counted = quantity.quantity().map_err(|_| Refused::PriceUnit)?;
        let (price, price_break_from) = match breaks.and_then(|article| article.price_for(&counted))
        {
            Some((price, from)) => (price, from),
            None => (price, None),
        };
        let net =
            line_net(&counted, &price, Rounding::COMMERCIAL).map_err(|_| Refused::PriceUnit)?;
        let cheaper_break = breaks.and_then(|article| article.cheaper_break(&counted, &net));
        lines.push(ProposedLine {
            part,
            name,
            quantity,
            unit_price: price,
            net,
            lead_time_days: lead,
            supplier_article_number: number,
            article_version: version,
            price_break_from,
            cheaper_break,
            packed: None,
        });
    }
    let currency = lines
        .first()
        .map(|line| line.unit_price.currency)
        .ok_or(Refused::Currencies)?;
    if lines
        .iter()
        .any(|line| line.unit_price.currency != currency)
    {
        return Err(Refused::Currencies);
    }
    order(supplier, currency, lines, today).ok_or(Refused::Currencies)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn supplier(n: u128, code: &str) -> Supplier {
        Supplier {
            id: Uuid::from_u128(n),
            code: code.into(),
            name: format!("Synthetic {code}"),
        }
    }

    fn line(n: u128, sku: &str, needed: i64, reserved: i64) -> CoverageLine {
        CoverageLine {
            line_id: Uuid::from_u128(n),
            offered_version: None,
            sku: sku.into(),
            product_revision: Some("A".into()),
            needed: Pieces(needed),
            reserved: Pieces(reserved),
            outstanding: Pieces(needed - reserved),
            in_stock: Some(Pieces(reserved + 1)),
            available: Pieces(1),
            in_assembly: Pieces(0),
            assembly_order_id: None,
            assembly_line_id: None,
            assembled: false,
        }
    }

    pub(crate) fn coverage() -> Coverage {
        Coverage {
            order_id: Uuid::from_u128(7),
            state: OrderState::Active,
            sales_revision: Some(3),
            blocked: false,
            lines: vec![
                line(10, "MB-GUIDE", 4, 1),
                line(11, "MB-MOTOR", 2, 0),
                line(12, "MB-GUIDE", 2, 0),
                line(13, "MB-SEAL", 5, 0),
                line(14, "MB-CELL", 1, 1),
                line(15, "MB-BOLT", 9, 0),
            ],
        }
    }

    fn part(sku: &str) -> Part {
        Part {
            offered_version: None,
            sku: sku.into(),
            product_revision: Some("A".into()),
        }
    }

    fn price(amount: &str, per: &str) -> UnitPrice {
        serde_json::from_value(
            json!({"amount": amount, "currency": "EUR", "per": {"value": per, "unit": "EA"}}),
        )
        .unwrap()
    }

    fn facts(price: Option<UnitPrice>, supplier: Option<(u128, u16)>) -> Option<ArticleFacts> {
        Some(ArticleFacts {
            article_id: Uuid::from_u128(7),
            name: "Synthetic part".into(),
            discontinued: false,
            version: None,
            purchase_price: price,
            price_withheld: false,
            purchase_price_breaks: Vec::new(),
            preferred_supplier: supplier.map(|(n, days)| PreferredSupplier {
                partner_id: Uuid::from_u128(n),
                lead_time_days: days,
                supplier_article_number: None,
            }),
            minimum_stock: None,
            assembled: false,
            purchase_unit: None,
        })
    }

    #[test]
    fn a_proposal_orders_whole_purchase_units_and_never_what_the_company_builds() {
        let mut screw = facts(Some(price("0.1", "1")), Some((1, 2))).unwrap();
        screw.purchase_unit = Some(PurchaseUnit {
            unit: "CARTON".into(),
            pieces: Pieces(100),
            increment: 1,
        });
        let mut machine = facts(Some(price("9000", "1")), Some((1, 2))).unwrap();
        machine.assembled = true;
        let known = HashMap::from([
            ("MB-BOLT".into(), Some(screw)),
            ("MB-CELL".into(), Some(machine)),
        ]);
        let (bolt, cell) = (part("MB-BOLT"), part("MB-CELL"));
        for (needed, cartons, pieces) in [(40, "1", 100), (100, "1", 100), (101, "2", 200)] {
            let (orders, skipped) = group(
                Purpose::SalesOrder,
                [(&bolt, Pieces(needed)), (&cell, Pieces(1))].into_iter(),
                &known,
                &HashMap::from([(Uuid::from_u128(1), supplier(1, "SUP-A"))]),
                Date::constant(2026, 12, 20),
            )
            .unwrap();
            let line = &orders[0].lines[0];
            assert_eq!(line.quantity, Pieces(pieces));
            let packed = line.packed.as_ref().unwrap();
            assert_eq!(packed.quantity.value.to_string(), cartons);
            assert_eq!(packed.needed, Pieces(needed));
            assert_eq!(skipped[0].part.sku, "MB-CELL");
            assert_eq!(skipped[0].reason, Unresolved::Assembled);
        }
    }

    #[test]
    fn many_parts_from_one_supplier_become_several_purchase_orders() {
        let parts: Vec<Part> = (0..60).map(|n| part(&format!("MB-{n:03}"))).collect();
        let article = facts(Some(price("2", "1")), Some((1, 2)));
        let known = parts
            .iter()
            .map(|part| (part.sku.clone(), article.clone()))
            .collect();
        let (orders, skipped) = group(
            Purpose::Stock,
            parts.iter().map(|part| (part, Pieces(1))),
            &known,
            &HashMap::from([(Uuid::from_u128(1), supplier(1, "SUP-A"))]),
            Date::constant(2026, 12, 20),
        )
        .unwrap();
        assert!(skipped.is_empty());
        let lines: Vec<usize> = orders.iter().map(|order| order.lines.len()).collect();
        assert_eq!(lines, [events::MAX_LINES, 10]);
        assert_eq!(orders[1].total.amount().to_string(), "20.00");
    }

    #[test]
    fn discontinued_parts_are_not_ordered_even_with_an_explicit_price() {
        let mut article = facts(Some(price("12", "1")), Some((1, 2))).unwrap();
        article.discontinued = true;
        let known = HashMap::from([("MB-GUIDE".into(), Some(article))]);
        let today = Date::constant(2026, 12, 20);
        let part = part("MB-GUIDE");
        let (orders, skipped) = group(
            Purpose::Stock,
            std::iter::once((&part, Pieces(1))),
            &known,
            &HashMap::new(),
            today,
        )
        .unwrap();
        assert!(orders.is_empty());
        assert_eq!(skipped[0].reason, Unresolved::Discontinued);
        let line = Wanted::Article {
            part,
            quantity: Pieces(1),
            unit_price: Some(price("1", "1")),
        };
        assert_eq!(
            stated(supplier(1, "SUP-A"), &[line], &known, today),
            Err(Refused::Discontinued("MB-GUIDE".into()))
        );
    }

    #[test]
    fn the_preferred_supplier_s_quantity_break_prices_the_line_with_a_cheaper_hint() {
        let mut article = facts(Some(price("11.2", "1")), Some((1, 5))).unwrap();
        article.purchase_price_breaks = vec![PriceBreak {
            from: Pieces(50).quantity().unwrap(),
            price: price("9.8", "1"),
        }];
        let known = HashMap::from([("MB-SENSOR".to_owned(), Some(article))]);
        let suppliers = HashMap::from([(Uuid::from_u128(1), supplier(1, "SUP-A"))]);
        let today = Date::constant(2026, 12, 20);
        let part = part("MB-SENSOR");
        let proposed = |pieces| {
            let (orders, _) = group(
                Purpose::Stock,
                std::iter::once((&part, Pieces(pieces))),
                &known,
                &suppliers,
                today,
            )
            .unwrap();
            serde_json::to_value(&orders[0].lines[0]).unwrap()
        };
        // 40 × 11.20 = 448.00 is less than 50 × 9.80 = 490.00: no hint.
        let forty = proposed(40);
        assert_eq!(forty["unit_price"]["amount"], "11.2");
        assert!(forty.get("price_break_from").is_none() && forty.get("cheaper_break").is_none());
        // 45 × 11.20 = 504.00: buying 50 at 9.80 is cheaper overall.
        let hint = &proposed(45)["cheaper_break"];
        assert_eq!(hint["from"], json!({"value": "50", "unit": "EA"}));
        assert_eq!(hint["net"]["amount"], "490.00");
        let sixty = proposed(60);
        assert_eq!(sixty["unit_price"]["amount"], "9.8");
        assert_eq!(sixty["price_break_from"]["value"], "50");
        // A stated price, or another supplier, keeps the single price without breaks.
        let stated_line = |unit_price, supplier_id| {
            let wanted = [Wanted::Article {
                part: part.clone(),
                quantity: Pieces(60),
                unit_price,
            }];
            stated(supplier(supplier_id, "SUP"), &wanted, &known, today)
                .unwrap()
                .lines[0]
                .clone()
        };
        assert_eq!(
            stated_line(None, 1).price_break_from,
            Some(Pieces(50).quantity().unwrap())
        );
        assert_eq!(
            stated_line(Some(price("10", "1")), 1).unit_price,
            price("10", "1")
        );
        assert_eq!(stated_line(None, 2).unit_price, price("11.2", "1"));
    }

    #[test]
    fn the_same_sku_can_need_two_different_releases_without_double_counting_purchases() {
        let version = |id, label: &str| ArticleVersion {
            article_id: Uuid::from_u128(50),
            version_id: Uuid::from_u128(id),
            label: label.into(),
        };
        let mut order = coverage();
        order.lines.retain(|l| l.sku == "MB-GUIDE");
        order.lines[0].offered_version = Some(version(51, "v1.2"));
        order.lines[1].offered_version = Some(version(52, "v2.0"));
        let mut article = facts(Some(price("12", "1")), Some((1, 2))).unwrap();
        let suppliers = HashMap::from([(Uuid::from_u128(1), supplier(1, "SUP-A"))]);
        let today = Date::constant(2026, 12, 20);
        let view = availability(&order, &HashMap::new()).unwrap();
        assert_eq!(view.parts.len(), 2);
        article.version = Some(version(53, "v1.10"));
        let proposal = propose(
            &view,
            &HashMap::from([("MB-GUIDE".into(), Some(article))]),
            &suppliers,
            today,
        )
        .unwrap();
        assert_eq!(proposal.unresolved.len(), 1);
        assert_eq!(
            proposal.unresolved[0].reason,
            Unresolved::IncompatibleVersion
        );
        assert_eq!(proposal.unresolved[0].missing, Pieces(2));
        let line = &proposal.purchase_orders[0].lines[0];
        assert_eq!(line.article_version, Some(version(53, "v1.10")));
        let stored: ProposedLine =
            mongodb::bson::from_document(mongodb::bson::to_document(line).unwrap()).unwrap();
        let bought = stored.part.unwrap();
        assert_eq!(bought.offered_version, Some(version(51, "v1.2")));
        let open = HashMap::from([(
            bought,
            OnOrder {
                drafted: line.quantity,
                ordered: Pieces(0),
            },
        )]);
        let after = availability(&order, &open).unwrap();
        assert_eq!(after.parts[0].missing, Pieces(0));
        assert_eq!(after.parts[1].missing, Pieces(2));
        assert!(!version(52, "v2.0").covers(None));
        assert!(!version(52, "v2.0").covers(Some(&version(51, "v1.2"))));
        assert!(!version(54, "v1.1").covers(Some(&version(51, "v1.2"))));
    }

    #[test]
    fn missing_subtracts_reserved_and_open_purchases_per_part() {
        let on_order = HashMap::from([(
            part("MB-GUIDE"),
            OnOrder {
                drafted: Pieces(1),
                ordered: Pieces(1),
            },
        )]);
        let view = availability(&coverage(), &on_order).unwrap();
        let rows: Vec<_> = view
            .parts
            .iter()
            .map(|row| {
                (
                    row.part.sku.as_str(),
                    row.needed.0,
                    row.reserved.0,
                    row.drafted.0 + row.ordered.0,
                    row.missing.0,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("MB-GUIDE", 6, 1, 2, 3),
                ("MB-MOTOR", 2, 0, 0, 2),
                ("MB-SEAL", 5, 0, 0, 5),
                ("MB-CELL", 1, 1, 0, 0),
                ("MB-BOLT", 9, 0, 0, 9),
            ]
        );
        assert_eq!(
            view.parts[0].line_ids,
            [Uuid::from_u128(10), Uuid::from_u128(12)]
        );
        // More on order than missing never goes negative.
        let covered = HashMap::from([(
            part("MB-MOTOR"),
            OnOrder {
                drafted: Pieces(0),
                ordered: Pieces(5),
            },
        )]);
        assert_eq!(
            availability(&coverage(), &covered).unwrap().parts[1].missing,
            Pieces(0)
        );
        let json = serde_json::to_value(&view.parts[0]).unwrap();
        assert_eq!(json["needed"], json!({"value": "6", "unit": "EA"}));
        assert_eq!(json["sku"], "MB-GUIDE");
        // What an assembly order builds is not bought.
        let mut assembled = coverage();
        assembled.lines[1].in_assembly = Pieces(2);
        let before = availability(&coverage(), &HashMap::new()).unwrap().parts[1].missing;
        let after = availability(&assembled, &HashMap::new()).unwrap().parts[1].clone();
        assert_eq!(
            (after.in_assembly, after.missing),
            (Pieces(2), before.less(Pieces(2)))
        );
        let mut broken = coverage();
        broken.lines[0].outstanding = Pieces(9);
        assert_eq!(availability(&broken, &HashMap::new()), Err(Inconsistent));
    }

    #[test]
    fn proposal_groups_by_preferred_supplier_and_lists_what_it_cannot_buy() {
        let view = availability(&coverage(), &HashMap::new()).unwrap();
        let known = HashMap::from([
            (
                "MB-GUIDE".to_owned(),
                facts(Some(price("7.25", "1")), Some((1, 14))),
            ),
            (
                "MB-MOTOR".to_owned(),
                facts(Some(price("725", "100")), Some((1, 3))),
            ),
            ("MB-SEAL".to_owned(), facts(Some(price("1", "1")), None)),
            ("MB-BOLT".to_owned(), None),
        ]);
        let suppliers = HashMap::from([(Uuid::from_u128(1), supplier(1, "SUP-A"))]);
        let today = Date::constant(2026, 12, 20);
        let proposal = propose(&view, &known, &suppliers, today).unwrap();
        assert_eq!(proposal.purchase_orders.len(), 1);
        let order = &proposal.purchase_orders[0];
        assert_eq!(order.expected_date, "2027-01-03");
        assert_eq!(order.total, Money::parse("50.75", "EUR").unwrap());
        assert_eq!(
            order
                .lines
                .iter()
                .map(|line| (line.sku(), line.quantity.0, line.net.amount()))
                .collect::<Vec<_>>(),
            [
                ("MB-GUIDE", 5, "36.25".into()),
                ("MB-MOTOR", 2, "14.50".into())
            ]
        );
        let reasons: Vec<_> = proposal
            .unresolved
            .iter()
            .map(|row| (row.part.sku.as_str(), row.missing.0, row.reason))
            .collect();
        assert_eq!(
            reasons,
            [
                ("MB-SEAL", 5, Unresolved::NoPreferredSupplier),
                ("MB-BOLT", 9, Unresolved::UnknownArticle)
            ]
        );
        // A supplier Master Data no longer confirms, a missing price and a price per kilogram.
        let mut other = known.clone();
        other.insert("MB-MOTOR".into(), facts(None, Some((1, 3))));
        other.insert(
            "MB-GUIDE".into(),
            facts(Some(price("1", "1")), Some((2, 3))),
        );
        let mut per_kg = price("1", "1");
        per_kg.per = Quantity::parse("1", "KG").unwrap();
        other.insert("MB-SEAL".into(), facts(Some(per_kg), Some((1, 3))));
        let proposal = propose(&view, &other, &suppliers, today).unwrap();
        assert!(proposal.purchase_orders.is_empty());
        let reasons: Vec<_> = proposal.unresolved.iter().map(|row| row.reason).collect();
        assert_eq!(
            reasons,
            [
                Unresolved::SupplierUnavailable,
                Unresolved::NoPurchasePrice,
                Unresolved::PriceUnitMismatch,
                Unresolved::UnknownArticle
            ]
        );
        // Every missing part needs facts; a gap is an owner failure, not an empty proposal.
        assert_eq!(
            propose(&view, &HashMap::new(), &suppliers, today),
            Err(Inconsistent)
        );
    }

    fn level(
        sku: &str,
        minimum: i64,
        available: i64,
        coming: (i64, i64),
        waiting: i64,
    ) -> StockLevel {
        StockLevel {
            part: Part {
                offered_version: None,
                sku: sku.into(),
                product_revision: None,
            },
            minimum_stock: Pieces(minimum),
            available: Pieces(available),
            coming: OnOrder {
                drafted: Pieces(coming.0),
                ordered: Pieces(coming.1),
            },
            waiting: Pieces(waiting),
        }
    }

    #[test]
    fn reorder_brings_articles_below_their_minimum_back_up_to_it() {
        let known = HashMap::from([
            (
                "MB-BELT".to_owned(),
                facts(Some(price("12.5", "1")), Some((1, 10))),
            ),
            ("MB-SEAL".to_owned(), facts(Some(price("1", "1")), None)),
            (
                "MB-BOLT".to_owned(),
                facts(Some(price("1", "1")), Some((1, 2))),
            ),
        ]);
        let suppliers = HashMap::from([(Uuid::from_u128(1), supplier(1, "SUP-A"))]);
        let levels = [
            // 6 free + 1 drafted + 1 on order - 3 waiting = 5, minimum 20: reorder 15.
            level("MB-BELT", 20, 6, (1, 1), 3),
            level("MB-SEAL", 10, 0, (0, 0), 0),
            // Exactly at the minimum counts as enough.
            level("MB-BOLT", 5, 4, (4, 0), 3),
        ];
        let today = Date::constant(2026, 12, 15);
        let proposal = reorder(&levels, &known, &suppliers, today).unwrap();
        let rows: Vec<_> = proposal
            .articles
            .iter()
            .map(|row| (row.part.sku.as_str(), row.reorder.0))
            .collect();
        assert_eq!(rows, [("MB-BELT", 15), ("MB-SEAL", 10)]);
        let [order] = proposal.purchase_orders.as_slice() else {
            panic!("one purchase order");
        };
        assert_eq!(order.expected_date, "2026-12-25");
        assert_eq!(order.total, Money::parse("187.50", "EUR").unwrap());
        assert_eq!(
            proposal
                .unresolved
                .iter()
                .map(|row| (row.part.sku.as_str(), row.reason))
                .collect::<Vec<_>>(),
            [("MB-SEAL", Unresolved::NoPreferredSupplier)]
        );
        let json = serde_json::to_value(&proposal.articles[0]).unwrap();
        assert_eq!(json["reorder"], json!({"value": "15", "unit": "EA"}));
        assert_eq!(json["drafted"], json!({"value": "1", "unit": "EA"}));
        assert_eq!(json["on_order"], json!({"value": "1", "unit": "EA"}));
        assert_eq!(json["product_revision"], json!(null));
        assert_eq!(json["article_id"], json!(Uuid::from_u128(7)));
    }

    #[test]
    fn purchase_lines_keep_the_preferred_supplier_article_number() {
        let mut belt = facts(Some(price("12.5", "1")), Some((1, 10)));
        if let Some(preferred) = belt
            .as_mut()
            .and_then(|facts| facts.preferred_supplier.as_mut())
        {
            preferred.supplier_article_number = Some("SUP-4711".into());
        }
        let known = HashMap::from([("MB-BELT".to_owned(), belt)]);
        let suppliers = HashMap::from([(Uuid::from_u128(1), supplier(1, "SUP-A"))]);
        let today = Date::constant(2026, 12, 15);
        let (orders, _) = group(
            Purpose::Stock,
            [(&part("MB-BELT"), Pieces(2))].into_iter(),
            &known,
            &suppliers,
            today,
        )
        .unwrap();
        assert_eq!(
            orders[0].lines[0].supplier_article_number.as_deref(),
            Some("SUP-4711")
        );
        let wanted = [Wanted::Article {
            part: part("MB-BELT"),
            quantity: Pieces(5),
            unit_price: None,
        }];
        let line = &stated(supplier(1, "SUP-A"), &wanted, &known, today)
            .unwrap()
            .lines[0];
        assert_eq!(line.supplier_article_number.as_deref(), Some("SUP-4711"));
        let json = serde_json::to_value(line).unwrap();
        assert_eq!(json["supplier_article_number"], "SUP-4711");
        assert_eq!(&serde_json::from_value::<ProposedLine>(json).unwrap(), line);
        // Another supplier's number is not known.
        let other = stated(supplier(3, "SUP-C"), &wanted, &known, today).unwrap();
        assert_eq!(other.lines[0].supplier_article_number, None);
        let json = serde_json::to_value(&other.lines[0]).unwrap();
        assert!(json.get("supplier_article_number").is_none());
    }

    #[test]
    fn a_stated_order_has_article_and_text_lines_in_one_currency() {
        let known = HashMap::from([
            (
                "MB-BELT".to_owned(),
                facts(Some(price("12.5", "1")), Some((1, 10))),
            ),
            ("MB-SEAL".to_owned(), facts(None, Some((2, 30)))),
            ("MB-GONE".to_owned(), None),
        ]);
        let today = Date::constant(2026, 12, 15);
        let belt = Wanted::Article {
            part: part("MB-BELT"),
            quantity: Pieces(5),
            unit_price: None,
        };
        let wrench = Wanted::Text {
            text: "Torque wrench".into(),
            quantity: Pieces(1),
            unit_price: price("89", "1"),
        };
        let order = stated(
            supplier(1, "SUP-A"),
            &[belt.clone(), wrench.clone()],
            &known,
            today,
        )
        .unwrap();
        assert_eq!(order.total, Money::parse("151.50", "EUR").unwrap());
        assert_eq!(order.expected_date, "2026-12-25");
        assert_eq!(order.lines[1].part, None);
        let json = serde_json::to_value(&order.lines[1]).unwrap();
        assert!(json.get("sku").is_none() && json.get("product_revision").is_none());
        assert_eq!(json["name"], "Torque wrench");
        let back: ProposedLine = serde_json::from_value(json).unwrap();
        assert_eq!(back, order.lines[1]);
        // Another supplier than the preferred one: its lead time is not known, so none counts.
        let other = stated(
            supplier(3, "SUP-C"),
            std::slice::from_ref(&belt),
            &known,
            today,
        )
        .unwrap();
        assert_eq!(other.expected_date, "2026-12-15");
        // A given price wins; a missing one, an unknown article and mixed currencies refuse.
        let seal = |unit_price| Wanted::Article {
            part: part("MB-SEAL"),
            quantity: Pieces(2),
            unit_price,
        };
        assert!(
            stated(
                supplier(1, "SUP-A"),
                &[seal(Some(price("3", "1")))],
                &known,
                today
            )
            .is_ok()
        );
        assert_eq!(
            stated(supplier(1, "SUP-A"), &[seal(None)], &known, today),
            Err(Refused::NoPurchasePrice("MB-SEAL".into()))
        );
        let gone = Wanted::Article {
            part: part("MB-GONE"),
            quantity: Pieces(1),
            unit_price: None,
        };
        assert_eq!(
            stated(supplier(1, "SUP-A"), &[gone], &known, today),
            Err(Refused::UnknownArticle("MB-GONE".into()))
        );
        let mut usd = price("1", "1");
        usd.currency = "USD".parse().unwrap();
        let dollars = Wanted::Text {
            text: "Gauge".into(),
            quantity: Pieces(1),
            unit_price: usd,
        };
        assert_eq!(
            stated(supplier(1, "SUP-A"), &[belt, dollars], &known, today),
            Err(Refused::Currencies)
        );
    }

    #[test]
    fn purchase_lines_round_half_up_once_and_the_total_sums_them() {
        let known = HashMap::new();
        let text = |quantity, amount, per| Wanted::Text {
            text: "Synthetic shim".into(),
            quantity: Pieces(quantity),
            unit_price: price(amount, per),
        };
        // 1 × 0.125 = 0.125 → 0.13; 3 × 0.333 = 0.999 → 1.00; 5 × 4.5 / 100 = 0.225 → 0.23.
        let order = stated(
            supplier(1, "SUP-A"),
            &[
                text(1, "0.125", "1"),
                text(3, "0.333", "1"),
                text(5, "4.5", "100"),
            ],
            &known,
            Date::constant(2026, 12, 15),
        )
        .unwrap();
        let nets: Vec<_> = order.lines.iter().map(|line| line.net.amount()).collect();
        assert_eq!(nets, ["0.13", "1.00", "0.23"]);
        assert_eq!(order.total, Money::parse("1.36", "EUR").unwrap());
    }

    #[test]
    fn pieces_are_whole_count_quantities_on_the_wire() {
        assert_eq!(
            serde_json::from_value::<Pieces>(json!({"value": "3", "unit": "EA"})).unwrap(),
            Pieces(3)
        );
        for invalid in [
            json!({"value": "1.5", "unit": "EA"}),
            json!({"value": "-1", "unit": "EA"}),
            json!({"value": "1", "unit": "KG"}),
            json!("3"),
        ] {
            assert!(serde_json::from_value::<Pieces>(invalid).is_err());
        }
    }
}
