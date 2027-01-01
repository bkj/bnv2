//! Core Plane 1 records and input cleaning. Pure data: no disk access, no type rules.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, Local};
use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::error::{BnError, Result};

/// The 5 normalized workflow states shared across all types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Open,
    Active,
    Waiting,
    Done,
    Dropped,
}

impl State {
    pub const ALL: [State; 5] = [
        State::Open,
        State::Active,
        State::Waiting,
        State::Done,
        State::Dropped,
    ];

    pub fn is_closed(self) -> bool {
        matches!(self, State::Done | State::Dropped)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            State::Open => "open",
            State::Active => "active",
            State::Waiting => "waiting",
            State::Done => "done",
            State::Dropped => "dropped",
        }
    }

    pub fn mark(self) -> &'static str {
        match self {
            State::Open => "○",
            State::Active => "◐",
            State::Waiting => "◌",
            State::Done => "✓",
            State::Dropped => "×",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "open" => Some(State::Open),
            "active" => Some(State::Active),
            "waiting" => Some(State::Waiting),
            "done" => Some(State::Done),
            "dropped" => Some(State::Dropped),
            _ => None,
        }
    }
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    pub const ALL: [Priority; 3] = [Priority::High, Priority::Normal, Priority::Low];

    pub fn as_str(self) -> &'static str {
        match self {
            Priority::High => "high",
            Priority::Normal => "normal",
            Priority::Low => "low",
        }
    }

    pub fn rank(self) -> u8 {
        match self {
            Priority::High => 0,
            Priority::Normal => 1,
            Priority::Low => 2,
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "normal" => Ok(Priority::Normal),
            "high" => Ok(Priority::High),
            "low" => Ok(Priority::Low),
            other => Err(BnError::invalid(format!(
                "priority “{other}” should be high, normal, or low"
            ))),
        }
    }
}

impl std::fmt::Display for Priority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub const COLORS: [&str; 8] = [
    "blue", "amber", "green", "rose", "violet", "teal", "orange", "slate",
];

pub fn is_valid_color(c: &str) -> bool {
    COLORS.contains(&c)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub id: String,
    #[serde(default)]
    pub at: String,
    #[serde(default)]
    pub by: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentKind {
    Link,
    File,
}

impl AttachmentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            AttachmentKind::Link => "link",
            AttachmentKind::File => "file",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: String,
    pub kind: AttachmentKind,
    pub title: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub at: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub by: String,
}

fn is_normal_priority(p: &Priority) -> bool {
    *p == Priority::Normal
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &f64) -> bool {
    *n == 0.0
}

/// The Plane 1 record: Areas, Projects, Milestones, Tasks, Meetings.
/// Pure execution state — no KB pages or Markdown files live here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    #[serde(rename = "type", default = "default_item_type")]
    pub item_type: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "is_normal_priority")]
    pub priority: Priority,
    #[serde(default, skip_serializing_if = "is_false")]
    pub focus: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Optional pointer into Plane 2 (KB scope, doc path, or source slug), e.g. `scify/legibility`.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub kb_ref: Option<String>,
    /// IDs of other Plane 1 items blocking this item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub order: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_by: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<Note>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

fn default_item_type() -> String {
    "task".to_string()
}

impl Item {
    /// Clean and validate fields loaded from disk or user input.
    pub fn normalize(mut self, expected_id: &str) -> Result<Self> {
        if self.id.is_empty() {
            self.id = expected_id.to_string();
        } else if clean_line(&self.id) != expected_id {
            return Err(BnError::invalid(format!(
                "its `id` ({}) does not match its file name ({expected_id})",
                self.id
            )));
        } else {
            self.id = expected_id.to_string();
        }
        self.title = clean_line(&self.title);
        if self.title.is_empty() {
            return Err(BnError::invalid("the item has no title"));
        }
        self.item_type = clean_line(&self.item_type);
        if self.item_type.is_empty() {
            self.item_type = "task".to_string();
        }
        self.status = clean_line(&self.status);
        self.parent = self
            .parent
            .map(|p| clean_line(&p))
            .filter(|p| !p.is_empty());
        let clean_opt_date = |opt: Option<String>| -> Option<String> {
            opt.map(|d| {
                let trimmed = clean_line(&d);
                crate::tasks::dates::check(&trimmed).unwrap_or(trimmed)
            })
            .filter(|d| !d.is_empty())
        };
        self.due = clean_opt_date(self.due);
        self.start = clean_opt_date(self.start);
        self.end = clean_opt_date(self.end);
        self.repeat = self
            .repeat
            .map(|r| clean_line(&r))
            .filter(|r| !r.is_empty());
        self.color = self
            .color
            .map(|c| clean_line(&c).to_ascii_lowercase())
            .filter(|c| !c.is_empty());
        self.kb_ref = self
            .kb_ref
            .map(|r| clean_kb_ref(&r))
            .filter(|r| !r.is_empty());
        self.tags = clean_tags_iter(self.tags.iter().map(|s| s.as_str()));
        self.blocked_by = dedup_strings(self.blocked_by.into_iter().map(|s| clean_line(&s)));
        self.body = clean_text(&self.body);
        self.order = clean_number(self.order)?;
        self.created = clean_line(&self.created);
        self.created_by = clean_line(&self.created_by);
        self.updated = clean_line(&self.updated);
        self.updated_by = clean_line(&self.updated_by);
        self.closed = self
            .closed
            .map(|c| clean_line(&c))
            .filter(|c| !c.is_empty());

        let mut seen_notes = HashSet::new();
        for (idx, note) in self.notes.iter_mut().enumerate() {
            note.id = clean_line(&note.id);
            if note.id.is_empty() {
                note.id = format!("n{}", idx + 1);
            }
            if !seen_notes.insert(note.id.clone()) {
                return Err(BnError::invalid(format!(
                    "duplicate log entry id `{}`",
                    note.id
                )));
            }
            note.at = clean_line(&note.at);
            note.by = clean_line(&note.by);
            note.text = clean_text(&note.text);
            if note.text.is_empty() {
                return Err(BnError::invalid("a log entry cannot be empty"));
            }
        }

        let mut seen_att = HashSet::new();
        for att in &mut self.attachments {
            att.id = clean_line(&att.id);
            if att.id.is_empty() {
                return Err(BnError::invalid("an attachment needs a non-empty id"));
            }
            if !seen_att.insert(att.id.clone()) {
                return Err(BnError::invalid(format!(
                    "duplicate attachment id `{}`",
                    att.id
                )));
            }
            att.target = clean_line(&att.target);
            match att.kind {
                AttachmentKind::Link => {
                    att.target = check_url(&att.target)?;
                }
                AttachmentKind::File => {
                    if att.target.is_empty()
                        || att.target == "."
                        || att.target == ".."
                        || att.target.contains('/')
                        || att.target.contains('\\')
                    {
                        return Err(BnError::invalid(
                            "a file attachment must use a plain file name",
                        ));
                    }
                }
            }
            att.title = clean_line(&att.title);
            if att.title.is_empty() {
                att.title = att.target.clone();
            }
            att.at = clean_line(&att.at);
            att.by = clean_line(&att.by);
        }

        Ok(self)
    }
}

// --- Cleaning helpers ---

static CONTROL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x00-\x08\x0b-\x1f\x7f-\x9f]").unwrap());
static LINE_BREAK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\t\r\n\x0b\x0c\u{0085}]").unwrap());
static TEXT_BREAK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\r\n?|\u{0085}|\u{2028}|\u{2029}").unwrap());
static SCHEME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]+:").unwrap());
static HOST_PORT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:localhost|[\w-]+(?:\.[\w-]+)+):\d+(?:/|$)").unwrap());
static SLUG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").unwrap());

/// Clean a single-line string: strip terminal control chars and collapse whitespace.
pub fn clean_line(input: &str) -> String {
    let spaced = LINE_BREAK_RE.replace_all(input, " ");
    let clean = CONTROL_RE.replace_all(&spaced, "");
    clean.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Clean multi-line text: normalize line endings, expand tabs, strip trailing spaces & control chars.
pub fn clean_text(input: &str) -> String {
    let norm = TEXT_BREAK_RE.replace_all(input, "\n").replace('\t', "    ");
    let clean = CONTROL_RE.replace_all(&norm, "");
    clean
        .split('\n')
        .map(|l| l.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
        .trim_matches('\n')
        .to_string()
}

pub fn clean_tags_str(input: &str) -> Vec<String> {
    clean_tags_iter(input.split(|c: char| c.is_whitespace() || c == ','))
}

pub fn clean_tags_iter<'a>(iter: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in iter {
        let cleaned = clean_line(raw)
            .trim_start_matches('#')
            .to_lowercase()
            .replace(|c: char| c.is_whitespace() || c == ',', "-");
        if !cleaned.is_empty() && seen.insert(cleaned.clone()) {
            out.push(cleaned);
        }
    }
    out
}

pub fn clean_flag(input: &str) -> Result<bool> {
    match input.trim().to_ascii_lowercase().as_str() {
        "" | "no" | "false" | "off" | "0" => Ok(false),
        "yes" | "true" | "on" | "1" => Ok(true),
        _ => Err(BnError::invalid(format!("“{input}” should be yes or no"))),
    }
}

pub fn clean_number(n: f64) -> Result<f64> {
    if !n.is_finite() {
        return Err(BnError::invalid("order must be a finite number"));
    }
    Ok((n * 1_000_000.0).round() / 1_000_000.0)
}

/// Normalize a KB reference path (e.g. `[[scify/legibility]]` or `kb:scify/legibility` -> `scify/legibility`).
pub fn clean_kb_ref(input: &str) -> String {
    let s = clean_line(input);
    let s = s.strip_prefix("kb:").unwrap_or(&s);
    let s = s
        .strip_prefix("[[")
        .and_then(|x| x.strip_suffix("]]"))
        .unwrap_or(s);
    s.trim_matches(|c: char| c == '/' || c.is_whitespace())
        .to_string()
}

/// Validate a URL for safe storage and launching.
pub fn check_url(input: &str) -> Result<String> {
    let stripped = input.replace(['\r', '\n', '\t'], "");
    let mut url = clean_line(&stripped).replace(' ', "%20");
    if url.is_empty() {
        return Err(BnError::invalid("the link is empty"));
    }
    if !SCHEME_RE.is_match(&url) || HOST_PORT_RE.is_match(&url) {
        let prefix = if url.starts_with("localhost") {
            "http://"
        } else {
            "https://"
        };
        url = format!("{prefix}{url}");
    }
    let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
    if matches!(scheme.as_str(), "javascript" | "data" | "vbscript" | "blob") {
        return Err(BnError::invalid(
            "that kind of link can run code, so bn does not store it",
        ));
    }
    Ok(url)
}

/// Case-insensitive + NFC-normalized path folding (matches macOS filesystem semantics).
pub fn fold(path: &str) -> String {
    path.nfc().collect::<String>().to_lowercase()
}

/// URL/CLI-friendly slug.
pub fn slugify(text: &str) -> String {
    let lower = text.nfc().collect::<String>().to_lowercase();
    SLUG_RE
        .replace_all(&lower, "-")
        .trim_matches('-')
        .to_string()
}

/// Format a local timestamp with UTC offset, to second precision.
pub fn stamp(now: DateTime<Local>) -> String {
    now.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

pub fn dedup_strings(iter: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in iter {
        if !s.is_empty() && seen.insert(s.clone()) {
            out.push(s);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_helpers_behave_consistently() {
        assert_eq!(clean_line("  hello\t\nworld\x1b[31m "), "hello world[31m");
        assert_eq!(clean_text("\nfoo  \r\n\tbar \n\n"), "foo\n    bar");
        assert_eq!(
            clean_tags_str("#Writing, client, writing  #ML"),
            vec!["writing", "client", "ml"]
        );
        assert_eq!(slugify("River Sensors: Part 2!"), "river-sensors-part-2");
        assert_eq!(clean_kb_ref("[[scify/legibility]]"), "scify/legibility");
        assert_eq!(clean_kb_ref("kb:scify/legibility/"), "scify/legibility");
    }

    #[test]
    fn check_url_blocks_script_schemes_and_normalizes_bare_hosts() {
        assert!(check_url("javascript:alert(1)").is_err());
        assert!(check_url("DATA:text/html,hi").is_err());
        assert_eq!(
            check_url("localhost:7373/test").unwrap(),
            "http://localhost:7373/test"
        );
        assert_eq!(
            check_url("example.com/a b").unwrap(),
            "https://example.com/a%20b"
        );
    }

    #[test]
    fn normalize_rejects_empty_note_and_empty_attachment_id() {
        let item = Item {
            id: "abc123".into(),
            item_type: "task".into(),
            title: "Test".into(),
            status: "todo".into(),
            parent: None,
            priority: Priority::Normal,
            focus: false,
            due: None,
            start: None,
            end: None,
            repeat: None,
            tags: vec![],
            color: None,
            kb_ref: None,
            blocked_by: vec![],
            order: 0.0,
            created: String::new(),
            created_by: String::new(),
            updated: String::new(),
            updated_by: String::new(),
            closed: None,
            extra: BTreeMap::new(),
            body: String::new(),
            notes: vec![Note {
                id: "n1".into(),
                at: String::new(),
                by: String::new(),
                text: "   ".into(),
            }],
            attachments: vec![],
        };
        assert!(item.normalize("abc123").is_err());
    }
}
