//! A resource is one UID, including any detached instances of the series.
//! Store calendar text, not expanded occurrences. Keep alarms, attendees,
//! exceptions and extension properties when editing from the web or API.
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use ical::{property::Property, IcalParser};
use rrule::{RRule, RRuleSet, Tz, Unvalidated};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub type Moment = DateTime<Tz>;
pub const COLORS: [&str; 6] = ["iris", "ocean", "leaf", "sun", "rose", "plum"];

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Fields {
    pub title: String,
    pub start: String,
    pub end: String,
    pub zone: String,
    pub location: String,
    pub notes: String,
    pub repeat: String,
    pub color: String,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub fields: Fields,
    pub start: Moment,
    pub duration: Duration,
    pub all_day: bool,
    pub busy: bool,
    pub cancelled: bool,
    pub set: Option<RRuleSet>,
}

pub struct Resource {
    pub uid: String,
    pub data: String,
    pub etag: String,
    pub master: Event,
    pub exceptions: Vec<Event>,
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace('\r', "")
        .replace('\n', "\\n")
}

fn unescape(s: &str) -> String {
    let mut chars = s.chars();
    let mut text = String::new();
    while let Some(c) = chars.next() {
        text.push(if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => '\n',
                Some(x) => x,
                None => '\\',
            }
        } else {
            c
        });
    }
    text
}

fn fold(output: &mut String, line: &str) {
    let mut n = 0;
    for c in line.chars() {
        if n + c.len_utf8() > 75 {
            output.push_str("\r\n ");
            n = 1;
        }
        output.push(c);
        n += c.len_utf8();
    }
    output.push_str("\r\n");
}

const HEADER: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Darude//Calendar//EN\r\n";
fn calendar<'a>(components: impl Iterator<Item = &'a str>) -> String {
    let mut out = HEADER.to_string();
    for block in components {
        for line in block.lines() {
            fold(&mut out, line);
        }
    }
    out.push_str("END:VCALENDAR\r\n");
    out
}

fn prop<'a>(ps: &'a [Property], name: &str) -> Option<&'a Property> {
    ps.iter().find(|p| p.name == name)
}
fn val<'a>(ps: &'a [Property], name: &str) -> &'a str {
    prop(ps, name).and_then(|p| p.value.as_deref()).unwrap_or("")
}
fn tzid(p: &Property) -> &str {
    p.params
        .iter()
        .flatten()
        .find(|(key, _)| key == "TZID")
        .and_then(|(_, v)| v.first())
        .map(|s| s.trim_matches('"'))
        .unwrap_or("UTC")
}

pub fn zone(name: &str) -> Result<Tz> {
    let tz = if name.is_empty() { "UTC" } else { name };
    Ok(tz
        .parse::<chrono_tz::Tz>()
        .context("Use an IANA time zone such as America/New_York.")?
        .into())
}

pub fn moment(text: &str, tz: Tz) -> Result<Moment> {
    let (raw, tz) = text.strip_suffix('Z').map_or((text, tz), |s| (s, Tz::UTC));
    let naive = if !raw.contains('T') {
        NaiveDate::parse_from_str(raw, if raw.contains('-') { "%Y-%m-%d" } else { "%Y%m%d" })?
            .and_hms_opt(0, 0, 0)
            .unwrap()
    } else {
        NaiveDateTime::parse_from_str(
            raw,
            match raw.len() {
                16 if raw.contains('-') => "%Y-%m-%dT%H:%M",
                19 => "%Y-%m-%dT%H:%M:%S",
                _ => "%Y%m%dT%H%M%S",
            },
        )?
    };
    ensure!((1900..=2200).contains(&naive.year()), "Choose a year between 1900 and 2200.");
    tz.from_local_datetime(&naive)
        .earliest()
        .context("That local time doesn't exist due to daylight saving.")
}

fn date(p: &Property) -> Result<Moment> {
    moment(p.value.as_deref().context("Missing date.")?, zone(tzid(p))?)
}
fn format_local(d: Moment, day: bool) -> String {
    d.format(if day { "%Y-%m-%d" } else { "%Y-%m-%dT%H:%M:%S" }).to_string()
}
fn duration(s: &str) -> Result<Duration> {
    let mut seconds = 0;
    let mut digits = String::new();
    let mut time = false;
    for c in s.strip_prefix('P').context("Invalid duration.")?.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        if c == 'T' {
            time = true;
            continue;
        }
        let n = digits.parse::<u32>()?;
        digits.clear();
        seconds += i64::from(n)
            * match (time, c) {
                (false, 'D') => 86400,
                (false, 'W') => 604800,
                (true, 'H') => 3600,
                (true, 'M') => 60,
                (true, 'S') => 1,
                _ => bail!("Invalid duration."),
            };
        ensure!(seconds <= 366 * 86400, "Duration exceeds a year.");
    }
    ensure!(digits.is_empty() && seconds > 0, "Invalid duration.");
    Ok(Duration::seconds(seconds))
}

fn recurrence(rule: &str, start: Moment) -> Result<RRuleSet> {
    // No sub-daily fanout. Bound work even for untrusted imports.
    ensure!(
        rule.len() <= 512 && rule.is_ascii() && !rule.contains(['\r', '\n']),
        "Invalid repeat rule."
    );
    for part in rule.split(';') {
        let (key, v) = part.split_once('=').context("Invalid repeat rule.")?;
        match key {
            "FREQ" => ensure!(
                matches!(v, "DAILY" | "WEEKLY" | "MONTHLY" | "YEARLY"),
                "Choose a daily, weekly, monthly or yearly repeat."
            ),
            "INTERVAL" => ensure!((1..=366).contains(&v.parse::<u16>()?), "Invalid interval."),
            "BYHOUR" | "BYMINUTE" | "BYSECOND" => bail!("Sub-daily repeats aren't supported."),
            _ => {}
        }
    }
    let r = rule.parse::<RRule<Unvalidated>>()?.validate(start)?;
    Ok(RRuleSet::new(start).rrule(r))
}

impl Event {
    fn parse(ps: &[Property]) -> Result<Self> {
        let dt = prop(ps, "DTSTART").context("An event is missing DTSTART.")?;
        let start = date(dt)?;
        let all_day = !val(ps, "DTSTART").contains('T');
        let duration = if let Some(end) = prop(ps, "DTEND") {
            ensure!(all_day != val(ps, "DTEND").contains('T'), "Use matching start and end types.");
            date(end)? - start
        } else if !val(ps, "DURATION").is_empty() {
            duration(val(ps, "DURATION"))?
        } else if all_day {
            Duration::days(1)
        } else {
            Duration::hours(1)
        };
        ensure!(
            duration > Duration::zero()
                && duration <= Duration::days(366)
                && (!all_day || duration.num_seconds() % 86400 == 0),
            "End must follow start by at most a year."
        );
        ensure!(
            ps.iter()
                .filter(|p| matches!(p.name.as_str(), "RDATE" | "EXDATE"))
                .map(|p| p.value.as_deref().unwrap_or("").split(',').count())
                .sum::<usize>()
                <= 1024,
            "Too many exceptions."
        );
        let repeat = val(ps, "RRULE").to_ascii_uppercase();
        let mut set = if repeat.is_empty() {
            None
        } else {
            Some(recurrence(&repeat, start).context("Invalid or unsupported repeat rule.")?)
        };
        for p in ps.iter().filter(|p| matches!(p.name.as_str(), "RDATE" | "EXDATE")) {
            for raw in p.value.as_deref().unwrap_or("").split(',') {
                let d = moment(raw, zone(tzid(p))?)?;
                let r = set.take().unwrap_or_else(|| RRuleSet::new(start).rdate(start));
                set = Some(if p.name == "RDATE" { r.rdate(d) } else { r.exdate(d) });
            }
        }
        let color = val(ps, "X-DARUDE-COLOR");
        let fields = Fields {
            title: unescape(val(ps, "SUMMARY")),
            start: format_local(start, all_day),
            end: format_local(start + duration, all_day),
            zone: start.timezone().name().into(),
            repeat,
            location: unescape(val(ps, "LOCATION")),
            notes: unescape(val(ps, "DESCRIPTION")),
            color: if COLORS.contains(&color) { color } else { COLORS[0] }.into(),
        };
        ensure!(
            fields.title.len() <= 1024
                && fields.notes.len() <= 32768
                && fields.location.len() <= 2048,
            "Event text is too long."
        );
        Ok(Self {
            fields,
            start,
            duration,
            all_day,
            busy: val(ps, "TRANSP") != "TRANSPARENT",
            cancelled: val(ps, "STATUS") == "CANCELLED",
            set,
        })
    }

    pub fn intersects(&self, from: Moment, to: Moment) -> bool {
        if self.cancelled {
            return false;
        }
        let Some(set) = &self.set else {
            return self.start < to && self.start + self.duration > from;
        };
        !set.clone()
            .after(from - self.duration + Duration::seconds(1))
            .before(to - Duration::seconds(1))
            .all(1)
            .dates
            .is_empty()
    }
    pub fn occurrences(&self, from: Moment, to: Moment) -> Result<Vec<Moment>> {
        if self.cancelled || self.start >= to && self.set.is_none() {
            return Ok(vec![]);
        }
        let from = from - self.duration;
        let mut starts = if let Some(set) = &self.set {
            let result = set.clone().after(from).before(to).all(2048);
            ensure!(!result.limited, "Too many repeats. Choose a shorter range.");
            result.dates
        } else {
            vec![self.start]
        };
        starts.retain(|d| *d > from && *d < to);
        Ok(starts)
    }
}

fn unfold(data: &str) -> Vec<String> {
    let mut lines: Vec<String> = vec![];
    for line in data.lines() {
        if let (Some(prev), Some(suffix)) = (lines.last_mut(), line.strip_prefix([' ', '\t'])) {
            prev.push_str(suffix)
        } else {
            lines.push(line.to_owned())
        }
    }
    lines
}

// Retain original content lines, including nested VALARMs. The parser
// supplies values and validates component nesting before we split by UID.
fn blocks(data: &str, kind: &str) -> Vec<String> {
    let (begin, end) = (format!("BEGIN:{kind}"), format!("END:{kind}"));
    let mut result = vec![];
    let mut block = String::new();
    for line in unfold(data) {
        if !block.is_empty() || line == begin {
            block.push_str(&line);
            block.push('\n');
            if line == end {
                result.push(std::mem::take(&mut block))
            }
        }
    }
    result
}

pub fn export<'a>(resources: impl Iterator<Item = &'a Resource>) -> String {
    let mut zones = BTreeSet::new();
    let mut events = vec![];
    for r in resources {
        zones.extend(blocks(&r.data, "VTIMEZONE"));
        events.extend(blocks(&r.data, "VEVENT"));
    }
    calendar(zones.iter().chain(events.iter()).map(String::as_str))
}

pub fn parse(data: &str) -> Result<Vec<Resource>> {
    use sha2::{Digest, Sha256};
    ensure!(
        data.len() <= 4_194_304
            && !data.chars().any(|c| c < ' ' && !matches!(c, '\r' | '\n' | '\t')),
        "Invalid or too large calendar."
    );
    let data = data.trim_start_matches('\u{feff}').trim();
    ensure!(
        data.lines().all(|line| !line.contains('\r'))
            && data.starts_with("BEGIN:VCALENDAR")
            && data.ends_with("END:VCALENDAR"),
        "Expected an iCalendar file."
    );
    ensure!(data.lines().take(100_001).count() <= 100_000, "Too many calendar lines.");
    let normalized = unfold(data).join("\n");
    let mut parser = IcalParser::new(normalized.as_bytes());
    let cal = parser.next().context("Empty calendar.")??;
    ensure!(
        parser.next().is_none()
            && !cal.events.is_empty()
            && cal.todos.is_empty()
            && cal.journals.is_empty()
            && cal.free_busys.is_empty(),
        "Import one calendar containing events."
    );
    let parts = blocks(data, "VEVENT");
    let zones = blocks(data, "VTIMEZONE");
    ensure!(
        parts.len() == cal.events.len()
            && zones.len() == cal.timezones.len()
            && parts.len() <= 5000,
        "Invalid event components."
    );
    let mut groups = BTreeMap::new();
    for (block, component) in parts.into_iter().zip(cal.events) {
        let ps = component.properties;
        let uid = val(&ps, "UID");
        ensure!(!uid.is_empty() && uid.len() <= 1024, "An event needs a valid UID.");
        for key in ["UID", "DTSTART", "DTEND", "RRULE", "RECURRENCE-ID"] {
            ensure!(ps.iter().filter(|p| p.name == key).count() <= 1, "Duplicate {key}.");
        }
        groups.entry(uid.to_owned()).or_insert_with(Vec::new).push((block, ps));
    }
    let mut resources = vec![];
    let mut bytes = 0;
    for (uid, items) in groups {
        let mut master = None;
        let mut exceptions = vec![];
        let mut exclude = vec![];
        let mut used = BTreeSet::new();
        for (_, ps) in &items {
            used.extend(ps.iter().map(tzid));
            if let Some(p) = prop(ps, "RECURRENCE-ID") {
                exclude.push(date(p)?);
                if val(ps, "STATUS") != "CANCELLED" {
                    exceptions.push(Event::parse(ps)?)
                }
            } else {
                ensure!(master.is_none(), "Duplicate event UID.");
                master = Some(Event::parse(ps)?);
            }
        }
        let mut master = master.context("Missing series master.")?;
        ensure!(exclude.len() <= 1024, "Too many rescheduled occurrences.");
        for x in exclude {
            master.set =
                Some(master.set.take().context("Exception without repeat rule.")?.exdate(x));
        }
        let mut relevant: Vec<_> = zones
            .iter()
            .zip(&cal.timezones)
            .filter_map(|(block, info)| {
                used.contains(val(&info.properties, "TZID")).then_some(block.as_str())
            })
            .collect();
        // A client may accept TZID without VTIMEZONE, but readers without
        // tzdata need the matching observances to expand recurrences.
        static ZONES: std::sync::LazyLock<BTreeMap<String, String>> =
            std::sync::LazyLock::new(|| {
                serde_json::from_str(include_str!("../assets/timezones.json"))
                    .expect("embedded zone data")
            });
        for id in used {
            if id != "UTC" && !cal.timezones.iter().any(|info| val(&info.properties, "TZID") == id)
            {
                if let Some(block) = ZONES.get(id) {
                    relevant.push(block.as_str())
                }
            }
        }
        let data =
            calendar(relevant.into_iter().chain(items.iter().map(|(block, _)| block.as_str())));
        bytes += data.len();
        ensure!(data.len() <= 262144 && bytes <= 16_777_216, "Calendar is too large.");
        let etag = format!("{:x}", Sha256::digest(data.as_bytes()));
        resources.push(Resource { uid, data, etag, master, exceptions });
    }
    Ok(resources)
}

pub fn edit(old: Option<&Resource>, uid: &str, fields: Fields) -> Result<Resource> {
    ensure!(!fields.title.trim().is_empty(), "Add an event title.");
    ensure!(
        fields.repeat.bytes().all(|c| c.is_ascii_alphanumeric() || b"+-=,;".contains(&c)),
        "Invalid repeat rule."
    );
    let day = !fields.start.contains('T');
    ensure!(day != fields.end.contains('T'), "Use matching start and end types.");
    let tz = if day { Tz::UTC } else { zone(&fields.zone)? };
    let mut lines = vec![
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{uid}"),
        format!("DTSTAMP:{}", Utc::now().format("%Y%m%dT%H%M%SZ")),
    ];
    for (key, s) in [("DTSTART", &fields.start), ("DTEND", &fields.end)] {
        let d = moment(s, tz)?.with_timezone(&tz);
        lines.push(if day {
            format!("{key};VALUE=DATE:{}", d.format("%Y%m%d"))
        } else if tz == Tz::UTC {
            format!("{key}:{}", d.format("%Y%m%dT%H%M%SZ"))
        } else {
            format!("{key};TZID={}:{}", tz.name(), d.format("%Y%m%dT%H%M%S"))
        });
    }
    for (key, s) in [
        ("SUMMARY", fields.title.trim()),
        ("LOCATION", &fields.location),
        ("DESCRIPTION", &fields.notes),
        ("X-DARUDE-COLOR", &fields.color),
    ] {
        if !s.is_empty() {
            lines.push(format!("{key}:{}", escape(s)))
        }
    }
    if !fields.repeat.is_empty() {
        lines.push(format!("RRULE:{}", fields.repeat))
    }
    let mut rest = vec![];
    if let Some(r) = old {
        if r.master.fields.repeat != fields.repeat {
            ensure!(
                !r.data.contains("RECURRENCE-ID")
                    && !r.data.contains("RDATE")
                    && !r.data.contains("EXDATE"),
                "Change repeats with exceptions in a CalDAV client."
            );
        }
        rest.extend(blocks(&r.data, "VTIMEZONE"));
        for block in blocks(&r.data, "VEVENT") {
            if block.lines().any(|s| s.starts_with("RECURRENCE-ID")) {
                rest.push(block);
                continue;
            }
            let mut alarm = false;
            for line in block.lines() {
                if line == "BEGIN:VALARM" {
                    alarm = true
                }
                if alarm
                    || !matches!(
                        line.split([';', ':']).next().unwrap_or("").to_ascii_uppercase().as_str(),
                        "BEGIN"
                            | "END"
                            | "UID"
                            | "DTSTAMP"
                            | "DTSTART"
                            | "DTEND"
                            | "DURATION"
                            | "SUMMARY"
                            | "DESCRIPTION"
                            | "LOCATION"
                            | "RRULE"
                            | "X-DARUDE-COLOR"
                            | "LAST-MODIFIED"
                    )
                {
                    lines.push(line.to_owned());
                }
                if line == "END:VALARM" {
                    alarm = false
                }
            }
        }
    }
    lines.push("END:VEVENT".to_owned());
    rest.push(lines.join("\n"));
    parse(&calendar(rest.iter().map(String::as_str)))?.pop().context("Invalid event.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_day_end_exclusive() -> Result<()> {
        let data="BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:cal-sync\r\nDTSTAMP:20260101T000000Z\r\nDTSTART;VALUE=DATE:20260812\r\nDTEND;VALUE=DATE:20260814\r\nSUMMARY:Kayaking\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let r = parse(data)?.remove(0);
        assert_eq!(r.master.fields.end, "2026-08-14");
        assert_eq!(r.master.duration, Duration::days(2));
        assert!(!r
            .master
            .intersects(moment("2026-08-14", Tz::UTC)?, moment("2026-08-16", Tz::UTC)?));
        Ok(())
    }

    #[test]
    fn daily_dst_and_text_round_trip() -> Result<()> {
        let f = Fields {
            start: "2026-03-07T09:00".into(),
            end: "2026-03-07T10:00".into(),
            zone: "America/New_York".into(),
            title: "Tea; pasta, ☃".repeat(12),
            notes: "a\nb\\n".into(),
            repeat: "FREQ=DAILY;COUNT=3".into(),
            ..Fields::default()
        };
        let r = edit(None, "test", f.clone())?;
        let event = &r.master;
        assert_eq!(event.fields.title, f.title);
        assert!(r.data.contains("BEGIN:VTIMEZONE\r\nTZID:America/New_York"));
        assert_eq!(parse(&r.data)?[0].etag, r.etag);
        assert_eq!(event.fields.notes, f.notes);
        assert!(r.data.lines().all(|l| l.len() <= 75));
        let times =
            event.occurrences(moment("2026-03-01", Tz::UTC)?, moment("2026-04-01", Tz::UTC)?)?;
        assert_eq!(times.len(), 3);
        assert_eq!(times[1] - times[0], Duration::hours(23));
        assert_eq!(times[2] - times[1], Duration::hours(24));
        Ok(())
    }

    #[test]
    fn exceptions_and_alarms_survive_edits() -> Result<()> {
        let data="BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nUID:series\nDTSTART;VALUE=DATE:20260401\nSUMMARY:Coffee\nRRULE:FREQ=DAILY;COUNT=4\nEXDATE;VALUE=DATE:20260402\nATTENDEE:mailto:alice@example.org\nBEGIN:VALARM\nACTION:DISPLAY\nTRIGGER:-PT10M\nDESCRIPTION:Time for coffee\nEND:VALARM\nEND:VEVENT\nBEGIN:VEVENT\nUID:series\nRECURRENCE-ID;VALUE=DATE:20260403\nDTSTART;VALUE=DATE:20260407\nSUMMARY:Moved\nEND:VEVENT\nEND:VCALENDAR";
        let series = parse(data)?.remove(0);
        let mut fields = series.master.fields.clone();
        fields.title = "Tea".into();
        let updated = edit(Some(&series), "series", fields)?;
        let starts = updated
            .master
            .occurrences(moment("2026-04-01", Tz::UTC)?, moment("2026-04-10", Tz::UTC)?)?;
        assert_eq!(starts.iter().map(|d| d.day()).collect::<Vec<_>>(), [1, 4]);
        assert_eq!(updated.exceptions[0].start.day(), 7);
        assert!(updated.data.contains("ATTENDEE:mailto:alice@example.org"));
        assert!(updated.data.contains("DESCRIPTION:Time for coffee"));
        Ok(())
    }

    #[test]
    fn invalid_inputs_do_not_become_events() {
        for (start, end, repeat) in [
            ("2026-03-08T02:30", "2026-03-08T03:00", ""),
            ("2026-03-12", "2026-03-12", ""),
            ("2026-03-12", "2026-03-12T13:00", ""),
            ("2026-03-12", "2026-03-13", "FREQ=SECONDLY"),
            ("2026-03-12", "2026-03-13", "FREQ=DAILY\r\nATTENDEE:a"),
        ] {
            assert!(edit(
                None,
                "uid",
                Fields {
                    title: "Event".into(),
                    start: start.into(),
                    end: end.into(),
                    zone: "America/New_York".into(),
                    repeat: repeat.into(),
                    ..Fields::default()
                }
            )
            .is_err());
        }
    }
}
