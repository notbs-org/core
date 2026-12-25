//! How long a quotation is valid: through a whole day in the company's time zone.
use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use time::{OffsetDateTime, UtcOffset};

/// Where a day ends last on earth.
const ANYWHERE: &str = "Etc/GMT+12";

/// The time zone of the company, by the country of its address in the company profile. Where a
/// country has several, the one where the day ends last; where it is not known, the last one on
/// earth. So a quotation never ends before the day it shows does.
fn zone(country: Option<&str>) -> Option<TimeZone> {
    let name = match country.unwrap_or_default() {
        "AD" | "AL" | "AT" | "BA" | "BE" | "CH" | "CZ" | "DE" | "DK" | "FR" | "HR" | "HU"
        | "IT" | "LI" | "LU" | "MC" | "ME" | "MK" | "MT" | "NL" | "NO" | "PL" | "RS" | "SE"
        | "SI" | "SK" | "SM" | "VA" | "XK" => "Europe/Berlin",
        "BG" | "CY" | "EE" | "FI" | "GR" | "LT" | "LV" | "RO" | "UA" => "Europe/Athens",
        "GB" | "IE" => "Europe/London",
        "IS" => "Atlantic/Reykjavik",
        "ES" => "Atlantic/Canary",
        "PT" => "Atlantic/Azores",
        _ => ANYWHERE,
    };
    TimeZone::get(name).ok()
}

/// This moment on the clocks of the company; in UTC where its country is not known. An invoice
/// written just after midnight carries the date the person sees.
pub(crate) fn local(now: OffsetDateTime, country: Option<&str>) -> OffsetDateTime {
    let offset = || {
        let zone = zone(country).filter(|zone| zone.iana_name() != Some(ANYWHERE))?;
        let instant = Timestamp::from_second(now.unix_timestamp()).ok()?;
        UtcOffset::from_whole_seconds(zone.to_offset(instant).seconds()).ok()
    };
    offset().map_or(now, |offset| now.to_offset(offset))
}

/// The day a deadline falls on (a deadline at midnight ends the day before) and the moment that
/// day ends.
pub(crate) fn whole_day(
    until: OffsetDateTime,
    country: Option<&str>,
) -> Option<(String, OffsetDateTime)> {
    let last = Timestamp::from_second(until.unix_timestamp())
        .ok()?
        .checked_sub(1.second())
        .ok()?;
    let day = last.to_zoned_datetime(zone(country)?).date();
    Some((day.to_string(), end(day, country)?))
}

/// The moment `day` (`YYYY-MM-DD`) ends.
pub(crate) fn end_of(day: &str, country: Option<&str>) -> Option<OffsetDateTime> {
    end(day.parse().ok()?, country)
}

fn end(day: Date, country: Option<&str>) -> Option<OffsetDateTime> {
    let end = day
        .tomorrow()
        .ok()?
        .to_zoned_datetime(zone(country)?)
        .ok()?;
    OffsetDateTime::from_unix_timestamp(end.timestamp().as_second())
        .ok()?
        .checked_to_offset(UtcOffset::UTC)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::format_description::well_known::Rfc3339;

    #[test]
    fn just_after_midnight_it_is_already_the_next_day() {
        let now = OffsetDateTime::parse("2026-12-31T23:30:00Z", &Rfc3339).unwrap();
        for (country, seen) in [
            (Some("DE"), "2027-01-01T00:30:00+01:00"),
            (Some("GB"), "2026-12-31T23:30:00Z"),
            (Some("US"), "2026-12-31T23:30:00Z"),
            (None, "2026-12-31T23:30:00Z"),
        ] {
            assert_eq!(local(now, country).format(&Rfc3339).unwrap(), seen);
        }
    }

    #[test]
    fn a_deadline_is_the_end_of_a_whole_day() {
        for (country, until, day, end) in [
            // The end of a German day, in winter and in summer, stays what it is.
            (
                "DE",
                "2027-01-19T23:00:00Z",
                "2027-01-19",
                "2027-01-19T23:00:00Z",
            ),
            (
                "DE",
                "2027-07-19T22:00:00Z",
                "2027-07-19",
                "2027-07-19T22:00:00Z",
            ),
            // Any other time is extended to the end of the day it falls on.
            (
                "DE",
                "2027-01-20T17:00:00Z",
                "2027-01-20",
                "2027-01-20T23:00:00Z",
            ),
            (
                "DE",
                "2027-01-20T23:30:00Z",
                "2027-01-21",
                "2027-01-21T23:00:00Z",
            ),
            // The days the clocks change.
            (
                "DE",
                "2027-03-28T12:00:00Z",
                "2027-03-28",
                "2027-03-28T22:00:00Z",
            ),
            (
                "DE",
                "2027-10-31T12:00:00Z",
                "2027-10-31",
                "2027-10-31T23:00:00Z",
            ),
            (
                "GB",
                "2027-01-20T17:00:00Z",
                "2027-01-20",
                "2027-01-21T00:00:00Z",
            ),
            // Not known: the day has ended everywhere.
            (
                "US",
                "2027-01-20T17:00:00Z",
                "2027-01-20",
                "2027-01-21T12:00:00Z",
            ),
        ] {
            let until = OffsetDateTime::parse(until, &Rfc3339).unwrap();
            let (last, extended) = whole_day(until, Some(country)).unwrap();
            assert_eq!(last, day);
            assert_eq!(extended.format(&Rfc3339).unwrap(), end);
            assert!(extended >= until);
            assert_eq!(
                whole_day(extended, Some(country)).unwrap(),
                (last, extended)
            );
            assert_eq!(end_of(day, Some(country)), Some(extended));
        }
        assert_eq!(end_of("2027-02-30", Some("DE")), None);
        assert_eq!(end_of("tomorrow", None), None);
    }
}
