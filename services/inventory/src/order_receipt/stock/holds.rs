use super::{ArticleVersion, Pool, Rejected, reject};
use crate::shipment::Pick;
use mongodb::{
    ClientSession, Database,
    bson::{self, Document, doc},
    error::{Error, Result},
};
use serde::{Deserialize, Serialize};

/// A legacy line can have a quantity without release evidence.
#[derive(Default)]
pub(crate) struct Hold {
    pub reserved: i32,
    picks: Vec<Pick>,
    drawn: Vec<Drawn>,
}

/// Held pieces that were built from a revision; they return to it when the order gives them back.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Drawn {
    pub revision: String,
    /// The release recorded with the pieces before and after, if any.
    pub was: Option<ArticleVersion>,
    pub counts_as: Option<ArticleVersion>,
    pub quantity: i32,
}

/// The field of a reservation with its drawn pieces.
pub(crate) const DRAWN: &str = "drawn";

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
        let drawn = match row.get(DRAWN) {
            Some(stored) => bson::from_bson(stored.clone()).map_err(|_| invalid())?,
            None => Vec::new(),
        };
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
                drawn,
            });
        };
        let takes = ArticleVersion::taken_by(row)?;
        picks.sort_by_key(|pick| pick.article_version.numbers());
        let mut total = 0_i32;
        for (i, pick) in picks.iter().enumerate() {
            if pick.quantity <= 0
                || !takes(Some(&pick.article_version))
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
        Ok(Self {
            reserved,
            picks,
            drawn,
        })
    }

    /// Notes that some of the held pieces were drawn from a revision.
    pub(crate) fn draw(&mut self, drawn: Vec<Drawn>) {
        for new in drawn {
            match self.drawn.iter_mut().find(|note| {
                note.revision == new.revision
                    && note.was == new.was
                    && note.counts_as == new.counts_as
            }) {
                Some(note) => note.quantity += new.quantity,
                None => self.drawn.push(new),
            }
        }
    }

    /// Takes the notes of `gone` pieces. Drawn ones go first, so that a bought piece never goes
    /// "back" to a revision it was not built from.
    pub(crate) fn give_back(&mut self, mut gone: i32) -> Vec<Drawn> {
        let mut back = Vec::new();
        for note in &mut self.drawn {
            let quantity = note.quantity.min(gone);
            if quantity > 0 {
                note.quantity -= quantity;
                gone -= quantity;
                back.push(Drawn {
                    quantity,
                    ..note.clone()
                });
            }
        }
        self.drawn.retain(|note| note.quantity > 0);
        back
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
        self.give_back(-delta);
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
        if !self.drawn.is_empty() {
            set.insert(DRAWN, bson::to_bson(&self.drawn).map_err(Error::custom)?);
        }
        Ok(())
    }

    pub(crate) fn update(&self, mut set: Document) -> Result<Document> {
        self.write(&mut set)?;
        let mut unset = Document::new();
        for key in ["articleVersion", "reservedVersions", DRAWN] {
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
        let takes = ArticleVersion::taken_by(row)?;
        let mut hold = Hold::default();
        for layer in &mut self.0 {
            let restored = old.quantity(layer.version.as_ref());
            layer.available = layer.available.checked_add(restored).ok_or_else(invalid)?;
            if !takes(layer.version.as_ref()) {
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
        hold.drawn = old.drawn;
        hold.give_back(old.reserved - hold.reserved);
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
        hold.give_back(quantity);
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
        crate::warehouse::settle(db, session, id, physical, available).await
    }
}
