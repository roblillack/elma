//! Invitations: the event in a `text/calendar` part (RFC 5545), as far as it
//! takes to show it.
//!
//! Times come with the name of a time zone, whose rules the sender includes in
//! a `VTIMEZONE`.  Those rules are what counts here: the names are only a
//! convention, and Outlook has a set of its own.  A time in a zone without
//! rules is shown as it is written, along with that name.

use crate::clock;
use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset, Weekday};

/// The event a message is about.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Invitation {
    pub(crate) kind: InvitationKind,
    pub(crate) title: String,
    pub(crate) when: String,
    pub(crate) repeats: Option<String>,
    pub(crate) place: String,
    pub(crate) organizer: Option<String>,
    pub(crate) participants: Vec<String>,
    /// The answer the message is about: that of the sender in a reply, and
    /// otherwise the user's own.
    pub(crate) answer: Option<Answer>,
    pub(crate) description: String,
    /// How many more events the message has.
    pub(crate) others: usize,
}

/// What the sender wants with the event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum InvitationKind {
    #[default]
    Event,
    Invitation,
    Canceled,
    /// A participant's answer.
    Reply,
    /// A participant's proposal for another time.
    Counter,
}

/// What a participant said to an invitation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Accepted,
    Declined,
    Tentative,
}

impl InvitationKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Event => "Event",
            Self::Invitation => "Invitation",
            Self::Canceled => "Canceled event",
            Self::Reply => "Reply to an invitation",
            Self::Counter => "Proposal for another time",
        }
    }
}

/// The first event in `source`, or `None` if there is none.  The user is the
/// participant with one of `own_addresses`.
pub(crate) fn parse(source: &str, own_addresses: &[String]) -> Option<Invitation> {
    let calendar = Component::parse(source);
    let calendars: Vec<_> = calendar.all("VCALENDAR").collect();
    let zones: Vec<_> = calendars
        .iter()
        .flat_map(|calendar| calendar.all("VTIMEZONE"))
        .filter_map(Zone::new)
        .collect();
    let events: Vec<_> = calendars
        .iter()
        .flat_map(|calendar| calendar.all("VEVENT"))
        .collect();
    // An event with a recurrence id is an exception to one that repeats.
    let event = events
        .iter()
        .find(|event| event.property("RECURRENCE-ID").is_none())
        .or(events.first())?;

    let method = calendars
        .iter()
        .find_map(|calendar| calendar.property("METHOD"))
        .map(|method| method.value.to_ascii_uppercase());
    let canceled = event
        .property("STATUS")
        .is_some_and(|status| status.value.eq_ignore_ascii_case("CANCELLED"));
    let kind = match method.as_deref() {
        Some("CANCEL") => InvitationKind::Canceled,
        _ if canceled => InvitationKind::Canceled,
        Some("REQUEST") => InvitationKind::Invitation,
        Some("REPLY") => InvitationKind::Reply,
        Some("COUNTER") => InvitationKind::Counter,
        _ => InvitationKind::Event,
    };

    let start = event
        .property("DTSTART")
        .and_then(|property| Moment::new(property, &zones));
    let end = event
        .property("DTEND")
        .and_then(|property| Moment::new(property, &zones))
        .or_else(|| {
            let duration = parse_duration(&event.property("DURATION")?.value)?;
            start.as_ref()?.plus(duration)
        });

    let mut attendees = event
        .properties
        .iter()
        .filter(|property| property.name == "ATTENDEE");
    let answer = match kind {
        // Whatever was said to it no longer matters.
        InvitationKind::Canceled => None,
        InvitationKind::Reply | InvitationKind::Counter => attendees.next(),
        InvitationKind::Event | InvitationKind::Invitation => attendees.find(|attendee| {
            own_addresses
                .iter()
                .any(|own| own.trim().eq_ignore_ascii_case(attendee.address()))
        }),
    }
    .and_then(Property::answer);

    Some(Invitation {
        kind,
        title: event.text("SUMMARY"),
        when: start
            .map(|start| describe_time(&start, end.as_ref()))
            .unwrap_or_default(),
        repeats: event
            .property("RRULE")
            .and_then(|rule| describe_rule(&rule.value)),
        place: event.text("LOCATION"),
        organizer: event.property("ORGANIZER").map(Property::person),
        participants: event
            .properties
            .iter()
            .filter(|property| property.name == "ATTENDEE")
            .map(Property::participant)
            .collect(),
        answer,
        description: event
            .property("DESCRIPTION")
            .map(|property| unescape(&property.value))
            .unwrap_or_default(),
        others: events
            .iter()
            .filter(|other| {
                other.property("UID").map(|uid| &uid.value)
                    != event.property("UID").map(|uid| &uid.value)
            })
            .count(),
    })
}

/// What is between a `BEGIN` and its `END`.
#[derive(Debug, Default)]
struct Component {
    name: String,
    properties: Vec<Property>,
    components: Vec<Component>,
}

/// `NAME;PARAMETER=value:value`, names in capitals.
#[derive(Debug)]
struct Property {
    name: String,
    parameters: Vec<(String, String)>,
    value: String,
}

impl Component {
    /// Everything in `source`, in a component without a name.
    ///
    /// Lines that make no sense are skipped, and what is left open at the end
    /// is closed: a mangled invitation still says more than none.
    fn parse(source: &str) -> Self {
        /// Real calendars nest three deep.
        const MAX_DEPTH: usize = 16;

        let mut open = vec![Self::default()];
        for line in unfold(source) {
            let Some(property) = Property::parse(&line) else {
                continue;
            };
            match property.name.as_str() {
                "BEGIN" if open.len() < MAX_DEPTH => open.push(Self {
                    name: property.value.trim().to_ascii_uppercase(),
                    ..Self::default()
                }),
                "END" => Self::close(&mut open),
                _ => {
                    if let Some(component) = open.last_mut() {
                        component.properties.push(property);
                    }
                }
            }
        }
        while open.len() > 1 {
            Self::close(&mut open);
        }
        open.pop().unwrap_or_default()
    }

    /// Put the innermost open component into the one around it.
    fn close(open: &mut Vec<Self>) {
        if open.len() > 1
            && let Some(done) = open.pop()
            && let Some(parent) = open.last_mut()
        {
            parent.components.push(done);
        }
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> {
        self.components
            .iter()
            .filter(move |component| component.name == name)
    }

    fn property(&self, name: &str) -> Option<&Property> {
        self.properties
            .iter()
            .find(|property| property.name == name)
    }

    /// A text property on a single line.
    fn text(&self, name: &str) -> String {
        self.property(name)
            .map(|property| single_line(&unescape(&property.value)))
            .unwrap_or_default()
    }
}

impl Property {
    fn parse(line: &str) -> Option<Self> {
        let (head, value) = split_unquoted(line, ':')?;
        let mut parts = Vec::new();
        let mut rest = head;
        while let Some((part, more)) = split_unquoted(rest, ';') {
            parts.push(part);
            rest = more;
        }
        parts.push(rest);
        let mut parts = parts.into_iter();
        let name = parts.next()?.trim().to_ascii_uppercase();
        let parameters = parts
            .filter_map(|part| part.split_once('='))
            .map(|(name, value)| (name.to_ascii_uppercase(), value.replace('"', "")))
            .collect();
        (!name.is_empty()).then(|| Self {
            name,
            parameters,
            value: value.to_string(),
        })
    }

    fn parameter(&self, name: &str) -> Option<&str> {
        self.parameters
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.as_str())
    }

    /// The address of the person this names.
    fn address(&self) -> &str {
        let value = self.value.trim();
        match value.get(..7) {
            Some(scheme) if scheme.eq_ignore_ascii_case("mailto:") => value[7..].trim(),
            _ => value,
        }
    }

    /// The person this names, as `Name <address>`.
    fn person(&self) -> String {
        let address = self.address();
        match self.parameter("CN").map(str::trim) {
            Some(name) if !name.is_empty() && name != address => {
                single_line(&format!("{name} <{address}>"))
            }
            _ => single_line(address),
        }
    }

    fn answer(&self) -> Option<Answer> {
        match self.parameter("PARTSTAT")?.to_ascii_uppercase().as_str() {
            "ACCEPTED" => Some(Answer::Accepted),
            "DECLINED" => Some(Answer::Declined),
            "TENTATIVE" => Some(Answer::Tentative),
            _ => None,
        }
    }

    fn participant(&self) -> String {
        let status = self.parameter("PARTSTAT").unwrap_or_default();
        let answer = match status.to_ascii_uppercase().as_str() {
            "ACCEPTED" => " (accepted)",
            "DECLINED" => " (declined)",
            "TENTATIVE" => " (tentative)",
            "DELEGATED" => " (delegated)",
            _ => "",
        };
        format!("{}{answer}", self.person())
    }
}

/// The lines of `source`, each put back together from those it was folded into.
fn unfold(source: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in source.lines() {
        match (line.strip_prefix([' ', '\t']), lines.last_mut()) {
            (Some(more), Some(last)) => last.push_str(more),
            _ => lines.push(line.to_string()),
        }
    }
    lines
}

/// Split at the first `separator` outside of quotes.
fn split_unquoted(text: &str, separator: char) -> Option<(&str, &str)> {
    let mut quoted = false;
    let at = text.char_indices().find_map(|(index, ch)| {
        if ch == '"' {
            quoted = !quoted;
        }
        (ch == separator && !quoted).then_some(index)
    })?;
    Some((&text[..at], &text[at + separator.len_utf8()..]))
}

fn unescape(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('n' | 'N') => text.push('\n'),
                Some(other) => text.push(other),
                None => text.push('\\'),
            },
            // Nothing a terminal would act on.
            ch if ch.is_control() && ch != '\n' => text.push(' '),
            ch => text.push(ch),
        }
    }
    text.trim().to_string()
}

fn single_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// When something starts or ends.
#[derive(Clone, Debug, PartialEq)]
enum Moment {
    /// All of a day.
    Day(Date),
    Exact(OffsetDateTime),
    /// A time on the clock of wherever this is, or of a zone known by nothing
    /// but its name.
    Wall(PrimitiveDateTime, Option<String>),
}

impl Moment {
    fn new(property: &Property, zones: &[Zone]) -> Option<Self> {
        let value = property.value.trim();
        let Some((date, time)) = value.split_once(['T', 't']) else {
            return parse_date(value).map(Self::Day);
        };
        let local = PrimitiveDateTime::new(parse_date(date)?, parse_time(time)?);
        if time.ends_with(['Z', 'z']) {
            return Some(Self::Exact(local.assume_utc()));
        }
        let Some(name) = property.parameter("TZID") else {
            return Some(Self::Wall(local, None));
        };
        Some(match zones.iter().find(|zone| zone.name == name) {
            Some(zone) => Self::Exact(local.assume_offset(zone.offset_at(local))),
            None if name.eq_ignore_ascii_case("UTC") => Self::Exact(local.assume_utc()),
            None => Self::Wall(local, Some(single_line(name))),
        })
    }

    fn plus(&self, duration: Duration) -> Option<Self> {
        Some(match self {
            Self::Day(day) => Self::Day(day.checked_add(duration)?),
            Self::Exact(time) => Self::Exact(time.checked_add(duration)?),
            Self::Wall(time, zone) => Self::Wall(time.checked_add(duration)?, zone.clone()),
        })
    }

    /// The date and time to show, on the clock of the user if possible.
    fn shown(&self) -> (Date, Option<Time>) {
        match self {
            Self::Day(day) => (*day, None),
            Self::Exact(time) => {
                let local = clock::to_local(*time);
                (local.date(), Some(local.time()))
            }
            Self::Wall(time, _) => (time.date(), Some(time.time())),
        }
    }
}

/// The rules of a time zone.
struct Zone {
    name: String,
    periods: Vec<ZonePeriod>,
}

/// Standard or summer time.
struct ZonePeriod {
    /// When it first applied, on the clock before the change.
    start: PrimitiveDateTime,
    before: UtcOffset,
    offset: UtcOffset,
    /// When in the year it applies again: the month, and which of the
    /// weekdays in it.  Without one, it applies only from `start`.
    yearly: Option<(Month, i8, Weekday)>,
    until: Option<Date>,
}

impl Zone {
    fn new(component: &Component) -> Option<Self> {
        let name = component.property("TZID")?.value.trim().to_string();
        let periods: Vec<_> = component
            .components
            .iter()
            .filter_map(ZonePeriod::new)
            .collect();
        (!periods.is_empty()).then_some(Self { name, periods })
    }

    /// The offset in force at `local`: that of the latest change before it.
    fn offset_at(&self, local: PrimitiveDateTime) -> UtcOffset {
        let latest = self
            .periods
            .iter()
            .filter_map(|period| Some((period.last_change(local)?, period.offset)))
            .max_by_key(|(change, _)| *change);
        match latest {
            Some((_, offset)) => offset,
            // Before any change on record: what the first of them changed.
            None => self
                .periods
                .iter()
                .min_by_key(|period| period.start)
                .map_or(UtcOffset::UTC, |period| period.before),
        }
    }
}

impl ZonePeriod {
    fn new(component: &Component) -> Option<Self> {
        let value = |name: &str| component.property(name).map(|property| &property.value[..]);
        let (date, time) = value("DTSTART")?.trim().split_once('T')?;
        let start = PrimitiveDateTime::new(parse_date(date)?, parse_time(time)?);
        let rule = value("RRULE").unwrap_or_default();
        let yearly = (rule_part(rule, "FREQ") == Some("YEARLY"))
            .then(|| {
                let month: u8 = rule_part(rule, "BYMONTH")?.parse().ok()?;
                let (nth, day) = parse_weekday(rule_part(rule, "BYDAY")?)?;
                Some((Month::try_from(month).ok()?, nth?, day))
            })
            .flatten();
        Some(Self {
            start,
            before: parse_offset(value("TZOFFSETFROM")?)?,
            offset: parse_offset(value("TZOFFSETTO")?)?,
            yearly,
            until: rule_part(rule, "UNTIL").and_then(|until| parse_date(until.get(..8)?)),
        })
    }

    /// The last time this period began before `local`.
    fn last_change(&self, local: PrimitiveDateTime) -> Option<PrimitiveDateTime> {
        if local < self.start {
            return None;
        }
        let Some((month, nth, day)) = self.yearly else {
            return Some(self.start);
        };
        let last_year = match self.until {
            Some(until) => until.year().min(local.year()),
            None => local.year(),
        };
        [last_year, last_year - 1]
            .into_iter()
            .filter_map(|year| nth_weekday(year, month, nth, day))
            .map(|date| PrimitiveDateTime::new(date, self.start.time()))
            .find(|change| {
                *change <= local && self.until.is_none_or(|until| change.date() <= until)
            })
            .filter(|change| *change >= self.start)
            .or(Some(self.start))
    }
}

/// The `nth` weekday of a month, counted from its end if negative.
fn nth_weekday(year: i32, month: Month, nth: i8, day: Weekday) -> Option<Date> {
    let days = i16::from(month.length(year));
    let first = Date::from_calendar_date(year, month, 1).ok()?.weekday();
    let ahead = |from: Weekday, to: Weekday| {
        (i16::from(to.number_days_from_monday()) - i16::from(from.number_days_from_monday()))
            .rem_euclid(7)
    };
    let date = if nth > 0 {
        1 + ahead(first, day) + 7 * (i16::from(nth) - 1)
    } else if nth < 0 {
        let last = Date::from_calendar_date(year, month, month.length(year))
            .ok()?
            .weekday();
        days - ahead(day, last) + 7 * (i16::from(nth) + 1)
    } else {
        return None;
    };
    Date::from_calendar_date(year, month, u8::try_from(date).ok()?).ok()
}

fn digits<T: std::str::FromStr>(text: &str, range: std::ops::Range<usize>) -> Option<T> {
    let digits = text.get(range)?;
    digits
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| digits.parse().ok())?
}

/// `20260314`
fn parse_date(text: &str) -> Option<Date> {
    let month: u8 = digits(text, 4..6)?;
    Date::from_calendar_date(
        digits(text, 0..4)?,
        Month::try_from(month).ok()?,
        digits(text, 6..8)?,
    )
    .ok()
}

/// `081500`, with or without a `Z`
fn parse_time(text: &str) -> Option<Time> {
    // A leap second is as good as the one before it.
    let second: u8 = digits(text, 4..6).unwrap_or(0);
    Time::from_hms(digits(text, 0..2)?, digits(text, 2..4)?, second.min(59)).ok()
}

/// `+0100`
fn parse_offset(text: &str) -> Option<UtcOffset> {
    let text = text.trim();
    let sign = match text.get(..1)? {
        "+" => 1,
        "-" => -1,
        _ => return None,
    };
    let hours: i8 = digits(text, 1..3)?;
    let minutes: i8 = digits(text, 3..5)?;
    let seconds: i8 = digits(text, 5..7).unwrap_or(0);
    UtcOffset::from_hms(sign * hours, sign * minutes, sign * seconds).ok()
}

/// `PT1H30M`, `P1D`, `P2W`
fn parse_duration(text: &str) -> Option<Duration> {
    let text = text.trim().trim_start_matches('+').strip_prefix('P')?;
    let mut total = Duration::ZERO;
    let mut number = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            number.push(ch);
            continue;
        }
        if ch == 'T' {
            continue;
        }
        let count: i32 = std::mem::take(&mut number).parse().ok()?;
        let unit = match ch {
            'W' => Duration::WEEK,
            'D' => Duration::DAY,
            'H' => Duration::HOUR,
            'M' => Duration::MINUTE,
            'S' => Duration::SECOND,
            _ => return None,
        };
        total = total.checked_add(unit.checked_mul(count)?)?;
    }
    Some(total)
}

/// `MO`, or with a number in front the `nth` of the month.
fn parse_weekday(text: &str) -> Option<(Option<i8>, Weekday)> {
    let at = text.len().checked_sub(2)?;
    let day = match text.get(at..)? {
        "MO" => Weekday::Monday,
        "TU" => Weekday::Tuesday,
        "WE" => Weekday::Wednesday,
        "TH" => Weekday::Thursday,
        "FR" => Weekday::Friday,
        "SA" => Weekday::Saturday,
        "SU" => Weekday::Sunday,
        _ => return None,
    };
    let nth = match text[..at].trim_start_matches('+') {
        "" => None,
        nth => Some(nth.parse().ok()?),
    };
    Some((nth, day))
}

/// A part of a rule such as `FREQ=WEEKLY;BYDAY=MO`.
fn rule_part<'a>(rule: &'a str, name: &str) -> Option<&'a str> {
    rule.split(';')
        .filter_map(|part| part.split_once('='))
        .find(|(known, _)| known.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

/// `Every 2 weeks on Mon and Wed, 10 times`
fn describe_rule(rule: &str) -> Option<String> {
    let unit = match rule_part(rule, "FREQ")?.to_ascii_uppercase().as_str() {
        "HOURLY" => "hour",
        "DAILY" => "day",
        "WEEKLY" => "week",
        "MONTHLY" => "month",
        "YEARLY" => "year",
        _ => return None,
    };
    let interval: u32 = rule_part(rule, "INTERVAL")
        .and_then(|interval| interval.parse().ok())
        .unwrap_or(1);
    let mut text = match interval {
        0 | 1 => format!("Every {unit}"),
        _ => format!("Every {interval} {unit}s"),
    };

    let days: Vec<_> = rule_part(rule, "BYDAY")
        .unwrap_or_default()
        .split(',')
        .filter_map(parse_weekday)
        .map(|(nth, day)| {
            let day = &day.to_string()[..3];
            match nth {
                None => day.to_string(),
                Some(1) => format!("the 1st {day}"),
                Some(2) => format!("the 2nd {day}"),
                Some(3) => format!("the 3rd {day}"),
                Some(-1) => format!("the last {day}"),
                Some(nth) if nth > 0 => format!("the {nth}th {day}"),
                Some(nth) => format!("the {}. to last {day}", nth.unsigned_abs()),
            }
        })
        .collect();
    if let Some((last, others)) = days.split_last() {
        text.push_str(" on ");
        if !others.is_empty() {
            text.push_str(&others.join(", "));
            text.push_str(" and ");
        }
        text.push_str(last);
    }

    let until = rule_part(rule, "UNTIL").and_then(|until| parse_date(until.get(..8)?));
    if let Some(until) = until {
        text.push_str(&format!(" until {}", describe_date(until)));
    } else if let Some(count) = rule_part(rule, "COUNT").and_then(|n| n.parse::<u32>().ok()) {
        text.push_str(&format!(", {count} times"));
    }
    Some(text)
}

/// `Mon, 16 Mar 2026`
fn describe_date(date: Date) -> String {
    format!(
        "{:.3}, {} {:.3} {}",
        date.weekday().to_string(),
        date.day(),
        date.month().to_string(),
        date.year()
    )
}

fn describe_time(start: &Moment, end: Option<&Moment>) -> String {
    let (start_date, start_time) = start.shown();
    let clock = |time: Time| format!("{:02}:{:02}", time.hour(), time.minute());
    let mut text = describe_date(start_date);

    let Some(start_time) = start_time else {
        // The end is the day after the last one.
        let last = end
            .and_then(|end| end.shown().0.previous_day())
            .filter(|last| *last > start_date);
        if let Some(last) = last {
            text.push_str(&format!(" – {}", describe_date(last)));
        }
        return text;
    };

    text.push_str(&format!(", {}", clock(start_time)));
    if let Some((end_date, Some(end_time))) = end.map(Moment::shown)
        && (end_date, end_time) > (start_date, start_time)
    {
        text.push_str(" – ");
        if end_date != start_date {
            text.push_str(&format!("{}, ", describe_date(end_date)));
        }
        text.push_str(&clock(end_time));
    }
    if let Moment::Wall(_, Some(zone)) = start {
        text.push_str(&format!(" ({zone})"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{date, datetime};

    const BERLIN: &str = "BEGIN:VTIMEZONE\r\nTZID:W. Europe Standard Time\r\n\
        BEGIN:STANDARD\r\nDTSTART:16010101T030000\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\n\
        RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=-1SU;BYMONTH=10\r\nEND:STANDARD\r\n\
        BEGIN:DAYLIGHT\r\nDTSTART:16010101T020000\r\nTZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\n\
        RRULE:FREQ=YEARLY;INTERVAL=1;BYDAY=-1SU;BYMONTH=3\r\nEND:DAYLIGHT\r\n\
        END:VTIMEZONE\r\n";

    fn calendar(method: &str, event: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\r\nMETHOD:{method}\r\n{BERLIN}\
             BEGIN:VEVENT\r\nUID:1\r\n{event}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    }

    fn parse_for_rob(source: &str) -> Option<Invitation> {
        parse(source, &["rob@example.com".to_string()])
    }

    /// When an event is, for someone whose clock shows UTC.
    fn when(times: &str) -> String {
        clock::freeze(datetime!(2026-03-14 09:00 UTC), std::time::Duration::ZERO);
        parse_for_rob(&calendar("REQUEST", times))
            .expect("an event")
            .when
    }

    #[test]
    fn an_invitation_is_read_with_its_people() {
        let invitation = parse_for_rob(&calendar(
            "REQUEST",
            "SUMMARY:Planning\\, part 2\r\n\
             LOCATION:Room 3\\nBuilding B\r\n\
             DESCRIPTION:Bring notes.\\n\\nSee you\\; soon\r\n\
             ORGANIZER;CN=\"Lovelace, Ada: CTO\":mailto:ada@example.com\r\n\
             ATTENDEE;PARTSTAT=ACCEPTED;CN=Bob:MAILTO:bob@exam\r\n ple.com\r\n\
             ATTENDEE;PARTSTAT=NEEDS-ACTION;CN=carol@example.com:mailto:carol@example.com\r\n\
             BEGIN:VALARM\r\nDESCRIPTION:Reminder\r\nEND:VALARM",
        ))
        .expect("an event");
        assert_eq!(invitation.kind, InvitationKind::Invitation);
        assert_eq!(invitation.title, "Planning, part 2");
        assert_eq!(invitation.place, "Room 3, Building B");
        assert_eq!(invitation.description, "Bring notes.\n\nSee you; soon");
        assert_eq!(
            invitation.organizer.as_deref(),
            Some("Lovelace, Ada: CTO <ada@example.com>")
        );
        assert_eq!(
            invitation.participants,
            ["Bob <bob@example.com> (accepted)", "carol@example.com"]
        );
    }

    #[test]
    fn times_are_shown_on_the_clock_of_the_user() {
        assert_eq!(
            when(
                "DTSTART;TZID=W. Europe Standard Time:20260316T100000\r\n\
                 DTEND;TZID=W. Europe Standard Time:20260316T113000"
            ),
            "Mon, 16 Mar 2026, 09:00 – 10:30"
        );
        // Summer time.
        assert_eq!(
            when("DTSTART;TZID=\"W. Europe Standard Time\":20260706T100000\r\nDURATION:PT45M"),
            "Mon, 6 Jul 2026, 08:00 – 08:45"
        );
        assert_eq!(
            when("DTSTART:20260316T230000Z\r\nDTEND:20260317T010000Z"),
            "Mon, 16 Mar 2026, 23:00 – Tue, 17 Mar 2026, 01:00"
        );
        assert_eq!(
            when("DTSTART;TZID=Mars/Olympus:20260316T100000"),
            "Mon, 16 Mar 2026, 10:00 (Mars/Olympus)"
        );
    }

    #[test]
    fn whole_days_are_shown_without_a_time() {
        assert_eq!(
            when("DTSTART;VALUE=DATE:20260316\r\nDTEND;VALUE=DATE:20260317"),
            "Mon, 16 Mar 2026"
        );
        assert_eq!(
            when("DTSTART;VALUE=DATE:20260316\r\nDTEND;VALUE=DATE:20260319"),
            "Mon, 16 Mar 2026 – Wed, 18 Mar 2026"
        );
    }

    #[test]
    fn the_offset_changes_on_the_day_the_rules_say() {
        let source = calendar("REQUEST", "SUMMARY:x");
        let root = Component::parse(&source);
        let zone = root
            .all("VCALENDAR")
            .flat_map(|calendar| calendar.all("VTIMEZONE"))
            .find_map(Zone::new)
            .expect("a zone");
        for (local, hours) in [
            (datetime!(2026-01-01 12:00), 1),
            (datetime!(2026-03-29 01:59), 1),
            (datetime!(2026-03-29 03:00), 2),
            (datetime!(2026-10-25 01:59), 2),
            (datetime!(2026-10-25 03:00), 1),
            (datetime!(2026-12-31 12:00), 1),
        ] {
            assert_eq!(zone.offset_at(local).whole_hours(), hours, "{local}");
        }
    }

    #[test]
    fn weekdays_are_counted_from_either_end_of_a_month() {
        for (nth, day, expected) in [
            (1, Weekday::Sunday, Some(date!(2026 - 03 - 01))),
            (2, Weekday::Monday, Some(date!(2026 - 03 - 09))),
            (-1, Weekday::Tuesday, Some(date!(2026 - 03 - 31))),
            (-1, Weekday::Sunday, Some(date!(2026 - 03 - 29))),
            (-2, Weekday::Sunday, Some(date!(2026 - 03 - 22))),
            (5, Weekday::Wednesday, None),
            (0, Weekday::Wednesday, None),
        ] {
            assert_eq!(nth_weekday(2026, Month::March, nth, day), expected);
        }
    }

    #[test]
    fn repetition_is_put_into_words() {
        for (rule, words) in [
            ("FREQ=DAILY", Some("Every day")),
            (
                "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE,FR;COUNT=10",
                Some("Every 2 weeks on Mon, Wed and Fri, 10 times"),
            ),
            (
                "FREQ=MONTHLY;BYDAY=-1TH;UNTIL=20261231T000000Z",
                Some("Every month on the last Thu until Thu, 31 Dec 2026"),
            ),
            ("FREQ=MONTHLY;BYDAY=2TU", Some("Every month on the 2nd Tue")),
            ("nonsense", None),
        ] {
            assert_eq!(describe_rule(rule).as_deref(), words, "{rule}");
        }
    }

    #[test]
    fn cancellations_and_replies_are_told_apart() {
        for (method, status, kind) in [
            ("CANCEL", "CONFIRMED", InvitationKind::Canceled),
            ("REQUEST", "CANCELLED", InvitationKind::Canceled),
            ("REPLY", "CONFIRMED", InvitationKind::Reply),
            ("PUBLISH", "CONFIRMED", InvitationKind::Event),
        ] {
            let source = calendar(method, &format!("SUMMARY:x\r\nSTATUS:{status}"));
            assert_eq!(parse_for_rob(&source).expect("an event").kind, kind);
        }
    }

    #[test]
    fn the_answer_is_the_senders_in_a_reply_and_otherwise_the_users() {
        let ada = "ATTENDEE;PARTSTAT=DECLINED:mailto:ada@example.com";
        let rob = |status: &str| format!("ATTENDEE;PARTSTAT={status}:MAILTO:Rob@Example.com");
        for (method, attendees, answer) in [
            ("REQUEST", rob("ACCEPTED"), Some(Answer::Accepted)),
            ("REQUEST", rob("tentative"), Some(Answer::Tentative)),
            ("REQUEST", rob("NEEDS-ACTION"), None),
            (
                "REQUEST",
                format!("{ada}\r\n{}", rob("ACCEPTED")),
                Some(Answer::Accepted),
            ),
            ("REQUEST", ada.to_string(), None),
            ("REPLY", ada.to_string(), Some(Answer::Declined)),
            ("CANCEL", rob("ACCEPTED"), None),
        ] {
            let source = calendar(method, &attendees);
            let invitation = parse_for_rob(&source).expect("an event");
            assert_eq!(invitation.answer, answer, "{method} {attendees}");
        }
    }

    #[test]
    fn broken_calendars_do_no_harm() {
        for source in [
            "",
            "hello",
            "BEGIN:VCALENDAR",
            "END:VEVENT\nEND:VEVENT",
            "BEGIN:VCALENDAR\nBEGIN:VTODO\nEND:VTODO\nEND:VCALENDAR",
        ] {
            assert_eq!(parse_for_rob(source), None, "{source}");
        }
        let nested = "BEGIN:VCALENDAR\n".repeat(100_000);
        assert_eq!(parse_for_rob(&nested), None);
        for value in [
            "DTSTART:2026",
            "DTSTART:20261399T999999",
            "DTSTART:äöüäöüäöüT",
            "DTSTART:99991231T235959Z\nDURATION:P99999999W",
            "DTSTART:20260316T100000Z\nDURATION:P",
            "RRULE:FREQ=WEEKLY;BYDAY=ö,99MO,-1;UNTIL=ääää",
            "ORGANIZER:mäiltö",
            "ATTENDEE;CN=:",
        ] {
            let source = format!("BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:x\n{value}");
            assert!(parse_for_rob(&source).is_some(), "{value}");
        }
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let invitation = parse_for_rob(&calendar(
            "REQUEST",
            "SUMMARY:a\u{1b}[31mb\r\nLOCATION:c\u{7}d\r\nORGANIZER;CN=e\u{1b}f:mailto:g@example.com",
        ))
        .expect("an event");
        let shown = format!(
            "{}{}{}",
            invitation.title,
            invitation.place,
            invitation.organizer.expect("an organizer")
        );
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
    }
}
