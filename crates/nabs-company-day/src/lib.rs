//! Which day it is for a company: papers and reminders go by its clocks, not by UTC.
use jiff::{Timestamp, tz::TimeZone};
use time::{Date, OffsetDateTime, UtcOffset};

/// Where a day ends last on earth.
const ANYWHERE: &str = "Etc/GMT+12";

/// The time zone of the company, by the country of its address in the company profile. Where a
/// country has several, the one where the day ends last; where it is not known, the last one on
/// earth. So a quotation never ends before the day it shows does.
#[must_use]
pub fn zone(country: Option<&str>) -> Option<TimeZone> {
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
#[must_use]
pub fn local(now: OffsetDateTime, country: Option<&str>) -> OffsetDateTime {
    let offset = || {
        let zone = zone(country).filter(|zone| zone.iana_name() != Some(ANYWHERE))?;
        let instant = Timestamp::from_second(now.unix_timestamp()).ok()?;
        UtcOffset::from_whole_seconds(zone.to_offset(instant).seconds()).ok()
    };
    offset().map_or(now, |offset| now.to_offset(offset))
}

/// The day it is at this moment where the company's country is not at hand: by German clocks.
#[must_use]
pub fn day(now: OffsetDateTime) -> Date {
    local(now, Some("DE")).date()
}

/// [`day`] of right now.
#[must_use]
pub fn today() -> Date {
    day(OffsetDateTime::now_utc())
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
        assert_eq!(day(now).to_string(), "2027-01-01");
    }
}
