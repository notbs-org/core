//! When the steps of an order fall and how full that makes each machine group. Nothing here is
//! stored: it is worked out anew from the delivery dates, the open steps and the hours of the
//! groups. It does not move anything because a group is full; it shows where it gets tight and
//! which order will be too late because others are in front of it, and a person decides.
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
    /// So many machines stand still from a day through a day.
    pub standing: Vec<(Date, Date, i64)>,
}

impl Capacity {
    /// The usual hours of one machine on the weekday.
    fn usual(&self, day: Date) -> i64 {
        self.week[usize::from(day.weekday().number_days_from_monday())]
    }

    /// The machines that do not stand still on this day.
    fn running(&self, day: Date) -> i64 {
        let standing = (self.standing.iter())
            .filter(|(from, to, _)| (*from..=*to).contains(&day))
            .map(|(_, _, machines)| machines);
        (self.machines - standing.sum::<i64>()).max(0)
    }

    /// What one machine works on this day, in hundredths of an hour. Other hours from Wednesday
    /// to Tuesday leave a closed weekend closed; other hours for the Saturday alone open it.
    fn machine(&self, day: Date) -> i64 {
        if self.running(day) == 0 {
            return 0;
        }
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
            .map(|day| self.machine(day) * self.running(day))
            .sum()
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

/// The next working day.
pub(crate) fn next_working_day(day: Date) -> Date {
    working_days(day, 1)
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
    /// The days from `start` on, or up to it, that the work takes if nothing else is there.
    fn place(
        &self,
        groups: &BTreeMap<Uuid, Capacity>,
        start: Date,
        backwards: bool,
    ) -> Option<Placed> {
        self.place_between(groups, start, backwards, None)
    }

    /// The same in the hours that others leave free, which it then takes.
    fn place_between(
        &self,
        groups: &BTreeMap<Uuid, Capacity>,
        start: Date,
        backwards: bool,
        mut others: Option<&mut Taken>,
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
                    let others = others.as_ref().and_then(|own| own.get(&(*group, day)));
                    let free = capacity.machine(day) * capacity.running(day)
                        - others.copied().unwrap_or(0);
                    let today = capacity.machine(day).min(free).min(left);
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
                if let Some(others) = &mut others {
                    for (day, hours) in &taken {
                        *others.entry((*group, *day)).or_insert(0) += hours;
                    }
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

/// The hours that are taken of a group on a day.
type Taken = BTreeMap<(Uuid, Date), i64>;

impl Step {
    fn counts(&self) -> bool {
        !self.done && self.work != Work::Open
    }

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
/// a delivery date, starts today instead. `gap` working days are kept free between two steps while
/// there is time; what is already tight goes straight on to the next machine.
pub(crate) fn place(
    groups: &BTreeMap<Uuid, Capacity>,
    steps: &[Step],
    due: Option<Date>,
    today: Date,
    gap: i64,
) -> Placement {
    let mut latest = vec![None; steps.len()];
    if let Some(due) = due {
        let mut end = working_days(due, -1);
        for (index, step) in steps
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, step)| step.counts())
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
        if !step.counts() {
            placement.steps.push(None);
            continue;
        }
        let start = step.start.or(latest).unwrap_or(today).max(earliest);
        let placed = match step.begun {
            Some(begun) => step.goes_on(groups, begun, today),
            None => step.work.place(groups, start, false),
        };
        if let Some(placed) = &placed {
            earliest = earliest.max(next_working_day(placed.to));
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

/// The steps of an order in the queue at the machines.
pub(crate) struct Waiting<'a> {
    pub steps: &'a [Step],
    pub due: Option<Date>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Queued {
    /// The day the last step ends.
    pub ready: Date,
    /// The group where others in front cost it the most days.
    pub waits_at: Option<Uuid>,
}

/// When the orders are ready if every group takes first what is due first, and what began goes
/// on. What a person put on a day goes first there. An order that is due later uses the hours the
/// others leave free. The quotations follow at the end, each by itself, so that none of them moves
/// an order. `None` without a step to place.
pub(crate) fn queue(
    groups: &BTreeMap<Uuid, Capacity>,
    orders: &[Waiting<'_>],
    quotations: &[Waiting<'_>],
    today: Date,
) -> (Vec<Option<Queued>>, Vec<Option<Queued>>) {
    let mut taken = Taken::new();
    let mut turn: Vec<usize> = (0..orders.len()).collect();
    turn.sort_by_key(|index| {
        let own = &orders[*index];
        let set = (own.steps.iter())
            .any(|step| step.counts() && step.begun.is_none() && step.start.is_some());
        (!set, own.due.is_none(), own.due)
    });
    // What began holds its machine, whatever is due before it.
    let mut going = BTreeMap::new();
    for order in &turn {
        for (index, step) in orders[*order].steps.iter().enumerate() {
            if step.counts() && step.begun.is_some() && matches!(step.work, Work::Machine { .. }) {
                let placed = (step.work).place_between(groups, today, false, Some(&mut taken));
                going.insert((*order, index), placed);
            }
        }
    }
    let line_up =
        |own: &Waiting<'_>, going: &dyn Fn(usize) -> Option<Placed>, taken: &mut Taken| {
            let (mut earliest, mut ready) = (today, None);
            let mut longest = (0, None);
            for (index, step) in own.steps.iter().enumerate().filter(|(_, own)| own.counts()) {
                let start = step.start.unwrap_or(today).max(earliest);
                let (alone, placed) = match (step.begun, &step.work) {
                    (Some(_), Work::Machine { .. }) => {
                        (step.work.place(groups, today, false)?, going(index)?)
                    }
                    (Some(begun), _) => {
                        let placed = step.goes_on(groups, begun, today)?;
                        (placed.clone(), placed)
                    }
                    _ => (
                        step.work.place(groups, start, false)?,
                        (step.work).place_between(groups, start, false, Some(taken))?,
                    ),
                };
                let waits = (placed.to - alone.to).whole_days();
                if let Work::Machine { group, .. } = step.work
                    && waits > longest.0
                {
                    longest = (waits, Some(group));
                }
                earliest = earliest.max(next_working_day(placed.to));
                ready = ready.max(Some(placed.to));
            }
            Some(Queued {
                ready: ready?,
                waits_at: longest.1,
            })
        };
    let mut queued = vec![None; orders.len()];
    for order in turn {
        let begun = |index| going.get(&(order, index)).cloned().flatten();
        queued[order] = line_up(&orders[order], &begun, &mut taken);
    }
    let offered = (quotations.iter())
        .map(|own| line_up(own, &|_| None, &mut taken.clone()))
        .collect();
    (queued, offered)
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
            standing: Vec::new(),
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
    fn a_machine_that_stands_takes_its_hours_along() {
        let mut mill = groups()[&MILL].clone();
        mill.standing = vec![(day(4), day(5), 1)];
        assert_eq!(mill.between(day(4), day(8)), 2 * 3800 - 1600);
        // The other machine goes on; with both standing nobody works.
        assert_eq!(mill.worked(day(4), day(6)), 1600);
        mill.standing.push((day(5), day(5), 1));
        assert_eq!(mill.worked(day(4), day(6)), 800);
    }

    #[test]
    fn the_days_between_two_steps_make_no_order_late() {
        let steps = [step(LATHE, 800), step(MILL, 800)];
        // Time enough: a working day stays free between them.
        let roomy = place(&groups(), &steps, Some(day(9)), day(4), 1);
        assert_eq!(span(&roomy), [Some((5, 5)), Some((7, 7))]);
        // Tight: the part goes straight on to the next machine, and that is in time.
        let tight = place(&groups(), &steps, Some(day(6)), day(4), 1);
        assert_eq!(span(&tight), [Some((4, 4)), Some((5, 5))]);
        assert!(!tight.late);
    }

    #[test]
    fn what_is_due_first_goes_first_and_the_rest_fills_the_gaps() {
        let ready = |orders: &[(&[Step], Option<u8>)]| -> Vec<_> {
            let orders: Vec<_> = (orders.iter())
                .map(|(steps, due)| Waiting {
                    steps,
                    due: due.map(day),
                })
                .collect();
            let (queued, _) = queue(&groups(), &orders, &[], day(4));
            (queued.into_iter())
                .map(|own| own.map(|own| (own.ready.day(), own.waits_at)))
                .collect()
        };
        let long = [step(LATHE, 1600)];
        let short = [step(LATHE, 800)];
        // Milling first: the lathe is free on Monday, and a later order uses that.
        let behind = [step(MILL, 800), step(LATHE, 1600)];
        assert_eq!(
            ready(&[(&short, None), (&behind, Some(8)), (&long, Some(12))]),
            [
                Some((11, Some(LATHE))),
                Some((6, None)),
                Some((7, Some(LATHE)))
            ]
        );
        // What began goes on, also when something else is due before.
        let mut begun = [step(LATHE, 800)];
        begun[0].begun = Some(day(4));
        assert_eq!(
            ready(&[(&short, Some(5)), (&begun, None)]),
            [Some((5, Some(LATHE))), Some((4, None))]
        );
        // Two mills: two orders side by side, but one order does not use both.
        let mill = [step(MILL, 1600)];
        assert_eq!(
            ready(&[(&mill, Some(8)), (&mill, Some(8)), (&mill, Some(8))]),
            [Some((5, None)), Some((5, None)), Some((7, Some(MILL)))]
        );
        let mut done = [step(LATHE, 800)];
        done[0].done = true;
        assert_eq!(ready(&[(&done, Some(8))]), [None]);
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
