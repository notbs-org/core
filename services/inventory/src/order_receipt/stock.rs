//! One guarded warehouse balance per SKU. Releases have separate quantities; the
//! warehouse totals are checked against them before any stock is used.
use super::{ArticleVersion, Rejected, reject};
use crate::legacy_stock;
use mongodb::{
    ClientSession, Database,
    bson::{self, Document, doc},
    error::{Error, Result},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

mod holds;
pub(crate) use holds::{DRAWN, Drawn, Hold};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Layer {
    pub version: Option<ArticleVersion>,
    pub available: i32,
    pub on_hand: Option<i32>,
}

pub(crate) struct Pool(Vec<Layer>);

/// The label of an article's first release.
pub(crate) const INITIAL: &str = "v1.0";

impl Pool {
    pub(crate) fn read(row: &Document) -> Result<Self> {
        let invalid = || reject(Rejected::Inconsistent);
        let available = legacy_stock::aggregate(row).map_err(|_| invalid())?;
        let on_hand = row
            .get("onHand")
            .map(|v| v.as_i32().filter(|n| *n >= available).ok_or_else(invalid))
            .transpose()?;
        let Some(stored) = row.get("versionBalances") else {
            let version = ArticleVersion::read(row, "articleVersion")?;
            return Ok(Self(vec![Layer {
                version,
                available,
                on_hand,
            }]));
        };
        let mut layers: Vec<Layer> = bson::from_bson(stored.clone()).map_err(|_| invalid())?;
        if layers.len() < 2 || row.contains_key("articleVersion") {
            return Err(invalid());
        }
        let mut ids = BTreeSet::new();
        let mut labels = BTreeSet::new();
        let mut article = None;
        let mut free = 0_i32;
        let mut physical = 0_i32;
        for layer in &layers {
            let version = layer.version.as_ref().ok_or_else(invalid)?;
            if !version.valid()
                || !ids.insert(version.version_id)
                || !labels.insert(&version.label)
                || *article.get_or_insert(version.article_id) != version.article_id
                || layer.available < 0
                || layer.on_hand.is_some() != on_hand.is_some()
                || layer.on_hand.is_some_and(|n| n < layer.available)
            {
                return Err(invalid());
            }
            free = free.checked_add(layer.available).ok_or_else(invalid)?;
            physical = physical
                .checked_add(layer.on_hand.unwrap_or_default())
                .ok_or_else(invalid)?;
        }
        if free != available || on_hand.is_some_and(|n| n != physical) {
            return Err(invalid());
        }
        layers.sort_by_key(|layer| layer.version.as_ref().and_then(ArticleVersion::numbers));
        Ok(Self(layers))
    }

    pub(crate) fn layers(&self) -> &[Layer] {
        &self.0
    }

    pub(crate) fn counted_layer(&self, id: Option<uuid::Uuid>) -> Option<&Layer> {
        match id {
            Some(id) => self
                .0
                .iter()
                .find(|l| l.version.as_ref().is_some_and(|v| v.version_id == id)),
            None if self.0.len() == 1 => self.0.first(),
            None => None,
        }
    }

    pub(crate) fn correct(
        &mut self,
        version: Option<&ArticleVersion>,
        free: i32,
        counted: i32,
    ) -> Result<()> {
        let invalid = || reject(Rejected::Inconsistent);
        let (physical, available) = self.totals();
        let single = self.0.len() == 1;
        let layer = self
            .0
            .iter_mut()
            .find(|l| l.version.as_ref() == version)
            .ok_or_else(invalid)?;
        if free < 0
            || free > counted
            || (available - layer.available).checked_add(free).is_none()
            || physical
                .zip(layer.on_hand)
                .is_some_and(|(all, old)| (all - old).checked_add(counted).is_none())
        {
            return Err(invalid());
        }
        layer.available = free;
        if single || physical.is_some() {
            layer.on_hand = Some(counted);
        }
        Ok(())
    }

    pub(crate) fn totals(&self) -> (Option<i32>, i32) {
        self.sum(|_| true)
    }

    fn sum(&self, include: impl Fn(&Layer) -> bool) -> (Option<i32>, i32) {
        let mut available = 0;
        let mut physical = self.0.first().and_then(|layer| layer.on_hand).map(|_| 0);
        for layer in self.0.iter().filter(|layer| include(layer)) {
            available += layer.available;
            physical = physical.zip(layer.on_hand).map(|(sum, n)| sum + n);
        }
        (physical, available)
    }

    pub(crate) fn compatible(&self, offered: Option<&ArticleVersion>) -> (Option<i32>, i32) {
        self.taken_by(|version| ArticleVersion::satisfies(version, offered))
    }

    /// The pieces of the releases a demand takes, see [`ArticleVersion::taken_by`].
    pub(crate) fn taken_by(
        &self,
        takes: impl Fn(Option<&ArticleVersion>) -> bool,
    ) -> (Option<i32>, i32) {
        self.sum(|layer| takes(layer.version.as_ref()))
    }

    /// Stock kept before article versions holds pieces of no recorded release.
    pub(crate) fn unversioned(&self) -> bool {
        matches!(self.0.as_slice(), [Layer { version: None, on_hand, .. }] if *on_hand != Some(0))
    }

    /// Unversioned stock is the article's first release. The explicit migration and the
    /// first versioned movement both assign it; afterwards this does nothing.
    pub(crate) fn adopt(&mut self, initial: &ArticleVersion) -> bool {
        if !self.unversioned() || initial.label != INITIAL || !initial.valid() {
            return false;
        }
        self.0[0].version = Some(initial.clone());
        true
    }

    /// Which release counted pieces without a recorded one are, going by what the orders waiting
    /// for them were `offered`: the first release, as for all such stock. An empty shelf may also
    /// get another one, if a person names it or all orders wait for the same.
    pub(crate) fn counted_as(
        &self,
        asked: Option<uuid::Uuid>,
        offered: &[ArticleVersion],
    ) -> Option<ArticleVersion> {
        let [layer] = self.0.as_slice() else {
            return None;
        };
        let empty = layer.available == 0 && layer.on_hand == Some(0);
        let version = match (asked, offered) {
            _ if layer.version.is_some() => None,
            (Some(id), _) => offered.iter().find(|version| version.version_id == id),
            (None, [first, rest @ ..]) => (offered.iter())
                .find(|version| version.label == INITIAL)
                .or((rest.iter().all(|other| other == first)).then_some(first)),
            (None, []) => None,
        }?;
        (empty || version.label == INITIAL).then(|| version.clone())
    }

    /// Records the release [`Self::counted_as`] found for the only layer.
    pub(crate) fn name(&mut self, version: &ArticleVersion) {
        if let [layer] = self.0.as_mut_slice() {
            layer.version = Some(version.clone());
        }
    }

    /// Whether receiving `version` needs the article's first release from Master Data.
    pub(crate) fn needs_initial(&self, version: Option<&ArticleVersion>) -> bool {
        match version {
            Some(version) => version.label != INITIAL && self.unversioned(),
            None => {
                self.0.iter().any(|layer| layer.version.is_some())
                    && !self
                        .0
                        .iter()
                        .any(|layer| layer.version.as_ref().is_some_and(|v| v.label == INITIAL))
            }
        }
    }

    /// Books a receipt. `initial` is the article's first release when the caller had to
    /// look it up. Returns the booked version and the release unversioned stock became.
    pub(crate) fn receive(
        &mut self,
        ordered: Option<&ArticleVersion>,
        quantity: i32,
        initial: Option<&ArticleVersion>,
    ) -> Result<(Option<ArticleVersion>, Option<ArticleVersion>)> {
        let conflict = || reject(Rejected::Conflict);
        let (physical, free) = self.totals();
        if quantity <= 0
            || free.checked_add(quantity).is_none_or(|n| n > i32::MAX / 2)
            || physical.is_some_and(|n| n.checked_add(quantity).is_none())
        {
            return Err(reject(Rejected::OverReceipt));
        }
        let mut adopted = None;
        if let Some(version) = ordered
            && self.unversioned()
        {
            let first = [Some(version), initial]
                .into_iter()
                .flatten()
                .find(|v| v.label == INITIAL && v.article_id == version.article_id)
                .ok_or_else(conflict)?
                .clone();
            if self.adopt(&first) {
                adopted = Some(first);
            }
        }
        let first = self.0.first_mut().ok_or_else(conflict)?;
        let version = match (&first.version, ordered) {
            (None, None) => None,
            (None, Some(version)) => {
                // Only an empty pool takes the release of its first receipt.
                first.version = Some(version.clone());
                first.version.clone()
            }
            (Some(existing), None) => {
                let article = existing.article_id;
                Some(
                    self.0
                        .iter()
                        .filter_map(|layer| layer.version.as_ref())
                        .find(|version| version.label == INITIAL)
                        .or(initial.filter(|v| {
                            v.label == INITIAL
                                && v.valid()
                                && v.article_id == article
                                && !self.0.iter().any(|layer| {
                                    layer
                                        .version
                                        .as_ref()
                                        .is_some_and(|l| l.version_id == v.version_id)
                                })
                        }))
                        .ok_or_else(conflict)?
                        .clone(),
                )
            }
            (Some(existing), Some(version)) => {
                if existing.article_id != version.article_id
                    || self
                        .0
                        .iter()
                        .filter_map(|layer| layer.version.as_ref())
                        .any(|v| (v.version_id == version.version_id) != (v.label == version.label))
                {
                    return Err(conflict());
                }
                Some(version.clone())
            }
        };
        if let Some(layer) = self.0.iter_mut().find(|layer| layer.version == version) {
            layer.available += quantity;
            if let Some(n) = &mut layer.on_hand {
                *n += quantity;
            }
        } else {
            self.0.push(Layer {
                version: version.clone(),
                available: quantity,
                on_hand: physical.map(|_| quantity),
            });
            self.0
                .sort_by_key(|layer| layer.version.as_ref().and_then(ArticleVersion::numbers));
        }
        Ok((version, adopted))
    }
}

/// Pieces of one release; `None` for stock without a recorded release.
pub(crate) type Lot = (Option<ArticleVersion>, i32);

impl Pool {
    /// Takes free pieces, the oldest release first.
    pub(crate) fn take(&mut self, quantity: i32) -> Result<Vec<Lot>> {
        let mut left = quantity;
        let mut lots = Vec::new();
        for layer in &mut self.0 {
            let pieces = layer.available.min(left);
            if pieces > 0 {
                layer.available -= pieces;
                layer.on_hand = layer.on_hand.map(|n| n - pieces);
                left -= pieces;
                lots.push((layer.version.clone(), pieces));
            }
        }
        if left != 0 {
            return Err(reject(Rejected::Conflict));
        }
        Ok(lots)
    }

    /// Takes up to `wanted` free pieces of exactly this release and returns how many.
    pub(crate) fn take_of(&mut self, version: Option<&ArticleVersion>, wanted: i32) -> i32 {
        let Some(layer) = self.0.iter_mut().find(|l| l.version.as_ref() == version) else {
            return 0;
        };
        let quantity = layer.available.min(wanted).max(0);
        layer.available -= quantity;
        layer.on_hand = layer.on_hand.map(|n| n - quantity);
        quantity
    }

    /// Takes pieces of a release that a line held until now.
    pub(crate) fn take_held(
        &mut self,
        version: Option<&ArticleVersion>,
        quantity: i32,
    ) -> Result<()> {
        let invalid = || reject(Rejected::Inconsistent);
        let mut layers = self.0.iter_mut();
        let layer = (layers.find(|l| l.version.as_ref() == version)).ok_or_else(invalid)?;
        if let Some(on_hand) = &mut layer.on_hand {
            if *on_hand - layer.available < quantity {
                return Err(invalid());
            }
            *on_hand -= quantity;
        }
        Ok(())
    }

    /// Adds pieces. Without a release that fits this stock they count as its oldest one, never
    /// as a newer one. Returns the release unversioned stock became.
    pub(crate) fn put(
        &mut self,
        version: Option<&ArticleVersion>,
        quantity: i32,
    ) -> Result<Option<ArticleVersion>> {
        for version in [version, None] {
            match self.receive(version, quantity, None) {
                Ok((_, adopted)) => return Ok(adopted),
                Err(error) if error.get_custom::<Rejected>() == Some(&Rejected::Conflict) => {}
                Err(error) => return Err(error),
            }
        }
        self.absorb(quantity, quantity)?;
        Ok(None)
    }

    /// Adds pieces of which some are held, to the oldest release.
    pub(crate) fn absorb(&mut self, on_hand: i32, available: i32) -> Result<()> {
        let layer = self
            .0
            .first_mut()
            .ok_or_else(|| reject(Rejected::Inconsistent))?;
        let sum = |a: i32, b: i32| {
            a.checked_add(b)
                .filter(|n| *n <= i32::MAX / 2)
                .ok_or_else(|| reject(Rejected::Inconsistent))
        };
        layer.available = sum(layer.available, available)?;
        layer.on_hand = layer.on_hand.map(|n| sum(n, on_hand)).transpose()?;
        Ok(())
    }

    /// A hold recorded without its release, attributed to the oldest one that holds as much.
    pub(crate) fn attributed(&self, hold: &Document) -> Result<Document> {
        if self.held(hold).is_ok() {
            return Ok(hold.clone());
        }
        let reserved = hold
            .get_i32("reserved")
            .map_err(|_| reject(Rejected::Inconsistent))?;
        let mut hold = hold.clone();
        let version = self
            .0
            .iter()
            .find(|layer| {
                layer
                    .on_hand
                    .is_none_or(|n| n - layer.available >= reserved)
            })
            .and_then(|layer| layer.version.as_ref())
            .ok_or_else(|| reject(Rejected::Inconsistent))?;
        hold.insert("articleVersion", version.document());
        hold.insert("offeredVersion", version.document());
        Ok(hold)
    }
}

/// Open demand holding pieces of adopted stock holds the first release, too.
pub(crate) async fn adopt_holds(
    db: &Database,
    stock: &Document,
    initial: &Document,
    session: &mut ClientSession,
) -> Result<u64> {
    let active = doc! {
        "stock": stock,
        "_id.tenantId": stock.get_str("tenantId").map_err(Error::custom)?,
        "_id.organizationId": stock.get_str("organizationId").map_err(Error::custom)?,
        "cancellation": {"$exists": false}, "requested": {"$gt": 0},
        "articleVersion": {"$exists": false},
    };
    let set = doc! {"$set": {"articleVersion": initial}};
    Ok(crate::preview::reservations(db)
        .update_many(active, set)
        .session(session)
        .await?
        .modified_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::doc;
    use uuid::Uuid;

    fn layer(id: u128, label: &str, available: i32) -> Document {
        doc! {
            "version": {"articleId": Uuid::from_u128(1).to_string(),
                "versionId": Uuid::from_u128(id).to_string(), "label": label},
            "available": available, "onHand": available + 1,
        }
    }

    #[test]
    fn receipts_keep_conflicting_releases_separate() {
        let v1 = ArticleVersion::read(&layer(2, "v1.0", 0), "version")
            .unwrap()
            .unwrap();
        let mut pool = Pool::read(&doc! {"available": 0, "onHand": 0}).unwrap();
        assert_eq!(
            pool.receive(Some(&v1), 2, None).unwrap(),
            (Some(v1.clone()), None)
        );
        let mut other = v1.clone();
        other.label = "v2.0".into();
        assert!(pool.receive(Some(&other), 3, None).is_err());
        other.version_id = Uuid::from_u128(3);
        pool.receive(Some(&other), 3, None).unwrap();
        assert_eq!(pool.receive(None, 1, None).unwrap().0, Some(v1));
        assert_eq!(pool.totals(), (Some(6), 6));
        assert_eq!(pool.compatible(None), (Some(3), 3));
    }

    #[test]
    fn stock_from_before_versions_is_the_first_release() {
        let v1 = ArticleVersion::read(&layer(2, "v1.0", 0), "version")
            .unwrap()
            .unwrap();
        let mut v11 = v1.clone();
        (v11.version_id, v11.label) = (Uuid::from_u128(3), "v1.1".into());
        // The purchase line names the first release: the kept pieces are that release.
        let legacy = doc! {"available": 1, "onHand": 4};
        let mut pool = Pool::read(&legacy).unwrap();
        assert_eq!(
            pool.receive(Some(&v1), 2, None).unwrap(),
            (Some(v1.clone()), Some(v1.clone()))
        );
        assert_eq!(pool.layers().len(), 1);
        assert_eq!(pool.totals(), (Some(6), 3));
        // A later release needs the first one looked up; it never guesses.
        let mut pool = Pool::read(&legacy).unwrap();
        assert!(pool.needs_initial(Some(&v11)));
        assert!(pool.receive(Some(&v11), 2, None).is_err());
        assert!(pool.receive(Some(&v11), 2, Some(&v11)).is_err());
        assert_eq!(
            pool.receive(Some(&v11), 2, Some(&v1)).unwrap(),
            (Some(v11.clone()), Some(v1.clone()))
        );
        assert_eq!(
            pool.layers()
                .iter()
                .map(|l| (l.version.clone(), l.available))
                .collect::<Vec<_>>(),
            [(Some(v1.clone()), 1), (Some(v11.clone()), 2)]
        );
        // The hold from before versions now holds the first release.
        let hold = pool.held(&doc! {"reserved": 3, "requested": 3}).unwrap();
        assert_eq!(hold.quantity(Some(&v1)), 3);
        assert!(pool.held(&doc! {"reserved": 4, "requested": 4}).is_err());
        // An old unversioned purchase line books the first release, even into newer stock.
        let mut pool = Pool::read(&doc! {"available": 0, "onHand": 0}).unwrap();
        pool.receive(Some(&v11), 1, None).unwrap();
        assert!(pool.needs_initial(None));
        assert!(pool.receive(None, 1, None).is_err());
        assert_eq!(
            pool.receive(None, 1, Some(&v1)).unwrap().0,
            Some(v1.clone())
        );
        assert!(!pool.needs_initial(None));
        // Adoption happens once and only for stock that holds pieces.
        assert!(!pool.adopt(&v1));
        assert!(
            !Pool::read(&doc! {"available": 0, "onHand": 0})
                .unwrap()
                .adopt(&v1)
        );
        assert!(!Pool::read(&legacy).unwrap().adopt(&v11));
        assert!(Pool::read(&doc! {"available": 2}).unwrap().adopt(&v1));
    }

    #[test]
    fn coverage_counts_only_replacements_and_sorts_minors_numerically() {
        let row = doc! {"available": 17, "onHand": 21, "versionBalances": [
            layer(4,"v1.10",4), layer(2,"v1.0",2), layer(5,"v2.0",8), layer(3,"v1.2",3)
        ]};
        let pool = Pool::read(&row).unwrap();
        let minimum = pool.layers()[1].version.as_ref().unwrap();
        assert_eq!(minimum.label, "v1.2");
        assert_eq!(pool.compatible(Some(minimum)), (Some(9), 7));
        assert_eq!(pool.compatible(None), (Some(12), 9));
        assert_eq!(pool.totals(), (Some(21), 17));
        assert!(legacy_stock::available(&row).is_err());
    }

    #[test]
    fn split_hold_ships_oldest_first_and_releases_only_the_remainder() {
        let row = doc! {"available": 16, "onHand": 19, "versionBalances": [
            layer(4,"v1.10",5), layer(5,"v2.0",8), layer(3,"v1.2",3)
        ]};
        let mut pool = Pool::read(&row).unwrap();
        let mut line = doc! {"offeredVersion": layer(3,"v1.2",3).get_document("version").unwrap(), "reserved": 0};
        let hold = pool.resize(&line, 10).unwrap();
        assert_eq!(hold.reserved, 8);
        hold.write(&mut line).unwrap();
        assert_eq!(pool.totals(), (Some(19), 8));
        let (rest, shipped) = pool.ship(&line, 4).unwrap();
        assert_eq!(
            shipped
                .iter()
                .map(|p| (p.article_version.label.as_str(), p.quantity))
                .collect::<Vec<_>>(),
            [("v1.2", 3), ("v1.10", 1)]
        );
        assert_eq!(pool.totals(), (Some(15), 8));
        let update = rest.update(doc! {}).unwrap();
        assert!(
            update
                .get_document("$unset")
                .unwrap()
                .contains_key("reservedVersions")
        );
        let remaining = update.get_document("$set").unwrap();
        assert_eq!(remaining.get_i32("reserved"), Ok(4));
        assert!(pool.ship(remaining, 5).is_err());
        pool.resize(remaining, 0).unwrap();
        assert_eq!(pool.totals(), (Some(15), 12));
        assert_eq!(pool.compatible(None), (Some(6), 4));
    }

    #[test]
    fn refuses_ambiguous_release_or_inconsistent_totals() {
        for other in [
            layer(2, "v1.1", 2),
            layer(3, "v1.0", 2),
            layer(3, "v1.1", 3),
        ] {
            assert!(
                Pool::read(&doc! {"available": 4, "onHand": 6,
                "versionBalances": [layer(2,"v1.0",2), other]})
                .is_err()
            );
        }
    }
}
