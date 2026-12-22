use super::{ArticleVersion, Pool, Rejected, reject};
use crate::shipment::Pick;
use mongodb::{
    ClientSession, Database,
    bson::{self, Document, doc},
    error::{Error, Result},
};

/// A legacy line can have a quantity without release evidence.
#[derive(Default)]
pub(crate) struct Hold {
    pub reserved: i32,
    picks: Vec<Pick>,
}

fn invalid() -> Error {
    reject(Rejected::Inconsistent)
}

impl Hold {
    pub(crate) fn into_picks(self) -> Vec<Pick> {
        self.picks
    }

    pub(crate) fn read(row: &Document) -> Result<Self> {
        let reserved = row
            .get_i32("reserved")
            .ok()
            .filter(|n| *n >= 0)
            .ok_or_else(invalid)?;
        let version = ArticleVersion::read(row, "articleVersion")?;
        let mut picks = if let Some(value) = row.get("reservedVersions") {
            if version.is_some() {
                return Err(invalid());
            }
            bson::from_bson::<Vec<Pick>>(value.clone()).map_err(|_| invalid())?
        } else if let Some(article_version) = version.filter(|_| reserved > 0) {
            vec![Pick {
                article_version,
                quantity: reserved,
            }]
        } else {
            return Ok(Self {
                reserved,
                picks: Vec::new(),
            });
        };
        let offered = ArticleVersion::read(row, "offeredVersion")?;
        picks.sort_by_key(|pick| pick.article_version.numbers());
        let mut total = 0_i32;
        for (i, pick) in picks.iter().enumerate() {
            if pick.quantity <= 0
                || !ArticleVersion::satisfies(Some(&pick.article_version), offered.as_ref())
                || picks[..i].iter().any(|other| {
                    other.article_version.version_id == pick.article_version.version_id
                })
            {
                return Err(invalid());
            }
            total = total.checked_add(pick.quantity).ok_or_else(invalid)?;
        }
        if total != reserved {
            return Err(invalid());
        }
        Ok(Self { reserved, picks })
    }

    pub(crate) fn quantity(&self, version: Option<&ArticleVersion>) -> i32 {
        match version {
            None => self.reserved,
            Some(v) => self
                .picks
                .iter()
                .find(|p| &p.article_version == v)
                .map_or(0, |p| p.quantity),
        }
    }

    pub(crate) fn adjust(&mut self, version: Option<&ArticleVersion>, delta: i32) -> Result<()> {
        let new = self
            .quantity(version)
            .checked_add(delta)
            .filter(|n| *n >= 0)
            .ok_or_else(invalid)?;
        self.reserved = self
            .reserved
            .checked_add(delta)
            .filter(|n| *n >= 0)
            .ok_or_else(invalid)?;
        if let Some(version) = version {
            self.picks.retain(|p| &p.article_version != version);
            if new > 0 {
                self.picks.push(Pick {
                    article_version: version.clone(),
                    quantity: new,
                });
                self.picks
                    .sort_by_key(|pick| pick.article_version.numbers());
            }
        }
        Ok(())
    }

    pub(crate) fn write(&self, set: &mut Document) -> Result<()> {
        set.insert("reserved", self.reserved);
        match self.picks.as_slice() {
            [] => {}
            [one] => {
                set.insert("articleVersion", one.article_version.document());
            }
            many => {
                set.insert(
                    "reservedVersions",
                    bson::to_bson(many).map_err(Error::custom)?,
                );
            }
        }
        Ok(())
    }

    pub(crate) fn update(&self, mut set: Document) -> Result<Document> {
        self.write(&mut set)?;
        let mut unset = Document::new();
        for key in ["articleVersion", "reservedVersions"] {
            if !set.contains_key(key) {
                unset.insert(key, "");
            }
        }
        Ok(doc! {"$set": set, "$unset": unset})
    }
}

impl Pool {
    pub(crate) fn held(&self, row: &Document) -> Result<Hold> {
        let mut hold = Hold::read(row)?;
        // A hold from before versions holds pieces of the adopted first release.
        if hold.reserved > 0
            && hold.picks.is_empty()
            && !row.contains_key("offeredVersion")
            && let Some(initial) = self
                .0
                .iter()
                .filter_map(|layer| layer.version.as_ref())
                .find(|version| version.label == super::INITIAL)
        {
            hold.picks.push(Pick {
                article_version: initial.clone(),
                quantity: hold.reserved,
            });
        }
        if hold.reserved > 0
            && hold.picks.is_empty()
            && (row.contains_key("offeredVersion")
                || self.0.iter().any(|layer| layer.version.is_some()))
        {
            return Err(invalid());
        }
        for pick in &hold.picks {
            let layer = self
                .0
                .iter()
                .find(|layer| layer.version.as_ref() == Some(&pick.article_version))
                .ok_or_else(invalid)?;
            if layer
                .on_hand
                .is_some_and(|n| n - layer.available < pick.quantity)
            {
                return Err(invalid());
            }
        }
        Ok(hold)
    }

    /// Return the old hold, then pick the oldest qualifying pieces up to the new demand.
    pub(crate) fn resize(&mut self, row: &Document, requested: i32) -> Result<Hold> {
        let old = self.held(row)?;
        if requested < 0 || self.totals().1.checked_add(old.reserved).is_none() {
            return Err(invalid());
        }
        let offered = ArticleVersion::read(row, "offeredVersion")?;
        let mut hold = Hold::default();
        for layer in &mut self.0 {
            let restored = old.quantity(layer.version.as_ref());
            layer.available = layer.available.checked_add(restored).ok_or_else(invalid)?;
            if !ArticleVersion::satisfies(layer.version.as_ref(), offered.as_ref()) {
                continue;
            }
            let quantity = layer.available.min(requested - hold.reserved);
            layer.available -= quantity;
            hold.reserved += quantity;
            if quantity > 0
                && let Some(version) = &layer.version
            {
                hold.picks.push(Pick {
                    article_version: version.clone(),
                    quantity,
                });
            }
        }
        Ok(hold)
    }

    pub(crate) fn ship(&mut self, row: &Document, quantity: i32) -> Result<(Hold, Vec<Pick>)> {
        let mut hold = self.held(row)?;
        if quantity <= 0 || quantity > hold.reserved {
            return Err(invalid());
        }
        let mut left = quantity;
        let mut shipped = Vec::new();
        for layer in &mut self.0 {
            if left == 0 {
                break;
            }
            let take = if let Some(version) = &layer.version {
                let Some(pick) = hold
                    .picks
                    .iter_mut()
                    .find(|p| &p.article_version == version)
                else {
                    continue;
                };
                let take = left.min(pick.quantity);
                pick.quantity -= take;
                shipped.push(Pick {
                    article_version: version.clone(),
                    quantity: take,
                });
                take
            } else {
                left
            };
            if let Some(n) = &mut layer.on_hand {
                if *n - layer.available < take {
                    return Err(invalid());
                }
                *n -= take;
            }
            left -= take;
        }
        if left != 0 {
            return Err(invalid());
        }
        hold.reserved -= quantity;
        hold.picks.retain(|p| p.quantity > 0);
        Ok((hold, shipped))
    }

    pub(crate) async fn save(
        &self,
        session: &mut ClientSession,
        db: &Database,
        before: &Document,
    ) -> Result<()> {
        let (physical, available) = self.totals();
        let mut set = doc! {"available": available};
        if let Some(n) = physical {
            set.insert("onHand", n);
        }
        let mut unset = Document::new();
        if let [layer] = self.layers() {
            if let Some(version) = &layer.version {
                set.insert("articleVersion", version.document());
            }
        } else {
            set.insert(
                "versionBalances",
                bson::to_bson(&self.0).map_err(Error::custom)?,
            );
            unset.insert("articleVersion", "");
        }
        let result = db.collection::<Document>("balances").update_one(
            doc! {"_id": before.get_document("_id").map_err(Error::custom)?, "available": before.get("available")},
            doc! {"$set": set, "$unset": unset},
        ).session(&mut *session).await?;
        if result.matched_count != 1 {
            return Err(invalid());
        }
        let id = before.get_document("_id").map_err(Error::custom)?;
        crate::warehouse::settle(db, session, id, physical, available).await?;
        let gone = before.get_i32("onHand").unwrap_or_default() - physical.unwrap_or_default();
        crate::warehouse::drawn_left(db, session, before, gone).await
    }
}
