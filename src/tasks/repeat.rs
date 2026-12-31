//! Recurrence rules (`every friday`, `every 2 weeks`, `every month on the last day`, etc.),
//! canonical round-trip formatting, O(1) occurrence stepping, and trailing capture splitting.

use std::fmt;
use std::sync::LazyLock;

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::{BnError, Result};
use crate::tasks::dates;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepeatUnit {
    Day,
    Week,
    Month,
    Year,
}

impl RepeatUnit {
    pub fn as_str(self) -> &'static str {
        match self {
            RepeatUnit::Day => "day",
            RepeatUnit::Week => "week",
            RepeatUnit::Month => "month",
            RepeatUnit::Year => "year",
        }
    }
}

impl fmt::Display for RepeatUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical recurrence rule stored on an item.
///
/// `Display` produces a canonical string that round-trips back to the identical `Rule`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub unit: RepeatUnit,
    pub every: u32,
    /// Weekdays (`0` = Monday .. `6` = Sunday), sorted and deduplicated.
    pub days: Vec<u32>,
    /// Day of the month (`1..=31`, `-1` = last day of month, `0` = unset).
    pub on: i32,
    /// Nth weekday of the month (`1..=4`, `-1` = last, `0` = unset).
    pub nth: i32,
    /// Count from completion date rather than scheduled date.
    pub after_done: bool,
    /// Optional inclusive end date in `YYYY-MM-DD` form.
    pub until: Option<String>,
}

/// Result of parsing a user-typed repeat phrase (which may include an initial date/time span).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRepeat {
    pub rule: Rule,
    pub start: Option<String>,
    pub end: Option<String>,
}

static START_UNTIL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?) (?:starting|from|beginning)(?: on)? (.+?) until (.+)$").unwrap()
});

static UNTIL_START_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?) until (.+?) (?:starting|from|beginning)(?: on)? (.+)$").unwrap()
});

static UNTIL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+?) until (.+)$").unwrap());

static STARTING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?) (?:starting|from|beginning)(?: on)? (.+)$").unwrap());

static AFTER_DONE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r" after (?:it is |it's |being )?(?:done|finished)$").unwrap());

static TRAILING_TIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?) (?:at )?((?:from )?\d\S*(?: ?(?:am|pm|-|–|to) ?\S*)*|noon)$").unwrap()
});

static UNIT_RULE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(\d{1,3}|[a-z]+) )?(day|week|month|quarter|year)s?(?: on (.+))?$").unwrap()
});

static FIRST_LAST_MONTH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(first|last)(?: of the month)?$").unwrap());

static WEEKDAY_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*(?:,|\band\b|&|\+|\s)\s*").unwrap());

static DOM_CLEAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^the | of (?:the|each|every) month$| of the quarter$").unwrap());

static DOM_ORDINAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,2})(?:st|nd|rd|th)$").unwrap());

static NAMES_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:the )?(?:[a-z]+\.? \d{1,2}(?:st|nd|rd|th)?|\d{1,2}(?:st|nd|rd|th)? [a-z]+\.?|\d{1,2}/\d{1,2})$",
    )
    .unwrap()
});

fn nth_name(nth: i32) -> &'static str {
    match nth {
        1 => "first",
        2 => "second",
        3 => "third",
        4 => "fourth",
        -1 => "last",
        _ => "first",
    }
}

fn parse_nth(word: &str) -> Option<i32> {
    match word {
        "first" | "1st" => Some(1),
        "second" | "2nd" => Some(2),
        "third" | "3rd" => Some(3),
        "fourth" | "4th" => Some(4),
        "last" => Some(-1),
        _ => None,
    }
}

fn ordinal(n: i32) -> String {
    let rem100 = n.rem_euclid(100);
    let suffix = if (10..=20).contains(&rem100) {
        "th"
    } else {
        match n.rem_euclid(10) {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    format!("{n}{suffix}")
}

impl Rule {
    pub fn new(unit: RepeatUnit) -> Self {
        Self {
            unit,
            every: 1,
            days: Vec::new(),
            on: 0,
            nth: 0,
            after_done: false,
            until: None,
        }
    }

    /// Whether `day` satisfies this rule's calendar constraints (`days` / `on` / `nth`).
    /// Interval-only rules like `every 2 weeks` fit any day.
    pub fn fits(&self, day: NaiveDate) -> bool {
        (self.days.is_empty() && self.on == 0) || self.first(day) == day
    }

    /// Default starting date from `today`: `today` itself if it fits, or the next date that fits.
    pub fn first(&self, today: NaiveDate) -> NaiveDate {
        if self.days.is_empty() && self.on == 0 {
            return today;
        }
        let mut single = self.clone();
        single.every = 1;
        single.after_done = false;
        single.until = None;
        let Some(yesterday) = today.checked_sub_signed(TimeDelta::days(1)) else {
            return today;
        };
        single
            .first_after_anchor_gt(yesterday, yesterday)
            .unwrap_or(today)
    }

    /// Compute the first occurrence strictly after `after`, counting pace from `day`
    /// (or from `after` when `self.after_done` is true). Returns `None` if past `self.until`.
    ///
    /// Computed in O(1) arithmetic even across multi-year or multi-decade gaps.
    pub fn next(&self, day: NaiveDate, after: NaiveDate) -> Option<NaiveDate> {
        let anchor = if self.after_done { after } else { day };
        let target = anchor.max(after);
        let found = self.first_after_anchor_gt(anchor, target)?;
        if !(1900..=2999).contains(&found.year()) {
            return None;
        }
        if let Some(u) = self.until.as_deref() {
            if !u.is_empty() {
                let until_day = dates::day(u).ok()?;
                if found > until_day {
                    return None;
                }
            }
        }
        Some(found)
    }

    /// Pin a loose monthly rule starting on day 29..=31 so stepping across February
    /// preserves the 29th/30th/31st in subsequent months.
    pub fn pinned(&self, day: NaiveDate) -> Rule {
        let loose = self.unit == RepeatUnit::Month
            && self.on == 0
            && self.nth == 0
            && !self.after_done;
        if loose && day.day() > 28 {
            let mut copy = self.clone();
            copy.on = day.day() as i32;
            copy
        } else {
            self.clone()
        }
    }

    /// Iterator of occurrences strictly after `day`, stopping at `self.until` (if set).
    pub fn onward(&self, day: NaiveDate) -> impl Iterator<Item = NaiveDate> + '_ {
        let until_limit = self
            .until
            .as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|s| dates::day(s).ok());

        let mut cursor = day;
        std::iter::from_fn(move || {
            let found = self.first_after_anchor_gt(day, cursor)?;
            if !(1900..=2999).contains(&found.year()) {
                return None;
            }
            if let Some(limit) = until_limit {
                if found > limit {
                    return None;
                }
            }
            cursor = found;
            Some(found)
        })
    }

    /// Core O(1) stepper: finds the earliest date `d > target` on the schedule anchored at `start`.
    /// Callers guarantee `target >= start`.
    fn first_after_anchor_gt(&self, start: NaiveDate, target: NaiveDate) -> Option<NaiveDate> {
        let every = (self.every.max(1)) as i64;
        match self.unit {
            RepeatUnit::Day => {
                let diff = (target - start).num_days();
                let k = (diff / every) + 1;
                start.checked_add_signed(TimeDelta::days(k.checked_mul(every)?))
            }
            RepeatUnit::Week if self.days.is_empty() => {
                let step = 7_i64.checked_mul(every)?;
                let diff = (target - start).num_days();
                let k = (diff / step) + 1;
                start.checked_add_signed(TimeDelta::days(k.checked_mul(step)?))
            }
            RepeatUnit::Week => {
                let min_wd = *self.days.iter().min()? as i64;
                let start_w0 = start.weekday().num_days_from_monday() as i64;
                let monday = start.checked_sub_signed(TimeDelta::days(start_w0))?;
                let first_cand = target.checked_add_signed(TimeDelta::days(1))?;
                let days_since_monday = (first_cand - monday).num_days();
                let cand_week = days_since_monday.div_euclid(7);
                let rem = cand_week.rem_euclid(every);

                if rem == 0 {
                    // `first_cand` is inside an active week; scan at most the remaining days of this week.
                    let cand_wd = first_cand.weekday().num_days_from_monday() as i64;
                    for offset in 0..=(6 - cand_wd) {
                        let d = first_cand.checked_add_signed(TimeDelta::days(offset))?;
                        let wd = d.weekday().num_days_from_monday();
                        if self.days.contains(&wd) {
                            return Some(d);
                        }
                    }
                    let next_week = cand_week.checked_add(every)?;
                    let total_days = next_week.checked_mul(7)?.checked_add(min_wd)?;
                    monday.checked_add_signed(TimeDelta::days(total_days))
                } else {
                    // Jump directly in O(1) to the first matching weekday of the next active week.
                    let next_week = cand_week.checked_add(every - rem)?;
                    let total_days = next_week.checked_mul(7)?.checked_add(min_wd)?;
                    monday.checked_add_signed(TimeDelta::days(total_days))
                }
            }
            RepeatUnit::Month | RepeatUnit::Year => {
                let mult = if self.unit == RepeatUnit::Year { 12 } else { 1 };
                let step_months = (self.every.max(1) as i32).checked_mul(mult)?;
                let start_ym = start
                    .year()
                    .checked_mul(12)?
                    .checked_add(start.month() as i32 - 1)?;
                let target_ym = target
                    .year()
                    .checked_mul(12)?
                    .checked_add(target.month() as i32 - 1)?;
                let diff_months = (target_ym - start_ym).max(0);
                let k0 = diff_months / step_months;

                // Jump directly to the month containing `target` and test at most 2 steps.
                for k in [k0, k0.checked_add(1)?, k0.checked_add(2)?] {
                    let months_offset = k.checked_mul(step_months)?;
                    let base = dates::add_months(start, months_offset);
                    let cand = self.in_month(base)?;
                    if cand > target {
                        return Some(cand);
                    }
                }
                None
            }
        }
    }

    fn in_month(&self, base: NaiveDate) -> Option<NaiveDate> {
        let first_of_month = base.with_day(1)?;
        let last_of_month =
            dates::add_months(first_of_month, 1).checked_sub_signed(TimeDelta::days(1))?;

        if self.nth > 0 {
            let target_wd = *self.days.first()? as i32;
            let first_wd = first_of_month.weekday().num_days_from_monday() as i32;
            let offset = (target_wd - first_wd).rem_euclid(7);
            let dom = (1 + offset + 7 * (self.nth - 1)) as u32;
            return base.with_day(dom);
        }
        if self.nth < 0 {
            let target_wd = *self.days.first()? as i32;
            let last_wd = last_of_month.weekday().num_days_from_monday() as i32;
            let back = (last_wd - target_wd).rem_euclid(7) as i64;
            return last_of_month.checked_sub_signed(TimeDelta::days(back));
        }
        if self.on < 0 {
            return Some(last_of_month);
        }
        if self.on > 0 {
            let dom = (self.on as u32).min(last_of_month.day());
            return base.with_day(dom);
        }
        Some(base)
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = self
            .days
            .iter()
            .filter_map(|&d| dates::WEEKDAYS.get(d as usize).copied())
            .collect::<Vec<_>>()
            .join(", ");
        let unit_phrase = if self.every > 1 {
            format!("every {} {}s", self.every, self.unit.as_str())
        } else {
            format!("every {}", self.unit.as_str())
        };

        let mut text = if self.nth != 0 {
            format!("{unit_phrase} on the {} {names}", nth_name(self.nth))
        } else if self.on != 0 {
            if self.on < 0 {
                format!("{unit_phrase} on the last day")
            } else {
                format!("{unit_phrase} on the {}", ordinal(self.on))
            }
        } else if self.unit == RepeatUnit::Week
            && self.every == 1
            && self.days.as_slice() == [0, 1, 2, 3, 4]
        {
            "every weekday".to_string()
        } else if !self.days.is_empty() {
            if self.every == 1 {
                format!("every {names}")
            } else {
                format!("{unit_phrase} on {names}")
            }
        } else {
            unit_phrase
        };

        if self.after_done {
            text.push_str(" after done");
        }
        if let Some(u) = self.until.as_deref() {
            if !u.is_empty() {
                text.push_str(" until ");
                text.push_str(u);
            }
        }
        f.write_str(&text)
    }
}

/// Parse a user-typed repeat phrase (e.g. `"every tue 10-11am"`, `"every weekday starting mon 9-9:15am"`,
/// `"fortnightly"`, `"every 3 days after done"`).
pub fn parse(text: &str, now: NaiveDateTime) -> Result<ParsedRepeat> {
    let parsed = parse_inner(text, now)?;
    if let Some(u) = parsed.rule.until.as_deref() {
        let first_day = match parsed.start.as_deref() {
            Some(s) => dates::day(s)?,
            None => parsed.rule.first(now.date()),
        };
        if first_day > dates::day(u)? {
            return Err(BnError::invalid(format!(
                "“{text}” is over before it starts"
            )));
        }
    }
    Ok(parsed)
}

/// Validate a stored `repeat` rule on an item, normalizing it to its canonical string.
///
/// Refuses rules that embed a start date/time (which belong in `due` or `start`) or non-ISO `until` dates,
/// while allowing stored rules whose `until` date is already in the past.
pub fn check(text: &str, now: NaiveDateTime) -> Result<String> {
    let parsed = parse_inner(text, now)?;
    if parsed.start.is_some() {
        return Err(BnError::invalid(format!(
            "`repeat` should not say when it starts, as “{text}” does; that goes in `due` or `start`"
        )));
    }
    if let Some(u) = parsed.rule.until.as_deref() {
        if !text.contains(u) {
            return Err(BnError::invalid(format!(
                "in `repeat`, “{text}” should give its last day as a date like 2027-01-15"
            )));
        }
    }
    Ok(parsed.rule.to_string())
}

/// Parse a stored canonical rule directly into a [`Rule`] (independent of wall-clock date).
pub fn read_stored(text: &str) -> Result<Rule> {
    let epoch = NaiveDate::from_ymd_opt(2000, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    let parsed = parse_inner(text, epoch)?;
    if parsed.start.is_some() {
        return Err(BnError::invalid(format!(
            "`repeat` should not say when it starts, as “{text}” does; that goes in `due` or `start`"
        )));
    }
    if let Some(u) = parsed.rule.until.as_deref() {
        if !text.contains(u) {
            return Err(BnError::invalid(format!(
                "in `repeat`, “{text}” should give its last day as a date like 2027-01-15"
            )));
        }
    }
    Ok(parsed.rule)
}

/// Split a trailing `"every ..."` recurrence phrase from a capture line (case-insensitively).
///
/// Propagates [`BnError::Ambiguous`] (e.g. `"every second friday"`) so ambiguous rules are never
/// silently swallowed into the title; returns `(text, "")` if no valid trailing repeat phrase is present.
pub fn split_trailing(text: &str, now: NaiveDateTime) -> Result<(String, String)> {
    let mut in_word = false;
    let mut word_index = 0usize;

    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            in_word = false;
            continue;
        }
        if in_word {
            continue;
        }
        in_word = true;
        word_index += 1;
        if word_index == 1 {
            continue;
        }

        let rest = &text[idx..];
        let first_word = rest.split_whitespace().next().unwrap_or("");
        if !first_word.eq_ignore_ascii_case("every") {
            continue;
        }
        let after_every = rest[first_word.len()..].trim();
        if after_every.is_empty() {
            continue;
        }

        match parse(rest, now) {
            Ok(_) => {
                let raw_head = text[..idx].trim_end();
                let cleaned_head = dates::before(raw_head);
                if !cleaned_head.is_empty() {
                    return Ok((cleaned_head, rest.trim().to_string()));
                }
            }
            Err(err @ BnError::Ambiguous { .. }) => return Err(err),
            Err(_) => continue,
        }
    }

    Ok((text.to_string(), String::new()))
}

fn expand_short(lower: &str) -> Option<String> {
    let (first, rest) = match lower.split_once(' ') {
        Some((f, r)) => (f, Some(r)),
        None => (lower, None),
    };
    let expanded = match first {
        "daily" => "every day",
        "weekly" => "every week",
        "monthly" => "every month",
        "quarterly" => "every quarter",
        "yearly" | "annually" => "every year",
        "weekdays" => "every weekday",
        "fortnightly" => "every 2 weeks",
        _ => return None,
    };
    Some(match rest {
        Some(r) => format!("{expanded} {r}"),
        None => expanded.to_string(),
    })
}

fn not_understood(text: &str) -> BnError {
    BnError::invalid(format!(
        "“{text}” is not a way of repeating I understand (try “every friday”, “every 2 weeks”, “every month on the 15th”)"
    ))
}

fn parse_inner(text: &str, now: NaiveDateTime) -> Result<ParsedRepeat> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = collapsed.to_lowercase();
    let expanded = expand_short(&lower).unwrap_or(lower);

    let Some(rest) = expanded.strip_prefix("every ") else {
        return Err(not_understood(&collapsed));
    };

    let mut words = rest.to_string();
    let mut after_done = false;
    if AFTER_DONE_RE.is_match(&words) {
        words = AFTER_DONE_RE.replace(&words, "").into_owned();
        after_done = true;
    }

    let mut until_raw: Option<String> = None;
    let mut begins = String::new();

    if let Some(caps) = START_UNTIL_RE.captures(&words) {
        let w = caps[1].to_string();
        begins = caps[2].to_string();
        until_raw = Some(caps[3].to_string());
        words = w;
    } else if let Some(caps) = UNTIL_START_RE.captures(&words) {
        let w = caps[1].to_string();
        until_raw = Some(caps[2].to_string());
        begins = caps[3].to_string();
        words = w;
    } else {
        if let Some(caps) = UNTIL_RE.captures(&words) {
            let w = caps[1].to_string();
            until_raw = Some(caps[2].to_string());
            words = w;
        }
        if let Some(caps) = STARTING_RE.captures(&words) {
            let w = caps[1].to_string();
            begins = caps[2].to_string();
            words = w;
        }
    }

    if AFTER_DONE_RE.is_match(&words) {
        words = AFTER_DONE_RE.replace(&words, "").into_owned();
        after_done = true;
    }

    let until = match until_raw {
        Some(u_str) => {
            let parsed_u = dates::parse(&u_str, now)?;
            Some(parsed_u[..10].to_string())
        }
        None => None,
    };

    let mut time = String::new();
    let mut core = read_core(&words, now)?;
    if core.is_none() {
        if let Some(caps) = TRAILING_TIME_RE.captures(&words) {
            core = read_core(&caps[1], now)?;
            time = caps[2].to_string();
        }
    }

    let Some((mut rule, rule_day)) = core else {
        return Err(not_understood(&collapsed));
    };
    if after_done && (!rule.days.is_empty() || rule.on != 0) {
        return Err(not_understood(&collapsed));
    }

    rule.after_done = after_done;
    rule.until = until;

    if !begins.is_empty() && time.is_empty() && dates::only_time(&begins) {
        time = std::mem::take(&mut begins);
    }

    let (first, last) = if !begins.is_empty() {
        let (s, e) = dates::parse_span(&begins, now)?;
        (Some(s), e)
    } else {
        (None, None)
    };

    if let Some(l) = last.as_deref() {
        let f = first.as_deref().unwrap_or("");
        if !f.contains('T')
            || (dates::moment(l, false)? - dates::moment(f, false)?) > TimeDelta::days(1)
        {
            return Err(not_understood(&collapsed));
        }
    }
    if !time.is_empty() && first.as_deref().is_some_and(|f| f.contains('T')) {
        return Err(not_understood(&collapsed));
    }

    let said = first.is_some() || rule_day.is_some();
    let earliest = match first.as_deref() {
        Some(f) => dates::day(f)?,
        None => now.date(),
    };

    let mut pace = rule.clone();
    pace.until = None;
    pace.after_done = false;

    let mut day = rule_day.unwrap_or_else(|| rule.first(earliest));
    if day < earliest {
        let prev = earliest
            .checked_sub_signed(TimeDelta::days(1))
            .ok_or_else(|| not_understood(&collapsed))?;
        day = pace
            .next(day, prev)
            .ok_or_else(|| not_understood(&collapsed))?;
    }

    let (start, end) = if !said && time.is_empty() {
        (None, None)
    } else if let Some(f) = first.as_deref().filter(|f| f.contains('T')) {
        let (s, e) = dates::on_day(&day.format("%Y-%m-%d").to_string(), f, last.as_deref())?;
        (Some(s), e)
    } else {
        let expr = if time.is_empty() {
            day.format("%Y-%m-%d").to_string()
        } else {
            format!("{} {time}", day.format("%Y-%m-%d"))
        };
        let (mut s, mut e) = dates::parse_span(&expr, now)?;
        let end_or_start = e.as_deref().unwrap_or(&s);
        if !said && dates::moment(end_or_start, true)? < now {
            let next_day = pace
                .next(day, now.date())
                .ok_or_else(|| not_understood(&collapsed))?;
            let next_expr = if time.is_empty() {
                next_day.format("%Y-%m-%d").to_string()
            } else {
                format!("{} {time}", next_day.format("%Y-%m-%d"))
            };
            let (ns, ne) = dates::parse_span(&next_expr, now)?;
            s = ns;
            e = ne;
        }
        (Some(s), e)
    };

    Ok(ParsedRepeat { rule, start, end })
}

fn read_core(words: &str, now: NaiveDateTime) -> Result<Option<(Rule, Option<NaiveDate>)>> {
    if matches!(words, "weekday" | "workday") {
        let mut r = Rule::new(RepeatUnit::Week);
        r.days = vec![0, 1, 2, 3, 4];
        return Ok(Some((r, None)));
    }
    if matches!(words, "weekend" | "weekends") {
        let mut r = Rule::new(RepeatUnit::Week);
        r.days = vec![5, 6];
        return Ok(Some((r, None)));
    }

    if let Some(caps) = UNIT_RULE_RE.captures(words) {
        let (unit, size) = match &caps[2] {
            "day" => (RepeatUnit::Day, 1u32),
            "week" => (RepeatUnit::Week, 1u32),
            "month" => (RepeatUnit::Month, 1u32),
            "quarter" => (RepeatUnit::Month, 3u32),
            "year" => (RepeatUnit::Year, 1u32),
            _ => return Ok(None),
        };
        let count = match caps.get(1).map(|m| m.as_str()) {
            None => 1u32,
            Some(s) if s.chars().all(|c| c.is_ascii_digit()) => s.parse::<u32>().unwrap_or(0),
            Some(s) => match s {
                "other" | "two" => 2,
                "three" => 3,
                "four" => 4,
                "five" => 5,
                "six" => 6,
                _ => 0,
            },
        };
        if count == 0 {
            return Ok(None);
        }

        let mut rule = Rule::new(unit);
        rule.every = count * size;

        let Some(on_target) = caps.get(3).map(|m| m.as_str()) else {
            return Ok(Some((rule, None)));
        };

        return match unit {
            RepeatUnit::Week => {
                let days = parse_weekdays(on_target);
                if days.is_empty() {
                    Ok(None)
                } else {
                    rule.days = days;
                    Ok(Some((rule, None)))
                }
            }
            RepeatUnit::Month => {
                let normalized = FIRST_LAST_MONTH_RE.replace(on_target, "$1 day");
                if let Some((on, nth, days)) = parse_day_of_month(&normalized) {
                    rule.on = on;
                    rule.nth = nth;
                    rule.days = days;
                    Ok(Some((rule, None)))
                } else {
                    Ok(None)
                }
            }
            RepeatUnit::Year => {
                if names_a_date(on_target) {
                    let parsed = dates::parse(on_target, now)?;
                    let d = dates::day(&parsed)?;
                    Ok(Some((rule, Some(d))))
                } else {
                    Ok(None)
                }
            }
            RepeatUnit::Day => Ok(None),
        };
    }

    let (has_other, wd_rest) = match words.strip_prefix("other ") {
        Some(r) => (true, r),
        None => (false, words),
    };
    let wds = parse_weekdays(wd_rest);
    if !wds.is_empty() {
        let mut rule = Rule::new(RepeatUnit::Week);
        rule.every = if has_other { 2 } else { 1 };
        rule.days = wds;
        return Ok(Some((rule, None)));
    }

    if let Some((first_word, rest)) = words.split_once(' ') {
        if matches!(first_word, "second" | "2nd") && !parse_weekdays(rest).is_empty() {
            return Err(BnError::ambiguous(
                format!(
                    "“every {words}” could mean two things: say 'every other {rest}' or 'every month on the {words}'"
                ),
                Vec::new(),
            ));
        }
    }

    if let Some((on, nth, days)) = parse_day_of_month(words) {
        let mut rule = Rule::new(RepeatUnit::Month);
        rule.on = on;
        rule.nth = nth;
        rule.days = days;
        return Ok(Some((rule, None)));
    }

    if names_a_date(words) {
        let parsed = dates::parse(words, now)?;
        let d = dates::day(&parsed)?;
        return Ok(Some((Rule::new(RepeatUnit::Year), Some(d))));
    }

    Ok(None)
}

fn parse_weekdays(words: &str) -> Vec<u32> {
    let mut found = Vec::new();
    for part in WEEKDAY_SPLIT_RE.split(words) {
        if part.is_empty() {
            continue;
        }
        let Some(wd) = dates::weekday(part) else {
            return Vec::new();
        };
        if !found.contains(&wd) {
            found.push(wd);
        }
    }
    found.sort_unstable();
    found
}

fn parse_day_of_month(words: &str) -> Option<(i32, i32, Vec<u32>)> {
    let cleaned = DOM_CLEAN_RE.replace_all(words, "");
    let s = cleaned.trim();
    if s == "last day" {
        return Some((-1, 0, Vec::new()));
    }
    if s == "first day" {
        return Some((1, 0, Vec::new()));
    }
    if let Some(caps) = DOM_ORDINAL_RE.captures(s) {
        if let Ok(dom) = caps[1].parse::<i32>() {
            if (1..=31).contains(&dom) {
                return Some((dom, 0, Vec::new()));
            }
        }
    }
    if let Some((nth_str, name)) = s.split_once(' ') {
        if let (Some(nth), Some(wd)) = (parse_nth(nth_str), dates::weekday(name)) {
            return Some((0, nth, vec![wd]));
        }
    }
    None
}

fn names_a_date(words: &str) -> bool {
    NAMES_DATE_RE.is_match(words)
        && words
            .split_whitespace()
            .any(|w| w.contains('/') || dates::month(w).is_some())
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

    fn falls(text: &str, count: usize, now: NaiveDateTime) -> Vec<String> {
        let parsed = parse(text, now).unwrap();
        let first = match parsed.start.as_deref() {
            Some(s) => dates::day(s).unwrap(),
            None => parsed.rule.first(now.date()),
        };
        let mut found = vec![first];
        while found.len() < count {
            let last = *found.last().unwrap();
            let Some(following) = parsed.rule.next(last, last) else {
                break;
            };
            found.push(following);
        }
        found
            .into_iter()
            .map(|d| format!("{} {}", d.format("%b"), d.day()))
            .collect()
    }

    #[test]
    fn ways_to_say_it_and_display_roundtrip() {
        let now = now_wed();
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "every friday",
                "every friday",
                &["Jan 1", "Jan 8", "Jan 15", "Jan 22"],
            ),
            (
                "every other fri",
                "every 2 weeks on friday",
                &["Jan 1", "Jan 15", "Jan 29", "Feb 12"],
            ),
            (
                "every mon, wed and fri",
                "every monday, wednesday, friday",
                &["Dec 30", "Jan 1", "Jan 4", "Jan 6"],
            ),
            (
                "weekdays",
                "every weekday",
                &["Dec 30", "Dec 31", "Jan 1", "Jan 4"],
            ),
            (
                "fortnightly",
                "every 2 weeks",
                &["Dec 30", "Jan 13", "Jan 27", "Feb 10"],
            ),
            (
                "every 2 weeks starting jan 8",
                "every 2 weeks",
                &["Jan 8", "Jan 22", "Feb 5", "Feb 19"],
            ),
            (
                "every month on the 31st",
                "every month on the 31st",
                &["Dec 31", "Jan 31", "Feb 28", "Mar 31"],
            ),
            (
                "every last day of the month",
                "every month on the last day",
                &["Dec 31", "Jan 31", "Feb 28", "Mar 31"],
            ),
            (
                "every month on the first",
                "every month on the 1st",
                &["Jan 1", "Feb 1", "Mar 1", "Apr 1"],
            ),
            (
                "every first monday",
                "every month on the first monday",
                &["Jan 4", "Feb 1", "Mar 1", "Apr 5"],
            ),
            (
                "every month on the last friday",
                "every month on the last friday",
                &["Jan 29", "Feb 26", "Mar 26", "Apr 30"],
            ),
            (
                "every quarter on the 15th",
                "every 3 months on the 15th",
                &["Jan 15", "Apr 15", "Jul 15", "Oct 15"],
            ),
            (
                "every april 15th",
                "every year",
                &["Apr 15", "Apr 15", "Apr 15", "Apr 15"],
            ),
            (
                "every friday until jan 10",
                "every friday until 2027-01-10",
                &["Jan 1", "Jan 8"],
            ),
            (
                "monthly",
                "every month",
                &["Dec 30", "Jan 30", "Feb 28", "Mar 28"],
            ),
            (
                "every friday starting jan 4",
                "every friday",
                &["Jan 8", "Jan 15", "Jan 22", "Jan 29"],
            ),
            (
                "every friday from 9am",
                "every friday",
                &["Jan 1", "Jan 8", "Jan 15", "Jan 22"],
            ),
            (
                "every month on the 15th starting jan 20",
                "every month on the 15th",
                &["Feb 15", "Mar 15", "Apr 15", "May 15"],
            ),
            (
                "every dec 15",
                "every year",
                &["Dec 15", "Dec 15", "Dec 15", "Dec 15"],
            ),
            (
                "every 3 days after done",
                "every 3 days after done",
                &["Dec 30", "Jan 2", "Jan 5", "Jan 8"],
            ),
        ];

        for &(typed, canonical, expected_days) in cases {
            let parsed = parse(typed, now).unwrap();
            assert_eq!(parsed.rule.to_string(), canonical, "canonical mismatch for {typed:?}");
            let actual_days = falls(typed, 4, now);
            let exp: Vec<String> = expected_days.iter().map(|s| s.to_string()).collect();
            assert_eq!(actual_days, exp, "days mismatch for {typed:?}");

            // Round-trip canonical rule through both parse and check
            let reparsed = parse(canonical, now).unwrap();
            assert_eq!(reparsed.rule, parsed.rule);
            assert_eq!(check(canonical, now).unwrap(), canonical);
        }
    }

    #[test]
    fn start_and_end_extraction_including_starting_span_fix() {
        let now = now_wed();
        let cases: &[(&str, Option<&str>, Option<&str>)] = &[
            // FIXED: `starting mon 9-9:15am` span works cleanly!
            (
                "every weekday starting mon 9-9:15am",
                Some("2027-01-04T09:00"),
                Some("2027-01-04T09:15"),
            ),
            (
                "every weekday 9-9:15am starting sat",
                Some("2027-01-04T09:00"),
                Some("2027-01-04T09:15"),
            ),
            (
                "every friday starting jan 4 10pm-1am",
                Some("2027-01-08T22:00"),
                Some("2027-01-09T01:00"),
            ),
            (
                "every tue 10-11am",
                Some("2027-01-05T10:00"),
                Some("2027-01-05T11:00"),
            ),
            // Standup 9-9:15am on Wed 10:00am has already passed today -> advances to Thu Dec 31
            (
                "every weekday 9-9:15am",
                Some("2026-12-31T09:00"),
                Some("2026-12-31T09:15"),
            ),
            (
                "every day from 9am to 5pm",
                Some("2026-12-30T09:00"),
                Some("2026-12-30T17:00"),
            ),
            ("every friday from 9am", Some("2027-01-01T09:00"), None),
            ("every dec 15", Some("2027-12-15"), None),
            (
                "every april 15 starting 2028-01-01",
                Some("2028-04-15"),
                None,
            ),
            ("every 2 weeks starting dec 25", Some("2026-12-25"), None),
        ];

        for &(typed, exp_start, exp_end) in cases {
            let parsed = parse(typed, now).unwrap();
            assert_eq!(
                (parsed.start.as_deref(), parsed.end.as_deref()),
                (exp_start, exp_end),
                "mismatch for {typed:?}"
            );
        }
    }

    #[test]
    fn ambiguous_and_invalid_rules() {
        let now = now_wed();

        // Ambiguous: `every second friday` / `every 2nd monday`
        for amb in ["every second friday", "every 2nd monday"] {
            let err = parse(amb, now).unwrap_err();
            match err {
                BnError::Ambiguous {
                    message,
                    candidates,
                } => {
                    assert!(candidates.is_empty());
                    assert!(message.contains("could mean two things"));
                    assert!(message.contains("every other"));
                    assert!(message.contains("every month on the"));
                }
                other => panic!("expected Ambiguous for {amb:?}, got {other:?}"),
            }
        }

        // Invalid rules
        for bad in [
            "",
            "friday",
            "every",
            "every client",
            "every 0 days",
            "every 2 fridays",
            "every friday until dec 1",
            "every 40th",
            "every friday after done",
            "every first",
            "every day from jan 3 to jan 5",
            "every friday 9am starting mon 10am",
        ] {
            let err = parse(bad, now).unwrap_err();
            assert!(
                matches!(err, BnError::Invalid(_)),
                "expected Invalid for {bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn check_stored_rules() {
        let now = now_wed();
        assert_eq!(check("every friday", now).unwrap(), "every friday");
        assert_eq!(check("Weekly", now).unwrap(), "every week");
        // Stored rule whose `until` is already in the past remains valid on disk
        assert_eq!(
            check("every friday until 2020-01-10", now).unwrap(),
            "every friday until 2020-01-10"
        );

        // Stored rule cannot contain start date/time or relative `until`
        assert!(check("every friday starting 2027-01-04", now).is_err());
        assert!(check("every friday 3pm", now).is_err());
        assert!(check("every april 15", now).is_err());
        assert!(check("every friday until june 30", now).is_err());
    }

    #[test]
    fn split_trailing_case_insensitive_and_ambiguous_propagation() {
        let now = now_wed();

        // CRITICAL BUG FIX: Case-insensitive `" every "` matching
        assert_eq!(
            split_trailing("Pay rent Every Friday", now).unwrap(),
            ("Pay rent".to_string(), "Every Friday".to_string())
        );
        assert_eq!(
            split_trailing("Standup EVERY WEEKDAY 9-9:15am", now).unwrap(),
            ("Standup".to_string(), "EVERY WEEKDAY 9-9:15am".to_string())
        );
        assert_eq!(
            split_trailing("Payroll - every friday", now).unwrap(),
            ("Payroll".to_string(), "every friday".to_string())
        );
        assert_eq!(
            split_trailing("Pay rent every 15th of every month", now).unwrap(),
            (
                "Pay rent".to_string(),
                "every 15th of every month".to_string()
            )
        );
        assert_eq!(
            split_trailing("Call every client every friday", now).unwrap(),
            ("Call every client".to_string(), "every friday".to_string())
        );

        // Non-rule `every` stays intact
        assert_eq!(
            split_trailing("Call every client fri", now).unwrap(),
            ("Call every client fri".to_string(), String::new())
        );
        assert_eq!(
            split_trailing("Read every second draft fri", now).unwrap(),
            ("Read every second draft fri".to_string(), String::new())
        );

        // Ambiguous rule propagates as Err(BnError::Ambiguous)
        let err = split_trailing("Pay the rent every second friday", now).unwrap_err();
        assert!(matches!(err, BnError::Ambiguous { .. }));
    }

    #[test]
    fn o1_next_across_multi_century_gaps_and_month_pinning() {
        let now = now_wed();

        // 500-year jump in O(1) across all unit types
        let start = NaiveDate::from_ymd_opt(2000, 1, 7).unwrap(); // Friday
        let after = NaiveDate::from_ymd_opt(2500, 6, 10).unwrap(); // Thursday

        // Day
        let r_day = parse("every 3 days", now).unwrap().rule;
        let next_d = r_day.next(start, after).unwrap();
        assert!(next_d > after && (next_d - start).num_days() % 3 == 0);
        assert!((next_d - after).num_days() <= 3);

        // Week without days
        let r_w2 = parse("every 2 weeks", now).unwrap().rule;
        let next_w2 = r_w2.next(start, after).unwrap();
        assert!(next_w2 > after && (next_w2 - start).num_days() % 14 == 0);
        assert!((next_w2 - after).num_days() <= 14);

        // Week with days (`every 2 weeks on monday, friday`)
        let r_wd = parse("every 2 weeks on monday, friday", now).unwrap().rule;
        let next_wd = r_wd.next(start, after).unwrap();
        assert!(next_wd > after);
        assert!(matches!(next_wd.weekday().num_days_from_monday(), 0 | 4));
        let monday_2000 = NaiveDate::from_ymd_opt(2000, 1, 3).unwrap();
        assert_eq!(((next_wd - monday_2000).num_days() / 7) % 2, 0);

        // Month preserving 31st across decades (including Februaries)
        let r_month = parse("every month", now).unwrap().rule;
        let jan31_2016 = NaiveDate::from_ymd_opt(2016, 1, 31).unwrap();
        let dec30_2026 = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        assert_eq!(
            r_month.next(jan31_2016, dec30_2026),
            Some(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap())
        );

        // `onward` preserves 31st across Feb -> Mar
        let dec31_2026 = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let three: Vec<NaiveDate> = r_month.onward(dec31_2026).take(3).collect();
        assert_eq!(
            three,
            vec![
                NaiveDate::from_ymd_opt(2027, 1, 31).unwrap(),
                NaiveDate::from_ymd_opt(2027, 2, 28).unwrap(),
                NaiveDate::from_ymd_opt(2027, 3, 31).unwrap(),
            ]
        );

        // `fits` and `pinned`
        let r_fri = parse("every friday", now).unwrap().rule;
        assert!(r_fri.fits(NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()));
        assert!(!r_fri.fits(NaiveDate::from_ymd_opt(2026, 12, 30).unwrap()));
        assert_eq!(
            r_month.pinned(jan31_2016).to_string(),
            "every month on the 31st"
        );
    }
}
