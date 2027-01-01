//! One-line quick-capture parser for Plane 1.
//!
//! Example:
//! `Send proposal to Dana fri 3pm @acme #writing !high [[scify/legibility]] *`
//!
//! Protects quoted strings (`"..."`) and URLs (`https://...`) from token splitting,
//! supports wikilinks (`[[...]]`) and `ref:...`, prevents single-letter `/kind` hijacking,
//! warns on duplicate `@place` tokens instead of dropping them silently, and parses
//! trailing natural-language recurrence rules and dates/spans.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::{BnError, Result};
use crate::tasks::config::DateField;
use crate::tasks::dates;
use crate::tasks::model::{
    Priority, State, check_url, clean_kb_ref, clean_line, clean_tags_iter,
};
use crate::tasks::repeat;
use crate::tasks::snapshot::Snapshot;

const GAP: &str = "\0";

static SLASH_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_-]*$").unwrap());
static TAG_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}_][\p{L}\p{N}_-]*$").unwrap());
static URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://\S+$").unwrap());
static KEY_VAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(due|start|end|repeat|status|type|ref):(.+)$").unwrap());
static URL_TITLE_STRIP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https?://(?:www\.)?").unwrap());

/// Parsed representation of a single capture input line.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Captured {
    pub title: String,
    pub item_type: Option<String>,
    pub template: Option<String>,
    pub parent_query: Option<String>,
    pub parent_id: Option<String>,
    pub parent_title: Option<String>,
    pub state: Option<State>,
    pub status: Option<String>,
    pub priority: Option<Priority>,
    pub focus: bool,
    pub due: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub repeat: Option<String>,
    pub tags: Vec<String>,
    pub kb_ref: Option<String>,
    pub links: Vec<String>,
    pub warnings: Vec<String>,
    /// Explicit past completion date parsed after `/did` (e.g. `"2026-12-28"`).
    pub done_on: Option<String>,
    /// Ambiguity explanation when a token (`@place` or `every second fri`) needs disambiguation.
    pub unclear: Option<String>,
}

#[derive(Debug, Clone)]
enum Token {
    Quoted(String),
    WikiLink(String),
    KeyValue { key: String, val: String, raw: String },
    Word(String),
}

/// Parse a capture line against `snap` (without extra template names).
pub fn parse_line(line: &str, snap: &Snapshot) -> Result<Captured> {
    parse_line_with_templates(line, snap, &[])
}

/// Parse a capture line against `snap` and known `templates` names.
pub fn parse_line_with_templates(
    line: &str,
    snap: &Snapshot,
    templates: &[String],
) -> Result<Captured> {
    parse_line_with_options(line, snap, templates, None)
}

/// Parse a capture line against `snap`, known `templates`, and an optional `type_override`
/// applied before routing captured dates (`due` vs `start`).
pub fn parse_line_with_options(
    line: &str,
    snap: &Snapshot,
    templates: &[String],
    type_override: Option<&str>,
) -> Result<Captured> {
    let mut out = Captured::default();
    let now_naive = snap.now().naive_local();
    let today = snap.today();
    let config = snap.config();

    let tokens = tokenize(line);
    let mut title_words: Vec<String> = Vec::new();
    let mut raw_tags: Vec<String> = Vec::new();

    let mut explicit_due: Option<String> = None;
    let mut explicit_start: Option<String> = None;
    let mut explicit_end: Option<String> = None;
    let mut explicit_day_raw: Option<String> = None;
    let mut parsed_repeat: Option<repeat::ParsedRepeat> = None;

    for tok in tokens {
        match tok {
            Token::Quoted(text) => {
                title_words.push(text);
            }
            Token::WikiLink(inner) => {
                let cleaned = clean_kb_ref(&inner);
                if !cleaned.is_empty() {
                    if out.kb_ref.is_some() {
                        out.warnings.push(format!(
                            "multiple KB refs; ignoring “[[{inner}]]”"
                        ));
                    } else {
                        out.kb_ref = Some(cleaned);
                    }
                }
            }
            Token::KeyValue { key, val, raw } => {
                let key_lower = key.to_ascii_lowercase();
                let val_norm = val.replace('_', " ");
                match key_lower.as_str() {
                    "ref" => {
                        let cleaned = clean_kb_ref(&val);
                        if cleaned.is_empty() {
                            out.warnings.push(format!("empty ref in “{raw}”"));
                        } else if out.kb_ref.is_some() {
                            out.warnings
                                .push(format!("multiple KB refs; ignoring “{raw}”"));
                        } else {
                            out.kb_ref = Some(cleaned);
                        }
                    }
                    "type" => {
                        let lower = val.trim().to_ascii_lowercase();
                        if config.get_type(&lower).is_some() {
                            out.item_type = Some(lower);
                        } else {
                            out.warnings.push(format!(
                                "unknown type “{val}” in “{raw}”, keeping in title"
                            ));
                            title_words.push(raw);
                        }
                    }
                    "status" => {
                        let cleaned = clean_line(&val);
                        if !cleaned.is_empty() {
                            out.status = Some(cleaned);
                        }
                    }
                    "repeat" => match repeat::parse(&val_norm, now_naive) {
                        Ok(pr) => {
                            parsed_repeat = Some(pr);
                        }
                        Err(BnError::Ambiguous { message, .. }) => {
                            out.unclear = Some(message.clone());
                            out.warnings.push(message);
                        }
                        Err(e) => {
                            out.warnings.push(e.to_string());
                            title_words.push(raw);
                        }
                    },
                    "due" => match dates::parse_span(&val_norm, now_naive) {
                        Ok((s, e)) => {
                            if e.is_some() {
                                explicit_start = Some(s);
                                explicit_end = e;
                                explicit_due = None;
                            } else {
                                explicit_due = Some(s);
                            }
                            explicit_day_raw = Some(val_norm);
                        }
                        Err(e) => {
                            out.warnings.push(e.to_string());
                            title_words.push(raw);
                        }
                    },
                    "start" => match dates::parse_span(&val_norm, now_naive) {
                        Ok((s, e)) => {
                            explicit_start = Some(s);
                            if e.is_some() {
                                explicit_end = e;
                            }
                            explicit_day_raw = Some(val_norm);
                        }
                        Err(e) => {
                            out.warnings.push(e.to_string());
                            title_words.push(raw);
                        }
                    },
                    "end" => {
                        explicit_end = Some(val_norm);
                    }
                    _ => {
                        title_words.push(raw);
                    }
                }
            }
            Token::Word(word) => {
                // Standalone URLs.
                if URL_RE.is_match(&word) {
                    match check_url(&word) {
                        Ok(u) => {
                            out.links.push(u);
                            title_words.push(GAP.to_string());
                            continue;
                        }
                        Err(e) => {
                            out.warnings.push(e.to_string());
                            title_words.push(word);
                            continue;
                        }
                    }
                }

                // Standalone `*` -> focus.
                if word == "*" {
                    out.focus = true;
                    continue;
                }

                // Priority tokens (case-insensitive).
                if let Some(rest) = word.strip_prefix('!') {
                    match parse_priority_token(rest) {
                        Some(p) => {
                            out.priority = Some(p);
                            continue;
                        }
                        None => {
                            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphabetic()) {
                                out.warnings.push(format!(
                                    "“{word}” is not a priority (!high, !normal, or !low)"
                                ));
                            }
                            title_words.push(word);
                            continue;
                        }
                    }
                }

                // `#tag` tokens.
                if let Some(rest) = word.strip_prefix('#') {
                    if TAG_TOKEN_RE.is_match(rest) {
                        raw_tags.push(rest.to_string());
                        continue;
                    }
                    title_words.push(word);
                    continue;
                }

                // `@place` tokens.
                if let Some(rest) = word.strip_prefix('@') {
                    if !rest.is_empty() {
                        if out.parent_query.is_some() {
                            out.warnings.push(format!(
                                "multiple @places; ignoring “{word}”"
                            ));
                            continue;
                        }
                        out.parent_query = Some(rest.to_string());
                        match snap.place(rest) {
                            Ok(place) => {
                                out.parent_id = Some(place.id.clone());
                                out.parent_title = Some(place.title.clone());
                            }
                            Err(BnError::Ambiguous { candidates, .. }) => {
                                let mentions: Vec<String> = candidates
                                    .iter()
                                    .take(4)
                                    .map(|c| c.mention.clone())
                                    .collect();
                                let more = if candidates.len() > 4 {
                                    format!(", or {} more", candidates.len() - 4)
                                } else {
                                    String::new()
                                };
                                let msg = format!(
                                    "“{word}” could be {}{more}",
                                    mentions.join(" or ")
                                );
                                out.unclear = Some(msg.clone());
                                out.warnings.push(msg);
                            }
                            Err(_) => {
                                out.warnings.push(format!(
                                    "“{word}” did not match any existing place"
                                ));
                            }
                        }
                        continue;
                    }
                    title_words.push(word);
                    continue;
                }

                // `/kind` tokens (no single-letter prefix hijacking!).
                if let Some(rest) = word.strip_prefix('/') {
                    if SLASH_TOKEN_RE.is_match(rest) {
                        let lower = rest.to_ascii_lowercase();
                        // Exact `/did` or `/done` marks completed (unless overridden by a type name).
                        if (lower == "did" || lower == "done") && config.get_type(&lower).is_none()
                        {
                            out.state = Some(State::Done);
                            continue;
                        }
                        match match_slash_kind(&lower, config, templates) {
                            SlashMatch::Type(t) => {
                                out.item_type = Some(t);
                                continue;
                            }
                            SlashMatch::Template(tpl) => {
                                out.template = Some(tpl);
                                continue;
                            }
                            SlashMatch::Ambiguous(matches) => {
                                out.warnings.push(format!(
                                    "“{word}” is ambiguous ({}), keeping in title",
                                    matches
                                        .iter()
                                        .map(|m| format!("/{m}"))
                                        .collect::<Vec<_>>()
                                        .join(" or ")
                                ));
                                title_words.push(word);
                                continue;
                            }
                            SlashMatch::None => {
                                // Leave single-letter tokens (e.g. `/a`, `/p`) or unknown paths cleanly in title.
                                title_words.push(word);
                                continue;
                            }
                        }
                    }
                    title_words.push(word);
                    continue;
                }

                title_words.push(word);
            }
        }
    }

    // Trim trailing URL gap markers so trailing date extraction sees the real tail.
    while title_words.last().map(String::as_str) == Some(GAP) {
        title_words.pop();
    }

    let mut working_title = title_words.join(" ");

    // Handle `/did` completion date vs normal repeat/date extraction.
    if out.state == Some(State::Done) {
        // Explicit `end:` with `/did` and no start is invalid.
        if explicit_end.is_some() && explicit_start.is_none() {
            return Err(BnError::invalid("cannot set `end` without a `start` date"));
        }
        let phrase = if let Some(ref raw_day) = explicit_day_raw {
            raw_day.clone()
        } else {
            let (head, phrase, doubt) = dates::split_trailing(&working_title, now_naive);
            if let Some(w) = doubt {
                out.warnings.push(w);
            }
            if !phrase.is_empty() {
                working_title = head;
            }
            phrase
        };
        if !phrase.is_empty() {
            match dates::past(&phrase, now_naive) {
                Ok(d) => out.done_on = Some(d),
                Err(e) => {
                    out.warnings.push(format!("{e}, keeping in title"));
                    if explicit_day_raw.is_none() {
                        working_title = format!("{working_title} {phrase}");
                    }
                }
            }
        }
    } else {
        // Trailing repeat phrase (if not already given via `repeat:`).
        if parsed_repeat.is_none() {
            match repeat::split_trailing(&working_title, now_naive) {
                Ok((head, phrase)) if !phrase.is_empty() => {
                    match repeat::parse(&phrase, now_naive) {
                        Ok(pr) => {
                            working_title = head;
                            parsed_repeat = Some(pr);
                        }
                        Err(BnError::Ambiguous { message, .. }) => {
                            out.unclear = Some(message.clone());
                            out.warnings.push(message);
                        }
                        Err(e) => {
                            out.warnings.push(e.to_string());
                        }
                    }
                }
                Ok(_) => {}
                Err(BnError::Ambiguous { message, .. }) => {
                    out.unclear = Some(message.clone());
                    out.warnings.push(message);
                }
                Err(e) => {
                    out.warnings.push(e.to_string());
                }
            }
        }

        let mut final_start: Option<String> = None;
        let mut final_end: Option<String> = None;
        let mut explicit_both_due: Option<String> = None;
        let mut used_explicit_start = false;

        if let Some(ref pr) = parsed_repeat {
            out.repeat = Some(pr.rule.to_string());
            final_start = pr.start.clone();
            final_end = pr.end.clone();
        }

        // Merge explicit due:/start: with any repeat start/time, preserving explicit `start:` + `due:` together.
        match (explicit_start, explicit_due) {
            (Some(es), Some(ed)) => {
                used_explicit_start = true;
                explicit_both_due = Some(ed);
                if let Some(ref rs) = final_start {
                    if rs.contains('T') && !es.contains('T') {
                        let (combined_s, combined_e) =
                            dates::on_day(&es, rs, final_end.as_deref())?;
                        final_start = Some(combined_s);
                        final_end = combined_e;
                    } else {
                        final_start = Some(es);
                        final_end = None;
                    }
                } else {
                    final_start = Some(es);
                }
            }
            (Some(es), None) => {
                used_explicit_start = true;
                if let Some(ref rs) = final_start {
                    if rs.contains('T') && !es.contains('T') {
                        let (combined_s, combined_e) =
                            dates::on_day(&es, rs, final_end.as_deref())?;
                        final_start = Some(combined_s);
                        final_end = combined_e;
                    } else {
                        final_start = Some(es);
                        final_end = None;
                    }
                } else {
                    final_start = Some(es);
                }
            }
            (None, Some(ed)) => {
                if let Some(ref rs) = final_start {
                    if rs.contains('T') && !ed.contains('T') {
                        let (combined_s, combined_e) =
                            dates::on_day(&ed, rs, final_end.as_deref())?;
                        final_start = Some(combined_s);
                        final_end = combined_e;
                    } else {
                        if rs != &ed {
                            out.warnings.push(format!(
                                "two start dates given; using {}",
                                dates::humanize(&ed, today)
                            ));
                        }
                        final_start = Some(ed);
                        final_end = None;
                    }
                } else {
                    final_start = Some(ed);
                }
            }
            (None, None) => {
                if final_start.is_none() {
                    // Try trailing natural-language date/span.
                    let (head, phrase, doubt) = dates::split_trailing(&working_title, now_naive);
                    if let Some(w) = doubt {
                        out.warnings.push(w);
                    }
                    if !phrase.is_empty() {
                        if let Ok((s, e)) = dates::parse_span(&phrase, now_naive) {
                            working_title = head;
                            final_start = Some(s);
                            final_end = e;
                        }
                    } else if let Some(ref pr) = parsed_repeat {
                        final_start = Some(pr.rule.first(today).format("%Y-%m-%d").to_string());
                    }
                }
            }
        }

        // Resolve explicit `end:` token (reject orphan `end` without `start`!).
        if let Some(end_raw) = explicit_end {
            let Some(ref st) = final_start else {
                return Err(BnError::invalid(
                    "cannot set `end` without a `start` date",
                ));
            };
            let parsed_end = dates::parse_end(&end_raw, st, now_naive)?;
            if dates::moment(&parsed_end, true)? < dates::moment(st, false)? {
                return Err(BnError::invalid("end date cannot be before start date"));
            }
            final_end = Some(parsed_end);
        }

        // Route final `(start, end)` to `due` vs `start`/`end` respecting type's `DateField`.
        if let Some(s) = final_start {
            let chosen_type = type_override
                .or(out.item_type.as_deref())
                .unwrap_or(&config.default_type);
            let date_field = config.type_or_fallback(chosen_type).date;
            if final_end.is_some() || used_explicit_start || date_field == DateField::Start {
                out.start = Some(s);
                out.end = final_end;
                out.due = explicit_both_due;
            } else {
                out.due = Some(s);
                out.start = None;
                out.end = None;
            }
        }
    }

    // Final title cleanup (strip gap markers and collapse whitespace).
    let cleaned_title = clean_line(&working_title.replace(GAP, " "));
    out.title = if cleaned_title.is_empty() && !out.links.is_empty() {
        let stripped = URL_TITLE_STRIP_RE.replace(&out.links[0], "");
        let trimmed = stripped.trim_end_matches('/');
        if trimmed.is_empty() {
            out.links[0].clone()
        } else {
            trimmed.to_string()
        }
    } else {
        cleaned_title
    };

    out.tags = clean_tags_iter(raw_tags.iter().map(String::as_str));

    Ok(out)
}

enum SlashMatch {
    Type(String),
    Template(String),
    Ambiguous(Vec<String>),
    None,
}

fn match_slash_kind(
    wanted: &str,
    config: &crate::tasks::config::Config,
    templates: &[String],
) -> SlashMatch {
    // 1. Exact match in types.
    if let Some(spec) = config.get_type(wanted) {
        return SlashMatch::Type(spec.name.clone());
    }
    // 2. Exact match in templates.
    if let Some(tpl) = templates.iter().find(|t| t.eq_ignore_ascii_case(wanted)) {
        return SlashMatch::Template(tpl.clone());
    }
    // 3. Prefix matching requires at least 2 characters (prevents `/a`, `/p` hijacking).
    if wanted.len() < 2 {
        return SlashMatch::None;
    }

    let mut matches: Vec<(bool, String)> = Vec::new();
    for spec in &config.types {
        if spec.name.starts_with(wanted) {
            matches.push((true, spec.name.clone()));
        }
    }
    for tpl in templates {
        let lower = tpl.to_ascii_lowercase();
        if lower.starts_with(wanted) && !matches.iter().any(|(_, n)| n == &lower) {
            matches.push((false, tpl.clone()));
        }
    }

    match matches.len() {
        0 => SlashMatch::None,
        1 => {
            let (is_type, name) = matches.into_iter().next().unwrap();
            if is_type {
                SlashMatch::Type(name)
            } else {
                SlashMatch::Template(name)
            }
        }
        _ => SlashMatch::Ambiguous(matches.into_iter().map(|(_, n)| n).collect()),
    }
}

fn parse_priority_token(rest: &str) -> Option<Priority> {
    match rest.to_ascii_lowercase().as_str() {
        "" | "h" | "high" => Some(Priority::High),
        "l" | "low" => Some(Priority::Low),
        "n" | "norm" | "normal" | "m" | "med" | "medium" => Some(Priority::Normal),
        _ => None,
    }
}

/// Tokenize a capture line while preserving quoted substrings, `[[wikilinks]]`,
/// URLs, and `key:"quoted value"` tokens.
fn tokenize(input: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Skip whitespace.
        while i < len && input[i..].chars().next().is_some_and(char::is_whitespace) {
            let ch = input[i..].chars().next().unwrap();
            i += ch.len_utf8();
        }
        if i >= len {
            break;
        }

        // Quoted string `"..."` (protected from token splitting).
        if bytes[i] == b'"' {
            let start = i + 1;
            if let Some(rel_end) = input[start..].find('"') {
                let inner = &input[start..start + rel_end];
                tokens.push(Token::Quoted(inner.to_string()));
                i = start + rel_end + 1;
                continue;
            }
        }

        // Wikilink `[[...]]`.
        if input[i..].starts_with("[[") {
            let start = i + 2;
            if let Some(rel_end) = input[start..].find("]]") {
                let inner = &input[start..start + rel_end];
                tokens.push(Token::WikiLink(inner.to_string()));
                i = start + rel_end + 2;
                continue;
            }
        }

        // Quoted `@place` tokens such as `@"Biz Dev"` or `@Research/"Biz Dev"`.
        if bytes[i] == b'@' {
            let mut buf = String::from("@");
            let mut cur = i + 1;
            let mut used_quote = false;
            while cur < len {
                let ch = input[cur..].chars().next().unwrap();
                if ch.is_whitespace() {
                    break;
                }
                if ch == '"' {
                    let q_start = cur + 1;
                    if let Some(rel_end) = input[q_start..].find('"') {
                        buf.push_str(&input[q_start..q_start + rel_end]);
                        cur = q_start + rel_end + 1;
                        used_quote = true;
                        continue;
                    }
                }
                buf.push(ch);
                cur += ch.len_utf8();
            }
            if used_quote {
                tokens.push(Token::Word(buf));
                i = cur;
                continue;
            }
        }

        // Scan up to next whitespace, unless a `key:"..."` quoted value spans spaces.
        let tok_start = i;
        let mut emitted = false;
        while i < len {
            let ch = input[i..].chars().next().unwrap();
            if ch.is_whitespace() {
                break;
            }
            if ch == '"' {
                // Check if this starts a quoted value right after `key:`.
                let prefix = &input[tok_start..i];
                if let Some(key) = prefix.strip_suffix(':') {
                    if is_kv_key(key) {
                        let val_start = i + 1;
                        if let Some(rel_end) = input[val_start..].find('"') {
                            let val = &input[val_start..val_start + rel_end];
                            let raw_end = val_start + rel_end + 1;
                            tokens.push(Token::KeyValue {
                                key: key.to_string(),
                                val: val.to_string(),
                                raw: input[tok_start..raw_end].to_string(),
                            });
                            i = raw_end;
                            emitted = true;
                            break;
                        }
                    }
                }
            }
            i += ch.len_utf8();
        }

        if !emitted && i > tok_start {
            let raw = &input[tok_start..i];
            if URL_RE.is_match(raw) {
                tokens.push(Token::Word(raw.to_string()));
            } else if let Some(caps) = KEY_VAL_RE.captures(raw) {
                tokens.push(Token::KeyValue {
                    key: caps[1].to_string(),
                    val: caps[2].to_string(),
                    raw: raw.to_string(),
                });
            } else {
                tokens.push(Token::Word(raw.to_string()));
            }
        }
    }

    tokens
}

fn is_kv_key(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "due" | "start" | "end" | "repeat" | "status" | "type" | "ref"
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{DateTime, Local, TimeZone};

    use super::*;
    use crate::tasks::config::{DEFAULT_CONFIG, parse_config};
    use crate::tasks::model::Item;

    fn test_now() -> DateTime<Local> {
        // Thursday 2026-12-31 10:00
        Local.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap()
    }

    fn make_snap() -> Snapshot {
        let yaml = DEFAULT_CONFIG.replace(
            "default_type: task",
            "  meeting:\n    label: Meeting\n    role: item\n    date: start\n    passes: true\n\ndefault_type: task",
        );
        let cfg = parse_config(&yaml).unwrap();
        let make = |id: &str, t: &str, title: &str, parent: Option<&str>| Item {
            id: id.into(),
            item_type: t.into(),
            title: title.into(),
            status: String::new(),
            parent: parent.map(str::to_string),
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
            created: String::new(),
            created_by: String::new(),
            updated: String::new(),
            updated_by: String::new(),
            closed: None,
            extra: BTreeMap::new(),
            body: String::new(),
            notes: Vec::new(),
            attachments: Vec::new(),
        };
        Snapshot::new(
            vec![
                make("a1", "area", "Research", None),
                make("p1", "project", "Scify", Some("a1")),
                make("p2", "project", "Atlas", Some("a1")),
            ],
            cfg,
            test_now(),
        )
    }

    #[test]
    fn parses_rich_capture_line_with_wikilink_and_url() {
        let snap = make_snap();
        let cap = parse_line(
            "Send proposal @scify #Writing #ml !HIGH * [[scify/legibility]] https://example.org/spec#sec1 fri 3pm",
            &snap,
        )
        .unwrap();

        assert_eq!(cap.title, "Send proposal");
        assert_eq!(cap.parent_id.as_deref(), Some("p1"));
        assert_eq!(cap.parent_title.as_deref(), Some("Scify"));
        assert_eq!(cap.tags, vec!["writing", "ml"]);
        assert_eq!(cap.priority, Some(Priority::High));
        assert!(cap.focus);
        assert_eq!(cap.kb_ref.as_deref(), Some("scify/legibility"));
        assert_eq!(cap.links, vec!["https://example.org/spec#sec1"]);
        assert_eq!(cap.due.as_deref(), Some("2027-01-01T15:00"));
        assert!(cap.warnings.is_empty());
    }

    #[test]
    fn protects_quoted_strings_and_rejects_single_letter_slash_hijack() {
        let snap = make_snap();
        let cap = parse_line(
            "Check /a and /p in \"scify/legibility #notatag @notaplace\" !l",
            &snap,
        )
        .unwrap();

        assert_eq!(cap.item_type, None);
        assert_eq!(cap.parent_query, None);
        assert!(cap.tags.is_empty());
        assert_eq!(cap.priority, Some(Priority::Low));
        assert_eq!(
            cap.title,
            "Check /a and /p in scify/legibility #notatag @notaplace"
        );
    }

    #[test]
    fn slash_prefix_requires_two_chars_and_detects_ambiguity() {
        let snap = make_snap();
        // `/mi` unambiguously matches `milestone` vs `meeting` -> wait: `mi` matches `milestone` only!
        let cap1 = parse_line("Release v2 /mi", &snap).unwrap();
        assert_eq!(cap1.item_type.as_deref(), Some("milestone"));

        // `/m` is 1 char -> not matched, stays in title.
        let cap2 = parse_line("Check /m flag", &snap).unwrap();
        assert_eq!(cap2.item_type, None);
        assert_eq!(cap2.title, "Check /m flag");

        // `/pr` vs template `proposal` -> ambiguous!
        let cap3 = parse_line_with_templates("Draft /pr", &snap, &["proposal".into()]).unwrap();
        assert_eq!(cap3.item_type, None);
        assert_eq!(cap3.template, None);
        assert!(!cap3.warnings.is_empty());
    }

    #[test]
    fn multiple_at_places_warns_instead_of_silent_drop() {
        let snap = make_snap();
        let cap = parse_line("Review doc @scify @atlas", &snap).unwrap();
        assert_eq!(cap.parent_id.as_deref(), Some("p1"));
        assert!(cap.warnings.iter().any(|w| w.contains("multiple @places")));
    }

    #[test]
    fn key_value_case_insensitive_and_quoted_dates() {
        let snap = make_snap();
        let cap = parse_line("Submit report DUE:\"jan 15\" REF:Scify/Spec", &snap).unwrap();
        assert_eq!(cap.title, "Submit report");
        assert_eq!(cap.due.as_deref(), Some("2027-01-15"));
        assert_eq!(cap.kb_ref.as_deref(), Some("Scify/Spec"));
    }

    #[test]
    fn rejects_orphan_end_without_start() {
        let snap = make_snap();
        let err = parse_line("Broken task end:2027-01-10", &snap).unwrap_err();
        assert!(matches!(err, BnError::Invalid(_)));
    }

    #[test]
    fn did_parses_past_date_and_marks_done() {
        let snap = make_snap();
        let cap = parse_line("Called dentist /did yesterday", &snap).unwrap();
        assert_eq!(cap.title, "Called dentist");
        assert_eq!(cap.state, Some(State::Done));
        assert_eq!(cap.done_on.as_deref(), Some("2026-12-30"));
    }

    #[test]
    fn meeting_type_routes_date_to_start_and_combines_repeat_time() {
        let snap = make_snap();
        let cap = parse_line("Standup /meeting due:mon every weekday 9-9:15am", &snap).unwrap();
        assert_eq!(cap.item_type.as_deref(), Some("meeting"));
        assert_eq!(cap.repeat.as_deref(), Some("every weekday"));
        // Next Monday after Thu 2026-12-31 is 2027-01-04.
        assert_eq!(cap.start.as_deref(), Some("2027-01-04T09:00"));
        assert_eq!(cap.end.as_deref(), Some("2027-01-04T09:15"));
        assert_eq!(cap.due, None);
    }
}
