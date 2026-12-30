//! When the steps of an order fall and how full that makes each machine group. Nothing here is
//! stored: it is worked out anew from the delivery dates, the open steps and the hours of the
//! groups. It does not move anything because a group is full; it shows where it gets tight, and
//! a person decides.
use std::collections::BTreeMap;
use time::{Date, Duration, Weekday};
use uuid::Uuid;

/// Nothing is planned further ahead, in days.
const HORIZON: i64 = 730;

/// A group of machines that can stand in for each other.
#[derive(Clone, Debug)]
pub(crate) struct Capacity {
    pub machines: i64,
    /// Hours of one machine per weekday from Monday, in hundredths.
    pub week: [i64; 7],
    /// Other hours of one machine from a day through a day; the last one that fits counts.
    pub exceptions: Vec<(Date, Date, i64)>,
}

impl Capacity {
    /// The usual hours of one machine on the weekday.
    fn usual(&self, day: Date) -> i64 {
        self.week[usize::from(day.weekday().number_days_from_monday())]
    }

    /// What one machine works on this day, in hundredths of an hour. Other hours from Wednesday
    /// to Tuesday leave a closed weekend closed; other hours for the Saturday alone open it.
    fn machine(&self, day: Date) -> i64 {
        let usual = self.usual(day);
        (self.exceptions.iter().rev())
            .find(|(from, to, _)| {
                (*from..=*to).contains(&day)
                    && (usual > 0 || days(*from, *to).take(7).all(|day| self.usual(day) == 0))
            })
            .map_or(usual, |(_, _, hours)| *hours)
    }

    /// What one machine worked since a day, before today.
    pub(crate) fn worked(&self, since: Date, today: Date) -> i64 {
        let since = since.max(today - Duration::days(HORIZON));
        days(since, today - Duration::DAY)
            .map(|day| self.machine(day))
            .sum()
    }

    /// What the whole group works from a day through a day.
    pub(crate) fn between(&self, from: Date, through: Date) -> i64 {
        days(from, through)
            .map(|day| self.machine(day))
            .sum::<i64>()
            * self.machines
    }
}

fn days(from: Date, through: Date) -> impl Iterator<Item = Date> {
    std::iter::successors(Some(from), |day| day.next_day()).take_while(move |day| *day <= through)
}

/// The Monday of the week.
pub(crate) fn monday(day: Date) -> Date {
    day - Duration::days(i64::from(day.weekday().number_days_from_monday()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Work {
    /// Hours on one machine of the group, in hundredths.
    Machine { group: Uuid, hours: i64 },
    /// Somebody else does it; it takes this many working days.
    External { days: i64 },
    /// It is not known where, so it takes no time here.
    Open,
}

#[derive(Clone, Debug)]
pub(crate) struct Step {
    pub work: Work,
    /// A person set the day it starts.
    pub start: Option<Date>,
    /// The day it began; its hours are the ones still to do.
    pub begun: Option<Date>,
    pub done: bool,
}

/// Where a step falls; `hours` by the Monday of the week, in hundredths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Placed {
    pub from: Date,
    pub to: Date,
    pub hours: BTreeMap<Date, i64>,
}

#[derive(Debug, Default)]
pub(crate) struct Placement {
    /// One per step: `None` where it is done, open, or the group has no hours for it.
    pub steps: Vec<Option<Placed>>,
    /// The day the last step ends.
    pub ready: Option<Date>,
    /// It ends on the delivery date or later.
    pub late: bool,
    /// A step whose group never has the hours it needs.
    pub impossible: bool,
}

fn weekend(day: Date) -> bool {
    matches!(day.weekday(), Weekday::Saturday | Weekday::Sunday)
}

/// The working day `count` working days after (or, below zero, before) a day.
fn working_days(mut day: Date, count: i64) -> Date {
    let step = Duration::days(count.signum());
    for _ in 0..count.abs() {
        day += step;
        while weekend(day) {
            day += step;
        }
    }
    day
}

impl Work {
    /// The days from `start` on, or up to it, that the work takes.
    fn place(
        &self,
        groups: &BTreeMap<Uuid, Capacity>,
        start: Date,
        backwards: bool,
    ) -> Option<Placed> {
        let step = Duration::days(if backwards { -1 } else { 1 });
        let mut taken = BTreeMap::new();
        match self {
            Self::Open => return None,
            Self::External { days } => {
                let mut day = start;
                while weekend(day) {
                    day += step;
                }
                let end = working_days(day, (days - 1) * step.whole_days());
                taken.extend([(day, 0), (end, 0)]);
            }
            Self::Machine { group, hours } => {
                let capacity = groups.get(group)?;
                let (mut left, mut day) = (*hours, start);
                for _ in 0..HORIZON {
                    let today = capacity.machine(day).min(left);
                    if today > 0 {
                        taken.insert(day, today);
                        left -= today;
                    }
                    if left == 0 {
                        break;
                    }
                    day += step;
                }
                if left > 0 {
                    return None;
                }
            }
        }
        let mut hours = BTreeMap::new();
        for (day, taken) in taken.iter().filter(|(_, taken)| **taken > 0) {
            *hours.entry(monday(*day)).or_insert(0) += taken;
        }
        Some(Placed {
            from: *taken.first_key_value()?.0,
            to: *taken.last_key_value()?.0,
            hours,
        })
    }
}

impl Step {
    /// Where a step falls that began: work outside is away since that day and comes back today
    /// at the earliest, a machine goes on today. It waits for no other step.
    fn goes_on(
        &self,
        groups: &BTreeMap<Uuid, Capacity>,
        begun: Date,
        today: Date,
    ) -> Option<Placed> {
        let since = match self.work {
            Work::External { .. } => begun,
            _ => today,
        };
        let placed = self.work.place(groups, since, false)?;
        Some(Placed {
            from: begun,
            to: placed.to.max(today),
            ..placed
        })
    }
}

/// Places the steps one after the other so that the last ends the working day before the
/// delivery date, as late as possible. What no longer fits before today, and everything without
/// a delivery date, starts today instead. `gap` working days pass between two steps.
pub(crate) fn place(
    groups: &BTreeMap<Uuid, Capacity>,
    steps: &[Step],
    due: Option<Date>,
    today: Date,
    gap: i64,
) -> Placement {
    let counts = |step: &Step| !step.done && step.work != Work::Open;
    let mut latest = vec![None; steps.len()];
    if let Some(due) = due {
        let mut end = working_days(due, -1);
        for (index, step) in steps
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, step)| counts(step))
        {
            // Before today it does not matter how far, and a date far back ends the search.
            let from = match step.begun.or(step.start) {
                Some(start) => start,
                None if end < today => today,
                None => match step.work.place(groups, end, true) {
                    Some(placed) => placed.from,
                    None => today,
                },
            };
            latest[index] = Some(from);
            end = working_days(from, -1 - gap);
        }
    }
    let mut placement = Placement::default();
    let mut earliest = today;
    for (step, latest) in steps.iter().zip(latest) {
        if !counts(step) {
            placement.steps.push(None);
            continue;
        }
        let start = step.start.or(latest).unwrap_or(today).max(earliest);
        let placed = match step.begun {
            Some(begun) => step.goes_on(groups, begun, today),
            None => step.work.place(groups, start, false),
        };
        if let Some(placed) = &placed {
            earliest = earliest.max(working_days(placed.to, 1 + gap));
            placement.ready = placement.ready.max(Some(placed.to));
        } else {
            placement.impossible = true;
        }
        placement.steps.push(placed);
    }
    placement.late = due
        .zip(placement.ready)
        .is_some_and(|(due, ready)| ready >= due);
    placement
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::Month;

    const MILL: Uuid = Uuid::from_u128(1);
    const LATHE: Uuid = Uuid::from_u128(2);

    /// A day of January 2027; the 4th is a Monday.
    fn day(day: u8) -> Date {
        Date::from_calendar_date(2027, Month::January, day).unwrap()
    }

    fn groups() -> BTreeMap<Uuid, Capacity> {
        let group = |machines, exceptions| Capacity {
            machines,
            week: [800, 800, 800, 800, 600, 0, 0],
            exceptions,
        };
        BTreeMap::from([
            (MILL, group(2, vec![(day(12), day(13), 0)])),
            (LATHE, group(1, Vec::new())),
        ])
    }

    fn step(group: Uuid, hours: i64) -> Step {
        Step {
            work: Work::Machine { group, hours },
            start: None,
            begun: None,
            done: false,
        }
    }

    fn span(placement: &Placement) -> Vec<Option<(u8, u8)>> {
        (placement.steps.iter())
            .map(|step| step.as_ref().map(|step| (step.from.day(), step.to.day())))
            .collect()
    }

    #[test]
    fn a_group_has_the_hours_of_all_its_machines_without_the_days_it_is_closed() {
        let mill = &groups()[&MILL];
        assert_eq!(mill.between(day(4), day(10)), 2 * 3800);
        assert_eq!(mill.between(day(11), day(17)), 2 * 2200);
        assert_eq!(monday(day(17)), day(11));
    }

    #[test]
    fn other_hours_leave_a_closed_weekend_closed_unless_they_are_for_it_alone() {
        let mut lathe = groups()[&LATHE].clone();
        lathe.exceptions = vec![(day(6), day(12), 500)];
        // Wednesday to Tuesday with five hours: five working days of them.
        assert_eq!(lathe.between(day(6), day(12)), 5 * 500);
        lathe.exceptions.push((day(9), day(9), 600));
        assert_eq!(lathe.between(day(6), day(12)), 5 * 500 + 600);
    }

    #[test]
    fn the_last_step_ends_the_working_day_before_delivery() {
        // Delivery on Monday the 25th: ready on Friday the 22nd, two working days in between.
        let steps = [step(MILL, 1600), step(LATHE, 1000)];
        let placement = place(&groups(), &steps, Some(day(25)), day(4), 2);
        assert_eq!(span(&placement), [Some((14, 18)), Some((21, 22))]);
        assert_eq!(placement.ready, Some(day(22)));
        assert!(!placement.late && !placement.impossible);
        // The 16 hours cross a weekend and count in both weeks.
        let hours = &placement.steps[0].as_ref().unwrap().hours;
        assert_eq!(*hours, BTreeMap::from([(day(11), 1400), (day(18), 200)]));
    }

    #[test]
    fn what_no_longer_fits_starts_today_and_is_late() {
        let steps = [step(LATHE, 3000), step(MILL, 800)];
        let placement = place(&groups(), &steps, Some(day(8)), day(4), 0);
        assert_eq!(span(&placement), [Some((4, 7)), Some((8, 11))]);
        assert!(placement.late);
        let without_date = place(&groups(), &steps, None, day(4), 0);
        assert_eq!(span(&without_date), span(&placement));
        assert!(!without_date.late);
    }

    #[test]
    fn done_steps_take_nothing_and_a_set_day_wins() {
        let mut steps = [step(LATHE, 800), step(MILL, 800), step(LATHE, 800)];
        steps[0].done = true;
        steps[1].start = Some(day(6));
        let placement = place(&groups(), &steps, Some(day(22)), day(4), 0);
        assert_eq!(span(&placement), [None, Some((6, 6)), Some((21, 21))]);
    }

    #[test]
    fn work_outside_takes_working_days_and_no_hours() {
        let outside = Step {
            work: Work::External { days: 5 },
            start: None,
            begun: None,
            done: false,
        };
        let steps = [step(MILL, 800), outside, step(LATHE, 800)];
        let placement = place(&groups(), &steps, Some(day(25)), day(4), 0);
        assert_eq!(
            span(&placement),
            [Some((11, 11)), Some((14, 20)), Some((21, 21))]
        );
        assert!(placement.steps[1].as_ref().unwrap().hours.is_empty());
    }

    #[test]
    fn a_step_that_began_counts_from_that_day() {
        // Sent away on Monday the 4th for seven days: back on Tuesday the 12th, not a week later.
        let mut outside = step(MILL, 0);
        outside.work = Work::External { days: 7 };
        let steps = |begun| {
            let away = Step {
                begun,
                ..outside.clone()
            };
            [step(LATHE, 100), away, step(LATHE, 800)]
        };
        let planned = |begun, today| place(&groups(), &steps(begun), Some(day(14)), today, 0);
        assert!(planned(None, day(11)).late);
        let placement = planned(Some(day(4)), day(11));
        // The step before it is not reported yet, and nothing waits for it.
        assert_eq!(
            span(&placement),
            [Some((11, 11)), Some((4, 12)), Some((13, 13))]
        );
        assert!(!placement.late);
        // Overdue: it comes back today at the earliest.
        assert_eq!(span(&planned(Some(day(4)), day(14)))[1], Some((4, 14)));
        // A machine goes on today and counts only in the weeks to come.
        let mut mill = step(MILL, 900);
        mill.begun = Some(day(7));
        let placement = place(&groups(), &[mill], None, day(11), 0);
        assert_eq!(span(&placement), [Some((7, 14))]);
        assert_eq!(
            placement.steps[0].as_ref().unwrap().hours,
            BTreeMap::from([(day(11), 900)])
        );
        assert_eq!(groups()[&MILL].worked(day(7), day(11)), 1400);
        assert_eq!(groups()[&MILL].worked(day(11), day(11)), 0);
    }

    #[test]
    fn a_group_without_hours_is_named_and_unknown_work_takes_no_time() {
        let mut none = groups();
        none.get_mut(&MILL).unwrap().week = [0; 7];
        let open = Step {
            work: Work::Open,
            start: None,
            begun: None,
            done: false,
        };
        let placement = place(
            &none,
            &[step(MILL, 100), open, step(LATHE, 800)],
            None,
            day(4),
            0,
        );
        assert_eq!(span(&placement), [None, None, Some((4, 4))]);
        assert!(placement.impossible);
    }
}
