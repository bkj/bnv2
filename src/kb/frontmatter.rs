//! Lossless Markdown frontmatter handling and CommonMark-accurate wikilink/heading extraction.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use pulldown_cmark::{Event, HeadingLevel, Parser, Tag, TagEnd};
use regex::Regex;
use serde_yaml::{Mapping, Value as YamlValue};

use crate::error::{BnError, Result};
use crate::kb::model::{Doc, DocStatus, ReadingStatus, Source, SourceKind, normalize_topic};
use crate::tasks::model::{clean_line, clean_tags_iter, clean_tags_str, dedup_strings, fold};

static WIKILINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[\[([^\[\]\r\n]+)\]\]").unwrap());

static UNQUOTED_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.-]*$").unwrap());

const SOURCE_KNOWN_KEYS: &[&str] = &[
    "title", "kind", "status", "authors", "year", "venue", "url", "doi", "arxiv", "file", "hash",
    "topics", "tags",
];

const DOC_KNOWN_KEYS: &[&str] = &["title", "topics", "kind", "status", "repo", "tags"];

/// Split a Markdown document into `(frontmatter_with_fences, body)` such that
/// `top + body == text` byte-for-byte.
///
/// Only treats a leading `---` as YAML frontmatter if:
/// 1. The very first line after `---` is immediately a closing `---`/`...` fence (empty frontmatter),
///    OR is a YAML key-value line or YAML comment (never a blank line or prose).
/// 2. A closing `---` or `...` fence line exists and the enclosed content parses as a valid YAML mapping
///    (non-empty when not immediately closed, so decorative `---\n# Banner\n---` blocks are untouched).
pub fn split(text: &str) -> (&str, &str) {
    let bom_len = if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let rest = &text[bom_len..];
    let Some(first_nl_rel) = rest.find('\n') else {
        return ("", text);
    };
    let first_line_end = bom_len + first_nl_rel;
    let first_line = text[bom_len..first_line_end]
        .strip_suffix('\r')
        .unwrap_or(&text[bom_len..first_line_end]);
    if first_line.trim_end_matches([' ', '\t']) != "---" {
        return ("", text);
    }

    let after_open = first_line_end + 1;
    if after_open >= text.len() {
        return ("", text);
    }

    // Inspect the VERY FIRST line after the opening `---`.
    let line1_end = text[after_open..]
        .find('\n')
        .map(|off| after_open + off)
        .unwrap_or(text.len());
    let line1_raw = text[after_open..line1_end]
        .strip_suffix('\r')
        .unwrap_or(&text[after_open..line1_end]);

    if is_closing_fence(line1_raw) {
        let split_at = if line1_end < text.len() {
            line1_end + 1
        } else {
            text.len()
        };
        return (&text[..split_at], &text[split_at..]);
    }

    if !is_yaml_first_line(line1_raw) {
        return ("", text);
    }

    // Scan subsequent lines for a closing `---` or `...` fence.
    let mut cursor = if line1_end < text.len() {
        line1_end + 1
    } else {
        return ("", text);
    };

    while cursor < text.len() {
        let line_end = text[cursor..]
            .find('\n')
            .map(|off| cursor + off)
            .unwrap_or(text.len());
        let line = text[cursor..line_end]
            .strip_suffix('\r')
            .unwrap_or(&text[cursor..line_end]);
        if is_closing_fence(line) {
            let inner = &text[after_open..cursor];
            let split_at = if line_end < text.len() {
                line_end + 1
            } else {
                text.len()
            };
            if !all_top_level_lines_look_like_yaml(inner) {
                return ("", text);
            }
            match parse_yaml_inner(inner) {
                Ok(map) if !map.is_empty() => {
                    return (&text[..split_at], &text[split_at..]);
                }
                Err(_) if !line1_raw.trim_start().starts_with('#') => {
                    // All top-level lines have YAML key/list shape, with broken YAML syntax
                    // inside fences: split so `parse_yaml_top` reports the syntax error.
                    return (&text[..split_at], &text[split_at..]);
                }
                _ => return ("", text),
            }
        }
        if line_end < text.len() {
            cursor = line_end + 1;
        } else {
            break;
        }
    }

    ("", text)
}

fn is_closing_fence(line_no_cr: &str) -> bool {
    let trimmed = line_no_cr.trim_end_matches([' ', '\t']);
    trimmed == "---" || trimmed == "..."
}

fn is_yaml_first_line(line_no_cr: &str) -> bool {
    let trimmed = line_no_cr.trim_matches([' ', '\t']);
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('#') {
        return true;
    }
    is_yaml_key_line(line_no_cr)
}

fn is_yaml_key_line(line_no_cr: &str) -> bool {
    let trimmed = line_no_cr.trim_matches([' ', '\t']);
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return false;
    }
    if let Some(quote) = trimmed.chars().next().filter(|&c| c == '"' || c == '\'') {
        let mut escaped = false;
        for (idx, ch) in trimmed.char_indices().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' && quote == '"' {
                escaped = true;
                continue;
            }
            if ch == quote {
                let after_quote = &trimmed[idx + ch.len_utf8()..];
                return after_quote == ":"
                    || after_quote.starts_with(": ")
                    || after_quote.starts_with(":\t");
            }
        }
        return false;
    }
    let Some((key, after_colon)) = trimmed.split_once(':') else {
        return false;
    };
    if !UNQUOTED_KEY_RE.is_match(key) {
        return false;
    }
    after_colon.is_empty() || after_colon.starts_with(' ') || after_colon.starts_with('\t')
}

/// Verify that every non-empty column-0 line inside a `---` block has YAML key/comment/list
/// structure (not plain Markdown prose between horizontal rules).
fn all_top_level_lines_look_like_yaml(inner: &str) -> bool {
    let mut saw_key = false;
    let mut in_flow: i32 = 0;

    for raw_line in inner.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if in_flow > 0 {
                in_flow = update_flow_depth(in_flow, line);
            }
            continue;
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        if in_flow > 0 {
            in_flow = update_flow_depth(in_flow, line);
            continue;
        }
        if is_yaml_key_line(line) {
            saw_key = true;
            if let Some((_, after)) = line.split_once(':') {
                let val = after.trim();
                if val.starts_with('[') || val.starts_with('{') {
                    in_flow = update_flow_depth(0, val);
                }
            }
            continue;
        }
        if saw_key && (trimmed == "-" || trimmed.starts_with("- ") || trimmed.starts_with("-\t")) {
            continue;
        }
        return false;
    }

    saw_key
}

fn update_flow_depth(mut depth: i32, s: &str) -> i32 {
    for ch in s.chars() {
        match ch {
            '[' | '{' => depth += 1,
            ']' | '}' => depth = (depth - 1).max(0),
            _ => {}
        }
    }
    depth
}

/// Parse a YAML frontmatter block (with or without `---`/`...` fences) into a `serde_yaml::Mapping`.
/// Supports fallback quoting for unquoted scalar colons like `title: Rivers: a review`.
pub fn parse_yaml_top(top: &str) -> Result<Mapping> {
    let stripped = top.strip_prefix('\u{feff}').unwrap_or(top);
    if stripped.trim().is_empty() {
        return Ok(Mapping::new());
    }
    let inner = strip_yaml_fences(stripped);
    if inner.trim().is_empty() {
        return Ok(Mapping::new());
    }
    parse_yaml_inner(inner)
}

fn strip_yaml_fences(s: &str) -> &str {
    let trimmed = s.trim_end_matches(['\r', '\n']);
    let mut body = trimmed;

    if let Some(nl) = body.find('\n') {
        let first = body[..nl].strip_suffix('\r').unwrap_or(&body[..nl]);
        if first.trim_end_matches([' ', '\t']) == "---" {
            body = &body[nl + 1..];
        }
    } else if body.trim_end_matches([' ', '\t']) == "---" {
        return "";
    }

    if is_closing_fence(body) {
        return "";
    }

    if let Some(last_nl) = body.rfind('\n') {
        let last_line = &body[last_nl + 1..];
        if is_closing_fence(last_line) {
            body = &body[..last_nl];
        }
    }

    body
}

fn parse_yaml_inner(inner: &str) -> Result<Mapping> {
    match serde_yaml::from_str::<YamlValue>(inner) {
        Ok(YamlValue::Mapping(m)) => Ok(m),
        Ok(YamlValue::Null) => Ok(Mapping::new()),
        Ok(_) => Err(BnError::invalid("frontmatter must be a YAML mapping")),
        Err(first_err) => {
            let repaired = repair_unquoted_yaml_scalars(inner);
            match serde_yaml::from_str::<YamlValue>(&repaired) {
                Ok(YamlValue::Mapping(m)) => Ok(m),
                Ok(YamlValue::Null) => Ok(Mapping::new()),
                Ok(_) => Err(BnError::invalid("frontmatter must be a YAML mapping")),
                Err(_) => Err(BnError::invalid(format!(
                    "invalid YAML frontmatter: {first_err}"
                ))),
            }
        }
    }
}

fn repair_unquoted_yaml_scalars(inner: &str) -> String {
    let mut out = Vec::new();
    for raw_line in inner.split('\n') {
        let (line, cr) = match raw_line.strip_suffix('\r') {
            Some(l) => (l, "\r"),
            None => (raw_line, ""),
        };
        out.push(format!("{}{cr}", repair_single_yaml_line(line)));
    }
    out.join("\n")
}

fn repair_single_yaml_line(line: &str) -> String {
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];
    if rest.is_empty() || rest.starts_with('#') || rest.starts_with('-') {
        return line.to_string();
    }
    let Some((key, after_colon)) = rest.split_once(':') else {
        return line.to_string();
    };
    if !UNQUOTED_KEY_RE.is_match(key) {
        return line.to_string();
    }
    if !(after_colon.starts_with(' ') || after_colon.starts_with('\t')) {
        return line.to_string();
    }
    let val = after_colon.trim();
    if val.is_empty() {
        return line.to_string();
    }
    let starts_structured = val.starts_with('"')
        || val.starts_with('\'')
        || val.starts_with('[')
        || val.starts_with('{')
        || val.starts_with('|')
        || val.starts_with('>')
        || val.starts_with('&')
        || val.starts_with('*')
        || val.starts_with('!');
    if starts_structured {
        return line.to_string();
    }
    let needs_quoting = val.contains(": ")
        || val.contains(":\t")
        || val.ends_with(':')
        || val.starts_with('@')
        || val.starts_with('`')
        || val.starts_with('%');
    if !needs_quoting {
        return line.to_string();
    }
    let escaped = val.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{indent}{key}: \"{escaped}\"")
}

/// Extract the first `# H1` heading outside code blocks using `pulldown-cmark`.
pub fn first_heading(body: &str) -> Option<String> {
    let mut in_h1 = false;
    let mut in_code_block = 0usize;
    let mut buf = String::new();

    for event in Parser::new(body) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => {
                in_code_block += 1;
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code_block = in_code_block.saturating_sub(1);
            }
            Event::Start(Tag::Heading {
                level: HeadingLevel::H1,
                ..
            }) if in_code_block == 0 => {
                in_h1 = true;
                buf.clear();
            }
            Event::End(TagEnd::Heading(HeadingLevel::H1)) if in_h1 => {
                let cleaned = clean_line(&buf);
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
                in_h1 = false;
                buf.clear();
            }
            Event::Text(t) | Event::Code(t) if in_h1 => {
                buf.push_str(&t);
            }
            Event::SoftBreak | Event::HardBreak if in_h1 => {
                buf.push(' ');
            }
            _ => {}
        }
    }
    None
}

/// Derive a display title from `first_heading(body)` or a prettified `slug`.
pub fn title_from(body: &str, slug: &str) -> String {
    if let Some(heading) = first_heading(body) {
        return heading;
    }
    prettify_slug(slug)
}

fn prettify_slug(slug: &str) -> String {
    let leaf = slug.rsplit('/').next().unwrap_or(slug);
    let stem = leaf
        .strip_suffix(".md")
        .or_else(|| leaf.strip_suffix(".MD"))
        .unwrap_or(leaf);
    let words: Vec<String> = stem
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => {
                    let mut s = first.to_uppercase().collect::<String>();
                    s.push_str(chars.as_str());
                    s
                }
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        "Untitled".to_string()
    } else {
        words.join(" ")
    }
}

/// Compute disjoint, sorted byte ranges of all inline code spans (`Event::Code`)
/// and fenced/indented code blocks (`Tag::CodeBlock`) in `body` via `pulldown-cmark`.
fn code_ranges(body: &str) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut in_code_block = 0usize;

    for (event, range) in Parser::new(body).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => {
                in_code_block += 1;
                if !range.is_empty() {
                    ranges.push(range);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code_block = in_code_block.saturating_sub(1);
                if !range.is_empty() {
                    ranges.push(range);
                }
            }
            Event::Code(_) => {
                if !range.is_empty() {
                    ranges.push(range);
                }
            }
            _ if in_code_block > 0 => {
                if !range.is_empty() {
                    ranges.push(range);
                }
            }
            _ => {}
        }
    }

    ranges.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for r in ranges {
        let start = r.start.min(body.len());
        let end = r.end.min(body.len());
        if start >= end || !body.is_char_boundary(start) || !body.is_char_boundary(end) {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if start <= last.end {
                last.end = last.end.max(end);
                continue;
            }
        }
        merged.push(start..end);
    }
    merged
}

/// Normalize a wikilink target (`[[Scify/Eval-Design.md]]` -> `"scify/eval-design"`).
///
/// Strips optional `kb:` / `kb/` and `./` prefixes, folds case/diacritics, removes trailing `.md`,
/// and normalizes spaces within path segments to hyphens.
pub fn normalize_link_target(raw: &str) -> String {
    let cleaned = clean_line(raw).replace('\\', "/");
    let mut s = cleaned.trim();
    if s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("kb:")) {
        s = s[3..].trim();
    }
    s = s
        .trim_start_matches("./")
        .trim_matches(|c: char| c == '/' || c.is_whitespace());
    if s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("kb/")) {
        s = s[3..].trim_matches(|c: char| c == '/' || c.is_whitespace());
    }
    let folded = fold(s);
    let without_ext = folded.strip_suffix(".md").unwrap_or(&folded);
    without_ext
        .split('/')
        .map(|seg| seg.trim().replace(' ', "-"))
        .filter(|seg| !seg.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

struct ParsedWikilink<'a> {
    raw_target: &'a str,
    anchor: Option<&'a str>,
    pipe_prefix: &'a str,
    alias: Option<&'a str>,
}

fn parse_wikilink_inner(inner: &str) -> Option<ParsedWikilink<'_>> {
    let (before_pipe, pipe_prefix, alias) = match inner.split_once('|') {
        Some((lhs, rhs)) => match lhs.strip_suffix('\\') {
            Some(unescaped) => (unescaped, "\\|", Some(rhs)),
            None => (lhs, "|", Some(rhs)),
        },
        None => (inner, "", None),
    };
    let (raw_target, anchor) = match before_pipe.split_once('#') {
        Some((t, a)) => (t, Some(a)),
        None => (before_pipe, None),
    };
    if raw_target.trim().is_empty() {
        return None;
    }
    Some(ParsedWikilink {
        raw_target,
        anchor,
        pipe_prefix,
        alias,
    })
}

/// Extract deduplicated, normalized link targets from `[[target]]`, `[[target|alias]]`,
/// and `[[target#anchor]]`, strictly outside inline code and fenced/indented code blocks.
pub fn extract_links(body: &str) -> Vec<String> {
    let excluded = code_ranges(body);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = 0usize;

    for code_range in &excluded {
        if cursor < code_range.start {
            collect_links_in_segment(&body[cursor..code_range.start], &mut out, &mut seen);
        }
        cursor = code_range.end;
    }
    if cursor < body.len() {
        collect_links_in_segment(&body[cursor..], &mut out, &mut seen);
    }

    out
}

fn collect_links_in_segment(seg: &str, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    for caps in WIKILINK_RE.captures_iter(seg) {
        let Some(m) = caps.get(1) else {
            continue;
        };
        let Some(parsed) = parse_wikilink_inner(m.as_str()) else {
            continue;
        };
        let target = normalize_link_target(parsed.raw_target);
        if !target.is_empty() && seen.insert(target.clone()) {
            out.push(target);
        }
    }
}

/// Rewrite `[[old]]`, `[[old|alias]]`, and `[[old#sec]]` to `[[new]]`, `[[new|alias]]`,
/// and `[[new#sec]]` ONLY in body text outside inline code and fenced/indented code blocks.
/// Frontmatter and code regions are preserved byte-for-byte.
pub fn relink(text: &str, replacements: &BTreeMap<String, String>) -> String {
    if replacements.is_empty() {
        return text.to_string();
    }

    let mut normalized_map: BTreeMap<String, &str> = BTreeMap::new();
    for (k, v) in replacements {
        let norm_k = normalize_link_target(k);
        if !norm_k.is_empty() {
            normalized_map.insert(norm_k, v.as_str());
        }
    }

    let (top, body) = split(text);
    let excluded = code_ranges(body);

    let mut out = String::with_capacity(text.len());
    out.push_str(top);

    let mut cursor = 0usize;
    for code_range in &excluded {
        if cursor < code_range.start {
            relink_segment(
                &body[cursor..code_range.start],
                replacements,
                &normalized_map,
                &mut out,
            );
        }
        out.push_str(&body[code_range.start..code_range.end]);
        cursor = code_range.end;
    }
    if cursor < body.len() {
        relink_segment(&body[cursor..], replacements, &normalized_map, &mut out);
    }

    out
}

fn relink_segment(
    seg: &str,
    exact_map: &BTreeMap<String, String>,
    normalized_map: &BTreeMap<String, &str>,
    out: &mut String,
) {
    let mut last = 0usize;
    for caps in WIKILINK_RE.captures_iter(seg) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        let Some(inner_match) = caps.get(1) else {
            continue;
        };
        out.push_str(&seg[last..full.start()]);
        last = full.end();

        let Some(parsed) = parse_wikilink_inner(inner_match.as_str()) else {
            out.push_str(full.as_str());
            continue;
        };

        let trimmed_target = parsed.raw_target.trim();
        let replacement = exact_map
            .get(trimmed_target)
            .map(|s| s.as_str())
            .or_else(|| {
                let norm = normalize_link_target(trimmed_target);
                normalized_map.get(&norm).copied()
            });

        match replacement {
            Some(new_target) => {
                out.push_str("[[");
                out.push_str(new_target);
                if let Some(anchor) = parsed.anchor {
                    out.push('#');
                    out.push_str(anchor);
                }
                if let Some(alias) = parsed.alias {
                    out.push_str(parsed.pipe_prefix);
                    out.push_str(alias);
                }
                out.push_str("]]");
            }
            None => {
                out.push_str(full.as_str());
            }
        }
    }
    out.push_str(&seg[last..]);
}

fn strip_leading_separator<'a>(top: &str, raw_body: &'a str) -> &'a str {
    if top.is_empty() {
        raw_body
    } else {
        raw_body
            .strip_prefix("\r\n")
            .or_else(|| raw_body.strip_prefix('\n'))
            .unwrap_or(raw_body)
    }
}

fn clean_rel_path(rel_path: &str) -> String {
    rel_path
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_string()
}

fn slug_from_rel_path(path: &str) -> String {
    let leaf = path.rsplit('/').next().unwrap_or(path);
    leaf.strip_suffix(".md")
        .or_else(|| leaf.strip_suffix(".MD"))
        .unwrap_or(leaf)
        .to_string()
}

fn scope_from_rel_path(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, _)) => normalize_topic(parent),
        None => String::new(),
    }
}

fn yaml_opt_string(map: &Mapping, key: &str) -> Option<String> {
    let val = map.get(key)?;
    match val {
        YamlValue::Null => None,
        YamlValue::String(s) => {
            let cleaned = clean_line(s);
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            }
        }
        YamlValue::Number(n) => Some(n.to_string()),
        YamlValue::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn yaml_string_list(map: &Mapping, key: &str, split_commas: bool) -> Vec<String> {
    let Some(val) = map.get(key) else {
        return Vec::new();
    };
    match val {
        YamlValue::Null => Vec::new(),
        YamlValue::Sequence(seq) => seq
            .iter()
            .filter_map(|item| match item {
                YamlValue::String(s) => Some(clean_line(s)),
                YamlValue::Number(n) => Some(n.to_string()),
                YamlValue::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect(),
        YamlValue::String(s) => {
            let cleaned = clean_line(s);
            if cleaned.is_empty() {
                Vec::new()
            } else if split_commas {
                cleaned
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .map(clean_line)
                    .filter(|part| !part.is_empty())
                    .collect()
            } else {
                vec![cleaned]
            }
        }
        _ => Vec::new(),
    }
}

fn yaml_topics(map: &Mapping) -> Vec<String> {
    dedup_strings(
        yaml_string_list(map, "topics", true)
            .into_iter()
            .map(|t| normalize_topic(&t)),
    )
}

fn yaml_tags(map: &Mapping) -> Vec<String> {
    let Some(val) = map.get("tags") else {
        return Vec::new();
    };
    match val {
        YamlValue::Sequence(seq) => {
            let strs: Vec<String> = seq
                .iter()
                .filter_map(|item| match item {
                    YamlValue::String(s) => Some(s.clone()),
                    YamlValue::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect();
            clean_tags_iter(strs.iter().map(|s| s.as_str()))
        }
        YamlValue::String(s) => clean_tags_str(s),
        _ => Vec::new(),
    }
}

fn yaml_to_json(val: &YamlValue) -> serde_json::Value {
    match val {
        YamlValue::Null => serde_json::Value::Null,
        YamlValue::Bool(b) => serde_json::Value::Bool(*b),
        YamlValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                serde_json::Value::Number(i.into())
            } else if let Some(u) = n.as_u64() {
                serde_json::Value::Number(u.into())
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        YamlValue::String(s) => serde_json::Value::String(s.clone()),
        YamlValue::Sequence(seq) => {
            serde_json::Value::Array(seq.iter().map(yaml_to_json).collect())
        }
        YamlValue::Mapping(map) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in map {
                let key = match k {
                    YamlValue::String(s) => s.clone(),
                    YamlValue::Number(n) => n.to_string(),
                    YamlValue::Bool(b) => b.to_string(),
                    _ => continue,
                };
                obj.insert(key, yaml_to_json(v));
            }
            serde_json::Value::Object(obj)
        }
        YamlValue::Tagged(tagged) => yaml_to_json(&tagged.value),
    }
}

fn json_to_yaml(val: &serde_json::Value) -> YamlValue {
    match val {
        serde_json::Value::Null => YamlValue::Null,
        serde_json::Value::Bool(b) => YamlValue::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                YamlValue::Number(i.into())
            } else if let Some(u) = n.as_u64() {
                YamlValue::Number(u.into())
            } else if let Some(f) = n.as_f64() {
                YamlValue::Number(serde_yaml::Number::from(f))
            } else {
                YamlValue::Null
            }
        }
        serde_json::Value::String(s) => YamlValue::String(s.clone()),
        serde_json::Value::Array(arr) => {
            YamlValue::Sequence(arr.iter().map(json_to_yaml).collect())
        }
        serde_json::Value::Object(obj) => {
            let mut map = Mapping::new();
            for (k, v) in obj {
                map.insert(YamlValue::String(k.clone()), json_to_yaml(v));
            }
            YamlValue::Mapping(map)
        }
    }
}

fn collect_extra(map: &Mapping, known_keys: &[&str]) -> BTreeMap<String, serde_json::Value> {
    let mut extra = BTreeMap::new();
    for (k, v) in map {
        let Some(key_str) = k.as_str() else {
            continue;
        };
        if !known_keys.contains(&key_str) {
            extra.insert(key_str.to_string(), yaml_to_json(v));
        }
    }
    extra
}

/// Parse a `kb/sources/<slug>.md` file into a `Source`.
pub fn parse_source(text: &str, rel_path: &str, updated: &str) -> Result<Source> {
    let path = clean_rel_path(rel_path);
    let slug = slug_from_rel_path(&path);
    let (top, raw_body) = split(text);
    let map = parse_yaml_top(top)?;
    let body = strip_leading_separator(top, raw_body).to_string();

    let title = yaml_opt_string(&map, "title").unwrap_or_else(|| title_from(&body, &slug));
    let kind = match yaml_opt_string(&map, "kind") {
        Some(k) => SourceKind::parse(&k)?,
        None => SourceKind::default(),
    };
    let status = match yaml_opt_string(&map, "status") {
        Some(s) => ReadingStatus::parse(&s)?,
        None => ReadingStatus::default(),
    };
    let authors = dedup_strings(yaml_string_list(&map, "authors", false));
    let year = match map.get("year") {
        None | Some(YamlValue::Null) => None,
        Some(YamlValue::Number(n)) => {
            let i = n
                .as_i64()
                .ok_or_else(|| BnError::invalid("source `year` must be an integer"))?;
            let y = i32::try_from(i)
                .map_err(|_| BnError::invalid("source `year` is out of range"))?;
            Some(y)
        }
        Some(YamlValue::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                let y = trimmed.parse::<i32>().map_err(|_| {
                    BnError::invalid(format!("source `year` (“{trimmed}”) must be an integer"))
                })?;
                Some(y)
            }
        }
        Some(_) => return Err(BnError::invalid("source `year` must be an integer")),
    };

    let venue = yaml_opt_string(&map, "venue");
    let url = yaml_opt_string(&map, "url");
    let doi = yaml_opt_string(&map, "doi");
    let arxiv = yaml_opt_string(&map, "arxiv");
    let file = yaml_opt_string(&map, "file");
    let hash = yaml_opt_string(&map, "hash");
    let topics = yaml_topics(&map);
    let tags = yaml_tags(&map);
    let extra = collect_extra(&map, SOURCE_KNOWN_KEYS);

    Ok(Source {
        path,
        slug,
        title,
        kind,
        status,
        authors,
        year,
        venue,
        url,
        doi,
        arxiv,
        file,
        hash,
        topics,
        tags,
        updated: updated.to_string(),
        extra,
        body,
    })
}

/// Parse a `kb/<scope>/...md` file into a `Doc`.
pub fn parse_doc(text: &str, rel_path: &str, updated: &str) -> Result<Doc> {
    let path = clean_rel_path(rel_path);
    let slug = slug_from_rel_path(&path);
    let scope = scope_from_rel_path(&path);
    let (top, raw_body) = split(text);
    let map = parse_yaml_top(top)?;
    let body = strip_leading_separator(top, raw_body).to_string();

    let title = yaml_opt_string(&map, "title").unwrap_or_else(|| title_from(&body, &slug));
    let mut all_topics = Vec::new();
    if !scope.is_empty() {
        all_topics.push(scope.clone());
    }
    all_topics.extend(yaml_topics(&map));
    let topics = dedup_strings(all_topics);

    let kind = yaml_opt_string(&map, "kind");
    let status = match yaml_opt_string(&map, "status") {
        Some(s) => Some(DocStatus::parse(&s)?),
        None => None,
    };
    let repo = yaml_opt_string(&map, "repo");
    let tags = yaml_tags(&map);
    let extra = collect_extra(&map, DOC_KNOWN_KEYS);

    Ok(Doc {
        path,
        slug,
        title,
        scope,
        topics,
        kind,
        status,
        repo,
        tags,
        updated: updated.to_string(),
        extra,
        body,
    })
}

fn apply_ordered_updates(
    old_map: &Mapping,
    updates: &BTreeMap<String, Option<YamlValue>>,
    preferred_order: &[&str],
) -> Mapping {
    let mut pending = updates.clone();
    let mut next = Mapping::new();

    for (k, v) in old_map {
        if let Some(key_str) = k.as_str() {
            if let Some(update) = pending.remove(key_str) {
                if let Some(new_val) = update {
                    next.insert(k.clone(), new_val);
                }
                continue;
            }
        }
        next.insert(k.clone(), v.clone());
    }

    for &pref_key in preferred_order {
        if let Some(Some(new_val)) = pending.remove(pref_key) {
            next.insert(YamlValue::String(pref_key.to_string()), new_val);
        }
    }

    for (k, update) in pending {
        if let Some(new_val) = update {
            next.insert(YamlValue::String(k), new_val);
        }
    }

    next
}

fn format_frontmatter_block(map: &Mapping) -> String {
    if map.is_empty() {
        return String::new();
    }
    let serialized = serde_yaml::to_string(map).unwrap_or_default();
    let body = serialized
        .strip_prefix("---\n")
        .unwrap_or(&serialized)
        .trim_end_matches(['\r', '\n']);
    format!("---\n{body}\n---\n")
}

fn join_frontmatter_and_body(
    fm_top: &str,
    new_body: &str,
    existing_parts: Option<(&str, &str, bool)>,
) -> String {
    if fm_top.is_empty() {
        if let Some((ex_top, ex_raw_body, true)) = existing_parts {
            return strip_leading_separator(ex_top, ex_raw_body).to_string();
        }
        return new_body.to_string();
    }

    let fm_normalized = if fm_top.ends_with('\n') {
        fm_top.to_string()
    } else {
        format!("{fm_top}\n")
    };

    if let Some((ex_top, ex_raw_body, true)) = existing_parts {
        if !ex_top.is_empty() {
            return format!("{fm_normalized}{ex_raw_body}");
        }
        if ex_raw_body.is_empty() {
            return fm_normalized;
        }
        return format!("{fm_normalized}\n{ex_raw_body}");
    }

    if new_body.is_empty() {
        fm_normalized
    } else {
        format!("{fm_normalized}\n{new_body}")
    }
}

/// Insert, update, or remove (`None`) specific frontmatter keys while preserving untouched
/// frontmatter keys, key order, and the Markdown body byte-for-byte.
pub fn update_frontmatter_keys(
    text: &str,
    updates: &BTreeMap<String, Option<YamlValue>>,
) -> Result<String> {
    if updates.is_empty() {
        return Ok(text.to_string());
    }
    let (ex_top, ex_raw_body) = split(text);
    let old_map = parse_yaml_top(ex_top)?;
    let next_map = apply_ordered_updates(&old_map, updates, &[]);

    if !ex_top.is_empty() && next_map == old_map {
        return Ok(text.to_string());
    }

    let fm_top = format_frontmatter_block(&next_map);
    let body = strip_leading_separator(ex_top, ex_raw_body);
    Ok(join_frontmatter_and_body(
        &fm_top,
        body,
        Some((ex_top, ex_raw_body, true)),
    ))
}

fn seq_of_strings(items: &[String]) -> YamlValue {
    YamlValue::Sequence(
        items
            .iter()
            .map(|s| YamlValue::String(s.clone()))
            .collect(),
    )
}

/// Render a `Source` to Markdown, preserving unknown frontmatter keys and keeping
/// `existing`'s body byte-for-byte if `source.body` has not changed.
pub fn render_source(source: &Source, existing: Option<&str>) -> String {
    let existing_parsed = existing.and_then(|ex| {
        let (ex_top, ex_raw_body) = split(ex);
        let ex_map = parse_yaml_top(ex_top).ok()?;
        let ex_body = strip_leading_separator(ex_top, ex_raw_body);
        Some((ex_top, ex_raw_body, ex_map, ex_body == source.body))
    });

    let old_map = existing_parsed
        .as_ref()
        .map(|(_, _, m, _)| m.clone())
        .unwrap_or_default();

    let clean_title = clean_line(&source.title);
    let effective_title = if clean_title.is_empty() {
        title_from(&source.body, &source.slug)
    } else {
        clean_title
    };
    let clean_authors = dedup_strings(source.authors.iter().map(|a| clean_line(a)));
    let clean_topics = dedup_strings(source.topics.iter().map(|t| normalize_topic(t)));
    let clean_tags = clean_tags_iter(source.tags.iter().map(|t| t.as_str()));
    let opt_str = |opt: &Option<String>| -> Option<YamlValue> {
        opt.as_deref()
            .map(clean_line)
            .filter(|s| !s.is_empty())
            .map(YamlValue::String)
    };

    let mut updates: BTreeMap<String, Option<YamlValue>> = BTreeMap::new();
    updates.insert("title".to_string(), Some(YamlValue::String(effective_title)));
    updates.insert(
        "kind".to_string(),
        Some(YamlValue::String(source.kind.as_str().to_string())),
    );
    updates.insert(
        "status".to_string(),
        Some(YamlValue::String(source.status.as_str().to_string())),
    );
    updates.insert(
        "authors".to_string(),
        if clean_authors.is_empty() {
            None
        } else {
            Some(seq_of_strings(&clean_authors))
        },
    );
    updates.insert(
        "year".to_string(),
        source.year.map(|y| YamlValue::Number(i64::from(y).into())),
    );
    updates.insert("venue".to_string(), opt_str(&source.venue));
    updates.insert("url".to_string(), opt_str(&source.url));
    updates.insert("doi".to_string(), opt_str(&source.doi));
    updates.insert("arxiv".to_string(), opt_str(&source.arxiv));
    updates.insert("file".to_string(), opt_str(&source.file));
    updates.insert("hash".to_string(), opt_str(&source.hash));
    updates.insert(
        "topics".to_string(),
        if clean_topics.is_empty() {
            None
        } else {
            Some(seq_of_strings(&clean_topics))
        },
    );
    updates.insert(
        "tags".to_string(),
        if clean_tags.is_empty() {
            None
        } else {
            Some(seq_of_strings(&clean_tags))
        },
    );
    for (k, v) in &source.extra {
        if !SOURCE_KNOWN_KEYS.contains(&k.as_str()) {
            updates.insert(k.clone(), Some(json_to_yaml(v)));
        }
    }

    let next_map = apply_ordered_updates(&old_map, &updates, SOURCE_KNOWN_KEYS);

    let fm_top = match &existing_parsed {
        Some((ex_top, _, ex_map, _)) if !ex_top.is_empty() && next_map == *ex_map => {
            (*ex_top).to_string()
        }
        _ => format_frontmatter_block(&next_map),
    };

    let ex_parts = existing_parsed
        .as_ref()
        .map(|(ex_top, ex_raw_body, _, unchanged)| (*ex_top, *ex_raw_body, *unchanged));

    join_frontmatter_and_body(&fm_top, &source.body, ex_parts)
}

/// Render a `Doc` to Markdown.
///
/// - Plain notes needing no frontmatter (no explicit title differing from heading/slug,
///   no status/kind/repo/tags/extra topics/extra fields) are written as clean Markdown
///   with NO frontmatter block.
/// - When `existing` is provided, keeps `existing`'s body byte-for-byte if `doc.body`
///   has not changed, and updates only changed frontmatter keys while preserving unknown
///   `extra` keys and key ordering.
pub fn render_doc(doc: &Doc, existing: Option<&str>) -> String {
    let existing_parsed = existing.and_then(|ex| {
        let (ex_top, ex_raw_body) = split(ex);
        let ex_map = parse_yaml_top(ex_top).ok()?;
        let ex_body = strip_leading_separator(ex_top, ex_raw_body);
        Some((ex_top, ex_raw_body, ex_map, ex_body == doc.body))
    });

    let ex_parts = existing_parsed
        .as_ref()
        .map(|(ex_top, ex_raw_body, _, unchanged)| (*ex_top, *ex_raw_body, *unchanged));

    let clean_title = clean_line(&doc.title);
    let derived_title = title_from(&doc.body, &doc.slug);
    let needs_title = !clean_title.is_empty() && clean_title != derived_title;

    let norm_scope = normalize_topic(&doc.scope);
    let extra_topics = dedup_strings(
        doc.topics
            .iter()
            .map(|t| normalize_topic(t))
            .filter(|t| !t.is_empty() && *t != norm_scope),
    );
    let clean_kind = doc
        .kind
        .as_deref()
        .map(clean_line)
        .filter(|s| !s.is_empty());
    let clean_repo = doc
        .repo
        .as_deref()
        .map(clean_line)
        .filter(|s| !s.is_empty());
    let clean_tags = clean_tags_iter(doc.tags.iter().map(|t| t.as_str()));

    let has_preserved_unknown_extra = existing_parsed
        .as_ref()
        .map(|(_, _, ex_map, _)| {
            ex_map.keys().any(|k| {
                k.as_str()
                    .map(|ks| !DOC_KNOWN_KEYS.contains(&ks))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);

    let needs_frontmatter = needs_title
        || doc.status.is_some()
        || clean_kind.is_some()
        || clean_repo.is_some()
        || !clean_tags.is_empty()
        || !extra_topics.is_empty()
        || !doc.extra.is_empty()
        || has_preserved_unknown_extra;

    if !needs_frontmatter {
        return join_frontmatter_and_body("", &doc.body, ex_parts);
    }

    let old_map = existing_parsed
        .as_ref()
        .map(|(_, _, m, _)| m.clone())
        .unwrap_or_default();

    let mut updates: BTreeMap<String, Option<YamlValue>> = BTreeMap::new();
    if needs_title {
        updates.insert("title".to_string(), Some(YamlValue::String(clean_title)));
    } else if old_map.get("title").and_then(|v| v.as_str()) == Some(clean_title.as_str()) {
        // Leave existing untouched `title` key in place when frontmatter is still emitted.
    } else {
        updates.insert("title".to_string(), None);
    }

    updates.insert("kind".to_string(), clean_kind.map(YamlValue::String));
    updates.insert(
        "status".to_string(),
        doc.status
            .map(|s| YamlValue::String(s.as_str().to_string())),
    );
    updates.insert(
        "topics".to_string(),
        if extra_topics.is_empty() {
            None
        } else {
            Some(seq_of_strings(&extra_topics))
        },
    );
    updates.insert("repo".to_string(), clean_repo.map(YamlValue::String));
    updates.insert(
        "tags".to_string(),
        if clean_tags.is_empty() {
            None
        } else {
            Some(seq_of_strings(&clean_tags))
        },
    );

    for (k, v) in &doc.extra {
        if !DOC_KNOWN_KEYS.contains(&k.as_str()) {
            updates.insert(k.clone(), Some(json_to_yaml(v)));
        }
    }

    let preferred_order = ["title", "kind", "status", "topics", "repo", "tags"];
    let next_map = apply_ordered_updates(&old_map, &updates, &preferred_order);

    let fm_top = match &existing_parsed {
        Some((ex_top, _, ex_map, _)) if !ex_top.is_empty() && next_map == *ex_map => {
            (*ex_top).to_string()
        }
        _ => format_frontmatter_block(&next_map),
    };

    join_frontmatter_and_body(&fm_top, &doc.body, ex_parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_does_not_eat_horizontal_rule_sections() {
        // Blank line after `---` followed by key-like prose and another `---`: NOT frontmatter!
        let hr_with_blank = "---\n\nNote: real content\n\n---\n\nMore content.\n";
        let (top, body) = split(hr_with_blank);
        assert_eq!(top, "");
        assert_eq!(body, hr_with_blank);

        // Prose immediately after `---`: NOT frontmatter!
        let hr_with_prose = "---\nIntroduction to river legibility.\n---\n# Section 2\n";
        let (top2, body2) = split(hr_with_prose);
        assert_eq!(top2, "");
        assert_eq!(body2, hr_with_prose);

        // Decorative Markdown heading banner between two `---` rules: NOT frontmatter!
        let hr_banner = "---\n# Important Banner\n---\n\nBody text.\n";
        let (top3, body3) = split(hr_banner);
        assert_eq!(top3, "");
        assert_eq!(body3, hr_banner);

        // Prose with a colon later on line 1 followed by prose: NOT frontmatter!
        let hr_colon_prose = "---\nRemember this rule: never eat prose.\n\nMore text.\n---\n";
        let (top4, body4) = split(hr_colon_prose);
        assert_eq!(top4, "");
        assert_eq!(body4, hr_colon_prose);

        // Callout line followed by plain prose between horizontal rules: NOT frontmatter!
        let hr_callout_prose = "---\nNote: summary\nSecond prose line.\n---\n\nBody.\n";
        let (top5, body5) = split(hr_callout_prose);
        assert_eq!(top5, "");
        assert_eq!(body5, hr_callout_prose);
    }

    #[test]
    fn split_accepts_valid_frontmatter_and_preserves_exact_concatenation() {
        let doc = "---\ntitle: Sensor Placement\nstatus: active\n---\n\n# Sensor Placement\n";
        let (top, body) = split(doc);
        assert_eq!(top, "---\ntitle: Sensor Placement\nstatus: active\n---\n");
        assert_eq!(body, "\n# Sensor Placement\n");
        assert_eq!(format!("{top}{body}"), doc);

        // Comment on line 1 followed by valid YAML keys
        let commented = "---\n# metadata\nstatus: planned\n...\n# Heading\n";
        let (ctop, cbody) = split(commented);
        assert_eq!(ctop, "---\n# metadata\nstatus: planned\n...\n");
        assert_eq!(cbody, "# Heading\n");
        assert_eq!(format!("{ctop}{cbody}"), commented);

        // Immediately adjacent empty frontmatter `---\n---`
        let empty_fm = "---\n---\n# Clean\n";
        let (etop, ebody) = split(empty_fm);
        assert_eq!(etop, "---\n---\n");
        assert_eq!(ebody, "# Clean\n");
        assert_eq!(format!("{etop}{ebody}"), empty_fm);
    }

    #[test]
    fn parse_yaml_top_supports_unquoted_colons_in_values() {
        let raw = "---\ntitle: Rivers: a review: part 2\nstatus: unread\nyear: 2025\n---\n";
        let (top, _) = split(raw);
        assert!(!top.is_empty());
        let map = parse_yaml_top(top).unwrap();
        assert_eq!(
            map.get("title").and_then(|v| v.as_str()),
            Some("Rivers: a review: part 2")
        );
        assert_eq!(map.get("status").and_then(|v| v.as_str()), Some("unread"));
        assert_eq!(map.get("year").and_then(|v| v.as_i64()), Some(2025));
    }

    #[test]
    fn first_heading_and_title_from_ignore_code_blocks() {
        let body = "````markdown\n# Fake Heading Inside 4-Backtick Fence\n```\n# Also Fake\n```\n````\n\n# Real `H1` Heading\n\n# Second H1\n";
        assert_eq!(first_heading(body), Some("Real H1 Heading".to_string()));
        assert_eq!(title_from(body, "fallback-slug"), "Real H1 Heading");
        assert_eq!(
            title_from("Just a quick note without headings.", "greedy-experiment.md"),
            "Greedy Experiment"
        );
    }

    #[test]
    fn extract_links_ignores_inline_multi_backtick_and_fenced_code() {
        let body = concat!(
            "Read [[ortiz-2025|Ortiz et al.]] and [[Scify/Legibility/Eval-Design.md#metrics]].\n",
            "Ignore single `[[inline-one]]` and double ``[[inline-two]]`` and `` `[[inline-three]]` ``.\n",
            "Duplicate [[ortiz-2025#intro]] dedups.\n\n",
            "````python\n",
            "```markdown\n",
            "[[fenced-inside-four-backticks]]\n",
            "```\n",
            "[[still-fenced]]\n",
            "````\n\n",
            "~~~rust\n",
            "// [[tilde-fenced]]\n",
            "~~~\n\n",
            "Also check [[scify/_alpha]] and [[scify/_beta|Beta *v2*]] plus | [[table-doc\\|Cell]] |.\n",
        );

        let links = extract_links(body);
        assert_eq!(
            links,
            vec![
                "ortiz-2025",
                "scify/legibility/eval-design",
                "scify/_alpha",
                "scify/_beta",
                "table-doc",
            ]
        );
    }

    #[test]
    fn relink_rewrites_only_body_links_outside_code_and_frontmatter() {
        let text = concat!(
            "---\n",
            "title: \"Note on [[old-doc]]\"\n",
            "---\n\n",
            "# Heading with [[old-doc]]\n\n",
            "Body mentions [[old-doc]], [[OLD-DOC.md|the design]], [[old-doc#sec-2]], ",
            "and [[old-doc#sec-2|Section 2]], plus table | [[old-doc\\|Alias]] |.\n\n",
            "Inline `[[old-doc]]` and ``[[old-doc]]`` and `` `[[old-doc]]` `` must not change.\n\n",
            "````markdown\n",
            "```\n",
            "[[old-doc]]\n",
            "```\n",
            "[[old-doc|in-4-backticks]]\n",
            "````\n\n",
            "Untouched [[other-doc]].\n",
        );

        let mut replacements = BTreeMap::new();
        replacements.insert("old-doc".to_string(), "scify/new-doc".to_string());

        let rewritten = relink(text, &replacements);
        let expected = concat!(
            "---\n",
            "title: \"Note on [[old-doc]]\"\n",
            "---\n\n",
            "# Heading with [[scify/new-doc]]\n\n",
            "Body mentions [[scify/new-doc]], [[scify/new-doc|the design]], [[scify/new-doc#sec-2]], ",
            "and [[scify/new-doc#sec-2|Section 2]], plus table | [[scify/new-doc\\|Alias]] |.\n\n",
            "Inline `[[old-doc]]` and ``[[old-doc]]`` and `` `[[old-doc]]` `` must not change.\n\n",
            "````markdown\n",
            "```\n",
            "[[old-doc]]\n",
            "```\n",
            "[[old-doc|in-4-backticks]]\n",
            "````\n\n",
            "Untouched [[other-doc]].\n",
        );
        assert_eq!(rewritten, expected);

        // `kb:` and `kb/` prefixed wikilinks are also rewritten cleanly.
        let prefixed = "See [[kb:old-doc]] and [[kb/old-doc.md|alias]].\n";
        assert_eq!(
            relink(prefixed, &replacements),
            "See [[scify/new-doc]] and [[scify/new-doc|alias]].\n"
        );
    }

    #[test]
    fn parse_doc_derives_scope_and_render_doc_writes_no_frontmatter_for_plain_notes() {
        let plain = "# Eval Design\n\nKeep trailing spaces ->   \n\n- bullet 1\n";
        let doc = parse_doc(plain, "scify/legibility/eval-design.md", "2026-04-01T12:00:00Z")
            .unwrap();
        assert_eq!(doc.slug, "eval-design");
        assert_eq!(doc.title, "Eval Design");
        assert_eq!(doc.scope, "scify/legibility");
        assert_eq!(doc.topics, vec!["scify/legibility"]);
        assert_eq!(doc.status, None);
        assert_eq!(doc.body, plain);

        // Plain note renders with NO frontmatter block and byte-identical body!
        let rendered = render_doc(&doc, Some(plain));
        assert_eq!(rendered, plain);
        assert_eq!(render_doc(&doc, None), plain);

        // Root doc has empty scope
        let root_doc = parse_doc("# Inbox\n", "inbox.md", "2026-04-01T12:00:00Z").unwrap();
        assert_eq!(root_doc.scope, "");
        assert!(root_doc.topics.is_empty());
    }

    #[test]
    fn render_doc_and_update_frontmatter_preserve_body_and_extra_keys_losslessly() {
        let existing = concat!(
            "---\n",
            "kind: experiment\n",
            "status: planned\n",
            "custom_owner: alice\n",
            "topics:\n",
            "  - ml/submodular\n",
            "---\n\n",
            "# Greedy Experiment\n\n",
            "Exact user formatting:   \n",
            "\n\n",
            "Do not touch prose!\n",
        );

        let mut doc =
            parse_doc(existing, "scify/legibility/greedy-experiment.md", "2026-04-01").unwrap();
        assert_eq!(
            doc.topics,
            vec!["scify/legibility".to_string(), "ml/submodular".to_string()]
        );
        assert_eq!(doc.status, Some(DocStatus::Todo));
        assert_eq!(
            doc.extra.get("custom_owner"),
            Some(&serde_json::Value::String("alice".to_string()))
        );

        // Update status to Active; body and key ordering (`kind`, `status`, `custom_owner`, `topics`) stay intact!
        doc.status = Some(DocStatus::Active);
        let updated = render_doc(&doc, Some(existing));
        let (utop, ubody) = split(&updated);
        assert_eq!(
            ubody,
            "\n# Greedy Experiment\n\nExact user formatting:   \n\n\nDo not touch prose!\n"
        );
        let kind_pos = utop.find("kind:").unwrap();
        let status_pos = utop.find("status: active").unwrap();
        let owner_pos = utop.find("custom_owner: alice").unwrap();
        let topics_pos = utop.find("topics:").unwrap();
        assert!(kind_pos < status_pos && status_pos < owner_pos && owner_pos < topics_pos);

        // Direct update_frontmatter_keys removes `custom_owner` and updates `status` while keeping body untouched
        let mut patch = BTreeMap::new();
        patch.insert(
            "status".to_string(),
            Some(YamlValue::String("done".to_string())),
        );
        patch.insert("custom_owner".to_string(), None);
        let patched = update_frontmatter_keys(&updated, &patch).unwrap();
        let (ptop, pbody) = split(&patched);
        assert_eq!(pbody, ubody);
        assert!(ptop.contains("status: done"));
        assert!(!ptop.contains("custom_owner"));
    }

    #[test]
    fn parse_and_render_source_roundtrip_losslessly() {
        let raw = concat!(
            "---\n",
            "title: Rivers: a review\n",
            "kind: paper\n",
            "status: reading\n",
            "authors:\n",
            "  - Ortiz, Maria\n",
            "  - Chen, Wei\n",
            "year: 2025\n",
            "arxiv: 2501.12345\n",
            "topics:\n",
            "  - scify/legibility\n",
            "tags:\n",
            "  - sensors\n",
            "bibtex_key: ortiz2025rivers\n",
            "---\n\n",
            "## Takeaways\n\nGreat empirical section.  \n",
        );

        let mut source =
            parse_source(raw, "sources/ortiz-2025-rivers.md", "2026-04-01T00:00:00Z").unwrap();
        assert_eq!(source.slug, "ortiz-2025-rivers");
        assert_eq!(source.title, "Rivers: a review");
        assert_eq!(source.kind, SourceKind::Paper);
        assert_eq!(source.status, ReadingStatus::Reading);
        assert_eq!(source.authors, vec!["Ortiz, Maria", "Chen, Wei"]);
        assert_eq!(source.year, Some(2025));
        assert_eq!(source.arxiv.as_deref(), Some("2501.12345"));
        assert_eq!(source.topics, vec!["scify/legibility"]);
        assert_eq!(source.tags, vec!["sensors"]);
        assert_eq!(
            source.extra.get("bibtex_key"),
            Some(&serde_json::Value::String("ortiz2025rivers".to_string()))
        );

        source.status = ReadingStatus::Read;
        let rendered = render_source(&source, Some(raw));
        let (_, rbody) = split(&rendered);
        assert_eq!(rbody, "\n## Takeaways\n\nGreat empirical section.  \n");

        let reparsed =
            parse_source(&rendered, "sources/ortiz-2025-rivers.md", "2026-04-01T00:00:00Z")
                .unwrap();
        assert_eq!(reparsed, source);
    }
}
