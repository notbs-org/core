//! What would help where orders wait: a Saturday or a second shift at the machine group in front
//! of which they stand. Every way is worked out like a trial. Nothing is saved; a person tries it
//! out and decides.

use std::collections::BTreeSet;

use serde::Serialize;
use time::{Date, Duration};
use uuid::Uuid;

use super::{
    DAY, Exception, Group, Kind, Plant, Workload, date, decimal, hundredths, in_queue,
    shifts::{self, Shift},
};

/// So many ways are offered.
const MOST: usize = 3;
/// Nobody plans extra shifts further ahead.
const WEEKS: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Way {
    Saturday,
    SecondShift,
}

#[derive(Debug, Serialize)]
pub(crate) struct Relief {
    #[serde(with = "uuid::serde::hyphenated")]
    group_id: Uuid,
    way: Way,
    /// The name of the shift that is added, where the company has shifts.
    #[serde(skip_serializing_if = "Option::is_none")]
    shift: Option<String>,
    /// So many orders fewer are too late.
    fewer_late: usize,
    /// The other hours of the machine group, as a trial takes them.
    hours: Vec<Exception>,
}

impl Relief {
    /// In words, for the assistant.
    pub(crate) fn told(&self, load: &Workload) -> Option<String> {
        let group = load.groups.iter().find(|own| own.id == self.group_id)?;
        let (first, last) = (self.hours.first()?, self.hours.last()?);
        let way = match self.way {
            Way::Saturday => "Work on Saturdays".to_owned(),
            Way::SecondShift => (self.shift.as_ref()).map_or_else(
                || "A second shift".to_owned(),
                |own| format!("The shift {own} on top"),
            ),
        };
        Some(format!(
            "{way} at {} from {} through {} ({} hours a day per machine) would leave {} fewer \
             orders too late. A person tries it out under Workload and decides.",
            group.name, first.from, last.through, first.hours, self.fewer_late
        ))
    }
}

fn late(load: &Workload) -> usize {
    (load.jobs.iter())
        .filter(|job| job.late && (job.kind == Kind::Order || in_queue(job)))
        .count()
}

/// The other hours week by week. Weeks for which a person set other hours already, such as
/// holidays, stay as they are.
fn hours(
    group: &Group,
    shifts: &[Shift],
    way: Way,
    today: Date,
    until: Date,
) -> Option<(Vec<Exception>, Option<String>)> {
    let pattern = shifts::pattern(group);
    let next = pattern.and_then(|used| shifts::next(shifts, used));
    let shift = (group.hours.iter())
        .filter_map(|own| hundredths(own, DAY))
        .max()
        .filter(|shift| *shift > 0)?;
    let (first, last, hours) = match way {
        Way::Saturday if hundredths(&group.hours[5], DAY)? > 0 => return None,
        Way::Saturday => (5, 5, shift),
        // The company has no further shift.
        Way::SecondShift if pattern.is_some() && next.is_none() => return None,
        Way::SecondShift if next.is_some() => (0, 4, shift),
        // There is no second shift where they work around the clock.
        Way::SecondShift if 2 * shift > DAY => return None,
        Way::SecondShift => (0, 4, 2 * shift),
    };
    let taken: Vec<_> = (group.exceptions.iter())
        .filter_map(|own| Some((date(&own.from)?, date(&own.through)?)))
        .collect();
    let works = |from: Date, through: Date| {
        (group.hours.iter().zip(0..))
            .filter(|(own, _)| hundredths(own, DAY).is_some_and(|own| own > 0))
            .any(|(_, day)| {
                (from.weekday().number_days_from_monday()
                    ..=through.weekday().number_days_from_monday())
                    .contains(&day)
            })
    };
    let added = next.filter(|_| way == Way::SecondShift);
    let works_in = pattern.map(|used| {
        let mut all = used.clone();
        all.extend(added.map(Shift::id));
        all
    });
    let monday = super::monday(today);
    let periods = (0..WEEKS)
        .map(|week| monday + Duration::weeks(i64::try_from(week).unwrap_or(0)))
        .take_while(|monday| *monday <= until)
        .map(|monday| {
            (
                monday + Duration::days(first),
                monday + Duration::days(last),
            )
        })
        .filter(|(from, through)| {
            *through >= today
                && (way == Way::Saturday || works(*from.max(&today), *through))
                && !(taken.iter()).any(|(a, b)| a <= through && b >= from)
        })
        .map(|(from, through)| {
            let mut own = Exception {
                from: from.max(today).to_string(),
                through: through.to_string(),
                hours: decimal(hours).ok()?,
                shifts: works_in.clone(),
                reason: None,
            };
            own.settle(shifts).ok()?;
            Some(own)
        })
        .collect::<Option<_>>()?;
    Some((periods, added.map(|own| own.name().to_owned())))
}

/// The ways after which fewer orders are too late, the best first and each no longer than it
/// needs to be.
pub(super) fn find(
    plant: &Plant,
    now: &Workload,
    weigh: impl Fn(&Plant) -> Option<Workload>,
) -> Vec<Relief> {
    let Some(today) = date(&now.today) else {
        return Vec::new();
    };
    let waiting = || (now.jobs.iter()).filter(|job| job.late && in_queue(job));
    let Some(until) = waiting()
        .filter_map(|job| date(job.delivery_date.as_ref()?))
        .max()
    else {
        return Vec::new();
    };
    let before = late(now);
    let places: BTreeSet<Uuid> = waiting().filter_map(|job| job.waits_at).collect();
    let fewer = |group: Uuid, hours: &[Exception]| {
        let mut plant = plant.clone();
        if let Some(own) = plant.groups.iter_mut().find(|own| own.id == group) {
            own.exceptions.extend_from_slice(hours);
        }
        weigh(&plant).map_or(0, |load| before.saturating_sub(late(&load)))
    };
    // Every place counts, whatever its position in the list.
    let mut found = Vec::new();
    for group in (plant.groups.iter()).filter(|group| places.contains(&group.id)) {
        for way in [Way::Saturday, Way::SecondShift] {
            let Some((hours, shift)) = hours(group, &plant.shifts, way, today, until) else {
                continue;
            };
            let most = fewer(group.id, &hours);
            if most == 0 {
                continue;
            }
            found.push(Relief {
                group_id: group.id,
                way,
                shift,
                fewer_late: most,
                hours,
            });
        }
    }
    // The second shift only counts where it does more than the Saturdays.
    let saturdays: Vec<_> = (found.iter())
        .filter(|own| own.way == Way::Saturday)
        .map(|own| (own.group_id, own.fewer_late))
        .collect();
    found.retain(|own| {
        own.way == Way::Saturday
            || !(saturdays.iter())
                .any(|(group, fewer)| *group == own.group_id && *fewer >= own.fewer_late)
    });
    found.sort_by_key(|own| (std::cmp::Reverse(own.fewer_late), own.way));
    found.truncate(MOST);
    // As few weeks as do the same.
    for own in &mut found {
        let (mut low, mut high) = (1, own.hours.len());
        while low < high {
            let half = usize::midpoint(low, high);
            if fewer(own.group_id, &own.hours[..half]) >= own.fewer_late {
                high = half;
            } else {
                low = half + 1;
            }
        }
        own.hours.truncate(low);
    }
    found
}
