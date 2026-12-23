//! The clock the user interface reads, instead of the system's.
//!
//! Two things on screen come from the clock rather than from mail: the date
//! column of the message list, which drops the year for anything sent this
//! year, and the throbbers that count the seconds a background operation has
//! been running.  Both are why the same application state renders differently
//! at different moments, which is precisely what a snapshot test -- or a demo
//! recording that should look the same next year -- cannot have.
//!
//! [`freeze`] holds the clock still for the calling thread.  It exists only in
//! builds that can want it, the tests and the `recorder` feature; everywhere
//! else [`frozen`] is a function returning `None` and the branch folds away.

use std::time::{Duration, Instant};
use time::{OffsetDateTime, UtcOffset};

/// What the interface calls "now".
pub(crate) fn now_utc() -> OffsetDateTime {
    frozen().map_or_else(OffsetDateTime::now_utc, |(now, _)| now)
}

/// `time` where the user is, with the daylight saving rules of that date.
///
/// UTC while the clock is frozen: a snapshot has to look the same wherever it
/// is taken.
pub(crate) fn to_local(time: OffsetDateTime) -> OffsetDateTime {
    if frozen().is_some() {
        return time.to_offset(UtcOffset::UTC);
    }
    to_zone(time, &chrono::Local)
}

fn to_zone<Tz: chrono::TimeZone>(time: OffsetDateTime, zone: &Tz) -> OffsetDateTime {
    use chrono::Offset;

    let offset = chrono::DateTime::from_timestamp(time.unix_timestamp(), 0)
        .map(|utc| zone.offset_from_utc_datetime(&utc.naive_utc()).fix())
        .and_then(|offset| UtcOffset::from_whole_seconds(offset.local_minus_utc()).ok())
        .unwrap_or(UtcOffset::UTC);
    // `None` at the very ends of the calendar, where there is no local time.
    time.checked_to_offset(offset).unwrap_or(time)
}

/// How long ago `since` was.
pub(crate) fn elapsed(since: Instant) -> Duration {
    frozen().map_or_else(|| since.elapsed(), |(_, elapsed)| elapsed)
}

/// Nothing is ever frozen in a normal build.
#[cfg(not(any(test, feature = "recorder")))]
fn frozen() -> Option<(OffsetDateTime, Duration)> {
    None
}

#[cfg(any(test, feature = "recorder"))]
thread_local! {
    /// Wall-clock reading and operation age this thread reports, if frozen.
    static FROZEN: std::cell::Cell<Option<(OffsetDateTime, Duration)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "recorder"))]
fn frozen() -> Option<(OffsetDateTime, Duration)> {
    FROZEN.with(|frozen| frozen.get())
}

/// Hold time still on this thread: [`now_utc`] answers `now`, and every
/// operation reports `elapsed` as its age however long it has really been
/// running.
///
/// A single age for everything is coarse, but the age is only ever rendered as
/// a throbber frame and a tenth-of-a-second counter, and a caller that wants to
/// see a different one just freezes the clock again before drawing.  Per thread
/// rather than per process, so tests running next to each other -- `cargo test`
/// gives each its own thread -- cannot disturb one another.
///
/// Unused in a `recorder` build of the binary: what calls it there is the demo
/// example, which compiles this module into itself.
#[cfg(any(test, feature = "recorder"))]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn freeze(now: OffsetDateTime, elapsed: Duration) {
    FROZEN.with(|frozen| frozen.set(Some((now, elapsed))));
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, FixedOffset, NaiveDate, NaiveDateTime, TimeZone};

    /// Central European time, near enough: summer time from April to October.
    #[derive(Clone)]
    struct Cet;

    impl Cet {
        fn offset(date: NaiveDate) -> FixedOffset {
            let hours = if (4..=10).contains(&date.month()) {
                2
            } else {
                1
            };
            FixedOffset::east_opt(hours * 3600).expect("a valid offset")
        }
    }

    impl TimeZone for Cet {
        type Offset = FixedOffset;

        fn from_offset(_: &FixedOffset) -> Self {
            Cet
        }

        fn offset_from_local_date(&self, date: &NaiveDate) -> chrono::MappedLocalTime<FixedOffset> {
            chrono::MappedLocalTime::Single(Self::offset(*date))
        }

        fn offset_from_local_datetime(
            &self,
            local: &NaiveDateTime,
        ) -> chrono::MappedLocalTime<FixedOffset> {
            chrono::MappedLocalTime::Single(Self::offset(local.date()))
        }

        fn offset_from_utc_date(&self, date: &NaiveDate) -> FixedOffset {
            Self::offset(*date)
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            Self::offset(utc.date())
        }
    }

    #[test]
    fn the_offset_is_the_one_of_the_date_and_not_of_today() {
        let local = |time| to_zone(time, &Cet).to_string();
        assert_eq!(
            local(time::macros::datetime!(2026-01-15 23:30 UTC)),
            "2026-01-16 0:30:00.0 +01:00:00"
        );
        assert_eq!(
            local(time::macros::datetime!(2026-07-15 23:30 UTC)),
            "2026-07-16 1:30:00.0 +02:00:00"
        );
    }

    /// The same moment, whatever zone the machine is in.
    #[test]
    fn local_time_is_the_time_the_system_says_it_is() {
        for time in [
            time::macros::datetime!(2026-01-15 23:30 UTC),
            time::macros::datetime!(2026-07-15 23:30 UTC),
        ] {
            let expected = chrono::Local
                .timestamp_opt(time.unix_timestamp(), 0)
                .unwrap()
                .format("%Y-%m-%d %H:%M")
                .to_string();
            let local = to_local(time);
            assert_eq!(local, time);
            assert_eq!(
                format!(
                    "{:04}-{:02}-{:02} {:02}:{:02}",
                    local.year(),
                    local.month() as u8,
                    local.day(),
                    local.hour(),
                    local.minute()
                ),
                expected
            );
        }

        freeze(
            time::macros::datetime!(2026-02-01 12:00 UTC),
            Duration::ZERO,
        );
        assert!(
            to_local(time::macros::datetime!(2026-07-15 23:30 +5))
                .offset()
                .is_utc()
        );
    }
}
