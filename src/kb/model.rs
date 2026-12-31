//! Core Plane 2 (Knowledge Base) records: Sources, Documents, Scopes, Links, and Search results.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{BnError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    #[default]
    Paper,
    Web,
    Tweet,
    File,
}

impl SourceKind {
    pub const ALL: [SourceKind; 4] = [
        SourceKind::Paper,
        SourceKind::Web,
        SourceKind::Tweet,
        SourceKind::File,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Paper => "paper",
            SourceKind::Web => "web",
            SourceKind::Tweet => "tweet",
            SourceKind::File => "file",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "paper" => Ok(SourceKind::Paper),
            "web" | "url" | "article" => Ok(SourceKind::Web),
            "tweet" | "x" => Ok(SourceKind::Tweet),
            "file" | "local" => Ok(SourceKind::File),
            other => Err(BnError::invalid(format!(
                "unknown source kind “{other}”; use paper, web, tweet, or file"
            ))),
        }
    }
}

impl std::fmt::Display for SourceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReadingStatus {
    Inbox,
    #[default]
    Unread,
    Reading,
    Read,
    Archived,
}

impl ReadingStatus {
    pub const ALL: [ReadingStatus; 5] = [
        ReadingStatus::Inbox,
        ReadingStatus::Unread,
        ReadingStatus::Reading,
        ReadingStatus::Read,
        ReadingStatus::Archived,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ReadingStatus::Inbox => "inbox",
            ReadingStatus::Unread => "unread",
            ReadingStatus::Reading => "reading",
            ReadingStatus::Read => "read",
            ReadingStatus::Archived => "archived",
        }
    }

    /// Unified lifecycle glyph matching Plane 1 `State::mark()`.
    pub fn mark(self) -> &'static str {
        match self {
            ReadingStatus::Inbox | ReadingStatus::Unread => "○",
            ReadingStatus::Reading => "◐",
            ReadingStatus::Read => "✓",
            ReadingStatus::Archived => "·",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "inbox" => Ok(ReadingStatus::Inbox),
            "unread" => Ok(ReadingStatus::Unread),
            "reading" => Ok(ReadingStatus::Reading),
            "read" => Ok(ReadingStatus::Read),
            "archived" => Ok(ReadingStatus::Archived),
            other => Err(BnError::invalid(format!(
                "unknown reading status “{other}”; use inbox, unread, reading, read, or archived"
            ))),
        }
    }
}

impl std::fmt::Display for ReadingStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Glyph for plain evergreen KB notes (documents with `status: None`).
pub const PLAIN_NOTE_MARK: &str = "◇";

/// Optional status for active KB work docs (research threads, experimental plans, briefs).
/// Plain evergreen notes have `status: None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DocStatus {
    Planned,
    Active,
    Pending,
    Done,
    Parked,
}

impl DocStatus {
    pub const ALL: [DocStatus; 5] = [
        DocStatus::Planned,
        DocStatus::Active,
        DocStatus::Pending,
        DocStatus::Done,
        DocStatus::Parked,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            DocStatus::Planned => "planned",
            DocStatus::Active => "active",
            DocStatus::Pending => "pending",
            DocStatus::Done => "done",
            DocStatus::Parked => "parked",
        }
    }

    /// Unified lifecycle glyph matching Plane 1 `State::mark()`.
    pub fn mark(self) -> &'static str {
        match self {
            DocStatus::Planned => "○",
            DocStatus::Active => "◐",
            DocStatus::Pending => "◌",
            DocStatus::Done => "✓",
            DocStatus::Parked => "·",
        }
    }

    pub fn is_live(self) -> bool {
        matches!(self, DocStatus::Planned | DocStatus::Active | DocStatus::Pending)
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "planned" => Ok(DocStatus::Planned),
            "active" => Ok(DocStatus::Active),
            "pending" | "waiting" => Ok(DocStatus::Pending),
            "done" | "complete" | "completed" => Ok(DocStatus::Done),
            "parked" | "archived" => Ok(DocStatus::Parked),
            other => Err(BnError::invalid(format!(
                "unknown doc status “{other}”; use planned, active, pending, done, or parked"
            ))),
        }
    }
}

impl std::fmt::Display for DocStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A first-class external source stored in `kb/sources/<slug>.md`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    /// Path relative to `kb/`, e.g. `sources/ortiz-2025-sensor-placement.md`.
    pub path: String,
    /// Filename stem, e.g. `ortiz-2025-sensor-placement`.
    pub slug: String,
    pub title: String,
    pub kind: SourceKind,
    pub status: ReadingStatus,
    pub authors: Vec<String>,
    pub year: Option<i32>,
    pub venue: Option<String>,
    pub url: Option<String>,
    pub doi: Option<String>,
    pub arxiv: Option<String>,
    /// Companion raw file inside `kb/sources/files/` (or absolute/tilde external path if linked).
    pub file: Option<String>,
    /// Optional content hash for file dedup.
    pub hash: Option<String>,
    /// Hierarchical scopes/topics, e.g. `["scify/legibility", "ml/submodular"]`.
    pub topics: Vec<String>,
    pub tags: Vec<String>,
    pub updated: String,
    pub extra: BTreeMap<String, serde_json::Value>,
    /// User-owned Markdown notes (body of `kb/sources/<slug>.md`).
    pub body: String,
}

impl Source {
    pub fn byline(&self) -> String {
        let first = self
            .authors
            .first()
            .map(|a| {
                if a.contains(',') {
                    a.split(',').next().unwrap_or("").trim().to_string()
                } else {
                    a.split_whitespace().last().unwrap_or("").to_string()
                }
            })
            .unwrap_or_default();
        match (first.is_empty(), self.year) {
            (false, Some(y)) => format!("{first} {y}"),
            (false, None) => first,
            (true, Some(y)) => y.to_string(),
            (true, None) => self.kind.as_str().to_string(),
        }
    }
}

/// A Markdown document in `kb/<scope>/...md` (either a plain note or an active work doc).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Doc {
    /// Path relative to `kb/`, e.g. `scify/legibility/greedy-experiment.md`.
    pub path: String,
    /// Filename stem, e.g. `greedy-experiment`.
    pub slug: String,
    pub title: String,
    /// Primary scope derived from folder path, e.g. `scify/legibility` (empty if at `kb/` root).
    pub scope: String,
    /// All topics/scopes: primary scope (if any) + explicit `topics:` frontmatter.
    pub topics: Vec<String>,
    pub kind: Option<String>,
    pub status: Option<DocStatus>,
    pub repo: Option<String>,
    pub tags: Vec<String>,
    pub updated: String,
    pub extra: BTreeMap<String, serde_json::Value>,
    pub body: String,
}

/// Unified KB entry returned by listing and resolution APIs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "entry_type", rename_all = "lowercase")]
pub enum KbEntry {
    Source(Source),
    Doc(Doc),
}

impl KbEntry {
    pub fn path(&self) -> &str {
        match self {
            KbEntry::Source(s) => &s.path,
            KbEntry::Doc(d) => &d.path,
        }
    }

    pub fn slug(&self) -> &str {
        match self {
            KbEntry::Source(s) => &s.slug,
            KbEntry::Doc(d) => &d.slug,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            KbEntry::Source(s) => &s.title,
            KbEntry::Doc(d) => &d.title,
        }
    }

    pub fn body(&self) -> &str {
        match self {
            KbEntry::Source(s) => &s.body,
            KbEntry::Doc(d) => &d.body,
        }
    }

    pub fn topics(&self) -> &[String] {
        match self {
            KbEntry::Source(s) => &s.topics,
            KbEntry::Doc(d) => &d.topics,
        }
    }

    pub fn updated(&self) -> &str {
        match self {
            KbEntry::Source(s) => &s.updated,
            KbEntry::Doc(d) => &d.updated,
        }
    }

    pub fn is_source(&self) -> bool {
        matches!(self, KbEntry::Source(_))
    }
}

/// Normalize a hierarchical scope/topic path: lowercase segments, trimmed slashes.
pub fn normalize_topic(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('@')
        .trim_start_matches('#')
        .split('/')
        .map(|seg| crate::tasks::model::slugify(seg))
        .filter(|seg| !seg.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Check whether `topic` equals `scope` or lives beneath `scope/`.
pub fn topic_matches_scope(topic: &str, scope: &str) -> bool {
    if scope.is_empty() {
        return true;
    }
    topic == scope
        || (topic.len() > scope.len()
            && topic.starts_with(scope)
            && topic.as_bytes()[scope.len()] == b'/')
}

/// A search hit from the SQLite FTS5 index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub path: String,
    pub slug: String,
    pub title: String,
    pub entry_type: String, // "source" | "doc"
    pub kind: String,
    pub status: Option<String>,
    pub topics: Vec<String>,
    pub snippet: String,
    pub matched_full_text: bool,
    pub score: f64,
}

/// Summary of a hierarchical scope in the KB sidebar/listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeSummary {
    pub scope: String,
    pub doc_count: usize,
    pub active_count: usize,
    pub source_count: usize,
}
