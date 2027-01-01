//! Read-only derived view of Plane 1 items at a single point in time.
//!
//! A [`Snapshot`] never mutates items and never touches the filesystem. Every derived
//! property (cycle-safe hierarchy, effective status/state, `passes` auto-completion,
//! O(1) repeating schedule advancement, blocking, buckets, resolution, agenda, board,
//! and calendar) is computed here so CLI, TUI, and Bridge always agree.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeDelta, Timelike};
use serde::{Deserialize, Serialize};

use crate::error::{BnError, Candidate, Result};
use crate::tasks::config::{Config, DateField, Role, TypeSpec};
use crate::tasks::dates;
use crate::tasks::model::{
    Attachment, Item, Note, Priority, State, clean_kb_ref, clean_tags_iter, fold, is_valid_color,
    slugify,
};
use crate::tasks::repeat;

/// Maximum calendar occurrences emitted for a single item within a query window.
const MAX_OCCURRENCES: usize = 500;

/// Agenda horizon buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bucket {
    Focus,
    Overdue,
    Today,
    ThisWeek,
    NextWeek,
    Later,
    Undated,
}

impl Bucket {
    pub const ALL: [Bucket; 7] = [
        Bucket::Focus,
        Bucket::Overdue,
        Bucket::Today,
        Bucket::ThisWeek,
        Bucket::NextWeek,
        Bucket::Later,
        Bucket::Undated,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Bucket::Focus => "focus",
            Bucket::Overdue => "overdue",
            Bucket::Today => "today",
            Bucket::ThisWeek => "this_week",
            Bucket::NextWeek => "next_week",
            Bucket::Later => "later",
            Bucket::Undated => "undated",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Bucket::Focus => "Focus",
            Bucket::Overdue => "Overdue",
            Bucket::Today => "Today",
            Bucket::ThisWeek => "This week",
            Bucket::NextWeek => "Next week",
            Bucket::Later => "Later",
            Bucket::Undated => "No date",
        }
    }
}

/// Completion progress among trackable descendants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

/// JSON-friendly full description of an item with all derived fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemView {
    pub id: String,
    pub title: String,
    #[serde(rename = "type")]
    pub item_type: String,
    pub role: Role,
    pub parent: Option<String>,
    pub parent_title: Option<String>,
    pub path: Vec<String>,
    pub path_ids: Vec<String>,
    pub state: State,
    pub status: String,
    pub priority: Priority,
    pub focus: bool,
    pub live: bool,
    pub buried: bool,
    pub recent: bool,
    pub is_place: bool,
    pub due: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    /// Effective stored date string (`current(item)`).
    pub date: Option<String>,
    pub repeat: Option<String>,
    pub repeat_next: Option<String>,
    pub tags: Vec<String>,
    #[serde(rename = "ref")]
    pub kb_ref: Option<String>,
    pub blocked_by: Vec<String>,
    pub is_blocked: bool,
    pub color: Option<String>,
    pub own_color: Option<String>,
    pub mark: String,
    pub bucket: Option<Bucket>,
    /// Humanized date or span label (e.g. `"today 2pm–3pm"`, `"tomorrow"`).
    pub when: Option<String>,
    pub progress: Progress,
    pub description: String,
    pub notes: Vec<Note>,
    pub attachments: Vec<Attachment>,
    pub order: f64,
    pub created: String,
    pub created_by: String,
    pub modified: String,
    pub modified_by: String,
    pub finished: Option<String>,
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Filter criteria for [`Snapshot::select`].
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub under: Option<String>,
    pub types: Vec<String>,
    pub states: Vec<State>,
    pub statuses: Vec<String>,
    pub tags: Vec<String>,
    pub text: Option<String>,
    pub before: Option<NaiveDate>,
    pub after: Option<NaiveDate>,
    pub closed: bool,
    pub kb_ref: Option<String>,
    pub focus_only: bool,
    pub blocked_only: bool,
}

/// Agenda grouped into time-horizon buckets, each containing item IDs in display order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agenda {
    pub focus: Vec<String>,
    pub overdue: Vec<String>,
    pub today: Vec<String>,
    pub this_week: Vec<String>,
    pub next_week: Vec<String>,
    pub later: Vec<String>,
    pub undated: Vec<String>,
}

impl Agenda {
    pub fn bucket_ids(&self, bucket: Bucket) -> &[String] {
        match bucket {
            Bucket::Focus => &self.focus,
            Bucket::Overdue => &self.overdue,
            Bucket::Today => &self.today,
            Bucket::ThisWeek => &self.this_week,
            Bucket::NextWeek => &self.next_week,
            Bucket::Later => &self.later,
            Bucket::Undated => &self.undated,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.focus.is_empty()
            && self.overdue.is_empty()
            && self.today.is_empty()
            && self.this_week.is_empty()
            && self.next_week.is_empty()
            && self.later.is_empty()
            && self.undated.is_empty()
    }
}

/// One item placement on a specific calendar date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEntry {
    pub id: String,
    pub date: NaiveDate,
    pub is_occurrence: bool,
    pub time_label: Option<String>,
    pub span_end: Option<NaiveDate>,
}

/// Read-only derived view of the notebook at a specific timestamp.
#[derive(Debug, Clone)]
pub struct Snapshot {
    items: Vec<Item>,
    by_id: HashMap<String, usize>,
    parents: HashMap<String, Option<String>>,
    children: HashMap<Option<String>, Vec<usize>>,
    slugs: HashMap<String, String>,
    config: Config,
    now: DateTime<Local>,
    today: NaiveDate,
}

impl Snapshot {
    pub fn new(items: Vec<Item>, config: Config, now: DateTime<Local>) -> Self {
        let today = now.date_naive();
        let mut by_id = HashMap::with_capacity(items.len());
        let mut slugs = HashMap::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            by_id.insert(item.id.clone(), idx);
            slugs.insert(item.id.clone(), slugify(&item.title));
        }

        // Compute cycle-safe parent links deterministically.
        let mut parents = HashMap::with_capacity(items.len());
        for item in &items {
            let resolved = usable_parent(item, &items, &by_id);
            parents.insert(item.id.clone(), resolved);
        }

        // Group and sort children deterministically.
        let mut children: HashMap<Option<String>, Vec<usize>> = HashMap::new();
        for (idx, item) in items.iter().enumerate() {
            let pid = parents.get(&item.id).and_then(|p| p.clone());
            children.entry(pid).or_default().push(idx);
        }
        for siblings in children.values_mut() {
            siblings.sort_by(|&a, &b| cmp_item_order(&items[a], &items[b]));
        }

        Self {
            items,
            by_id,
            parents,
            children,
            slugs,
            config,
            now,
            today,
        }
    }

    pub fn get(&self, id: &str) -> Option<&Item> {
        self.by_id.get(id).map(|&idx| &self.items[idx])
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn now(&self) -> DateTime<Local> {
        self.now
    }

    pub fn today(&self) -> NaiveDate {
        self.today
    }

    /// Cycle-safe parent ID for `id`. Returns `None` if top-level, missing parent, or loop cut.
    pub fn parent_id(&self, id: &str) -> Option<&str> {
        self.parents.get(id).and_then(|p| p.as_deref())
    }

    pub fn parent(&self, item: &Item) -> Option<&Item> {
        self.parent_id(&item.id).and_then(|pid| self.get(pid))
    }

    pub fn children(&self, parent: Option<&str>) -> Vec<&Item> {
        let key = parent.map(str::to_string);
        self.children
            .get(&key)
            .map(|idxs| idxs.iter().map(|&i| &self.items[i]).collect())
            .unwrap_or_default()
    }

    /// Ancestors ordered from outermost root down to direct parent (cycle-safe).
    pub fn ancestors(&self, id: &str) -> Vec<&Item> {
        let mut chain = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(id);
        let mut cur = self.parent_id(id);
        while let Some(pid) = cur {
            if !visited.insert(pid) {
                break;
            }
            if let Some(anc) = self.get(pid) {
                chain.push(anc);
                cur = self.parent_id(pid);
            } else {
                break;
            }
        }
        chain.reverse();
        chain
    }

    /// Titles of ancestors from root down to direct parent.
    pub fn path_titles(&self, id: &str) -> Vec<String> {
        self.ancestors(id)
            .into_iter()
            .map(|a| a.title.clone())
            .collect()
    }

    /// Full slash-delimited title path including the item itself (e.g. `"Research / Scify / Legibility"`).
    pub fn path_string(&self, id: &str) -> String {
        let mut parts = self.path_titles(id);
        if let Some(item) = self.get(id) {
            parts.push(item.title.clone());
        }
        parts.join(" / ")
    }

    /// All descendants of `id` in deterministic DFS outline order (cycle-safe).
    pub fn descendants(&self, id: &str) -> Vec<&Item> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(id);
        let mut stack: Vec<&Item> = self.children(Some(id)).into_iter().rev().collect();
        while let Some(item) = stack.pop() {
            if !visited.insert(item.id.as_str()) {
                continue;
            }
            out.push(item);
            for child in self.children(Some(&item.id)).into_iter().rev() {
                if !visited.contains(child.id.as_str()) {
                    stack.push(child);
                }
            }
        }
        out
    }

    /// DFS outline of items under `root` (or the entire notebook if `None`) with relative depth.
    ///
    /// When `include_closed` is `false`, closed items (and their buried descendants) are pruned.
    pub fn outline(&self, root: Option<&str>, include_closed: bool) -> Vec<(&Item, usize)> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        if let Some(rid) = root {
            visited.insert(rid);
        }
        let mut stack: Vec<(&Item, usize)> = self
            .children(root)
            .into_iter()
            .rev()
            .map(|i| (i, 0))
            .collect();

        while let Some((item, depth)) = stack.pop() {
            if !visited.insert(item.id.as_str()) {
                continue;
            }
            if !include_closed && !self.is_live(item) {
                continue;
            }
            out.push((item, depth));
            for child in self.children(Some(&item.id)).into_iter().rev() {
                if !visited.contains(child.id.as_str()) {
                    stack.push((child, depth + 1));
                }
            }
        }
        out
    }

    // --- Type, date, status, state ---

    pub fn type_spec(&self, item: &Item) -> Option<&TypeSpec> {
        self.config.get_type(&item.item_type)
    }

    pub fn effective_type(&self, item: &Item) -> TypeSpec {
        self.config.type_or_fallback(&item.item_type)
    }

    /// Whether this item holds other items (area/project/milestone, or anything with children).
    pub fn is_place(&self, item: &Item) -> bool {
        matches!(self.effective_type(item).role, Role::Group | Role::Track)
            || !self.children(Some(&item.id)).is_empty()
    }

    /// Which date field (`Due` or `Start`) governs this item.
    pub fn date_field(&self, item: &Item) -> DateField {
        let usual = self.effective_type(item).date;
        match usual {
            DateField::Due => {
                if item.due.is_some() {
                    DateField::Due
                } else if item.start.is_some() {
                    DateField::Start
                } else {
                    DateField::Due
                }
            }
            DateField::Start => {
                if item.start.is_some() {
                    DateField::Start
                } else if item.due.is_some() {
                    DateField::Due
                } else {
                    DateField::Start
                }
            }
        }
    }

    /// Raw stored date string for the governing date field.
    pub fn stored_date<'a>(&self, item: &'a Item) -> Option<&'a str> {
        match self.date_field(item) {
            DateField::Due => item.due.as_deref(),
            DateField::Start => item.start.as_deref(),
        }
    }

    /// Raw stored end date string, ignoring orphan `end` when `start` is absent.
    pub fn stored_end<'a>(&self, item: &'a Item) -> Option<&'a str> {
        if item.start.is_some() && self.date_field(item) == DateField::Start {
            item.end.as_deref()
        } else {
            None
        }
    }

    fn raw_state(&self, item: &Item) -> State {
        self.effective_type(item).state(&item.status)
    }

    /// Effective `(start_or_due, optional_end)` after O(1) advancement for repeating `passes: true` items.
    pub fn current_span(&self, item: &Item) -> (Option<String>, Option<String>) {
        let stored_s = self.stored_date(item);
        let stored_e = self.stored_end(item);
        let Some(sd) = stored_s else {
            return (None, None);
        };

        let kind = self.effective_type(item);
        if !kind.passes || self.raw_state(item).is_closed() {
            return (Some(sd.to_string()), stored_e.map(str::to_string));
        }
        let Some(rep) = item.repeat.as_deref() else {
            return (Some(sd.to_string()), stored_e.map(str::to_string));
        };

        // Only advance if the stored occurrence has strictly passed `now`.
        let last_stored = stored_e.unwrap_or(sd);
        let is_past = dates::moment(last_stored, true)
            .map(|m| m < self.now.naive_local())
            .unwrap_or(false);
        if !is_past {
            return (Some(sd.to_string()), stored_e.map(str::to_string));
        }

        let Ok(rule) = repeat::read_stored(rep) else {
            return (Some(sd.to_string()), stored_e.map(str::to_string));
        };
        let Ok(first_day) = dates::day(sd) else {
            return (Some(sd.to_string()), stored_e.map(str::to_string));
        };
        let span_days = stored_e
            .and_then(|e| dates::day(e).ok())
            .map(|ed| (ed - first_day).num_days().max(0))
            .unwrap_or(0);

        let pinned = rule.pinned(first_day);

        // O(1) jump directly to the first occurrence whose end day >= today.
        let min_start = self.today - TimeDelta::days(span_days);
        let search_after = min_start - TimeDelta::days(1);

        if let Some(cand) = pinned.next(first_day, search_after) {
            if let Ok((ms, me)) =
                dates::on_day(&cand.format("%Y-%m-%d").to_string(), sd, stored_e)
            {
                let check_end = me.as_deref().unwrap_or(&ms);
                let still_past = dates::moment(check_end, true)
                    .map(|m| m < self.now.naive_local())
                    .unwrap_or(false);
                if still_past {
                    // Same-day timed event whose window already passed earlier today: step once more.
                    if let Some(next_cand) = pinned.next(first_day, cand) {
                        if let Ok((ns, ne)) = dates::on_day(
                            &next_cand.format("%Y-%m-%d").to_string(),
                            sd,
                            stored_e,
                        ) {
                            return (Some(ns), ne);
                        }
                    }
                }
                return (Some(ms), me);
            }
        }

        // Series has passed its `until` date: rest on its final occurrence <= `until`
        // rather than snapping back to the initial `stored_date`.
        if let Some(u_str) = pinned.until.as_deref().filter(|s| !s.is_empty()) {
            if let Ok(until_day) = dates::day(u_str) {
                if until_day > first_day {
                    let every = i64::from(pinned.every.max(1));
                    let lookback = match pinned.unit {
                        repeat::RepeatUnit::Day => until_day
                            .checked_sub_signed(TimeDelta::days(every.saturating_add(1)))
                            .unwrap_or(first_day),
                        repeat::RepeatUnit::Week => until_day
                            .checked_sub_signed(TimeDelta::days(
                                every.saturating_mul(7).saturating_add(7),
                            ))
                            .unwrap_or(first_day),
                        repeat::RepeatUnit::Month => {
                            let back = (every.min(12_000) as i32).saturating_add(1);
                            dates::add_months(until_day, -back)
                        }
                        repeat::RepeatUnit::Year => {
                            let back = (every.min(1_000) as i32)
                                .saturating_mul(12)
                                .saturating_add(12);
                            dates::add_months(until_day, -back)
                        }
                    };
                    let mut last_occ = first_day;
                    let mut cursor = lookback
                        .checked_sub_signed(TimeDelta::days(1))
                        .unwrap_or(first_day)
                        .max(first_day);
                    for _ in 0..64 {
                        let Some(next_d) = pinned.next(first_day, cursor) else {
                            break;
                        };
                        last_occ = next_d;
                        cursor = next_d;
                    }
                    if let Ok((ls, le)) = dates::on_day(
                        &last_occ.format("%Y-%m-%d").to_string(),
                        sd,
                        stored_e,
                    ) {
                        return (Some(ls), le);
                    }
                }
            }
        }

        (Some(sd.to_string()), stored_e.map(str::to_string))
    }

    /// Effective upcoming date string for `item`.
    pub fn current(&self, item: &Item) -> Option<String> {
        self.current_span(item).0
    }

    /// Effective end date string for `item` (ignoring orphan `end` without `start`).
    pub fn current_end(&self, item: &Item) -> Option<String> {
        self.current_span(item).1
    }

    /// Whether `current(item)` moved forward past the item's stored date.
    pub fn moved_on(&self, item: &Item) -> bool {
        self.current(item).as_deref() != self.stored_date(item)
    }

    /// Compute the next `(date, optional_end)` for a repeating item strictly after `after`
    /// (defaulting to `max(current_day, today)`). Returns `None` if the item is not live.
    pub fn next_occurrence(
        &self,
        item: &Item,
        after: Option<NaiveDate>,
    ) -> Option<(String, Option<String>)> {
        if !self.is_live(item) {
            return None;
        }
        let rep = item.repeat.as_deref()?;
        let (cur_s, cur_e) = self.current_span(item);
        let base_str = cur_s.unwrap_or_else(|| self.today.format("%Y-%m-%d").to_string());
        let base_day = dates::day(&base_str).ok()?;
        let anchor_day = self
            .stored_date(item)
            .and_then(|s| dates::day(s).ok())
            .unwrap_or(base_day);
        let rule = repeat::read_stored(rep).ok()?.pinned(anchor_day);
        let anchor_after = after.unwrap_or_else(|| base_day.max(self.today));
        let next_day = rule.next(anchor_day, anchor_after)?;
        dates::on_day(
            &next_day.format("%Y-%m-%d").to_string(),
            &base_str,
            cur_e.as_deref(),
        )
        .ok()
    }

    /// All calendar dates on which `item` appears within `[from, until]` (inclusive),
    /// supporting non-repeating single/spanned dates and repeating rules (capped at 500).
    pub fn occurrences(&self, item: &Item, from: NaiveDate, until: NaiveDate) -> Vec<NaiveDate> {
        if from > until {
            return Vec::new();
        }
        let (Some(cur_s), cur_e) = self.current_span(item) else {
            return Vec::new();
        };
        let Ok(base_day) = dates::day(&cur_s) else {
            return Vec::new();
        };
        let span_days = cur_e
            .as_deref()
            .and_then(|e| dates::day(e).ok())
            .map(|ed| (ed - base_day).num_days().max(0))
            .unwrap_or(0);

        let mut out = Vec::new();
        let push_span = |out: &mut Vec<NaiveDate>, start_d: NaiveDate| {
            let end_d = start_d + TimeDelta::days(span_days);
            let lo = start_d.max(from);
            let hi = end_d.min(until);
            let mut d = lo;
            while d <= hi && out.len() < MAX_OCCURRENCES {
                if out.last().copied() != Some(d) {
                    out.push(d);
                }
                let Some(next) = d.checked_add_signed(TimeDelta::days(1)) else {
                    break;
                };
                d = next;
            }
        };

        if base_day + TimeDelta::days(span_days) >= from && base_day <= until {
            push_span(&mut out, base_day);
        }

        let Some(rep) = item.repeat.as_deref() else {
            return out;
        };
        if !self.is_live(item) {
            return out;
        }
        let Ok(rule) = repeat::read_stored(rep) else {
            return out;
        };

        let anchor_day = self
            .stored_date(item)
            .and_then(|s| dates::day(s).ok())
            .unwrap_or(base_day);
        let pinned = rule.pinned(anchor_day);
        let jump_before = from - TimeDelta::days(span_days + 1);
        let mut cursor = base_day.max(jump_before);

        while out.len() < MAX_OCCURRENCES {
            let Some(next_d) = pinned.next(anchor_day, cursor) else {
                break;
            };
            if next_d > until {
                break;
            }
            push_span(&mut out, next_d);
            cursor = next_d;
        }

        out
    }

    /// Effective workflow state, accounting for `passes: true` auto-completion.
    pub fn state(&self, item: &Item) -> State {
        let kind = self.effective_type(item);
        let raw = kind.state(&item.status);
        if kind.passes && !raw.is_closed() {
            let (cur_s, cur_e) = self.current_span(item);
            if let Some(last) = cur_e.as_deref().or(cur_s.as_deref()) {
                if dates::moment(last, true)
                    .map(|m| m < self.now.naive_local())
                    .unwrap_or(false)
                {
                    return State::Done;
                }
            }
        }
        raw
    }

    /// Effective status string (never empty; handles omitted status and passed events).
    pub fn status(&self, item: &Item) -> String {
        let kind = self.effective_type(item);
        let eff_state = self.state(item);
        if eff_state == State::Done && !self.raw_state(item).is_closed() {
            return kind.status_for(State::Done).unwrap_or("done").to_string();
        }
        if item.status.is_empty() {
            return kind.default_status().to_string();
        }
        if kind.has_status(&item.status) {
            return item.status.clone();
        }
        if let Some(named) = kind.status_named(&item.status) {
            return named.to_string();
        }
        item.status.clone()
    }

    /// True if any ancestor has a closed effective state (`Done` or `Dropped`).
    pub fn is_buried(&self, id: &str) -> bool {
        self.ancestors(id)
            .into_iter()
            .any(|anc| self.state(anc).is_closed())
    }

    /// True if effective state is non-closed and no ancestor is closed.
    pub fn is_live(&self, item: &Item) -> bool {
        !self.state(item).is_closed() && !self.is_buried(&item.id)
    }

    /// True if `item` is finished (`Done`/`Dropped`) within `days` of `today`.
    pub fn is_recent(&self, item: &Item, days: i64) -> bool {
        if !self.state(item).is_closed() {
            return false;
        }
        let horizon = self.today - TimeDelta::days(days.max(0));
        let cur = self.current(item);
        let finished_ref = item
            .closed
            .as_deref()
            .or(cur.as_deref())
            .or_else(|| (!item.updated.is_empty()).then_some(item.updated.as_str()));
        match finished_ref.and_then(|s| dates::day(s).ok()) {
            Some(d) => d >= horizon,
            None => false,
        }
    }

    /// Live items currently blocking `item`.
    pub fn active_blockers(&self, item: &Item) -> Vec<&Item> {
        item.blocked_by
            .iter()
            .filter_map(|bid| self.get(bid))
            .filter(|b| self.is_live(b))
            .collect()
    }

    /// True if any item in `item.blocked_by` exists and is still live.
    pub fn is_blocked(&self, item: &Item) -> bool {
        !self.active_blockers(item).is_empty()
    }

    /// Agenda bucket for `item`, or `None` if excluded from the agenda.
    pub fn bucket(&self, item: &Item) -> Option<Bucket> {
        if !self.is_live(item) {
            return None;
        }
        let role = self.effective_type(item).role;
        let state = self.state(item);

        // Focus wins unconditionally (even if an item has subtasks!).
        // Note: Role::Group (e.g. `area`) uses `active` as its default resting status,
        // so groups only enter Focus when explicitly starred (`item.focus == true`).
        if item.focus || (role != Role::Group && state == State::Active) {
            return Some(Bucket::Focus);
        }

        let (cur_s, cur_e) = self.current_span(item);
        if let Some(s) = cur_s {
            if let Ok(d) = dates::day(&s) {
                // Multi-day span currently in progress belongs in Today.
                if d < self.today {
                    if let Some(end_day) = cur_e.as_deref().and_then(|e| dates::day(e).ok()) {
                        if end_day >= self.today {
                            return Some(Bucket::Today);
                        }
                    }
                    return Some(Bucket::Overdue);
                }
                if d == self.today {
                    return Some(Bucket::Today);
                }
                let days_to_sunday = 6 - i64::from(self.today.weekday().num_days_from_monday());
                let sunday = self.today + TimeDelta::days(days_to_sunday);
                if d <= sunday {
                    return Some(Bucket::ThisWeek);
                }
                if d <= sunday + TimeDelta::days(7) {
                    return Some(Bucket::NextWeek);
                }
                return Some(Bucket::Later);
            }
        }

        // Undated groups and tracks don't clutter Undated; undated items always appear.
        match role {
            Role::Item => Some(Bucket::Undated),
            Role::Group | Role::Track => None,
        }
    }

    /// Display glyph:
    /// - Closed items show their closed state glyph (`✓` done, `×` dropped).
    /// - Non-terminal containers (`area`, `project`) without an explicit custom mark return `""`
    ///   so branches read cleanly without redundant leading symbols.
    /// - Live items with an explicit type mark (`◆` milestone, `◷` event) show that mark.
    /// - Live blocked items show `⊘`.
    /// - Other live items show their state glyph (`○` todo, `◐` doing, `◌` waiting).
    pub fn mark(&self, item: &Item) -> String {
        let state = self.state(item);
        if state.is_closed() {
            return state.mark().to_string();
        }
        let spec = self.effective_type(item);
        if !spec.mark.is_empty() {
            return spec.mark.clone();
        }
        if matches!(spec.role, Role::Group | Role::Track) {
            return String::new();
        }
        if self.is_blocked(item) {
            return "⊘".to_string();
        }
        state.mark().to_string()
    }

    /// Humanized date or span label (e.g. `"today 2pm–3pm"`, `"tomorrow"`, `"Jan 15"`).
    pub fn when(&self, item: &Item) -> Option<String> {
        let (Some(start), end) = self.current_span(item) else {
            return None;
        };
        let start_label = dates::humanize(&start, self.today);
        let Some(e) = end else {
            return Some(start_label);
        };
        let same_day = dates::day(&start).ok() == dates::day(&e).ok();
        if same_day {
            if e.contains('T') {
                let end_clock = dates::clock(&e);
                if !end_clock.is_empty() {
                    return Some(format!("{start_label}–{end_clock}"));
                }
            }
            Some(start_label)
        } else {
            let end_label = dates::humanize(&e, self.today);
            Some(format!("{start_label} – {end_label}"))
        }
    }

    /// Effective color: own valid color, else inherited from nearest colored ancestor.
    pub fn color(&self, item: &Item) -> Option<String> {
        if let Some(c) = item.color.as_deref() {
            if is_valid_color(c) {
                return Some(c.to_string());
            }
        }
        for anc in self.ancestors(&item.id).into_iter().rev() {
            if let Some(c) = anc.color.as_deref() {
                if is_valid_color(c) {
                    return Some(c.to_string());
                }
            }
        }
        None
    }

    /// Trackable descendant progress (`done` vs `total`), excluding dropped items and
    /// items left open inside a closed intermediate container.
    pub fn progress(&self, id: &str) -> Progress {
        let mut done = 0usize;
        let mut total = 0usize;
        let mut visited = HashSet::new();
        visited.insert(id);

        let mut stack: Vec<(&Item, bool)> = self
            .children(Some(id))
            .into_iter()
            .map(|c| (c, false))
            .collect();

        while let Some((item, under_closed)) = stack.pop() {
            if !visited.insert(item.id.as_str()) {
                continue;
            }
            let st = self.state(item);
            if st == State::Dropped {
                continue;
            }
            if self.effective_type(item).role == Role::Item && (st == State::Done || !under_closed)
            {
                total += 1;
                if st == State::Done {
                    done += 1;
                }
            }
            let next_closed = under_closed || st.is_closed();
            for child in self.children(Some(&item.id)) {
                if !visited.contains(child.id.as_str()) {
                    stack.push((child, next_closed));
                }
            }
        }

        Progress { done, total }
    }

    /// Build a complete JSON-friendly [`ItemView`] for `item`.
    pub fn describe(&self, item: &Item) -> ItemView {
        let ancestors = self.ancestors(&item.id);
        let parent = self.parent(item);
        let (cur_s, cur_e) = self.current_span(item);
        let repeat_next = self.next_occurrence(item, None).map(|(s, _)| s);
        let kind = self.effective_type(item);

        ItemView {
            id: item.id.clone(),
            title: item.title.clone(),
            item_type: item.item_type.clone(),
            role: kind.role,
            parent: parent.map(|p| p.id.clone()),
            parent_title: parent.map(|p| p.title.clone()),
            path: ancestors.iter().map(|a| a.title.clone()).collect(),
            path_ids: ancestors.iter().map(|a| a.id.clone()).collect(),
            state: self.state(item),
            status: self.status(item),
            priority: item.priority,
            focus: item.focus,
            live: self.is_live(item),
            buried: self.is_buried(&item.id),
            recent: self.is_recent(item, 14),
            is_place: self.is_place(item),
            due: if self.date_field(item) == DateField::Due {
                cur_s.clone()
            } else {
                item.due.clone()
            },
            start: if self.date_field(item) == DateField::Start {
                cur_s.clone()
            } else {
                item.start.clone()
            },
            end: cur_e,
            date: cur_s,
            repeat: item.repeat.clone(),
            repeat_next,
            tags: item.tags.clone(),
            kb_ref: item.kb_ref.clone(),
            blocked_by: item.blocked_by.clone(),
            is_blocked: self.is_blocked(item),
            color: self.color(item),
            own_color: item.color.clone(),
            mark: self.mark(item),
            bucket: self.bucket(item),
            when: self.when(item),
            progress: self.progress(&item.id),
            description: item.body.clone(),
            notes: item.notes.clone(),
            attachments: item.attachments.clone(),
            order: item.order,
            created: item.created.clone(),
            created_by: item.created_by.clone(),
            modified: item.updated.clone(),
            modified_by: item.updated_by.clone(),
            finished: item.closed.clone(),
            extra: item.extra.clone(),
        }
    }

    // --- Resolution ---

    /// Resolve a user reference (`id`, title, slash path, slug, or fuzzy prefix/initials/substring).
    pub fn resolve(&self, query: &str, fuzzy: bool) -> Result<&Item> {
        self.resolve_in_pool(query, fuzzy, false)
    }

    /// Resolve a reference preferring containers/places first, falling back to any item.
    pub fn place(&self, query: &str) -> Result<&Item> {
        let trimmed = query.split_whitespace().collect::<Vec<_>>().join(" ");
        if trimmed.is_empty() {
            return Err(BnError::invalid("place reference cannot be empty"));
        }
        // Exact ID always resolves directly.
        if let Some(exact) = self.find_exact_id(&trimmed) {
            return Ok(exact);
        }
        // Prefer places first; fall back to full pool if nothing among places matched.
        match self.resolve_in_pool(&trimmed, true, true) {
            Ok(item) => Ok(item),
            Err(BnError::NotFound(_)) => self.resolve_in_pool(&trimmed, true, false),
            Err(amb) => Err(amb),
        }
    }

    /// Short `@mention` string that uniquely identifies `item` via [`Snapshot::place`].
    ///
    /// Uses a non-formatting uniqueness probe so ambiguous slugs never recurse back
    /// through candidate construction.
    pub fn mention(&self, item: &Item) -> String {
        let slug = self.slug_of(&item.id);
        if !slug.is_empty() {
            if let Some(found) = self.place_unique(slug) {
                if found.id == item.id {
                    return format!("@{slug}");
                }
            }
            let mut path_slugs: Vec<&str> = self
                .ancestors(&item.id)
                .into_iter()
                .map(|a| self.slug_of(&a.id))
                .collect();
            path_slugs.push(slug);
            for start in (0..path_slugs.len().saturating_sub(1)).rev() {
                let slice = &path_slugs[start..];
                if slice.iter().any(|s| s.is_empty()) {
                    continue;
                }
                let cand = slice.join("/");
                if let Some(found) = self.place_unique(&cand) {
                    if found.id == item.id {
                        return format!("@{cand}");
                    }
                }
            }
        }
        format!("@{}", item.id)
    }

    fn place_unique(&self, query: &str) -> Option<&Item> {
        let trimmed = query.split_whitespace().collect::<Vec<_>>().join(" ");
        if trimmed.is_empty() {
            return None;
        }
        if let Some(exact) = self.find_exact_id(&trimmed) {
            return Some(exact);
        }
        match self.resolve_in_pool_raw(&trimmed, true, true) {
            Ok(item) => Some(item),
            Err(ResolveMiss::NotFound(_)) => self.resolve_in_pool_raw(&trimmed, true, false).ok(),
            Err(_) => None,
        }
    }

    fn slug_of(&self, id: &str) -> &str {
        self.slugs.get(id).map(String::as_str).unwrap_or("")
    }

    fn find_exact_id(&self, query: &str) -> Option<&Item> {
        if let Some(item) = self.get(query) {
            return Some(item);
        }
        let folded = fold(query);
        self.items.iter().find(|i| fold(&i.id) == folded)
    }

    fn resolve_in_pool(&self, query: &str, fuzzy: bool, places_only: bool) -> Result<&Item> {
        let trimmed = query.split_whitespace().collect::<Vec<_>>().join(" ");
        match self.resolve_in_pool_raw(&trimmed, fuzzy, places_only) {
            Ok(item) => Ok(item),
            Err(ResolveMiss::Invalid(msg)) => Err(BnError::invalid(msg)),
            Err(ResolveMiss::NotFound(msg)) => Err(BnError::not_found(msg)),
            Err(ResolveMiss::Ambiguous(matches)) => self.format_ambiguous(matches, &trimmed),
        }
    }

    fn resolve_in_pool_raw<'a>(
        &'a self,
        trimmed: &str,
        fuzzy: bool,
        places_only: bool,
    ) -> std::result::Result<&'a Item, ResolveMiss<'a>> {
        if trimmed.is_empty() {
            return Err(ResolveMiss::Invalid("item reference cannot be empty".into()));
        }

        let pool: Vec<&Item> = self
            .items
            .iter()
            .filter(|i| !places_only || self.is_place(i))
            .collect();

        // Tier 1: Exact ID (case-insensitive).
        let folded = fold(trimmed);
        let id_matches: Vec<&Item> = pool
            .iter()
            .copied()
            .filter(|i| fold(&i.id) == folded)
            .collect();
        if !id_matches.is_empty() {
            return self
                .pick_unique(id_matches, fuzzy)
                .map_err(ResolveMiss::Ambiguous);
        }

        // Tier 2: Exact folded title.
        let title_matches: Vec<&Item> = pool
            .iter()
            .copied()
            .filter(|i| fold(&i.title) == folded)
            .collect();
        if !title_matches.is_empty() {
            return self
                .pick_unique(title_matches, fuzzy)
                .map_err(ResolveMiss::Ambiguous);
        }

        // Tier 3: Exact folded slash path (full or suffix, e.g. "scify/legibility").
        if trimmed.contains('/') {
            let segs: Vec<String> = trimmed
                .split('/')
                .map(|s| fold(s.trim()))
                .filter(|s| !s.is_empty())
                .collect();
            if segs.len() >= 2 {
                let (above, last) = (&segs[..segs.len() - 1], &segs[segs.len() - 1]);
                let path_matches: Vec<&Item> = pool
                    .iter()
                    .copied()
                    .filter(|i| {
                        fold(&i.title) == *last && self.ancestors_match_exact(i, above)
                    })
                    .collect();
                if !path_matches.is_empty() {
                    return self
                        .pick_unique(path_matches, fuzzy)
                        .map_err(ResolveMiss::Ambiguous);
                }
            }
        }

        // Tier 4: Exact slug (single or slash-separated slugs).
        let slug_segs: Vec<String> = trimmed
            .split('/')
            .map(slugify)
            .filter(|s| !s.is_empty())
            .collect();
        if !slug_segs.is_empty() {
            let (above_slugs, last_slug) =
                (&slug_segs[..slug_segs.len() - 1], &slug_segs[slug_segs.len() - 1]);
            let slug_matches: Vec<&Item> = pool
                .iter()
                .copied()
                .filter(|i| {
                    self.slug_of(&i.id) == last_slug.as_str()
                        && (above_slugs.is_empty() || self.ancestors_match_slugs(i, above_slugs))
                })
                .collect();
            if !slug_matches.is_empty() {
                return self
                    .pick_unique(slug_matches, fuzzy)
                    .map_err(ResolveMiss::Ambiguous);
            }
        }

        if !fuzzy {
            return Err(ResolveMiss::NotFound(format!(
                "no item has the id or full title “{trimmed}”"
            )));
        }

        // Fuzzy tiers (optionally scoped by slash-separated ancestor segments).
        let raw_segs: Vec<&str> = trimmed
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if raw_segs.is_empty() {
            return Err(ResolveMiss::NotFound(format!(
                "nothing matches “{trimmed}”"
            )));
        }
        let above_raw = &raw_segs[..raw_segs.len() - 1];
        let last_raw = raw_segs[raw_segs.len() - 1];
        let last_fold = fold(last_raw);
        let last_slug = slugify(last_raw);

        let scoped: Vec<&Item> = if above_raw.is_empty() {
            pool
        } else {
            pool.into_iter()
                .filter(|i| self.ancestors_match_fuzzy(i, above_raw))
                .collect()
        };

        // Tier 5: ID prefix.
        if last_fold.len() >= 3 && last_fold.bytes().all(|b| b.is_ascii_alphanumeric()) {
            let id_pref: Vec<&Item> = scoped
                .iter()
                .copied()
                .filter(|i| fold(&i.id).starts_with(&last_fold))
                .collect();
            if !id_pref.is_empty() {
                return self
                    .pick_unique(id_pref, true)
                    .map_err(ResolveMiss::Ambiguous);
            }
        }

        // Tier 6: Initials match (e.g. "sp" -> "Scify Paper").
        if !last_slug.is_empty() && !last_slug.contains('-') {
            let initials_matches: Vec<&Item> = scoped
                .iter()
                .copied()
                .filter(|i| {
                    let inits: String = self
                        .slug_of(&i.id)
                        .split('-')
                        .filter_map(|w| w.chars().next())
                        .collect();
                    inits.len() >= 2 && inits == last_slug
                })
                .collect();
            if !initials_matches.is_empty() {
                return self
                    .pick_unique(initials_matches, true)
                    .map_err(ResolveMiss::Ambiguous);
            }
        }

        // Tier 7: Title or slug prefix.
        let prefix_matches: Vec<&Item> = scoped
            .iter()
            .copied()
            .filter(|i| {
                fold(&i.title).starts_with(&last_fold)
                    || (!last_slug.is_empty() && self.slug_of(&i.id).starts_with(&last_slug))
            })
            .collect();
        if !prefix_matches.is_empty() {
            return self
                .pick_unique(prefix_matches, true)
                .map_err(ResolveMiss::Ambiguous);
        }

        // Tier 8: Word prefix in folded title / slug.
        let word_matches: Vec<&Item> = scoped
            .iter()
            .copied()
            .filter(|i| {
                fold(&i.title)
                    .split_whitespace()
                    .any(|w| w.starts_with(&last_fold))
                    || (!last_slug.is_empty()
                        && self
                            .slug_of(&i.id)
                            .split('-')
                            .any(|w| w.starts_with(&last_slug)))
            })
            .collect();
        if !word_matches.is_empty() {
            return self
                .pick_unique(word_matches, true)
                .map_err(ResolveMiss::Ambiguous);
        }

        // Tier 9: Substring in folded title.
        let sub_matches: Vec<&Item> = scoped
            .iter()
            .copied()
            .filter(|i| fold(&i.title).contains(&last_fold))
            .collect();
        if !sub_matches.is_empty() {
            return self
                .pick_unique(sub_matches, true)
                .map_err(ResolveMiss::Ambiguous);
        }

        Err(ResolveMiss::NotFound(format!(
            "nothing matches “{trimmed}”"
        )))
    }

    fn pick_unique<'a>(
        &'a self,
        matches: Vec<&'a Item>,
        fuzzy: bool,
    ) -> std::result::Result<&'a Item, Vec<&'a Item>> {
        if matches.len() == 1 {
            return Ok(matches[0]);
        }

        // In fuzzy mode, prefer live items over closed duplicates.
        // In strict mode (`fuzzy == false`), retain ALL colliding items (including closed)
        // so ambiguity diagnostics never drop a colliding item and report "matches 1 items".
        if fuzzy {
            let live: Vec<&Item> = matches
                .iter()
                .copied()
                .filter(|i| self.is_live(i))
                .collect();
            if live.len() == 1 {
                return Ok(live[0]);
            }
            if !live.is_empty() {
                return Err(live);
            }
        }

        Err(matches)
    }

    fn format_ambiguous<'a>(&'a self, mut sorted: Vec<&'a Item>, query: &str) -> Result<&'a Item> {
        // Sort candidates live-first, then by outline order.
        sorted.sort_by(|a, b| {
            let live_ord = self.is_live(b).cmp(&self.is_live(a));
            live_ord.then_with(|| cmp_item_order(a, b))
        });

        let candidates: Vec<Candidate> = sorted
            .iter()
            .map(|i| Candidate {
                id: i.id.clone(),
                item_type: i.item_type.clone(),
                title: i.title.clone(),
                status: self.status(i),
                path: self.path_titles(&i.id),
                mention: self.mention(i),
            })
            .collect();

        Err(BnError::ambiguous(
            format!(
                "“{query}” matches {} items; specify an id or path",
                candidates.len()
            ),
            candidates,
        ))
    }

    fn ancestors_match_exact(&self, item: &Item, above: &[String]) -> bool {
        let ancs = self.ancestors(&item.id);
        match_ancestor_subseq(&ancs, above, |a, w| {
            fold(&a.title) == *w || self.slug_of(&a.id) == w.as_str()
        })
    }

    fn ancestors_match_slugs(&self, item: &Item, above: &[String]) -> bool {
        let ancs = self.ancestors(&item.id);
        match_ancestor_subseq(&ancs, above, |a, w| self.slug_of(&a.id) == w.as_str())
    }

    fn ancestors_match_fuzzy(&self, item: &Item, above: &[&str]) -> bool {
        let ancs = self.ancestors(&item.id);
        match_ancestor_subseq(&ancs, above, |a, w| {
            let wf = fold(w);
            let ws = slugify(w);
            let slug = self.slug_of(&a.id);
            let inits: String = slug.split('-').filter_map(|p| p.chars().next()).collect();
            fold(&a.id) == wf
                || fold(&a.title).starts_with(&wf)
                || (!ws.is_empty() && slug.starts_with(&ws))
                || (!ws.is_empty() && inits == ws)
                || fold(&a.title).contains(&wf)
        })
    }

    // --- Views & Queries ---

    /// Filter items matching every criterion in [`Filter`], in deterministic outline order.
    pub fn select(&self, filter: &Filter) -> Vec<&Item> {
        let base: Vec<&Item> = if let Some(ref under) = filter.under {
            match self.resolve(under, true) {
                Ok(root) => self.descendants(&root.id),
                Err(_) => return Vec::new(),
            }
        } else {
            self.outline(None, true)
                .into_iter()
                .map(|(i, _)| i)
                .collect()
        };

        let want_types: HashSet<String> = filter
            .types
            .iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let want_statuses: HashSet<String> = filter
            .statuses
            .iter()
            .map(|s| slugify(s))
            .filter(|s| !s.is_empty())
            .collect();
        let want_tags: Vec<String> = clean_tags_iter(filter.tags.iter().map(String::as_str));
        let want_kb_ref = filter
            .kb_ref
            .as_deref()
            .map(clean_kb_ref)
            .filter(|r| !r.is_empty())
            .map(|r| fold(&r));
        let words: Vec<String> = filter
            .text
            .as_deref()
            .map(|t| {
                t.split_whitespace()
                    .map(|w| w.to_lowercase())
                    .collect()
            })
            .unwrap_or_default();

        let mut found = Vec::new();
        for item in base {
            if !want_types.is_empty() && !want_types.contains(&item.item_type.to_ascii_lowercase())
            {
                continue;
            }
            if !filter.states.is_empty() && !filter.states.contains(&self.state(item)) {
                continue;
            }
            if !want_statuses.is_empty() && !want_statuses.contains(&slugify(&self.status(item))) {
                continue;
            }
            if !(filter.closed
                || !filter.states.is_empty()
                || !want_statuses.is_empty()
                || self.is_live(item))
            {
                continue;
            }
            if !want_tags.iter().all(|t| item.tags.contains(t)) {
                continue;
            }
            if filter.focus_only && self.bucket(item) != Some(Bucket::Focus) {
                continue;
            }
            if filter.blocked_only && !self.is_blocked(item) {
                continue;
            }
            if let Some(ref want_ref) = want_kb_ref {
                let want_norm = want_ref
                    .strip_prefix("kb/")
                    .unwrap_or(want_ref)
                    .strip_suffix(".md")
                    .unwrap_or(want_ref.strip_prefix("kb/").unwrap_or(want_ref));
                let matches_ref = item.kb_ref.as_deref().is_some_and(|r| {
                    let rf = fold(r);
                    let rf_clean = rf
                        .strip_prefix("kb/")
                        .unwrap_or(&rf)
                        .strip_suffix(".md")
                        .unwrap_or(rf.strip_prefix("kb/").unwrap_or(&rf));
                    rf == *want_ref
                        || rf_clean == want_norm
                        || rf_clean.starts_with(&format!("{want_norm}/"))
                });
                if !matches_ref {
                    continue;
                }
            }
            if filter.before.is_some() || filter.after.is_some() {
                let (cur_s, cur_e) = self.current_span(item);
                let Some(start_day) = cur_s.as_deref().and_then(|s| dates::day(s).ok()) else {
                    continue;
                };
                let end_day = cur_e
                    .as_deref()
                    .and_then(|e| dates::day(e).ok())
                    .unwrap_or(start_day)
                    .max(start_day);
                if let Some(b) = filter.before {
                    if start_day > b {
                        continue;
                    }
                }
                if let Some(a) = filter.after {
                    if end_day < a {
                        continue;
                    }
                }
            }
            if !words.is_empty() {
                let mut pile = String::new();
                pile.push_str(&item.title.to_lowercase());
                pile.push('\n');
                pile.push_str(&item.body.to_lowercase());
                pile.push('\n');
                pile.push_str(&item.id.to_lowercase());
                for t in &item.tags {
                    pile.push('\n');
                    pile.push_str(&t.to_lowercase());
                }
                if let Some(ref r) = item.kb_ref {
                    pile.push('\n');
                    pile.push_str(&r.to_lowercase());
                }
                for n in &item.notes {
                    pile.push('\n');
                    pile.push_str(&n.text.to_lowercase());
                }
                if !words.iter().all(|w| pile.contains(w.as_str())) {
                    continue;
                }
            }
            found.push(item);
        }

        if !words.is_empty() {
            // Title matches first while preserving relative order.
            found.sort_by_key(|i| {
                let tl = i.title.to_lowercase();
                !words.iter().all(|w| tl.contains(w.as_str()))
            });
        }

        found
    }

    /// Build the time-horizon agenda across all live items.
    pub fn agenda(&self) -> Agenda {
        let mut focus = Vec::new();
        let mut overdue = Vec::new();
        let mut today = Vec::new();
        let mut this_week = Vec::new();
        let mut next_week = Vec::new();
        let mut later = Vec::new();
        let mut undated = Vec::new();

        for item in &self.items {
            let Some(b) = self.bucket(item) else {
                continue;
            };
            match b {
                Bucket::Focus => focus.push(item),
                Bucket::Overdue => overdue.push(item),
                Bucket::Today => today.push(item),
                Bucket::ThisWeek => this_week.push(item),
                Bucket::NextWeek => next_week.push(item),
                Bucket::Later => later.push(item),
                Bucket::Undated => undated.push(item),
            }
        }

        let sort_bucket = |list: &mut Vec<&Item>| {
            list.sort_by(|a, b| self.cmp_agenda_item(a, b));
        };
        sort_bucket(&mut focus);
        sort_bucket(&mut overdue);
        sort_bucket(&mut today);
        sort_bucket(&mut this_week);
        sort_bucket(&mut next_week);
        sort_bucket(&mut later);
        sort_bucket(&mut undated);

        let ids = |list: Vec<&Item>| list.into_iter().map(|i| i.id.clone()).collect();
        Agenda {
            focus: ids(focus),
            overdue: ids(overdue),
            today: ids(today),
            this_week: ids(this_week),
            next_week: ids(next_week),
            later: ids(later),
            undated: ids(undated),
        }
    }

    /// Board columns grouped by effective [`Snapshot::status`] (never raw `item.status`),
    /// matching configured statuses in order.
    pub fn board(&self) -> Vec<(String, Vec<&Item>)> {
        self.board_for(None, None)
    }

    /// Scoped board view filtered by optional ancestor `under` and/or `item_type`.
    pub fn board_for(&self, under: Option<&str>, item_type: Option<&str>) -> Vec<(String, Vec<&Item>)> {
        self.board_for_all(under, item_type, false)
    }

    /// Scoped board view filtered by optional ancestor `under` and/or `item_type`,
    /// optionally including all non-buried closed items (not just those closed within 14 days).
    /// Every column is deterministically sorted via [`Snapshot::cmp_agenda_item`].
    pub fn board_for_all(
        &self,
        under: Option<&str>,
        item_type: Option<&str>,
        include_all_closed: bool,
    ) -> Vec<(String, Vec<&Item>)> {
        let column_names: Vec<String> = if let Some(t) = item_type {
            self.config
                .type_or_fallback(t)
                .statuses
                .into_iter()
                .map(|(s, _)| s)
                .collect()
        } else {
            self.config
                .type_or_fallback(&self.config.default_type)
                .statuses
                .into_iter()
                .map(|(s, _)| s)
                .collect()
        };

        let mut cols: Vec<(String, Vec<&Item>)> = column_names
            .iter()
            .map(|name| (name.clone(), Vec::new()))
            .collect();

        let filter = Filter {
            under: under.map(str::to_string),
            types: item_type.map(|t| vec![t.to_string()]).unwrap_or_default(),
            closed: true,
            ..Default::default()
        };

        for item in self.select(&filter) {
            if self.is_buried(&item.id) {
                continue;
            }
            let st = self.state(item);
            if st.is_closed() && !include_all_closed && !self.is_recent(item, 14) {
                continue;
            }

            let kind = self.effective_type(item);
            let eff_status = self.status(item);
            // Exclude plain groups unless explicitly requested by type, focused, or non-default status.
            if item_type.is_none()
                && kind.role == Role::Group
                && !item.focus
                && eff_status == kind.default_status()
            {
                continue;
            }

            if let Some((_, list)) = cols.iter_mut().find(|(name, _)| *name == eff_status) {
                list.push(item);
            } else if let Some(mapped) = self
                .config
                .type_or_fallback(&self.config.default_type)
                .status_for(st)
            {
                if let Some((_, list)) = cols.iter_mut().find(|(name, _)| name == mapped) {
                    list.push(item);
                }
            }
        }

        for (_, list) in &mut cols {
            list.sort_by(|a, b| self.cmp_agenda_item(a, b));
        }

        cols
    }

    /// All calendar entries for the given `(year, month)` (`month` in `1..=12`).
    pub fn calendar_month(
        &self,
        year: i32,
        month: u32,
    ) -> BTreeMap<NaiveDate, Vec<CalendarEntry>> {
        let Some(first) = NaiveDate::from_ymd_opt(year, month, 1) else {
            return BTreeMap::new();
        };
        let next_month = dates::add_months(first, 1);
        let last = next_month - TimeDelta::days(1);
        self.calendar_range(first, last)
    }

    /// All live item placements (including spans and repeating occurrences) in `[start, end]`,
    /// sorted chronologically within each day (timed items ascending by minute, then all-day).
    pub fn calendar_range(
        &self,
        start: NaiveDate,
        end: NaiveDate,
    ) -> BTreeMap<NaiveDate, Vec<CalendarEntry>> {
        let mut cal_keyed: BTreeMap<NaiveDate, Vec<(Option<u16>, CalendarEntry)>> = BTreeMap::new();
        if start > end {
            return BTreeMap::new();
        }

        for item in &self.items {
            if !self.is_live(item) {
                continue;
            }
            let (Some(cur_s), cur_e) = self.current_span(item) else {
                continue;
            };
            let Ok(base_day) = dates::day(&cur_s) else {
                continue;
            };
            let span_days = cur_e
                .as_deref()
                .and_then(|e| dates::day(e).ok())
                .map(|ed| (ed - base_day).num_days().max(0))
                .unwrap_or(0);

            let start_minutes: Option<u16> = if cur_s.contains('T') {
                dates::moment(&cur_s, false)
                    .ok()
                    .map(|dt| (dt.hour() * 60 + dt.minute()) as u16)
            } else {
                None
            };

            let time_label = if cur_s.contains('T') {
                let start_c = dates::clock(&cur_s);
                if span_days == 0 {
                    if let Some(ref e) = cur_e {
                        if e.contains('T') {
                            let end_c = dates::clock(e);
                            if !end_c.is_empty() {
                                Some(format!("{start_c}–{end_c}"))
                            } else {
                                Some(start_c)
                            }
                        } else {
                            Some(start_c)
                        }
                    } else {
                        Some(start_c)
                    }
                } else {
                    Some(start_c)
                }
            } else {
                None
            };

            // Emit an occurrence starting on `occ_start` spanning `span_days`.
            let mut emit = |occ_start: NaiveDate, is_occurrence: bool| {
                let occ_end = occ_start + TimeDelta::days(span_days);
                let lo = occ_start.max(start);
                let hi = occ_end.min(end);
                let mut d = lo;
                while d <= hi {
                    let is_start_day = d == occ_start;
                    cal_keyed.entry(d).or_default().push((
                        if is_start_day { start_minutes } else { None },
                        CalendarEntry {
                            id: item.id.clone(),
                            date: d,
                            is_occurrence,
                            time_label: if is_start_day {
                                time_label.clone()
                            } else {
                                None
                            },
                            span_end: (span_days > 0).then_some(occ_end),
                        },
                    ));
                    let Some(next) = d.checked_add_signed(TimeDelta::days(1)) else {
                        break;
                    };
                    d = next;
                }
            };

            if base_day + TimeDelta::days(span_days) >= start && base_day <= end {
                emit(base_day, false);
            }

            if let Some(rep) = item.repeat.as_deref() {
                if let Ok(rule) = repeat::read_stored(rep) {
                    let anchor_day = self
                        .stored_date(item)
                        .and_then(|s| dates::day(s).ok())
                        .unwrap_or(base_day);
                    let pinned = rule.pinned(anchor_day);
                    let jump_before = start - TimeDelta::days(span_days + 1);
                    let mut cursor = base_day.max(jump_before);
                    let mut count = 0usize;
                    while count < MAX_OCCURRENCES {
                        let Some(next_d) = pinned.next(anchor_day, cursor) else {
                            break;
                        };
                        if next_d > end {
                            break;
                        }
                        emit(next_d, true);
                        cursor = next_d;
                        count += 1;
                    }
                }
            }
        }

        // Chronological intra-day ordering: timed ascending by local minute, then all-day,
        // without forcing repeating occurrences after non-repeating items.
        let mut cal = BTreeMap::new();
        for (day, mut entries) in cal_keyed {
            entries.sort_by(|(min_a, a), (min_b, b)| {
                let ia = self.get(&a.id);
                let ib = self.get(&b.id);
                min_a
                    .is_none()
                    .cmp(&min_b.is_none())
                    .then_with(|| min_a.cmp(min_b))
                    .then_with(|| match (ia, ib) {
                        (Some(x), Some(y)) => x
                            .priority
                            .rank()
                            .cmp(&y.priority.rank())
                            .then_with(|| a.is_occurrence.cmp(&b.is_occurrence))
                            .then_with(|| cmp_item_order(x, y)),
                        _ => a
                            .is_occurrence
                            .cmp(&b.is_occurrence)
                            .then_with(|| a.id.cmp(&b.id)),
                    })
            });
            cal.insert(day, entries.into_iter().map(|(_, e)| e).collect());
        }

        cal
    }

    fn cmp_agenda_item(&self, a: &Item, b: &Item) -> std::cmp::Ordering {
        let da = self.current(a);
        let db = self.current(b);
        let date_ord = match (da.as_deref(), db.as_deref()) {
            (Some(sa), Some(sb)) => sa.cmp(sb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        a.priority
            .rank()
            .cmp(&b.priority.rank())
            .then(date_ord)
            .then_with(|| cmp_item_order(a, b))
    }
}

enum ResolveMiss<'a> {
    Invalid(String),
    NotFound(String),
    Ambiguous(Vec<&'a Item>),
}

fn usable_parent(item: &Item, items: &[Item], by_id: &HashMap<String, usize>) -> Option<String> {
    let parent_id = item.parent.as_deref()?;
    if !by_id.contains_key(parent_id) {
        return None;
    }
    let mut seen: HashMap<&str, usize> = HashMap::new();
    seen.insert(item.id.as_str(), 0);
    let mut order_seen: Vec<&str> = vec![item.id.as_str()];
    let mut cur = parent_id;

    while let Some(&idx) = by_id.get(cur) {
        if let Some(&loop_start) = seen.get(cur) {
            let loop_ids = &order_seen[loop_start..];
            let cut_at = loop_ids.iter().copied().min().unwrap_or(item.id.as_str());
            return if item.id.as_str() == cut_at {
                None
            } else {
                Some(parent_id.to_string())
            };
        }
        seen.insert(cur, order_seen.len());
        order_seen.push(cur);
        match items[idx].parent.as_deref() {
            Some(next) => cur = next,
            None => break,
        }
    }
    Some(parent_id.to_string())
}

fn cmp_item_order(a: &Item, b: &Item) -> std::cmp::Ordering {
    let oa = if a.order.is_nan() {
        f64::INFINITY
    } else {
        a.order
    };
    let ob = if b.order.is_nan() {
        f64::INFINITY
    } else {
        b.order
    };
    oa.total_cmp(&ob)
        .then_with(|| a.created.cmp(&b.created))
        .then_with(|| a.title.cmp(&b.title))
        .then_with(|| a.id.cmp(&b.id))
}

fn match_ancestor_subseq<T>(
    ancestors: &[&Item],
    wanted: &[T],
    predicate: impl Fn(&Item, &T) -> bool,
) -> bool {
    if wanted.is_empty() {
        return true;
    }
    let mut wi = 0usize;
    for anc in ancestors {
        if predicate(anc, &wanted[wi]) {
            wi += 1;
            if wi == wanted.len() {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::config::{DEFAULT_CONFIG, parse_config};
    use chrono::TimeZone;

    fn test_now() -> DateTime<Local> {
        // Thursday, 2026-12-31 14:00 local time.
        Local.with_ymd_and_hms(2026, 12, 31, 14, 0, 0).unwrap()
    }

    fn test_config() -> Config {
        let yaml = DEFAULT_CONFIG.replace(
            "default_type: task",
            "  meeting:\n    label: Meeting\n    role: item\n    date: start\n    passes: true\n\ndefault_type: task",
        );
        parse_config(&yaml).unwrap()
    }

    fn make_item(id: &str, item_type: &str, title: &str) -> Item {
        Item {
            id: id.into(),
            item_type: item_type.into(),
            title: title.into(),
            status: String::new(),
            parent: None,
            priority: Priority::Normal,
            focus: false,
            due: None,
            start: None,
            end: None,
            repeat: None,
            tags: Vec::new(),
            color: None,
            kb_ref: None,
            blocked_by: Vec::new(),
            order: 0.0,
            created: "2026-12-01T09:00:00+00:00".into(),
            created_by: "tester".into(),
            updated: "2026-12-30T09:00:00+00:00".into(),
            updated_by: "tester".into(),
            closed: None,
            extra: BTreeMap::new(),
            body: String::new(),
            notes: Vec::new(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn cycle_safe_hierarchy_and_color_inheritance() {
        let mut a = make_item("aa11", "area", "Area A");
        a.parent = Some("bb22".into());
        a.color = Some("blue".into());

        let mut b = make_item("bb22", "project", "Project B");
        b.parent = Some("aa11".into());

        let mut c = make_item("cc33", "task", "Task C");
        c.parent = Some("bb22".into());

        let snap = Snapshot::new(vec![a, b, c], test_config(), test_now());
        // Loop cut deterministically at min id ("aa11").
        assert_eq!(snap.parent_id("aa11"), None);
        assert_eq!(snap.parent_id("bb22"), Some("aa11"));
        assert_eq!(snap.parent_id("cc33"), Some("bb22"));

        assert_eq!(snap.path_string("cc33"), "Area A / Project B / Task C");
        assert_eq!(snap.color(snap.get("cc33").unwrap()).as_deref(), Some("blue"));
        assert_eq!(snap.descendants("aa11").len(), 2);
        assert_eq!(snap.outline(None, true).len(), 3);
    }

    #[test]
    fn active_parent_task_with_subtasks_stays_in_focus_bucket() {
        let mut parent = make_item("p1", "task", "Ship release");
        parent.status = "active".into();

        let mut sub = make_item("s1", "task", "Write changelog");
        sub.parent = Some("p1".into());

        let area = make_item("a1", "area", "Work"); // default status `active`

        let snap = Snapshot::new(vec![area, parent, sub], test_config(), test_now());
        assert_eq!(snap.bucket(snap.get("p1").unwrap()), Some(Bucket::Focus));
        // Area with resting `active` status does NOT flood Focus unless starred.
        assert_eq!(snap.bucket(snap.get("a1").unwrap()), None);
        assert_eq!(snap.bucket(snap.get("s1").unwrap()), Some(Bucket::Undated));
    }

    #[test]
    fn passes_repeating_event_advances_in_o1_across_years() {
        let mut standup = make_item("m1", "meeting", "Daily standup");
        standup.start = Some("2020-01-01T09:00".into());
        standup.end = Some("2020-01-01T09:15".into());
        standup.repeat = Some("every weekday".into());

        let mut past_one_off = make_item("m2", "meeting", "Yesterday sync");
        past_one_off.start = Some("2026-12-30T10:00".into());
        past_one_off.end = Some("2026-12-30T11:00".into());

        let snap = Snapshot::new(vec![standup, past_one_off], test_config(), test_now());
        let m1 = snap.get("m1").unwrap();
        // Today is Thu 2026-12-31 14:00, so 09:00-09:15 already passed today -> jumps to Fri 2027-01-01.
        assert_eq!(snap.current(m1).as_deref(), Some("2027-01-01T09:00"));
        assert_eq!(snap.current_end(m1).as_deref(), Some("2027-01-01T09:15"));
        assert!(snap.moved_on(m1));
        assert_eq!(snap.state(m1), State::Open);

        let m2 = snap.get("m2").unwrap();
        assert_eq!(snap.state(m2), State::Done);
        assert_eq!(snap.status(m2), "done");
    }

    #[test]
    fn orphan_end_without_start_is_ignored_in_bucket() {
        let mut task = make_item("t1", "task", "Overdue bill");
        task.due = Some("2026-12-20".into());
        task.end = Some("2027-01-10".into()); // orphan end!

        let snap = Snapshot::new(vec![task], test_config(), test_now());
        let t1 = snap.get("t1").unwrap();
        assert_eq!(snap.stored_end(t1), None);
        assert_eq!(snap.bucket(t1), Some(Bucket::Overdue));
    }

    #[test]
    fn board_uses_effective_status_for_omitted_status() {
        let mut t1 = make_item("t1", "task", "Omitted status task");
        t1.status = String::new(); // hand-edited YAML omitting status

        let mut t2 = make_item("t2", "task", "Active task");
        t2.status = "active".into();

        let snap = Snapshot::new(vec![t1, t2], test_config(), test_now());
        let board = snap.board();
        let todo_col = board.iter().find(|(k, _)| k == "todo").unwrap();
        let active_col = board.iter().find(|(k, _)| k == "active").unwrap();
        assert_eq!(todo_col.1.len(), 1);
        assert_eq!(todo_col.1[0].id, "t1");
        assert_eq!(active_col.1.len(), 1);
        assert_eq!(active_col.1[0].id, "t2");
    }

    #[test]
    fn blocked_by_only_triggers_for_live_blockers() {
        let mut blocker = make_item("b1", "task", "Setup DB");
        blocker.status = "todo".into();

        let mut done_blocker = make_item("b2", "task", "Design schema");
        done_blocker.status = "done".into();

        let mut blocked = make_item("t1", "task", "Write migration");
        blocked.blocked_by = vec!["b1".into()];

        let mut unblocked = make_item("t2", "task", "Run tests");
        unblocked.blocked_by = vec!["b2".into()];

        let snap = Snapshot::new(
            vec![blocker, done_blocker, blocked, unblocked],
            test_config(),
            test_now(),
        );
        assert!(snap.is_blocked(snap.get("t1").unwrap()));
        assert!(!snap.is_blocked(snap.get("t2").unwrap()));
    }

    #[test]
    fn resolve_tiers_and_fuzzy_vs_strict() {
        let a1 = make_item("a100", "area", "Research");
        let mut p1 = make_item("p200", "project", "Scify Paper");
        p1.parent = Some("a100".into());
        let mut t1 = make_item("t300", "task", "Draft intro");
        t1.parent = Some("p200".into());
        let mut t2 = make_item("t301", "task", "Draft intro");
        t2.status = "done".into();

        let snap = Snapshot::new(vec![a1, p1, t1, t2], test_config(), test_now());
        // Exact ID
        assert_eq!(snap.resolve("p200", false).unwrap().id, "p200");
        // Initials
        assert_eq!(snap.resolve("sp", true).unwrap().id, "p200");
        // Fuzzy prefers single live over closed duplicate
        assert_eq!(snap.resolve("Draft intro", true).unwrap().id, "t300");
        // Strict rejects ambiguous title even when one is closed? Let's verify exact path works!
        assert_eq!(
            snap.resolve("Research/Scify Paper/Draft intro", false)
                .unwrap()
                .id,
            "t300"
        );
        // Fuzzy refuses strict-only mismatch
        assert!(snap.resolve("sp", false).is_err());
    }

    #[test]
    fn calendar_range_expands_spans_and_repeats() {
        let mut trip = make_item("tr1", "meeting", "Conference");
        trip.start = Some("2027-01-05".into());
        trip.end = Some("2027-01-07".into());

        let mut weekly = make_item("wk1", "task", "Weekly review");
        weekly.due = Some("2027-01-01".into());
        weekly.repeat = Some("every friday".into());

        let snap = Snapshot::new(vec![trip, weekly], test_config(), test_now());
        let jan = snap.calendar_month(2027, 1);

        // Multi-day span appears on Jan 5, 6, 7.
        for day in [5, 6, 7] {
            let d = NaiveDate::from_ymd_opt(2027, 1, day).unwrap();
            assert!(jan.get(&d).unwrap().iter().any(|e| e.id == "tr1"));
        }

        // Fridays in Jan 2027: 1, 8, 15, 22, 29.
        for (idx, day) in [1, 8, 15, 22, 29].into_iter().enumerate() {
            let d = NaiveDate::from_ymd_opt(2027, 1, day).unwrap();
            let entry = jan
                .get(&d)
                .unwrap()
                .iter()
                .find(|e| e.id == "wk1")
                .unwrap();
            assert_eq!(entry.is_occurrence, idx > 0);
        }
    }
}
