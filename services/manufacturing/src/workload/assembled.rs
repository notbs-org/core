//! What the assembly orders already say about the work of an order, so nobody reports it twice.
use super::{Goods, Job};
use crate::assembly::Built;
use serde::Serialize;
use std::collections::HashSet;

/// Finished pieces of the pieces wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Progress {
    pub finished: u32,
    pub total: u32,
}

impl Progress {
    pub(crate) fn complete(self) -> bool {
        self.finished >= self.total
    }

    /// The part of the hours that the open pieces still need, rounded up.
    pub(crate) fn left(self, hours: i64) -> i64 {
        let open = i64::from(self.total.saturating_sub(self.finished));
        let total = i64::from(self.total.max(1));
        (hours * open + total - 1) / total
    }
}

/// The lines of the order that are assembled: those with an assembly order, and those with a
/// bill of materials that still wait for one. A shipped piece needs no more work either.
pub(crate) fn lines(job: &Job, built: &[Built], buildable: &HashSet<String>) -> Vec<Progress> {
    let line = |goods: &Goods| {
        let mut orders = (built.iter())
            .filter(|own| own.line_id == goods.line_id)
            .peekable();
        if orders.peek().is_none() && !buildable.contains(&goods.sku) {
            return None;
        }
        let assembled = orders.map(|own| own.completed).sum::<u32>();
        Some(Progress {
            finished: assembled.max(goods.shipped).min(goods.ordered),
            total: goods.ordered,
        })
    };
    job.goods.iter().filter_map(line).collect()
}

/// How far the order is as a whole. With several articles that are not all finished nobody
/// knows whose hours are done, so nothing is said until a step names its assembly order.
pub(crate) fn whole(lines: &[Progress]) -> Option<Progress> {
    match lines {
        [] => None,
        [one] => Some(*one),
        many => many.iter().all(|line| line.complete()).then(|| Progress {
            finished: many.iter().map(|line| line.finished).sum(),
            total: many.iter().map(|line| line.total).sum(),
        }),
    }
}

/// The pieces the order makes: those that are assembled, else all it sells.
pub(crate) fn pieces(lines: &[Progress], goods: &[Goods]) -> u32 {
    let sum = |pieces: &mut dyn Iterator<Item = u32>| pieces.fold(0, u32::saturating_add);
    if lines.is_empty() {
        sum(&mut goods.iter().map(|line| line.ordered))
    } else {
        sum(&mut lines.iter().map(|line| line.total))
    }
}
