//! Human-friendly wall-clock date parsing, formatting, and stored ISO date operations.
//!
//! Stored dates use local wall-clock time in one of two canonical forms:
//! - `YYYY-MM-DD` (bare calendar day)
//! - `YYYY-MM-DDTHH:MM` (minute-precision local wall-clock timestamp)
//!
//! Years are validated consistently within `1900..=2999`.

use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Timelike};
use regex::Regex;

use crate::error::{BnError, Result};

pub const WEEKDAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

pub const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

const KEEPS_DATE: &[&str] = &[
    "for", "of", "from", "the", "about", "last", "since", "every", "after", "black", "good",
    "cyber", "usa",
];

const HALF_WORDS: &[&str] = &["to", "@", "until", "through", "starting", "beginning"];
const DASHES: &[&str] = &["-", "–", "—", "--"];

static CHECK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4})-(\d\d)-(\d\d)(?:[T ](\d\d):(\d\d)(?::(\d\d))?)?$").unwrap()
});

static STORED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d\d-\d\d(?:T\d\d:\d\d)?$").unwrap());

static TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?i)(\d{4}-\d\d-\d\d)[T ](\d\d:\d\d)(?::(\d\d)(?:\.\d+)?)?(Z|[+-]\d\d:?\d\d)?$")
        .unwrap()
});

static ORDINAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d)(?:st|nd|rd|th)\b").unwrap());

static ISO_T_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d{4}-\d\d-\d\d)t(\d)").unwrap());

static NOON_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bnoon\b").unwrap());

static THIS_PART_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bthis (?:morning|afternoon|evening)\b|\btonight\b").unwrap()
});

static DAY_PART_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(wednesday|thursday|saturday|tomorrow|yesterday|tuesday|monday|friday|sunday|thurs|tues|weds|thur|mon|tue|wed|thu|fri|sat|sun|today|tod|tmr|\d{1,2}) (?:morning|afternoon|evening|night)\b",
    )
    .unwrap()
});

static NEAR_DAYS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:today|tod|tomorrow|tmr|yesterday)\b").unwrap());

static PREPOSITIONS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:on|at|by|due|before|until)\b").unwrap());

static ANCHORED_RANGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d{1,2})(?::(\d\d))?(?:\s*(am|pm)\b|\b)\s*(?:-|–|\bto\b)\s*(\d{1,2})(?::(\d\d))?(?:\s*(am|pm)\b|\b)",
    )
    .unwrap()
});

static ANCHORED_TIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(\d{1,2})(?::(\d\d))?\s*(am|pm)\b|(\d{1,2}):(\d\d)\b)").unwrap()
});

static TRAILING_FROM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bfrom\s*$").unwrap());

static MONTH_SPAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:from |on )?([a-z]+)\.? (\d{1,2}) ?[-–] ?(\d{1,2})(?: (\d{4}))?$").unwrap()
});

static WEEKDAY_SPAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:from |on )?([a-z]+)[-–]([a-z]+)$").unwrap());

static GENERAL_SPAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:from )?(.+?) (?:to|-|–|through|until) (.+)$").unwrap());

static ONLY_TIME_NOISE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:at|by|before|until|from|to)\b|[-–@]").unwrap());

static WEEKDAY_PHRASE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(next |this )?([a-z]+)$").unwrap());

static REL_OFFSET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:in )?([+-]?)(\d{1,4}) ?(d|w|m|y|days?|weeks?|months?|years?)$").unwrap()
});

static SHIFT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^([+-]?)\s*(\d{1,4})\s*(d|w|m|y|days?|weeks?|months?|years?)$").unwrap()
});

static ISO_LOOSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{4})-(\d{1,2})-(\d{1,2})$").unwrap());

static MONTH_DAY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z]+)\.? (\d{1,2})(?: (\d{4}))?$").unwrap());

static DAY_MONTH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,2}) ([a-z]+)\.?(?: (\d{4}))?$").unwrap());

static SLASH_DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,2})/(\d{1,2})(?:/(\d{4}|\d\d))?$").unwrap());

static EXPLICIT_FUTURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\d{4}|\+|\b(?:in|next|this|today|tonight|tomorrow|tmr|end|eo[wmy])\b").unwrap()
});

static ALPHA_WORDS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z]+").unwrap());

static BARE_HM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{1,2}:\d\d$").unwrap());

static BEFORE_TRIM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" (?:--?|–|—)$|[,;]+$").unwrap());

static NAMES_DAY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:wednesday|thursday|saturday|tomorrow|yesterday|tuesday|monday|friday|sunday|thurs|tues|weds|thur|mon|tue|wed|thu|fri|sat|sun|today|tod|tmr|(?:september|february|november|december|january|october|august|march|april|june|july|sept|jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)\.? \d{1,2}|\d{1,2} (?:september|february|november|december|january|october|august|march|april|june|july|sept|jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)\.?)\b",
    )
    .unwrap()
});

fn check_year(y: i32) -> bool {
    (1900..=2999).contains(&y)
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn store_dt(when: NaiveDateTime, timed: bool) -> String {
    if timed {
        when.format("%Y-%m-%dT%H:%M").to_string()
    } else {
        when.format("%Y-%m-%d").to_string()
    }
}

fn format_at(that_day: NaiveDate, time: Option<(u32, u32)>) -> String {
    match time {
        Some((h, m)) => format!("{}T{h:02}:{m:02}", that_day.format("%Y-%m-%d")),
        None => that_day.format("%Y-%m-%d").to_string(),
    }
}

fn weekday_singular(lower: &str) -> Option<u32> {
    match lower {
        "mon" | "monday" => Some(0),
        "tue" | "tues" | "tuesday" => Some(1),
        "wed" | "weds" | "wednesday" => Some(2),
        "thu" | "thur" | "thurs" | "thursday" => Some(3),
        "fri" | "friday" => Some(4),
        "sat" | "saturday" => Some(5),
        "sun" | "sunday" => Some(6),
        _ => None,
    }
}

fn is_weekday_word(lower: &str) -> bool {
    weekday_singular(lower).is_some()
}

/// Validate a stored date (`YYYY-MM-DD` or `YYYY-MM-DD[T ]HH:MM(:SS)?`),
/// dropping seconds and normalizing the separator to `T`. Years must be in `1900..=2999`.
pub fn check(text: &str) -> Result<String> {
    let trimmed = text.trim();
    if let Some(caps) = CHECK_RE.captures(trimmed) {
        let y: i32 = caps[1].parse().unwrap_or(0);
        let mo: u32 = caps[2].parse().unwrap_or(0);
        let d: u32 = caps[3].parse().unwrap_or(0);
        if check_year(y) && NaiveDate::from_ymd_opt(y, mo, d).is_some() {
            if let (Some(h_m), Some(m_m)) = (caps.get(4), caps.get(5)) {
                let h: u32 = h_m.as_str().parse().unwrap_or(99);
                let mi: u32 = m_m.as_str().parse().unwrap_or(99);
                let s: u32 = caps
                    .get(6)
                    .and_then(|sm| sm.as_str().parse().ok())
                    .unwrap_or(0);
                if h <= 23 && mi <= 59 && s <= 60 {
                    return Ok(format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}"));
                }
            } else {
                return Ok(format!("{y:04}-{mo:02}-{d:02}"));
            }
        }
    }
    Err(BnError::invalid(format!(
        "“{text}” is not a date like 2027-01-15 or 2027-01-15T15:00"
    )))
}

/// Extract the calendar day from a stored date (or full RFC3339 timestamp).
pub fn day(stored: &str) -> Result<NaiveDate> {
    let s = stored.trim();
    if s.len() == 10 {
        if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            if check_year(d.year()) {
                return Ok(d);
            }
        }
    } else if let Ok(checked) = check(s) {
        if let Ok(d) = NaiveDate::parse_from_str(&checked[..10], "%Y-%m-%d") {
            return Ok(d);
        }
    } else if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        let d = dt.date_naive();
        if check_year(d.year()) {
            return Ok(d);
        }
    }
    Err(BnError::invalid(format!(
        "“{stored}” is not a date like 2027-01-15 or 2027-01-15T15:00"
    )))
}

/// The wall-clock instant a stored date refers to (`00:00:00` or `23:59:59` for bare days).
pub fn moment(stored: &str, end_of_day: bool) -> Result<NaiveDateTime> {
    let trimmed = stored.trim();
    if let Some(caps) = CHECK_RE.captures(trimmed) {
        let y: i32 = caps[1].parse().unwrap_or(0);
        let mo: u32 = caps[2].parse().unwrap_or(0);
        let d: u32 = caps[3].parse().unwrap_or(0);
        if let Some(date) = NaiveDate::from_ymd_opt(y, mo, d).filter(|dt| check_year(dt.year())) {
            if let (Some(h_m), Some(m_m)) = (caps.get(4), caps.get(5)) {
                let h: u32 = h_m.as_str().parse().unwrap_or(99);
                let mi: u32 = m_m.as_str().parse().unwrap_or(99);
                let s: u32 = caps
                    .get(6)
                    .and_then(|sm| sm.as_str().parse().ok())
                    .unwrap_or(0);
                let sec = s.min(59);
                if s <= 60 {
                    if let Some(t) = NaiveTime::from_hms_opt(h, mi, sec) {
                        return Ok(NaiveDateTime::new(date, t));
                    }
                }
            } else {
                let t = if end_of_day {
                    NaiveTime::from_hms_opt(23, 59, 59).unwrap()
                } else {
                    NaiveTime::from_hms_opt(0, 0, 0).unwrap()
                };
                return Ok(NaiveDateTime::new(date, t));
            }
        }
    }
    Err(BnError::invalid(format!(
        "“{stored}” is not a date like 2027-01-15 or 2027-01-15T15:00"
    )))
}

/// Shift `end` when `start` moves to `new_start`, preserving duration (if timedness matches)
/// or multi-day count (if a time was gained or lost).
pub fn follow(start: &str, end: &str, new_start: &str) -> Result<Option<String>> {
    let s = check(start)?;
    let e = check(end)?;
    let ns = check(new_start)?;

    if s.contains('T') == ns.contains('T') {
        let delta = moment(&ns, false)? - moment(&s, false)?;
        let shifted = moment(&e, false)? + delta;
        let formatted = store_dt(shifted, e.contains('T'));
        return Ok(Some(check(&formatted)?));
    }

    let days = (day(&e)? - day(&s)?).num_days();
    if days == 0 {
        return Ok(None);
    }
    let new_end_day = day(&ns)?
        .checked_add_signed(TimeDelta::days(days))
        .ok_or_else(|| BnError::invalid("shifted end date is out of range"))?;
    let formatted = new_end_day.format("%Y-%m-%d").to_string();
    Ok(Some(check(&formatted)?))
}

/// Place the time(s) of `start` (and optional `end`) onto `that_day`.
pub fn on_day(that_day: &str, start: &str, end: Option<&str>) -> Result<(String, Option<String>)> {
    let d = day(that_day)?;
    let s = check(start)?;
    let moved = check(&format!("{}{}", d.format("%Y-%m-%d"), &s[10..]))?;
    let moved_end = match end {
        Some(e) => follow(&s, e, &moved)?,
        None => None,
    };
    Ok((moved, moved_end))
}

/// Short 12-hour clock label: `"3pm"`, `"10:30am"`, `"12pm"`, `"12am"`.
pub fn clock(stored: &str) -> String {
    let hm = if let Ok(dt) = moment(stored, false) {
        Some((dt.hour(), dt.minute()))
    } else if let Ok(dt) = DateTime::parse_from_rfc3339(stored.trim()) {
        Some((dt.hour(), dt.minute()))
    } else {
        None
    };

    let Some((hour, minute)) = hm else {
        return String::new();
    };
    let h12 = match hour % 12 {
        0 => 12,
        h => h,
    };
    let ampm = if hour < 12 { "am" } else { "pm" };
    if minute == 0 {
        format!("{h12}{ampm}")
    } else {
        format!("{h12}:{minute:02}{ampm}")
    }
}

fn has_clock_component(stored: &str) -> bool {
    let s = stored.trim();
    s.contains('T') || (s.len() > 10 && s.as_bytes().get(10) == Some(&b' '))
}

/// Split a stored date (or span) into two tabular columns: `(modifier, date)`.
///
/// - `modifier`: relative/timing tag (`"1d late"`, `"today"`, `"tomorrow"`, `"Sat"`,
///   `"Sun 2–3pm"`, `"now"`, or `""` for dates 7+ days away without a clock).
/// - `date`: fixed-format calendar date (`"Dec 30"`, `"Jan 01"`, `"Jan 14"`, or
///   `"Jan 01 '28"` if far outside the current year), zero-padded so days align vertically.
pub fn split_when(
    start: &str,
    end: Option<&str>,
    today: NaiveDate,
    is_live: bool,
) -> (String, String) {
    let Ok(start_day) = day(start) else {
        return (String::new(), start.to_string());
    };
    let end_day = end.and_then(|e| day(e).ok()).unwrap_or(start_day);
    let away = (start_day - today).num_days();

    let date_str = if end_day > start_day {
        if start_day.month() == end_day.month() && start_day.year() == end_day.year() {
            format!("{} {:02}–{:02}", start_day.format("%b"), start_day.day(), end_day.day())
        } else {
            format!(
                "{} {:02}–{} {:02}",
                start_day.format("%b"),
                start_day.day(),
                end_day.format("%b"),
                end_day.day()
            )
        }
    } else if away.abs() > 300 {
        format!(
            "{} {:02} '{:02}",
            start_day.format("%b"),
            start_day.day(),
            start_day.year().rem_euclid(100)
        )
    } else {
        format!("{} {:02}", start_day.format("%b"), start_day.day())
    };

    let time_str = compact_time_span(start, end, start_day == end_day);

    let mod_str = if is_live && end_day < today {
        let late = (today - end_day).num_days();
        if late <= 13 {
            format!("{late}d late")
        } else if late < 60 {
            format!("{}w late", late / 7)
        } else {
            "overdue".to_string()
        }
    } else if is_live && start_day < today && today <= end_day {
        "now".to_string()
    } else {
        let rel = match away {
            0 => Some("today"),
            1 => Some(if time_str.is_empty() { "tomorrow" } else { "tmrw" }),
            2..=6 => None, // formatted via weekday below
            _ => None,
        };
        if let Some(r) = rel {
            if time_str.is_empty() {
                r.to_string()
            } else {
                format!("{r} {time_str}")
            }
        } else if (2..=6).contains(&away) {
            let wd = start_day.format("%a").to_string();
            if time_str.is_empty() {
                wd
            } else {
                format!("{wd} {time_str}")
            }
        } else {
            time_str
        }
    };

    (mod_str, date_str)
}

fn compact_time_span(start: &str, end: Option<&str>, same_day: bool) -> String {
    if !has_clock_component(start) {
        return String::new();
    }
    let sc = clock(start);
    if sc.is_empty() {
        return String::new();
    }
    if same_day {
        if let Some(e) = end {
            if has_clock_component(e) {
                let ec = clock(e);
                if !ec.is_empty() && ec != sc {
                    if let (Some(s_num), Some(_)) = (sc.strip_suffix("pm"), ec.strip_suffix("pm")) {
                        return format!("{s_num}–{ec}");
                    }
                    if let (Some(s_num), Some(_)) = (sc.strip_suffix("am"), ec.strip_suffix("am")) {
                        return format!("{s_num}–{ec}");
                    }
                    return format!("{sc}–{ec}");
                }
            }
        }
    }
    sc
}

/// Human-friendly short relative date: `"yesterday"`, `"today"`, `"tomorrow"`, `"Fri"`,
/// `"Jan 15"`, `"Jan 15 2028"`, plus clock if timed.
pub fn humanize(stored: &str, today: NaiveDate) -> String {
    let Ok(then) = day(stored) else {
        return stored.to_string();
    };
    let away = (then - today).num_days();
    let mut label = match away {
        -1 => "yesterday".to_string(),
        0 => "today".to_string(),
        1 => "tomorrow".to_string(),
        2..=6 => then.format("%a").to_string(),
        _ => {
            let mut s = format!("{} {}", then.format("%b"), then.day());
            if away.abs() > 300 {
                s.push_str(&format!(" {}", then.year()));
            }
            s
        }
    };
    if has_clock_component(stored) {
        let c = clock(stored);
        if !c.is_empty() {
            label.push(' ');
            label.push_str(&c);
        }
    }
    label
}

/// Weekday plus date and optional clock: `"Fri Jan 8 3pm"`, `"Sat Jan 8 2028"`.
pub fn full_date(stored: &str, today: NaiveDate) -> String {
    let Ok(then) = day(stored) else {
        return stored.to_string();
    };
    let away = (then - today).num_days();
    let mut out = format!("{} {}", then.format("%a %b"), then.day());
    if away.abs() > 300 {
        out.push_str(&format!(" {}", then.year()));
    }
    if has_clock_component(stored) {
        let c = clock(stored);
        if !c.is_empty() {
            out.push(' ');
            out.push_str(&c);
        }
    }
    out
}

/// Journal day heading: `"Today"`, `"Yesterday"`, `"Tomorrow"`, `"Mon Dec 28"`, `"Wed Dec 24 2025"`.
pub fn heading(stored: &str, today: NaiveDate) -> String {
    let Ok(then) = day(stored) else {
        return stored.to_string();
    };
    let away = (then - today).num_days();
    match away {
        -1 => "Yesterday".to_string(),
        0 => "Today".to_string(),
        1 => "Tomorrow".to_string(),
        _ => {
            let mut out = format!("{} {}", then.format("%a %b"), then.day());
            if away.abs() > 300 {
                out.push_str(&format!(" {}", then.year()));
            }
            out
        }
    }
}

/// Parse a weekday name (`0` = Monday .. `6` = Sunday), accepting abbreviations and plurals
/// (`mon`, `monday`, `tues`, `weds`, `thur`, `thurs`, `fridays`, etc.).
pub fn weekday(name: &str) -> Option<u32> {
    let lower = name.trim().to_ascii_lowercase();
    weekday_singular(&lower).or_else(|| {
        lower
            .strip_suffix('s')
            .filter(|&stem| stem != "thu")
            .and_then(weekday_singular)
    })
}

/// Parse a month name (`1..=12`), accepting 3-letter names, full names, and `sept`.
pub fn month(name: &str) -> Option<u32> {
    let lower = name.trim().trim_end_matches('.').to_ascii_lowercase();
    match lower.as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

/// Add (or subtract) `months` calendar months, clamping the day to the end of the target month.
pub fn add_months(start: NaiveDate, months: i32) -> NaiveDate {
    let index = start.year() * 12 + (start.month() as i32 - 1) + months;
    let year = index.div_euclid(12);
    let month0 = index.rem_euclid(12) as u32;
    let target_month = month0 + 1;
    let last = days_in_month(year, target_month);
    let target_day = start.day().min(last);
    NaiveDate::from_ymd_opt(year, target_month, target_day).unwrap_or(start)
}

/// Parse a single date expression (rejecting ranges).
pub fn parse(text: &str, now: NaiveDateTime) -> Result<String> {
    let (start, end) = parse_span(text, now)?;
    if end.is_some() {
        return Err(BnError::invalid(format!(
            "“{text}” is a range; a single date is needed here"
        )));
    }
    Ok(start)
}

/// Parse a standalone end date/time anchored to `start`.
///
/// Time-only strings (e.g. `"4pm"`, `"16:30"`, `"1am"`) resolve on `start`'s calendar day,
/// wrapping to the next day when `start` has a clock time and the end clock is earlier than `start`'s clock.
pub fn parse_end(text: &str, start: &str, now: NaiveDateTime) -> Result<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(BnError::invalid(
            "“” is not a date I understand (try “fri”, “jan 15 3pm”, “+3d”)",
        ));
    }
    let start_checked = check(start)?;
    if let Ok(checked) = check(trimmed) {
        return Ok(checked);
    }
    let start_dt = moment(&start_checked, false)?;
    if only_time(trimmed) {
        let start_day = day(&start_checked)?;
        let same_day = parse(&format!("{} {trimmed}", start_day.format("%Y-%m-%d")), start_dt)?;
        if start_checked.contains('T') && moment(&same_day, false)? < start_dt {
            let next_day = start_day
                .checked_add_signed(TimeDelta::days(1))
                .filter(|d| check_year(d.year()))
                .ok_or_else(|| BnError::invalid(format!("“{text}” is out of date range")))?;
            return check(&format!("{}{}", next_day.format("%Y-%m-%d"), &same_day[10..]));
        }
        return Ok(same_day);
    }
    let lower = trimmed.to_lowercase();
    let anchor = if NEAR_DAYS_RE.is_match(&lower) {
        now
    } else {
        start_dt
    };
    parse(trimmed, anchor)
}

/// Shift an existing stored date (or `today` if unset) by an offset like `"+1d"`, `"-2w"`, `"3m"`, `"1y"`.
pub fn shift(current: Option<&str>, offset_str: &str, today: NaiveDate) -> Result<String> {
    let caps = SHIFT_RE.captures(offset_str.trim()).ok_or_else(|| {
        BnError::invalid(format!(
            "date shift “{offset_str}” should look like +1d, -2w, 3m, or 1y"
        ))
    })?;

    let sign = if &caps[1] == "-" { -1 } else { 1 };
    let amount: i32 = caps[2]
        .parse()
        .map_err(|_| BnError::invalid(format!("invalid shift amount in “{offset_str}”")))?;
    let unit = caps[3].to_ascii_lowercase();

    let base_day = match current {
        Some(s) if !s.trim().is_empty() => day(s)?,
        _ => today,
    };

    let signed_amount = sign * amount;
    let target_day = match unit.as_str() {
        "d" | "day" | "days" => base_day
            .checked_add_signed(TimeDelta::days(i64::from(signed_amount)))
            .ok_or_else(|| BnError::invalid("shifted date is out of range"))?,
        "w" | "week" | "weeks" => base_day
            .checked_add_signed(TimeDelta::days(i64::from(signed_amount) * 7))
            .ok_or_else(|| BnError::invalid("shifted date is out of range"))?,
        "m" | "month" | "months" => add_months(base_day, signed_amount),
        "y" | "year" | "years" => add_months(base_day, signed_amount * 12),
        _ => {
            return Err(BnError::invalid(format!(
                "unknown shift unit in “{offset_str}”"
            )));
        }
    };

    if !check_year(target_day.year()) {
        return Err(BnError::invalid("shifted date is out of range"));
    }

    let day_str = target_day.format("%Y-%m-%d").to_string();
    if let Some(cur) = current.filter(|s| !s.trim().is_empty()) {
        let (moved, _) = on_day(&day_str, cur, None)?;
        Ok(moved)
    } else {
        check(&day_str)
    }
}

/// Parse a date or date/time range into `(start, Option<end>)`.
pub fn parse_span(text: &str, now: NaiveDateTime) -> Result<(String, Option<String>)> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return Err(BnError::invalid(
            "“” is not a date I understand (try “fri”, “jan 15 3pm”, “+3d”)",
        ));
    }

    if STORED_RE.is_match(&collapsed) {
        return Ok((check(&collapsed)?, None));
    }

    if let Some(caps) = TIMESTAMP_RE.captures(&collapsed) {
        return parse_iso_timestamp(&collapsed, &caps);
    }

    let lowered = collapsed
        .to_lowercase()
        .replace(',', " ")
        .replace('@', " at ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let words = ORDINAL_RE.replace_all(&lowered, "$1");
    let words = ISO_T_RE.replace_all(&words, "$1 $2");
    let words = NOON_RE.replace_all(&words, "12:00");
    let words = THIS_PART_RE.replace_all(&words, "today");
    let words = DAY_PART_RE.replace_all(&words, "$1").into_owned();

    if let Some((left, right)) = split_range(&words) {
        let start = parse(&left, now)?;
        let anchor = if NEAR_DAYS_RE.is_match(&right) {
            now
        } else {
            moment(&start, false)?
        };
        let mut end = parse(&right, anchor)?;
        let week = TimeDelta::days(7);
        let right_words: Vec<&str> = right.split_whitespace().collect();
        if start.contains('T')
            && moment(&end, false)? - week > moment(&start, false)?
            && !right_words.contains(&"next")
            && right_words.iter().any(|w| is_weekday_word(w))
        {
            end = check(&store_dt(moment(&end, false)? - week, end.contains('T')))?;
        }
        if moment(&end, true)? < moment(&start, false)? {
            return Err(BnError::invalid(format!("“{text}” ends before it starts")));
        }
        return Ok((start, Some(end)));
    }

    let mut words = PREPOSITIONS_RE.replace_all(&words, " ").into_owned();
    let mut start_time: Option<(u32, u32)> = None;
    let mut end_time: Option<(u32, u32)> = None;

    if let Some(rm) = find_time_range(&words) {
        let et = parse_clock_parts(&rm.h2, rm.m2.as_deref(), rm.ap2.as_deref(), text)?;
        let h1_val: u32 = rm.h1.parse().unwrap_or(99);
        let shared = if rm.ap1.is_none() && (1..=12).contains(&h1_val) {
            rm.ap2.as_deref()
        } else {
            None
        };
        let mut st = parse_clock_parts(&rm.h1, rm.m1.as_deref(), rm.ap1.as_deref().or(shared), text)?;
        if let Some(end_ap) = shared {
            if st >= et {
                let flipped = if end_ap == "pm" { "am" } else { "pm" };
                st = parse_clock_parts(&rm.h1, rm.m1.as_deref(), Some(flipped), text)?;
            }
        }
        start_time = Some(st);
        end_time = Some(et);
        let prefix = TRAILING_FROM_RE.replace(&words[..rm.start], "");
        words = format!("{prefix} {}", &words[rm.end..]);
    } else if let Some(tm) = find_single_time(&words) {
        let st = parse_clock_parts(&tm.h, tm.m.as_deref(), tm.ap.as_deref(), text)?;
        start_time = Some(st);
        words = format!("{} {}", &words[..tm.start], &words[tm.end..]);
    }

    let clean_words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let that_day = if !clean_words.is_empty() {
        parse_day(&clean_words, now.date())
    } else if let Some(st) = start_time {
        let passed = st <= (now.hour(), now.minute());
        now.date()
            .checked_add_signed(TimeDelta::days(if passed { 1 } else { 0 }))
    } else {
        None
    };

    let Some(that_day) = that_day.filter(|d| check_year(d.year())) else {
        return Err(BnError::invalid(format!(
            "“{text}” is not a date I understand (try “fri”, “jan 15 3pm”, “+3d”)"
        )));
    };

    let start = format_at(that_day, start_time);
    let Some(et) = end_time else {
        return Ok((start, None));
    };
    let st = start_time.unwrap_or((0, 0));
    let overnight = et <= st;
    let end_day = that_day
        .checked_add_signed(TimeDelta::days(if overnight { 1 } else { 0 }))
        .filter(|d| check_year(d.year()))
        .ok_or_else(|| {
            BnError::invalid(format!(
                "“{text}” is not a date I understand (try “fri”, “jan 15 3pm”, “+3d”)"
            ))
        })?;
    Ok((start, Some(format_at(end_day, Some(et)))))
}

fn parse_iso_timestamp(
    raw: &str,
    caps: &regex::Captures<'_>,
) -> Result<(String, Option<String>)> {
    let date_part = &caps[1];
    let hm_part = &caps[2];
    let sec_str = caps.get(3).map(|m| m.as_str()).unwrap_or("00");
    let sec: u32 = sec_str
        .parse()
        .map_err(|_| BnError::invalid(format!("“{raw}” is not a real date")))?;
    if sec > 60 {
        return Err(BnError::invalid(format!("“{raw}” is not a real date")));
    }

    if let Some(tz_m) = caps.get(4) {
        let tz_raw = tz_m.as_str();
        let tz = if tz_raw.eq_ignore_ascii_case("z") {
            "+00:00".to_string()
        } else if tz_raw.len() == 5 {
            format!("{}:{}", &tz_raw[..3], &tz_raw[3..])
        } else {
            tz_raw.to_string()
        };
        let rfc = format!("{date_part}T{hm_part}:{sec_str}{tz}");
        let dt = DateTime::parse_from_rfc3339(&rfc)
            .map_err(|_| BnError::invalid(format!("“{raw}” is not a real date")))?;
        let local_naive = dt.with_timezone(&Local).naive_local();
        let stored = check(&store_dt(local_naive, true))?;
        Ok((stored, None))
    } else {
        let candidate = format!("{date_part}T{hm_part}:{sec_str}");
        let stored =
            check(&candidate).map_err(|_| BnError::invalid(format!("“{raw}” is not a real date")))?;
        Ok((stored, None))
    }
}

/// Parse a date that has already occurred (`<= now`).
///
/// Shifts bare recurring expressions (weekdays, month/day dates including `2/29`, and times of day)
/// backwards to their most recent past occurrence while rejecting explicitly future phrases.
pub fn past(text: &str, now: NaiveDateTime) -> Result<String> {
    let (mut found, _) = parse_span(text, now)?;
    let lower = text.to_lowercase();
    let alpha_words: Vec<&str> = ALPHA_WORDS_RE.find_iter(&lower).map(|m| m.as_str()).collect();
    let slash_count = text.chars().filter(|&c| c == '/').count();
    let explicit_future = EXPLICIT_FUTURE_RE.is_match(&lower) || slash_count >= 2;

    if moment(&found, false)? > now && !explicit_future {
        let that = day(&found)?;
        let time_suffix = &found[10..];

        if alpha_words.iter().any(|w| is_weekday_word(w)) {
            for back in [7_i64, 14_i64] {
                if let Some(d) = that.checked_sub_signed(TimeDelta::days(back)) {
                    if check_year(d.year()) {
                        let cand = format!("{}{time_suffix}", d.format("%Y-%m-%d"));
                        if moment(&cand, false)? <= now {
                            found = cand;
                            break;
                        }
                    }
                }
            }
        } else if alpha_words.iter().any(|w| month(w).is_some()) || slash_count == 1 {
            if that != now.date() {
                for yr in ((that.year() - 12)..that.year()).rev() {
                    if !check_year(yr) {
                        continue;
                    }
                    if let Some(d) = NaiveDate::from_ymd_opt(yr, that.month(), that.day()) {
                        let cand = format!("{}{time_suffix}", d.format("%Y-%m-%d"));
                        if moment(&cand, false)? <= now {
                            found = cand;
                            break;
                        }
                    }
                }
            }
        } else if let Some(d) = that.checked_sub_signed(TimeDelta::days(1)) {
            if check_year(d.year()) {
                let cand = format!("{}{time_suffix}", d.format("%Y-%m-%d"));
                if moment(&cand, false)? <= now {
                    found = cand;
                }
            }
        }
    }

    if moment(&found, false)? > now {
        return Err(BnError::invalid(format!("“{text}” has not been yet")));
    }
    Ok(found)
}

/// Extract a trailing date phrase from a capture line, returning `(title, date_phrase, warning)`.
pub fn split_trailing(text: &str, now: NaiveDateTime) -> (String, String, Option<String>) {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() <= 1 {
        return (text.to_string(), String::new(), None);
    }

    let max_size = 8.min(words.len() - 1);
    for size in (1..=max_size).rev() {
        let split_at = words.len() - size;
        let head = &words[..split_at];
        let phrase = words[split_at..].join(" ");

        if phrase.contains('/')
            || matches!(phrase.as_str(), "SAT" | "SUN" | "MON")
            || BARE_HM_RE.is_match(&phrase)
        {
            continue;
        }
        if parse_span(&phrase, now).is_err() {
            continue;
        }

        let last_head = head[head.len() - 1];
        let last_lower = last_head.to_lowercase();
        if last_lower == "every" {
            return (
                text.to_string(),
                String::new(),
                Some(format!(
                    "“every {phrase}” is not a way of repeating I understand, so it stays in the title"
                )),
            );
        }
        if KEEPS_DATE.contains(&last_lower.as_str()) {
            return (text.to_string(), String::new(), None);
        }

        let is_dash = DASHES.contains(&last_head);
        let half = if is_dash {
            joins(&head[..head.len() - 1], &phrase)
        } else {
            HALF_WORDS.contains(&last_lower.as_str())
        };

        if half || (only_time(&phrase) && names_a_day(head)) {
            return (
                text.to_string(),
                String::new(),
                Some(format!(
                    "“{phrase}” may be only part of a date, so it stays in the title"
                )),
            );
        }

        return (before(&head.join(" ")), phrase, None);
    }

    (text.to_string(), String::new(), None)
}

/// Strip a trailing dash separator or comma/semicolon before a date or repeat phrase.
pub fn before(title: &str) -> String {
    BEFORE_TRIM_RE.replace(title, "").into_owned()
}

/// Whether `words` contains one or more clock times (or `noon`) and names no day.
pub fn only_time(words: &str) -> bool {
    let mut rest = NOON_RE.replace_all(&words.to_lowercase(), "12:00").into_owned();
    let mut found_time = false;

    while let Some(rm) = find_time_range(&rest) {
        found_time = true;
        rest.replace_range(rm.start..rm.end, " ");
    }
    while let Some(tm) = find_single_time(&rest) {
        found_time = true;
        rest.replace_range(tm.start..tm.end, " ");
    }

    if !found_time {
        return false;
    }

    let cleaned = ONLY_TIME_NOISE_RE.replace_all(&rest, " ");
    cleaned.split_whitespace().next().is_none()
}

fn joins(before_dash: &[&str], phrase: &str) -> bool {
    let Some(&raw_last) = before_dash.last() else {
        return false;
    };
    let last = raw_last.to_lowercase();
    only_time(&last)
        || names_a_day(&[last.as_str()])
        || month(&last).is_some()
        || (last.chars().any(|c| c.is_ascii_digit())
            && phrase.chars().any(|c| c.is_ascii_digit()))
}

fn names_a_day(words: &[&str]) -> bool {
    let line = words.join(" ").to_lowercase();
    NAMES_DAY_RE.is_match(&line)
}

fn split_range(words: &str) -> Option<(String, String)> {
    if let Some(caps) = MONTH_SPAN_RE.captures(words) {
        if month(&caps[1]).is_some() {
            let m_name = &caps[1];
            let d1 = &caps[2];
            let d2 = &caps[3];
            if let Some(yr) = caps.get(4) {
                let y = yr.as_str();
                return Some((format!("{m_name} {d1} {y}"), format!("{m_name} {d2} {y}")));
            }
            return Some((format!("{m_name} {d1}"), format!("{m_name} {d2}")));
        }
        return None;
    }

    if let Some(caps) = WEEKDAY_SPAN_RE.captures(words) {
        if is_weekday_word(&caps[1]) && is_weekday_word(&caps[2]) {
            return Some((caps[1].to_string(), caps[2].to_string()));
        }
        return None;
    }

    if let Some(caps) = GENERAL_SPAN_RE.captures(words) {
        let left = &caps[1];
        let right = &caps[2];
        if !only_time(right) && !only_time(left) {
            return Some((left.to_string(), right.to_string()));
        }
    }

    None
}

struct RangeMatch {
    start: usize,
    end: usize,
    h1: String,
    m1: Option<String>,
    ap1: Option<String>,
    h2: String,
    m2: Option<String>,
    ap2: Option<String>,
}

struct TimeMatch {
    start: usize,
    end: usize,
    h: String,
    m: Option<String>,
    ap: Option<String>,
}

fn is_clock_neighbor(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '/' | ':' | '-')
}

fn find_time_range(words: &str) -> Option<RangeMatch> {
    let mut prev: Option<char> = None;
    for (idx, ch) in words.char_indices() {
        let left_ok = prev.is_none_or(|p| !is_clock_neighbor(p));
        prev = Some(ch);
        if !left_ok || !ch.is_ascii_digit() {
            continue;
        }
        let slice = &words[idx..];
        if let Some(caps) = ANCHORED_RANGE_RE.captures(slice) {
            let m0 = caps.get(0).unwrap();
            let end_idx = idx + m0.end();
            let right_ok = words[end_idx..]
                .chars()
                .next()
                .is_none_or(|n| !is_clock_neighbor(n));
            if !right_ok {
                continue;
            }
            let m1 = caps.get(2).map(|m| m.as_str().to_string());
            let ap1 = caps.get(3).map(|m| m.as_str().to_string());
            let m2 = caps.get(5).map(|m| m.as_str().to_string());
            let ap2 = caps.get(6).map(|m| m.as_str().to_string());
            if ap1.is_some() || ap2.is_some() || (m1.is_some() && m2.is_some()) {
                return Some(RangeMatch {
                    start: idx,
                    end: end_idx,
                    h1: caps[1].to_string(),
                    m1,
                    ap1,
                    h2: caps[4].to_string(),
                    m2,
                    ap2,
                });
            }
        }
    }
    None
}

fn find_single_time(words: &str) -> Option<TimeMatch> {
    let mut prev: Option<char> = None;
    for (idx, ch) in words.char_indices() {
        let left_ok = prev.is_none_or(|p| !is_clock_neighbor(p));
        prev = Some(ch);
        if !left_ok || !ch.is_ascii_digit() {
            continue;
        }
        let slice = &words[idx..];
        if let Some(caps) = ANCHORED_TIME_RE.captures(slice) {
            let m0 = caps.get(0).unwrap();
            let end_idx = idx + m0.end();
            let right_ok = words[end_idx..]
                .chars()
                .next()
                .is_none_or(|n| !is_clock_neighbor(n));
            if !right_ok {
                continue;
            }
            let h = caps
                .get(1)
                .or_else(|| caps.get(4))
                .map(|m| m.as_str().to_string())?;
            let m = caps
                .get(2)
                .or_else(|| caps.get(5))
                .map(|m| m.as_str().to_string());
            let ap = caps.get(3).map(|m| m.as_str().to_string());
            return Some(TimeMatch {
                start: idx,
                end: end_idx,
                h,
                m,
                ap,
            });
        }
    }
    None
}

fn parse_clock_parts(
    hour_str: &str,
    minute_str: Option<&str>,
    half: Option<&str>,
    original_text: &str,
) -> Result<(u32, u32)> {
    let mut hour: u32 = hour_str
        .parse()
        .map_err(|_| BnError::invalid(format!("“{original_text}” has an impossible time")))?;
    let minute: u32 = match minute_str {
        Some(ms) => ms
            .parse()
            .map_err(|_| BnError::invalid(format!("“{original_text}” has an impossible time")))?,
        None => 0,
    };
    if let Some(ap) = half {
        if !(1..=12).contains(&hour) {
            return Err(BnError::invalid(format!(
                "“{original_text}” has an impossible time"
            )));
        }
        hour = (hour % 12) + if ap.starts_with('p') { 12 } else { 0 };
    }
    if hour > 23 || minute > 59 {
        return Err(BnError::invalid(format!(
            "“{original_text}” has an impossible time"
        )));
    }
    Ok((hour, minute))
}

fn parse_day(words: &str, today: NaiveDate) -> Option<NaiveDate> {
    let w0 = today.weekday().num_days_from_monday() as i64;
    let monday = today.checked_sub_signed(TimeDelta::days(w0))?;

    match words {
        "today" | "tod" => return Some(today),
        "tomorrow" | "tmr" => return today.checked_add_signed(TimeDelta::days(1)),
        "yesterday" => return today.checked_sub_signed(TimeDelta::days(1)),
        "next week" => return monday.checked_add_signed(TimeDelta::days(7)),
        "next month" => return Some(add_months(today.with_day(1)?, 1)),
        "next year" => return NaiveDate::from_ymd_opt(today.year().checked_add(1)?, 1, 1),
        "eow" | "end of week" => {
            let offset = if w0 <= 4 { 4 } else { 11 };
            return monday.checked_add_signed(TimeDelta::days(offset));
        }
        "eom" | "end of month" => {
            return add_months(today.with_day(1)?, 1).checked_sub_signed(TimeDelta::days(1));
        }
        "eoy" | "end of year" => return NaiveDate::from_ymd_opt(today.year(), 12, 31),
        _ => {}
    }

    if let Some(caps) = WEEKDAY_PHRASE_RE.captures(words) {
        if is_weekday_word(&caps[2]) {
            let target_wd = weekday_singular(&caps[2])? as i64;
            if caps.get(1).map(|m| m.as_str()) == Some("next ") {
                return monday.checked_add_signed(TimeDelta::days(7 + target_wd));
            }
            let offset = (target_wd - w0 - 1).rem_euclid(7) + 1;
            return today.checked_add_signed(TimeDelta::days(offset));
        }
    }

    if let Some(caps) = REL_OFFSET_RE.captures(words) {
        let sign = &caps[1];
        if !sign.is_empty() || words.starts_with("in ") {
            let raw_count: i32 = caps[2].parse().ok()?;
            let count = if sign == "-" { -raw_count } else { raw_count };
            let unit = caps[3].as_bytes()[0];
            return match unit {
                b'd' => today.checked_add_signed(TimeDelta::days(count as i64)),
                b'w' => today.checked_add_signed(TimeDelta::days((count as i64) * 7)),
                b'm' => Some(add_months(today, count)),
                b'y' => Some(add_months(today, count.checked_mul(12)?)),
                _ => None,
            };
        }
    }

    if let Some(caps) = ISO_LOOSE_RE.captures(words) {
        let y: i32 = caps[1].parse().ok()?;
        let m: u32 = caps[2].parse().ok()?;
        let d: u32 = caps[3].parse().ok()?;
        return NaiveDate::from_ymd_opt(y, m, d);
    }

    let (m_num, d_str, y_opt) = if let Some(caps) = MONTH_DAY_RE.captures(words) {
        (
            month(&caps[1])?,
            caps.get(2)?.as_str(),
            caps.get(3).map(|m| m.as_str()),
        )
    } else if let Some(caps) = DAY_MONTH_RE.captures(words) {
        (
            month(&caps[2])?,
            caps.get(1)?.as_str(),
            caps.get(3).map(|m| m.as_str()),
        )
    } else if let Some(caps) = SLASH_DATE_RE.captures(words) {
        (
            caps[1].parse::<u32>().ok()?,
            caps.get(2)?.as_str(),
            caps.get(3).map(|m| m.as_str()),
        )
    } else {
        return None;
    };

    let d_num: u32 = d_str.parse().ok()?;
    if let Some(y_str) = y_opt {
        let mut y_num: i32 = y_str.parse().ok()?;
        if y_str.len() == 2 {
            y_num += 2000;
        }
        return NaiveDate::from_ymd_opt(y_num, m_num, d_num);
    }

    let cutoff = today.checked_sub_signed(TimeDelta::days(30))?;
    for yr in (today.year() - 1)..(today.year() + 9) {
        if let Some(found) = NaiveDate::from_ymd_opt(yr, m_num, d_num) {
            if found >= cutoff {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now_wed() -> NaiveDateTime {
        // Wednesday 2026-12-30 10:00:00
        NaiveDate::from_ymd_opt(2026, 12, 30)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
    }

    #[test]
    fn check_stored_dates_and_bounds() {
        assert_eq!(check("2027-01-15").unwrap(), "2027-01-15");
        assert_eq!(check("  2027-01-15 15:30:45  ").unwrap(), "2027-01-15T15:30");
        assert_eq!(check("1900-01-01").unwrap(), "1900-01-01");
        assert_eq!(check("2999-12-31T23:59").unwrap(), "2999-12-31T23:59");

        assert!(check("1899-12-31").is_err());
        assert!(check("3000-01-01").is_err());
        assert!(check("2027-02-29").is_err());
        assert!(check("2024-02-29").is_ok());
        assert!(check("2027-01-15T24:00").is_err());
        assert!(check("2027-01-15T12:60").is_err());

        // Consistent 1900..=2999 bound in parse_span too
        assert_eq!(parse("2999-06-15", now_wed()).unwrap(), "2999-06-15");
        assert!(parse("3000-01-01", now_wed()).is_err());
        assert!(parse("1899-12-31", now_wed()).is_err());
    }

    #[test]
    fn day_moment_and_follow() {
        assert_eq!(
            day("2027-01-15T15:00").unwrap(),
            NaiveDate::from_ymd_opt(2027, 1, 15).unwrap()
        );
        assert_eq!(
            moment("2027-01-15", false).unwrap(),
            NaiveDate::from_ymd_opt(2027, 1, 15)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
        );
        assert_eq!(
            moment("2027-01-15", true).unwrap(),
            NaiveDate::from_ymd_opt(2027, 1, 15)
                .unwrap()
                .and_hms_opt(23, 59, 59)
                .unwrap()
        );
        assert_eq!(
            moment("2027-01-15T15:00", true).unwrap(),
            NaiveDate::from_ymd_opt(2027, 1, 15)
                .unwrap()
                .and_hms_opt(15, 0, 0)
                .unwrap()
        );

        assert_eq!(
            follow("2027-01-01T15:00", "2027-01-01T16:30", "2027-01-08T10:00").unwrap(),
            Some("2027-01-08T11:30".to_string())
        );
        assert_eq!(
            follow("2027-01-01", "2027-01-03", "2027-01-10").unwrap(),
            Some("2027-01-12".to_string())
        );
        // Losing time on same-day span drops end
        assert_eq!(
            follow("2027-01-01T15:00", "2027-01-01T16:00", "2027-01-05").unwrap(),
            None
        );
        // Losing time on multi-day span preserves day count
        assert_eq!(
            follow("2027-01-01T15:00", "2027-01-03T16:00", "2027-01-05").unwrap(),
            Some("2027-01-07".to_string())
        );
    }

    #[test]
    fn humanize_full_date_heading_and_clock() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        assert_eq!(clock("2027-01-01T15:00"), "3pm");
        assert_eq!(clock("2027-01-01T10:30"), "10:30am");
        assert_eq!(clock("2027-01-01T12:00"), "12pm");
        assert_eq!(clock("2027-01-01T00:00"), "12am");

        assert_eq!(humanize("2026-12-29", today), "yesterday");
        assert_eq!(humanize("2026-12-30T15:00", today), "today 3pm");
        assert_eq!(humanize("2026-12-31", today), "tomorrow");
        assert_eq!(humanize("2027-01-01", today), "Fri");
        assert_eq!(humanize("2027-01-15", today), "Jan 15");
        assert_eq!(humanize("2028-01-15", today), "Jan 15 2028");

        assert_eq!(full_date("2027-01-08T15:00", today), "Fri Jan 8 3pm");
        assert_eq!(full_date("2028-01-08", today), "Sat Jan 8 2028");

        assert_eq!(heading("2026-12-30", today), "Today");
        assert_eq!(heading("2026-12-29T10:00", today), "Yesterday");
        assert_eq!(heading("2026-12-24", today), "Thu Dec 24");
        assert_eq!(heading("2025-12-24", today), "Wed Dec 24 2025");
    }

    #[test]
    fn weekday_month_and_add_months() {
        assert_eq!(weekday("mon"), Some(0));
        assert_eq!(weekday("Monday"), Some(0));
        assert_eq!(weekday("tues"), Some(1));
        assert_eq!(weekday("weds"), Some(2));
        assert_eq!(weekday("thur"), Some(3));
        assert_eq!(weekday("thurs"), Some(3));
        assert_eq!(weekday("fridays"), Some(4));
        assert_eq!(weekday("thus"), None);

        assert_eq!(month("jan"), Some(1));
        assert_eq!(month("January"), Some(1));
        assert_eq!(month("sept"), Some(9));
        assert_eq!(month("december"), Some(12));
        assert_eq!(month("foo"), None);

        let jan31 = NaiveDate::from_ymd_opt(2027, 1, 31).unwrap();
        assert_eq!(
            add_months(jan31, 1),
            NaiveDate::from_ymd_opt(2027, 2, 28).unwrap()
        );
        assert_eq!(
            add_months(jan31, 13),
            NaiveDate::from_ymd_opt(2028, 2, 29).unwrap()
        );
        assert_eq!(
            add_months(jan31, -2),
            NaiveDate::from_ymd_opt(2026, 11, 30).unwrap()
        );
    }

    #[test]
    fn typed_single_dates() {
        let now = now_wed();
        let cases = [
            ("today", "2026-12-30"),
            ("tod", "2026-12-30"),
            ("tomorrow", "2026-12-31"),
            ("tmr", "2026-12-31"),
            ("yesterday", "2026-12-29"),
            ("fri", "2027-01-01"),
            ("this fri", "2027-01-01"),
            ("wednesday", "2027-01-06"),
            ("next fri", "2027-01-08"),
            ("next week", "2027-01-04"),
            ("next month", "2027-01-01"),
            ("next year", "2027-01-01"),
            ("eow", "2027-01-01"),
            ("end of week", "2027-01-01"),
            ("eom", "2026-12-31"),
            ("end of month", "2026-12-31"),
            ("eoy", "2026-12-31"),
            ("end of year", "2026-12-31"),
            ("+3d", "2027-01-02"),
            ("-3d", "2026-12-27"),
            ("in 2 weeks", "2027-01-13"),
            ("+2m", "2027-02-28"),
            ("in 1y", "2027-12-30"),
            ("jan 15", "2027-01-15"),
            ("15 January", "2027-01-15"),
            ("Jan 15th, 2028", "2028-01-15"),
            ("1/15", "2027-01-15"),
            ("1/15/28", "2028-01-15"),
            ("1/15/2028", "2028-01-15"),
            ("2027-01-15", "2027-01-15"),
            ("2027-01-15 15:00", "2027-01-15T15:00"),
            ("2027-01-15T15:00", "2027-01-15T15:00"),
            ("fri 3pm", "2027-01-01T15:00"),
            ("3:30pm on fri", "2027-01-01T15:30"),
            ("by fri @ 3pm", "2027-01-01T15:00"),
            ("due before jan 15", "2027-01-15"),
            ("noon tomorrow", "2026-12-31T12:00"),
            ("this evening", "2026-12-30"),
            ("tonight 8pm", "2026-12-30T20:00"),
            ("fri morning 9am", "2027-01-01T09:00"),
            ("3pm", "2026-12-30T15:00"),
            ("9am", "2026-12-31T09:00"),
        ];
        for (typed, expected) in cases {
            assert_eq!(parse(typed, now).unwrap(), expected, "failed for {typed:?}");
        }

        // RFC3339 conversion to local wall-clock time
        let rfc_res = parse("2027-01-15T15:00:00Z", now).unwrap();
        assert!(rfc_res.starts_with("2027-01-1"));
        assert!(rfc_res.contains('T'));
    }

    #[test]
    fn nonsense_and_ranges_in_parse_are_refused() {
        let now = now_wed();
        for bad in [
            "",
            "soon",
            "feb 31",
            "13/45",
            "25:00",
            "2027-13-01",
            "3",
            "fri 13pm",
            "fri 3-4pm",
            "jan 12-14",
        ] {
            assert!(parse(bad, now).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn time_ranges_including_am_pm_flip_bug_fix() {
        let now = now_wed();
        let cases = [
            ("fri 3-4pm", ("2027-01-01T15:00", "2027-01-01T16:00")),
            ("fri 11-1pm", ("2027-01-01T11:00", "2027-01-01T13:00")),
            ("fri 9:30am to 11am", ("2027-01-01T09:30", "2027-01-01T11:00")),
            ("14:00-15:30 tomorrow", ("2026-12-31T14:00", "2026-12-31T15:30")),
            // CRITICAL BUG FIX: start has no am/pm and start >= end -> flip am <-> pm!
            ("fri 11-1am", ("2027-01-01T23:00", "2027-01-02T01:00")),
            ("fri 11-12am", ("2027-01-01T23:00", "2027-01-02T00:00")),
            ("fri 9-11am", ("2027-01-01T09:00", "2027-01-01T11:00")),
            ("fri 11am-1am", ("2027-01-01T11:00", "2027-01-02T01:00")),
            ("fri 10pm to 1am", ("2027-01-01T22:00", "2027-01-02T01:00")),
            ("fri 15:00 to 4pm", ("2027-01-01T15:00", "2027-01-01T16:00")),
            ("fri 22-1am", ("2027-01-01T22:00", "2027-01-02T01:00")),
            ("fri 22:00-1:00", ("2027-01-01T22:00", "2027-01-02T01:00")),
        ];
        for (typed, (s, e)) in cases {
            assert_eq!(
                parse_span(typed, now).unwrap(),
                (s.to_string(), Some(e.to_string())),
                "failed for {typed:?}"
            );
        }
    }

    #[test]
    fn multi_day_ranges() {
        let now = now_wed();
        let cases = [
            ("jan 12-14", ("2027-01-12", "2027-01-14")),
            ("jan 12-14 2028", ("2028-01-12", "2028-01-14")),
            ("mon-wed", ("2027-01-04", "2027-01-06")),
            ("fri to mon", ("2027-01-01", "2027-01-04")),
            ("from jan 3 through jan 5", ("2027-01-03", "2027-01-05")),
            ("from jan 3 until jan 5", ("2027-01-03", "2027-01-05")),
            ("dec 28 to today", ("2026-12-28", "2026-12-30")),
            ("mon 3pm to mon 5pm", ("2027-01-04T15:00", "2027-01-04T17:00")),
            ("mon 3pm to wed 5pm", ("2027-01-04T15:00", "2027-01-06T17:00")),
            ("fri to fri", ("2027-01-01", "2027-01-08")),
            ("yesterday to tomorrow 5pm", ("2026-12-29", "2026-12-31T17:00")),
        ];
        for (typed, (s, e)) in cases {
            assert_eq!(
                parse_span(typed, now).unwrap(),
                (s.to_string(), Some(e.to_string())),
                "failed for {typed:?}"
            );
        }

        let err = parse_span("fri to tomorrow", now).unwrap_err();
        assert!(err.to_string().contains("ends before it starts"));
    }

    #[test]
    fn past_dates_including_same_weekday_future_time_and_leap_day() {
        let now = now_wed(); // Wed 2026-12-30 10:00
        let cases = [
            ("mon", "2026-12-28"),
            ("wed", "2026-12-30"),
            ("thu", "2026-12-24"),
            ("yesterday", "2026-12-29"),
            ("today", "2026-12-30"),
            ("jan 12", "2026-01-12"),
            ("12/24", "2026-12-24"),
            ("dec 31", "2025-12-31"),
            ("yesterday 1-2pm", "2026-12-29T13:00"),
            ("2026-11-02", "2026-11-02"),
            ("-3d", "2026-12-27"),
            ("wed 9am", "2026-12-30T09:00"),
            // CRITICAL BUG FIX: wed 2pm on Wednesday 10am must go back 14 days to 2026-12-23T14:00
            ("wed 2pm", "2026-12-23T14:00"),
            ("2pm", "2026-12-29T14:00"),
            ("feb 29", "2024-02-29"),
            ("2/29 3pm", "2024-02-29T15:00"),
        ];
        for (typed, expected) in cases {
            assert_eq!(past(typed, now).unwrap(), expected, "failed for {typed:?}");
        }

        // Leap day on 2025-01-15 -> 2024-02-29
        let jan_2025 = NaiveDate::from_ymd_opt(2025, 1, 15)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        assert_eq!(past("2/29", jan_2025).unwrap(), "2024-02-29");

        // Explicitly future phrases rejected
        for future in [
            "tomorrow",
            "+3d",
            "2027-03-01",
            "next friday",
            "in 2 weeks",
            "eom",
            "dec 30 2pm",
            "today 2pm",
        ] {
            assert!(past(future, now).is_err(), "expected error for {future:?}");
        }
    }

    #[test]
    fn split_trailing_extractions_and_guards() {
        let now = now_wed();
        let cases = [
            ("Send proposal by friday 3pm", "Send proposal", "by friday 3pm"),
            ("Call the bank tomorrow", "Call the bank", "tomorrow"),
            ("File 1099s jan 31", "File 1099s", "jan 31"),
            ("Read chapter 1/2", "Read chapter 1/2", ""),
            ("Study SAT", "Study SAT", ""),
            ("Read John 3:16", "Read John 3:16", ""),
            ("Notes from monday", "Notes from monday", ""),
            ("Plan for next week", "Plan for next week", ""),
            ("Shop Black Friday", "Shop Black Friday", ""),
            ("Read USA Today", "Read USA Today", ""),
            ("Friday", "Friday", ""),
            ("Draft appendix 3 a", "Draft appendix 3 a", ""),
            // Dash separator after normal word is NOT rejected as broken range
            ("Review PR - tomorrow", "Review PR", "tomorrow"),
            ("Review 12 — fri", "Review 12", "fri"),
            ("Trip mon - wed", "Trip", "mon - wed"),
        ];
        for (line, title, phrase) in cases {
            let (t, p, _) = split_trailing(line, now);
            assert_eq!((t.as_str(), p.as_str()), (title, phrase), "failed for {line:?}");
        }

        // Half-range / partial date warnings
        for partial in [
            "Trip 12 - 14 jan",
            "Trip early jan - feb 3",
            "Trip sat - tomorrow",
            "Trip wed — fri 3pm",
            "Call noon - fri",
            "Payroll every friday starting jan 4",
        ] {
            let (t, p, warn) = split_trailing(partial, now);
            assert_eq!((t.as_str(), p.as_str()), (partial, ""));
            assert!(
                warn.as_deref().unwrap_or("").contains("only part of a date"),
                "expected partial-date warning for {partial:?}, got {warn:?}"
            );
        }

        // Unknown `every <date>` warning
        let (t, p, warn) = split_trailing("Check things every tomorrow", now);
        assert_eq!((t.as_str(), p.as_str()), ("Check things every tomorrow", ""));
        assert!(warn.unwrap().contains("not a way of repeating"));
    }
}
