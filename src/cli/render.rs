//! Terminal formatting, ANSI color handling (`NO_COLOR` + TTY-aware), JSON output,
//! and native editor / OS opener helpers for `bn`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::process::Command;

use chrono::{Datelike, NaiveDate, TimeDelta};
use serde::Serialize;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::bridge::{DoctorReport, KbTarget};
use crate::error::{BnError, Result};
use crate::kb::model::{
    DocStatus, KbEntry, PLAIN_NOTE_MARK, ReadingStatus, ScopeSummary, SearchHit, SourceKind,
};
use crate::tasks::config::Config;
use crate::tasks::dates;
use crate::tasks::history::Commit;
use crate::tasks::model::{AttachmentKind, COLORS, Item, Priority, State};
use crate::tasks::snapshot::{Agenda, Bucket, CalendarEntry, ItemView, Snapshot};

/// ANSI style helper that respects both `IsTerminal` and `NO_COLOR`.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    enabled: bool,
}

impl Style {
    pub fn stdout() -> Self {
        Self {
            enabled: color_allowed(io::stdout().is_terminal()),
        }
    }

    pub fn stderr() -> Self {
        Self {
            enabled: color_allowed(io::stderr().is_terminal()),
        }
    }

    pub fn plain() -> Self {
        Self { enabled: false }
    }

    pub fn colored() -> Self {
        Self { enabled: true }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.enabled && !text.is_empty() {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    pub fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    pub fn red(&self, text: &str) -> String {
        self.wrap("31", text)
    }

    pub fn bold_red(&self, text: &str) -> String {
        self.wrap("1;31", text)
    }

    pub fn green(&self, text: &str) -> String {
        self.wrap("32", text)
    }

    pub fn yellow(&self, text: &str) -> String {
        self.wrap("33", text)
    }

    pub fn bold_yellow(&self, text: &str) -> String {
        self.wrap("1;33", text)
    }

    pub fn blue(&self, text: &str) -> String {
        self.wrap("34", text)
    }

    pub fn magenta(&self, text: &str) -> String {
        self.wrap("35", text)
    }

    pub fn cyan(&self, text: &str) -> String {
        self.wrap("36", text)
    }

    pub fn bold_cyan(&self, text: &str) -> String {
        self.wrap("1;36", text)
    }

    pub fn reverse(&self, text: &str) -> String {
        self.wrap("7", text)
    }

    pub fn named(&self, color: Option<&str>, text: &str) -> String {
        match color {
            Some("blue") => self.blue(text),
            Some("amber" | "orange") => self.yellow(text),
            Some("green") => self.green(text),
            Some("rose") => self.red(text),
            Some("violet") => self.magenta(text),
            Some("teal") => self.cyan(text),
            Some("slate") => self.dim(text),
            _ => text.to_string(),
        }
    }

    pub fn bold_named(&self, color: Option<&str>, text: &str) -> String {
        match color {
            Some("slate") => self.wrap("1;90", text),
            other => self.bold(&self.named(other, text)),
        }
    }

    pub fn state_mark(&self, state: State, mark: &str) -> String {
        if mark == "⊘" {
            return self.bold_red(mark);
        }
        match state {
            State::Open => self.dim(mark),
            State::Active => self.bold_cyan(mark),
            State::Waiting => self.yellow(mark),
            State::Done => self.green(mark),
            State::Dropped => self.dim(mark),
        }
    }
}

fn color_allowed(is_tty: bool) -> bool {
    if !is_tty {
        return false;
    }
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if std::env::var("TERM").ok().as_deref() == Some("dumb") {
        return false;
    }
    true
}

/// Emit pretty-printed JSON to stdout.
pub fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| BnError::invalid(format!("failed to serialize JSON: {e}")))?;
    println!("{text}");
    Ok(())
}

/// Serialize a [`BnError`] to the standard agent-friendly JSON envelope.
pub fn format_error_json(err: &BnError) -> String {
    let payload = serde_json::json!({
        "error": err.to_string(),
        "candidates": err.candidates(),
    });
    serde_json::to_string_pretty(&payload)
        .unwrap_or_else(|_| format!(r#"{{"error":"{}","candidates":[]}}"#, err))
}

/// Print an error in either JSON (stdout) or human-readable form (stderr).
pub fn print_error(err: &BnError, json: bool) {
    if json {
        println!("{}", format_error_json(err));
        return;
    }
    let st = Style::stderr();
    eprintln!("{} {}", st.bold_red("error:"), err);
    let candidates = err.candidates();
    for c in candidates.iter().take(10) {
        let path_str = if c.path.is_empty() {
            c.title.clone()
        } else {
            format!("{} › {}", c.path.join(" › "), c.title)
        };
        let hint = if !c.mention.is_empty() {
            format!(" ({})", c.mention)
        } else {
            String::new()
        };
        eprintln!(
            "  {}  {}  {}{}",
            st.cyan(&c.id),
            st.dim(&format!("[{}]", c.status)),
            path_str,
            st.dim(&hint)
        );
    }
    if candidates.len() > 10 {
        eprintln!(
            "  {}",
            st.dim(&format!("… and {} more", candidates.len() - 10))
        );
    }
}

/// Truncate a string to at most `max_width` terminal display cells, adding `…` if truncated.
pub fn truncate_display(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if s.width() <= max_width {
        return s.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let limit = max_width - 1;
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > limit {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// Right-pad a plain string with spaces to `width` terminal display cells.
pub fn pad_display(s: &str, width: usize) -> String {
    let w = s.width();
    if w >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - w))
    }
}

fn terminal_width() -> usize {
    if let Ok(cols) = std::env::var("COLUMNS") {
        if let Ok(n) = cols.trim().parse::<usize>() {
            if n >= 40 {
                return n;
            }
        }
    }
    if io::stdout().is_terminal() {
        if let Ok((cols, _)) = crossterm::terminal::size() {
            if cols >= 40 {
                return cols as usize;
            }
        }
    }
    96
}

fn layout_width() -> usize {
    terminal_width().clamp(72, 120)
}

fn left_pad_display(s: &str, width: usize) -> String {
    let w = s.width();
    if w >= width {
        s.to_string()
    } else {
        format!("{}{s}", " ".repeat(width - w))
    }
}

/// Fixed 4-column far-left signal gutter: `★ ! ` (focus, priority).
fn format_signal_gutter(item: &Item, style: &Style) -> String {
    let focus_ch = if item.focus {
        style.bold_yellow("★")
    } else {
        " ".to_string()
    };
    let prio_ch = match item.priority {
        Priority::High => style.bold_red("!"),
        Priority::Low => style.dim("↓"),
        Priority::Normal => " ".to_string(),
    };
    format!("{focus_ch} {prio_ch} ")
}

/// Crisp dim footer legend explaining every symbol shown in Plane 1 CLI views.
fn format_tasks_footer(config: &Config, style: &Style) -> String {
    let default_spec = config.type_or_fallback(&config.default_type);
    let label_for = |st: State, fallback: &str| -> String {
        default_spec.status_for(st).unwrap_or(fallback).to_string()
    };
    let mut right_group: Vec<String> = Vec::new();
    for t in &config.types {
        if !t.mark.is_empty() {
            right_group.push(format!("{} {}", t.mark, t.label.to_lowercase()));
        }
    }
    right_group.push("≡ kb".to_string());
    right_group.push("↻ repeats".to_string());

    let line = format!(
        "★ focus  ! high  ↓ low  ⊘ blocked  │  {} {}  {} {}  {} {}  {} {}  {} {}  │  {}",
        State::Open.mark(),
        label_for(State::Open, "todo"),
        State::Active.mark(),
        label_for(State::Active, "active"),
        State::Waiting.mark(),
        label_for(State::Waiting, "waiting"),
        State::Done.mark(),
        label_for(State::Done, "done"),
        State::Dropped.mark(),
        label_for(State::Dropped, "archived"),
        right_group.join("  ")
    );
    style.dim(&line)
}

/// Crisp dim footer legend generated from `DocStatus::ALL`, `ReadingStatus::ALL`, and `SourceKind::ALL`.
fn format_kb_footer(style: &Style) -> String {
    let docs_parts: Vec<String> = DocStatus::ALL
        .iter()
        .map(|s| format!("{} {}", s.mark(), s.as_str()))
        .chain(std::iter::once(format!("{PLAIN_NOTE_MARK} note")))
        .collect();
    let src_parts: Vec<String> = ReadingStatus::ALL
        .iter()
        .map(|s| format!("{} {}", s.mark(), s.as_str()))
        .collect();
    let kinds: Vec<&str> = SourceKind::ALL.iter().map(|k| k.as_str()).collect();
    style.dim(&format!(
        "Docs: {}  │  Sources: {}  ({})",
        docs_parts.join("  "),
        src_parts.join("  "),
        kinds.join(" · ")
    ))
}

/// Fixed column widths computed across all visible rows in a table-like list or tree.
struct RowColumns {
    line_width: usize,
    path_w: usize,
    tags_w: usize,
    has_ind: bool,
    when_mod_w: usize,
    when_date_w: usize,
    show_ids: bool,
}

impl RowColumns {
    fn measure(snap: &Snapshot, items: &[&Item], show_path: bool, show_ids: bool) -> Self {
        let line_width = layout_width();
        let mut path_w = 0usize;
        let mut tags_w = 0usize;
        let mut has_ind = false;
        let mut when_mod_w = 0usize;
        let mut when_date_w = 0usize;

        for item in items {
            if show_path {
                let p = format_path_plain(snap, item);
                path_w = path_w.max(p.width());
            }
            if !item.tags.is_empty() {
                let t = format_tags_plain(item);
                tags_w = tags_w.max(t.width());
            }
            if item.kb_ref.is_some() || item.repeat.is_some() {
                has_ind = true;
            }
            let (m_str, d_str, _) = format_when_parts(snap, item);
            when_mod_w = when_mod_w.max(m_str.width());
            when_date_w = when_date_w.max(d_str.width());
        }

        // Clamp auxiliary columns so titles always have generous breathing room.
        path_w = path_w.min(18);
        tags_w = tags_w.min(16);
        let when_mod_max = if line_width >= 100 {
            22
        } else if line_width >= 80 {
            18
        } else {
            12
        };
        let when_date_max = if line_width >= 100 {
            22
        } else if line_width >= 80 {
            15
        } else {
            12
        };
        when_mod_w = when_mod_w.min(when_mod_max);
        when_date_w = when_date_w.min(when_date_max);

        if line_width < 88 {
            tags_w = 0;
        }
        if line_width < 76 {
            path_w = 0;
        }

        Self {
            line_width,
            path_w,
            tags_w,
            has_ind,
            when_mod_w,
            when_date_w,
            show_ids,
        }
    }

    fn right_total_width(&self) -> usize {
        let mut w = 0usize;
        let mut cols = 0usize;
        if self.path_w > 0 {
            w += self.path_w;
            cols += 1;
        }
        if self.tags_w > 0 {
            w += self.tags_w;
            cols += 1;
        }
        if self.has_ind {
            w += 2; // `≡` + `↻` compact 2-cell slot
            cols += 1;
        }
        if self.when_mod_w > 0 {
            w += self.when_mod_w;
            cols += 1;
        }
        if self.when_date_w > 0 {
            w += self.when_date_w;
            cols += 1;
        }
        if self.show_ids {
            w += 8;
            cols += 1;
        }
        if cols > 1 {
            w += (cols - 1) * 2;
        }
        w
    }

    fn render_row(
        &self,
        snap: &Snapshot,
        item: &Item,
        prefix_plain_w: usize,
        prefix_styled: &str,
        style: &Style,
    ) -> String {
        let gutter = format_signal_gutter(item, style);
        const GUTTER_W: usize = 4;

        let state = snap.state(item);
        let mark_raw = snap.mark(item);
        let has_custom_type_mark =
            !state.is_closed() && mark_raw != "⊘" && !snap.effective_type(item).mark.is_empty();
        let (mark_prefix, mark_w) = if mark_raw.is_empty() {
            (String::new(), 0usize)
        } else {
            let styled = if has_custom_type_mark {
                style.bold_named(snap.color(item).as_deref(), &mark_raw)
            } else {
                style.state_mark(state, &mark_raw)
            };
            (format!("{styled} "), mark_raw.width() + 1)
        };

        let left_overhead = GUTTER_W + prefix_plain_w + mark_w;
        let right_w = self.right_total_width();

        // Ensure at least 2 spaces between title and right-aligned columns.
        let min_gap = if right_w > 0 { 2 } else { 0 };
        let title_budget = self
            .line_width
            .saturating_sub(left_overhead + right_w + min_gap)
            .max(14);
        let title_plain = truncate_display(&item.title, title_budget);
        let title_w = title_plain.width();

        // Area color tints non-terminal containers (areas & projects); leaf items (tasks,
        // milestones, events) keep normal title text so containers vs leaves are unmistakable.
        let title_styled = if state.is_closed() {
            style.dim(&title_plain)
        } else if mark_raw.is_empty() && snap.is_place(item) {
            style.bold_named(snap.color(item).as_deref(), &title_plain)
        } else {
            title_plain
        };

        let left_str = format!("{gutter}{prefix_styled}{mark_prefix}{title_styled}");
        if right_w == 0 {
            return left_str;
        }

        let left_total_w = left_overhead + title_w;
        let gap = self
            .line_width
            .saturating_sub(left_total_w + right_w)
            .max(2);

        let mut right_parts: Vec<String> = Vec::new();

        if self.path_w > 0 {
            let p_plain = truncate_display(&format_path_plain(snap, item), self.path_w);
            let padded = pad_display(&p_plain, self.path_w);
            right_parts.push(if p_plain.is_empty() {
                padded
            } else {
                style.dim(&padded)
            });
        }

        if self.tags_w > 0 {
            let t_plain = truncate_display(&format_tags_plain(item), self.tags_w);
            let padded = pad_display(&t_plain, self.tags_w);
            right_parts.push(if t_plain.is_empty() {
                padded
            } else {
                style.dim(&padded)
            });
        }

        if self.has_ind {
            let kb_ch = if item.kb_ref.is_some() {
                style.magenta("≡")
            } else {
                " ".to_string()
            };
            let rep_ch = if item.repeat.is_some() {
                style.dim("↻")
            } else {
                " ".to_string()
            };
            right_parts.push(format!("{kb_ch}{rep_ch}"));
        }

        if self.when_mod_w > 0 || self.when_date_w > 0 {
            let (mod_raw, date_raw, kind) = format_when_parts(snap, item);
            if self.when_mod_w > 0 {
                let m_trunc = truncate_display(&mod_raw, self.when_mod_w);
                let m_aligned = left_pad_display(&m_trunc, self.when_mod_w);
                let m_styled = if m_trunc.is_empty() {
                    m_aligned
                } else {
                    match kind {
                        WhenKind::Empty => m_aligned,
                        WhenKind::Overdue => style.bold_red(&m_aligned),
                        WhenKind::Today => style.bold_cyan(&m_aligned),
                        WhenKind::Soon => m_aligned,
                        WhenKind::Normal => style.dim(&m_aligned),
                    }
                };
                right_parts.push(m_styled);
            }
            if self.when_date_w > 0 {
                let d_trunc = truncate_display(&date_raw, self.when_date_w);
                let d_aligned = left_pad_display(&d_trunc, self.when_date_w);
                let d_styled = if d_trunc.is_empty() {
                    d_aligned
                } else {
                    match kind {
                        WhenKind::Overdue => style.red(&d_aligned),
                        WhenKind::Today => style.cyan(&d_aligned),
                        _ => style.dim(&d_aligned),
                    }
                };
                right_parts.push(d_styled);
            }
        }

        if self.show_ids {
            right_parts.push(style.dim(&pad_display(&item.id, 8)));
        }

        format!("{left_str}{}{}", " ".repeat(gap), right_parts.join("  "))
    }
}

enum WhenKind {
    Empty,
    Overdue,
    Today,
    Soon,
    Normal,
}

fn format_path_plain(snap: &Snapshot, item: &Item) -> String {
    let parents = snap.path_titles(&item.id);
    if parents.is_empty() {
        String::new()
    } else {
        parents.join(" › ")
    }
}

fn format_tags_plain(item: &Item) -> String {
    if item.tags.is_empty() {
        String::new()
    } else {
        item.tags
            .iter()
            .map(|t| format!("#{t}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn format_when_parts(snap: &Snapshot, item: &Item) -> (String, String, WhenKind) {
    let (Some(cur_s), cur_e) = snap.current_span(item) else {
        return (String::new(), String::new(), WhenKind::Empty);
    };
    let is_live = snap.is_live(item);
    let (mod_str, date_str) =
        dates::split_when(&cur_s, cur_e.as_deref(), snap.today(), is_live);
    let kind = if !is_live {
        WhenKind::Normal
    } else {
        match snap.bucket(item) {
            Some(Bucket::Overdue) => WhenKind::Overdue,
            Some(Bucket::Today) => WhenKind::Today,
            _ => {
                if !mod_str.is_empty() {
                    WhenKind::Soon
                } else {
                    WhenKind::Normal
                }
            }
        }
    };
    (mod_str, date_str, kind)
}

// ============================================================================
// Plane 1 Renderers
// ============================================================================

/// Render the `bn` / `bn now` focus & upcoming agenda view.
pub fn render_agenda(
    snap: &Snapshot,
    agenda: &Agenda,
    include_undated: bool,
    show_ids: bool,
    style: &Style,
) -> String {
    let buckets: &[Bucket] = if include_undated {
        &Bucket::ALL
    } else {
        &[
            Bucket::Focus,
            Bucket::Overdue,
            Bucket::Today,
            Bucket::ThisWeek,
            Bucket::NextWeek,
            Bucket::Later,
        ]
    };

    let all_visible: Vec<&Item> = buckets
        .iter()
        .flat_map(|&b| agenda.bucket_ids(b).iter())
        .filter_map(|id| snap.get(id))
        .collect();
    let cols = RowColumns::measure(snap, &all_visible, true, show_ids);

    let mut out = String::new();
    let mut any = false;

    for &bucket in buckets {
        let ids = agenda.bucket_ids(bucket);
        if ids.is_empty() {
            continue;
        }
        if any {
            out.push('\n');
        }
        any = true;

        let heading = match bucket {
            Bucket::Focus => style.bold_yellow(&format!("★ {} ({})", bucket.title(), ids.len())),
            Bucket::Overdue => style.bold_red(&format!("! {} ({})", bucket.title(), ids.len())),
            Bucket::Today => style.bold_cyan(&format!("• {} ({})", bucket.title(), ids.len())),
            _ => style.bold(&format!("{} ({})", bucket.title(), ids.len())),
        };
        let _ = writeln!(out, "{heading}");

        for id in ids {
            let Some(item) = snap.get(id) else {
                continue;
            };
            let _ = writeln!(out, "{}", cols.render_row(snap, item, 0, "", style));
        }
    }

    if !any {
        if !include_undated && !agenda.undated.is_empty() {
            let _ = writeln!(
                out,
                "{}",
                style.dim(&format!(
                    "All clear on focus and scheduled items ({} undated — run `bn now --all` or `bn tree`).",
                    agenda.undated.len()
                ))
            );
        } else {
            let _ = writeln!(
                out,
                "{}",
                style.dim("Nothing here yet. Start with: bn add \"Projects /area\"")
            );
        }
    } else {
        let _ = writeln!(out, "\n{}", format_tasks_footer(snap.config(), style));
    }

    out
}

/// Render an indented hierarchical tree with Option A far-left signal gutter & right-aligned columns.
pub fn render_tree(
    snap: &Snapshot,
    root: Option<&str>,
    include_closed: bool,
    max_depth: Option<usize>,
    show_ids: bool,
    style: &Style,
) -> String {
    let mut collected: Vec<(usize, String, &'static str, &Item)> = Vec::new();
    // Collect flattened rows first so we can measure right-aligned column widths cleanly.
    if let Some(rid) = root {
        if let Some(root_item) = snap.get(rid) {
            collected.push((0, String::new(), "", root_item));
        }
    }

    let top_children: Vec<&Item> = snap
        .children(root)
        .into_iter()
        .filter(|i| include_closed || snap.is_live(i))
        .collect();

    if top_children.is_empty() && root.is_none() {
        return format!(
            "{}\n",
            style.dim("Nothing here yet. Start with: bn add \"Projects /area\"")
        );
    }

    if root.is_some() {
        if max_depth.is_none_or(|limit| limit > 0) {
            collect_tree_rows(
                snap,
                &top_children,
                include_closed,
                max_depth,
                1,
                "",
                true,
                &mut collected,
            );
        }
    } else {
        collect_tree_rows(
            snap,
            &top_children,
            include_closed,
            max_depth,
            0,
            "",
            false,
            &mut collected,
        );
    }

    let all_items: Vec<&Item> = collected.iter().map(|(_, _, _, it)| *it).collect();
    let cols = RowColumns::measure(snap, &all_items, false, show_ids);

    let mut out = String::new();
    let mut seen_top_group = false;

    for (depth, prefix, conn, item) in collected {
        // Add subtle breathing room between top-level root areas when viewing the whole tree.
        if root.is_none() && depth == 0 && conn.is_empty() {
            if seen_top_group {
                out.push('\n');
            }
            seen_top_group = true;
        }

        let plain_w = prefix.width() + conn.width();
        let styled_prefix = if prefix.is_empty() && conn.is_empty() {
            String::new()
        } else {
            style.dim(&format!("{prefix}{conn}"))
        };
        let _ = writeln!(
            out,
            "{}",
            cols.render_row(snap, item, plain_w, &styled_prefix, style)
        );
    }

    if !out.is_empty() {
        let _ = writeln!(out, "\n{}", format_tasks_footer(snap.config(), style));
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn collect_tree_rows<'a>(
    snap: &'a Snapshot,
    children: &[&'a Item],
    include_closed: bool,
    max_depth: Option<usize>,
    depth: usize,
    prefix: &str,
    draw_branch_at_zero: bool,
    out: &mut Vec<(usize, String, &'static str, &'a Item)>,
) {
    let len = children.len();
    for (idx, item) in children.iter().enumerate() {
        let is_last = idx + 1 == len;
        let (row_prefix, conn, child_prefix) = if depth == 0 && !draw_branch_at_zero {
            (String::new(), "", String::new())
        } else {
            let c = if is_last { "└─ " } else { "├─ " };
            let next_pre = format!("{prefix}{}", if is_last { "   " } else { "│  " });
            (prefix.to_string(), c, next_pre)
        };

        out.push((depth, row_prefix, conn, item));

        let can_descend = max_depth.is_none_or(|limit| depth < limit);
        if can_descend {
            let sub: Vec<&Item> = snap
                .children(Some(&item.id))
                .into_iter()
                .filter(|c| include_closed || snap.is_live(c))
                .collect();
            if !sub.is_empty() {
                let next_prefix = if depth == 0 && !draw_branch_at_zero {
                    " ".to_string()
                } else {
                    child_prefix
                };
                collect_tree_rows(
                    snap,
                    &sub,
                    include_closed,
                    max_depth,
                    depth + 1,
                    &next_prefix,
                    true,
                    out,
                );
            }
        }
    }
}

/// Render a flat filtered list of items with fixed signal gutter & right-aligned columns.
pub fn render_list(snap: &Snapshot, items: &[&Item], show_ids: bool, style: &Style) -> String {
    if items.is_empty() {
        return format!("{}\n", style.dim("No matching items."));
    }
    let cols = RowColumns::measure(snap, items, true, show_ids);
    let mut out = String::new();
    for item in items {
        let _ = writeln!(out, "{}", cols.render_row(snap, item, 0, "", style));
    }
    let _ = writeln!(out, "\n{}", format_tasks_footer(snap.config(), style));
    out
}

/// Render a clean multi-column terminal Kanban board.
pub fn render_board(
    snap: &Snapshot,
    cols: &[(String, Vec<&Item>)],
    show_ids: bool,
    style: &Style,
) -> String {
    if cols.is_empty() {
        return format!("{}\n", style.dim("No columns configured."));
    }

    let term_w = terminal_width();
    let num_cols = cols.len();
    let sep = " │ ";
    let sep_w = sep.width();

    // Compute how many columns fit cleanly side-by-side (minimum 22 chars per column).
    let max_per_band = ((term_w + sep_w) / (22 + sep_w)).max(1).min(num_cols);
    let mut out = String::new();

    for (band_idx, band) in cols.chunks(max_per_band).enumerate() {
        if band_idx > 0 {
            out.push('\n');
        }
        let n = band.len();
        let avail = term_w.saturating_sub(sep_w * n.saturating_sub(1));
        let col_w = (avail / n).clamp(20, 38);

        // Header line
        let headers: Vec<String> = band
            .iter()
            .map(|(name, items)| {
                let raw = format!("{} ({})", name.to_uppercase(), items.len());
                let trunc = truncate_display(&raw, col_w);
                style.bold(&pad_display(&trunc, col_w))
            })
            .collect();
        let _ = writeln!(out, "{}", headers.join(&style.dim(sep)));

        // Rule line
        let rule_seg = "─".repeat(col_w);
        let rules: Vec<String> = (0..n).map(|_| style.dim(&rule_seg)).collect();
        let _ = writeln!(out, "{}", rules.join(&style.dim("─┼─")));

        // Build per-column card lines (2 lines per card: title line + meta line)
        let rendered_cols: Vec<Vec<String>> = band
            .iter()
            .map(|(_, items)| {
                let mut lines = Vec::new();
                if items.is_empty() {
                    lines.push(style.dim(&pad_display("(empty)", col_w)));
                    return lines;
                }
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        lines.push(" ".repeat(col_w));
                    }
                    let mut prefix = String::new();
                    if item.focus {
                        prefix.push_str("★ ");
                    }
                    if item.priority == Priority::High {
                        prefix.push_str("! ");
                    }
                    if snap.is_blocked(item) {
                        prefix.push_str("⊘ ");
                    }
                    let raw_title = format!("{prefix}{}", item.title);
                    let t_trunc = pad_display(&truncate_display(&raw_title, col_w), col_w);
                    let styled_title = if snap.state(item).is_closed() {
                        style.dim(&t_trunc)
                    } else if item.focus {
                        style.bold_yellow(&t_trunc)
                    } else {
                        t_trunc
                    };
                    lines.push(styled_title);

                    let mut meta_parts = Vec::new();
                    if show_ids {
                        meta_parts.push(item.id.clone());
                    }
                    if let Some(when) = snap.when(item) {
                        meta_parts.push(when);
                    }
                    if let Some(parent) = snap.parent(item) {
                        meta_parts.push(parent.title.clone());
                    }
                    if item.kb_ref.is_some() {
                        meta_parts.push("≡".to_string());
                    }
                    let meta_str = if meta_parts.is_empty() {
                        String::new()
                    } else {
                        format!("  {}", meta_parts.join(" · "))
                    };
                    let m_trunc = pad_display(&truncate_display(&meta_str, col_w), col_w);
                    lines.push(style.dim(&m_trunc));
                }
                lines
            })
            .collect();

        let max_rows = rendered_cols.iter().map(Vec::len).max().unwrap_or(0);
        let blank = " ".repeat(col_w);
        let dim_sep = style.dim(sep);
        for row in 0..max_rows {
            let cells: Vec<&str> = rendered_cols
                .iter()
                .map(|col| col.get(row).map(String::as_str).unwrap_or(blank.as_str()))
                .collect();
            let _ = writeln!(out, "{}", cells.join(&dim_sep));
        }
    }

    out
}

/// Render a Sun–Sat terminal calendar grid followed by the chronological schedule list.
pub fn render_calendar(
    snap: &Snapshot,
    start: NaiveDate,
    end: NaiveDate,
    entries: &BTreeMap<NaiveDate, Vec<CalendarEntry>>,
    is_month_grid: bool,
    show_ids: bool,
    style: &Style,
) -> String {
    let mut out = String::new();
    let today = snap.today();

    let title = if is_month_grid {
        format!("{} {}", start.format("%b").to_string().to_ascii_uppercase(), start.year())
    } else {
        format!(
            "{} {:02}, {} – {} {:02}, {}",
            start.format("%b").to_string().to_ascii_uppercase(),
            start.day(),
            start.year(),
            end.format("%b").to_string().to_ascii_uppercase(),
            end.day(),
            end.year()
        )
    };
    let _ = writeln!(out, "{}", style.bold(&title));
    let _ = writeln!(
        out,
        "{}",
        style.dim("  Su     Mo     Tu     We     Th     Fr     Sa")
    );

    // Align grid start to Sunday on or before `start`, and grid end to Saturday on or after `end`.
    let lead = i64::from(start.weekday().num_days_from_sunday());
    let grid_start = start - TimeDelta::days(lead);
    let trail = 6 - i64::from(end.weekday().num_days_from_sunday());
    let grid_end = end + TimeDelta::days(trail);

    let mut cur = grid_start;
    while cur <= grid_end {
        let mut week_cells = Vec::with_capacity(7);
        for _ in 0..7 {
            let in_range = cur >= start && cur <= end;
            let count = entries.get(&cur).map(Vec::len).unwrap_or(0);
            let cell = if !in_range {
                "       ".to_string()
            } else {
                let marker = match count {
                    0 => "  ".to_string(),
                    1..=9 => format!("•{count}"),
                    _ => "•+".to_string(),
                };
                let raw = format!("{:>2}{:<2}", cur.day(), marker);
                let padded = format!(" {raw}  ");
                if cur == today {
                    style.reverse(&padded)
                } else if count > 0 {
                    let has_overdue = cur < today;
                    if has_overdue {
                        style.red(&padded)
                    } else {
                        style.bold_cyan(&padded)
                    }
                } else {
                    padded
                }
            };
            week_cells.push(cell);
            cur += TimeDelta::days(1);
        }
        let _ = writeln!(out, "{}", week_cells.join(""));
    }

    out.push('\n');
    if entries.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            style.dim("No scheduled items in this period.")
        );
        return out;
    }

    // Measure schedule columns across the entire displayed period so every day's rows align.
    let line_width = layout_width();
    let mut parent_w = 0usize;
    let mut has_ind = false;
    let mut time_span_w = 0usize;

    for (day, day_entries) in entries {
        for entry in day_entries {
            let Some(item) = snap.get(&entry.id) else {
                continue;
            };
            if let Some(parent) = snap.parent(item) {
                parent_w = parent_w.max(parent.title.width());
            }
            if item.kb_ref.is_some() || item.repeat.is_some() || entry.is_occurrence {
                has_ind = true;
            }
            let ts = cal_time_span_plain(entry, *day);
            time_span_w = time_span_w.max(ts.width());
        }
    }
    parent_w = parent_w.min(18);
    time_span_w = time_span_w.min(if line_width >= 100 { 22 } else { 16 });
    if line_width < 76 {
        parent_w = 0;
    }

    let mut right_w = 0usize;
    let mut right_cols = 0usize;
    if parent_w > 0 {
        right_w += parent_w;
        right_cols += 1;
    }
    if has_ind {
        right_w += 2;
        right_cols += 1;
    }
    if time_span_w > 0 {
        right_w += time_span_w;
        right_cols += 1;
    }
    if show_ids {
        right_w += 8;
        right_cols += 1;
    }
    if right_cols > 1 {
        right_w += (right_cols - 1) * 2;
    }

    for (day, day_entries) in entries {
        let heading = dates::heading(&day.format("%Y-%m-%d").to_string(), today);
        let styled_day = if *day == today {
            style.bold_cyan(&heading)
        } else if *day < today {
            style.red(&heading)
        } else {
            style.bold(&heading)
        };
        let _ = writeln!(out, "{styled_day}");

        for entry in day_entries {
            let Some(item) = snap.get(&entry.id) else {
                continue;
            };
            let gutter = format_signal_gutter(item, style);
            const GUTTER_W: usize = 4;
            let mark_raw = snap.mark(item);
            let st = snap.state(item);
            let has_custom_type_mark =
                !st.is_closed() && mark_raw != "⊘" && !snap.effective_type(item).mark.is_empty();
            let (mark_prefix, mark_w) = if mark_raw.is_empty() {
                (String::new(), 0usize)
            } else {
                let styled = if has_custom_type_mark {
                    style.bold_named(snap.color(item).as_deref(), &mark_raw)
                } else {
                    style.state_mark(st, &mark_raw)
                };
                (format!("{styled} "), mark_raw.width() + 1)
            };
            let left_overhead = GUTTER_W + mark_w;

            let min_gap = if right_w > 0 { 2 } else { 0 };
            let title_budget = line_width
                .saturating_sub(left_overhead + right_w + min_gap)
                .max(14);
            let title_plain = truncate_display(&item.title, title_budget);
            let title_w = title_plain.width();
            let title_styled = if snap.state(item).is_closed() {
                style.dim(&title_plain)
            } else {
                title_plain
            };

            if right_w == 0 {
                let _ = writeln!(out, "{gutter}{mark_prefix}{title_styled}");
                continue;
            }

            let gap = line_width
                .saturating_sub(left_overhead + title_w + right_w)
                .max(2);

            let mut parts: Vec<String> = Vec::new();
            if parent_w > 0 {
                let p_raw = snap
                    .parent(item)
                    .map(|p| p.title.as_str())
                    .unwrap_or("");
                let p_trunc = truncate_display(p_raw, parent_w);
                let p_pad = pad_display(&p_trunc, parent_w);
                parts.push(if p_trunc.is_empty() {
                    p_pad
                } else {
                    style.dim(&p_pad)
                });
            }
            if has_ind {
                let kb_ch = if item.kb_ref.is_some() {
                    style.magenta("≡")
                } else {
                    " ".to_string()
                };
                let rep_ch = if item.repeat.is_some() || entry.is_occurrence {
                    style.dim("↻")
                } else {
                    " ".to_string()
                };
                parts.push(format!("{kb_ch}{rep_ch}"));
            }
            if time_span_w > 0 {
                let ts_raw = cal_time_span_plain(entry, *day);
                let ts_trunc = truncate_display(&ts_raw, time_span_w);
                let ts_aligned = left_pad_display(&ts_trunc, time_span_w);
                let ts_styled = if ts_trunc.is_empty() {
                    ts_aligned
                } else if entry.time_label.is_some() {
                    style.cyan(&ts_aligned)
                } else {
                    style.dim(&ts_aligned)
                };
                parts.push(ts_styled);
            }
            if show_ids {
                parts.push(style.dim(&pad_display(&item.id, 8)));
            }

            let line = format!(
                "{gutter}{mark_prefix}{title_styled}{}{}",
                " ".repeat(gap),
                parts.join("  ")
            );
            let _ = writeln!(out, "{}", line.trim_end());
        }
    }

    let _ = writeln!(out, "\n{}", format_tasks_footer(snap.config(), style));

    out
}

fn cal_time_span_plain(entry: &CalendarEntry, day: NaiveDate) -> String {
    let mut parts = Vec::new();
    if let Some(ref t) = entry.time_label {
        parts.push(t.clone());
    }
    if let Some(se) = entry.span_end.filter(|&se| se > day) {
        parts.push(format!("→ {}", se.format("%b %-d")));
    }
    parts.join(" ")
}

/// Render full detailed view of a single Plane 1 item (`bn show`).
pub fn render_item_detail(
    snap: &Snapshot,
    item: &Item,
    resolved_kb: Option<&KbTarget>,
    style: &Style,
) -> String {
    let mut out = String::new();
    let state = snap.state(item);
    let mark = style.state_mark(state, &snap.mark(item));
    let star = if item.focus {
        format!(" {} ", style.bold_yellow("★"))
    } else {
        " ".to_string()
    };

    let _ = writeln!(
        out,
        "{mark}{star}{}  {}",
        style.bold(&item.title),
        style.dim(&format!("[{}]", item.id))
    );

    let parents = snap.path_titles(&item.id);
    if !parents.is_empty() {
        let _ = writeln!(
            out,
            "{}  {}",
            style.dim("Path:     "),
            parents.join(" › ")
        );
    }

    let kind = snap.effective_type(item);
    let _ = writeln!(
        out,
        "{}  {} ({})  •  {} ({})",
        style.dim("Type:     "),
        kind.label,
        item.item_type,
        snap.status(item),
        state
    );

    let mut meta_bits = Vec::new();
    if item.priority != Priority::Normal {
        meta_bits.push(format!("priority: {}", item.priority));
    }
    if item.focus {
        meta_bits.push("focus: yes".to_string());
    }
    if let Some(ref c) = snap.color(item) {
        meta_bits.push(format!("color: {c}"));
    }
    if !meta_bits.is_empty() {
        let _ = writeln!(
            out,
            "{}  {}",
            style.dim("Flags:    "),
            meta_bits.join("  •  ")
        );
    }

    if let Some(when) = snap.when(item) {
        let mut date_parts = vec![when];
        if let Some(ref d) = item.due {
            date_parts.push(format!("due={d}"));
        }
        if let Some(ref s) = item.start {
            date_parts.push(format!("start={s}"));
        }
        if let Some(ref e) = item.end {
            date_parts.push(format!("end={e}"));
        }
        let _ = writeln!(
            out,
            "{}  {}",
            style.dim("Schedule: "),
            date_parts.join("  ")
        );
    }

    if let Some(ref rep) = item.repeat {
        let next = snap
            .next_occurrence(item, None)
            .map(|(n, _)| format!(" (next: {})", dates::humanize(&n, snap.today())))
            .unwrap_or_default();
        let _ = writeln!(out, "{}  {rep}{next}", style.dim("Repeat:   "));
    }

    if !item.tags.is_empty() {
        let tags_str = item
            .tags
            .iter()
            .map(|t| format!("#{t}"))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = writeln!(out, "{}  {tags_str}", style.dim("Tags:     "));
    }

    if let Some(ref kb_ref) = item.kb_ref {
        let kb_label = match resolved_kb {
            Some(KbTarget::Entry(entry)) => {
                format!(
                    "{}  {} {}",
                    style.magenta(kb_ref),
                    style.dim("→"),
                    entry.title()
                )
            }
            Some(KbTarget::Scope {
                scope,
                overview: Some(doc),
            }) => {
                format!(
                    "{}  {} {} (scope `{scope}`)",
                    style.magenta(kb_ref),
                    style.dim("→"),
                    doc.title
                )
            }
            Some(KbTarget::Scope {
                scope,
                overview: None,
            }) => format!("{}  (scope `{scope}`)", style.magenta(kb_ref)),
            None => format!("{}  {}", style.magenta(kb_ref), style.yellow("(not resolved)")),
        };
        let _ = writeln!(out, "{}  {kb_label}", style.dim("KB Ref:   "));
    }

    if !item.blocked_by.is_empty() {
        let _ = writeln!(out, "{}", style.dim("Blocked by:"));
        for bid in &item.blocked_by {
            match snap.get(bid) {
                Some(blocker) => {
                    let b_state = snap.state(blocker);
                    let b_mark = style.state_mark(b_state, &snap.mark(blocker));
                    let live_tag = if snap.is_live(blocker) {
                        style.yellow(&snap.status(blocker))
                    } else {
                        style.green(&snap.status(blocker))
                    };
                    let _ = writeln!(
                        out,
                        "  {b_mark} {}  [{}]  ({})",
                        blocker.title, blocker.id, live_tag
                    );
                }
                None => {
                    let _ = writeln!(out, "  {}  {}", style.red(bid), style.dim("(missing)"));
                }
            }
        }
    }

    if !item.extra.is_empty() {
        let _ = writeln!(out, "{}", style.dim("Extra:"));
        for (k, v) in &item.extra {
            let _ = writeln!(out, "  {k}: {v}");
        }
    }

    if !item.body.is_empty() {
        let _ = writeln!(out, "\n{}", style.bold("Description"));
        for line in item.body.lines() {
            let _ = writeln!(out, "  {line}");
        }
    }

    if !item.attachments.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            style.bold(&format!("Attachments ({})", item.attachments.len()))
        );
        for (idx, att) in item.attachments.iter().enumerate() {
            let kind_tag = match att.kind {
                AttachmentKind::File => "file",
                AttachmentKind::Link => "link",
            };
            let _ = writeln!(
                out,
                "  {}. [{}] {}  {}",
                idx + 1,
                kind_tag,
                att.title,
                style.dim(&att.target)
            );
        }
    }

    if !item.notes.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            style.bold(&format!("Log ({})", item.notes.len()))
        );
        for note in &item.notes {
            let who = if note.by.is_empty() {
                String::new()
            } else {
                format!(" {}", note.by)
            };
            let _ = writeln!(
                out,
                "  {}  {}",
                style.dim(&format!("{}{who}", short_timestamp(&note.at))),
                note.text.replace('\n', "\n    ")
            );
        }
    }

    let mut stamps = Vec::new();
    if !item.created.is_empty() {
        stamps.push(format!(
            "created {} by {}",
            short_timestamp(&item.created),
            item.created_by
        ));
    }
    if !item.updated.is_empty() {
        stamps.push(format!(
            "updated {} by {}",
            short_timestamp(&item.updated),
            item.updated_by
        ));
    }
    if let Some(ref c) = item.closed {
        stamps.push(format!("closed {}", short_timestamp(c)));
    }
    if !stamps.is_empty() {
        let _ = writeln!(out, "\n{}", style.dim(&stamps.join("  •  ")));
    }

    out
}

/// Render git audit log with plane badges (`tasks` / `kb`).
pub fn render_history(commits: &[Commit], show_ids: bool, style: &Style) -> String {
    if commits.is_empty() {
        return format!("{}\n", style.dim("No history commits found."));
    }
    let mut out = String::new();
    for c in commits {
        let rev_disp = if show_ids {
            c.rev.as_str()
        } else {
            &c.rev[..7.min(c.rev.len())]
        };
        let plane_badge = match c.plane.as_str() {
            "tasks" => style.cyan("tasks"),
            "kb" => style.magenta("kb   "),
            other => style.dim(&pad_display(other, 5)),
        };
        let paths_tail = if show_ids && !c.paths.is_empty() {
            let keys: Vec<&str> = c.paths.keys().map(String::as_str).collect();
            format!("  {}", style.dim(&format!("[{}]", keys.join(", "))))
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "{}  {}  {}  {}  {}{}",
            style.yellow(rev_disp),
            plane_badge,
            style.dim(&short_timestamp(&c.at)),
            style.dim(&pad_display(&c.actor, 10)),
            c.summary,
            paths_tail
        );
    }
    out
}

/// Render configured types, statuses, marks, and templates (`bn types`).
pub fn render_types(config: &Config, templates: &[String], style: &Style) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {}",
        style.bold("Configured Types"),
        style.dim(&format!("(default: {})", config.default_type))
    );
    for t in &config.types {
        let mark = if t.mark.is_empty() { " " } else { &t.mark };
        let statuses = t
            .statuses
            .iter()
            .map(|(name, st)| format!("{name}→{st}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut extras = vec![
            format!("role={}", t.role.as_str()),
            format!("date={}", t.date.as_str()),
        ];
        if t.passes {
            extras.push("passes=true".to_string());
        }
        if let Some(ref tpl) = t.template {
            extras.push(format!("template={tpl}"));
        }
        let _ = writeln!(
            out,
            "  {}  {}  {}  {}",
            style.bold_cyan(mark),
            style.bold(&pad_display(&t.name, 12)),
            style.dim(&extras.join(", ")),
            statuses
        );
    }

    if !templates.is_empty() {
        let _ = writeln!(out, "\n{}", style.bold("Templates"));
        for tpl in templates {
            let _ = writeln!(out, "  /{tpl}");
        }
    }

    let _ = writeln!(out, "\n{}", style.bold("Legend"));
    for (mark, desc) in config.legend() {
        let _ = writeln!(out, "  {}  {}", style.bold(&mark), style.dim(&desc));
    }

    out
}

/// Render a single-page dynamic reference of EVERY state, type, glyph, color, and KB status
/// across both planes, generated directly from `config.yaml` and the core enums (`bn legend`).
pub fn render_legend(
    config: &Config,
    templates: &[String],
    scopes: &[ScopeSummary],
    using_default_config: bool,
    style: &Style,
) -> String {
    let mut out = String::new();
    let cfg_note = if using_default_config {
        "default config (no notebook initialized here)"
    } else {
        "generated from config.yaml"
    };
    let _ = writeln!(
        out,
        "{}  {}\n",
        style.bold("bn v2 Legend & Reference"),
        style.dim(&format!("({cfg_note})"))
    );

    // 1. Unified Lifecycle Glyphs (Plane 1 + Plane 2 side-by-side, derived from config + enums)
    let default_spec = config.type_or_fallback(&config.default_type);
    let shared_label = |st: State, doc: DocStatus| -> String {
        let task_word = default_spec.status_for(st).unwrap_or(doc.as_str());
        let doc_word = doc.as_str();
        if task_word == doc_word {
            task_word.to_string()
        } else {
            format!("{task_word} / {doc_word}")
        }
    };

    let _ = writeln!(out, "{}", style.bold("Lifecycle Glyphs (shared across Tasks & KB)"));
    let _ = writeln!(
        out,
        "  {}  {}  {}  {}",
        style.dim(&pad_display("Glyph", 6)),
        style.dim(&pad_display("Tasks & KB Docs", 22)),
        style.dim(&pad_display("KB Sources", 18)),
        style.dim("Color")
    );

    let lifecycle_rows: Vec<(String, String, &str, &str)> = vec![
        (
            style.dim(State::Open.mark()),
            shared_label(State::Open, DocStatus::Todo),
            ReadingStatus::Unread.as_str(),
            "dim",
        ),
        (
            style.bold_cyan(State::Active.mark()),
            shared_label(State::Active, DocStatus::Active),
            ReadingStatus::Reading.as_str(),
            "cyan",
        ),
        (
            style.yellow(State::Waiting.mark()),
            shared_label(State::Waiting, DocStatus::Waiting),
            "—",
            "yellow",
        ),
        (
            style.green(State::Done.mark()),
            shared_label(State::Done, DocStatus::Done),
            ReadingStatus::Read.as_str(),
            "green",
        ),
        (
            style.dim(State::Dropped.mark()),
            shared_label(State::Dropped, DocStatus::Archived),
            ReadingStatus::Archived.as_str(),
            "dim",
        ),
        (
            style.dim(PLAIN_NOTE_MARK),
            "note (no status)".to_string(),
            "—",
            "dim",
        ),
    ];
    for (glyph, work, src, color_name) in lifecycle_rows {
        let _ = writeln!(
            out,
            "  {glyph}       {}  {}  {}",
            pad_display(&work, 22),
            pad_display(src, 18),
            style.dim(color_name)
        );
    }

    // 2. Plane 1 Types & Statuses (dynamically read from config.yaml — showing ONLY glyphs that actually render!)
    let _ = writeln!(
        out,
        "\n{}  {}",
        style.bold("Plane 1 — Configured Types"),
        style.dim(&format!("(default: {})", config.default_type))
    );
    let type_rows: Vec<(_, String)> = config
        .types
        .iter()
        .map(|t| {
            let mut meta = vec![
                format!("role={}", t.role.as_str()),
                format!("date={}", t.date.as_str()),
            ];
            if t.passes {
                meta.push("passes=true".to_string());
            }
            if let Some(ref tpl) = t.template {
                meta.push(format!("template=/{tpl}"));
            }
            (t, meta.join(", "))
        })
        .collect();
    let name_w = type_rows
        .iter()
        .map(|(t, _)| t.name.width())
        .max()
        .unwrap_or(9)
        .max(9);
    let meta_w = type_rows
        .iter()
        .map(|(_, m)| m.width())
        .max()
        .unwrap_or(20);
    for (t, meta_str) in &type_rows {
        let mark_cell = if t.mark.is_empty() {
            style.dim("—")
        } else {
            style.bold_cyan(&t.mark)
        };
        let is_container =
            matches!(t.role, crate::tasks::config::Role::Group | crate::tasks::config::Role::Track);
        let statuses = if !t.mark.is_empty() {
            // Live statuses share the explicit type mark (`◆`, `◷`); closed statuses show `✓`/`×`.
            let mut live_names: Vec<&str> = Vec::new();
            let mut closed_parts: Vec<String> = Vec::new();
            for (name, st) in &t.statuses {
                if st.is_closed() {
                    closed_parts.push(format!("{name} ({})", style.state_mark(*st, st.mark())));
                } else {
                    live_names.push(name.as_str());
                }
            }
            let mut parts: Vec<String> = Vec::new();
            if !live_names.is_empty() {
                parts.push(format!(
                    "{} ({})",
                    live_names.join(", "),
                    style.bold_cyan(&t.mark)
                ));
            }
            parts.extend(closed_parts);
            parts.join(", ")
        } else if is_container {
            // Non-terminal containers omit glyphs while live; closed statuses show `✓`/`×`.
            t.statuses
                .iter()
                .map(|(name, st)| {
                    if st.is_closed() {
                        format!("{name} ({})", style.state_mark(*st, st.mark()))
                    } else {
                        name.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            // Standard items render each status's own lifecycle glyph.
            t.statuses
                .iter()
                .map(|(name, st)| format!("{name} ({})", style.state_mark(*st, st.mark())))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            out,
            "  {mark_cell}  {}  {}  {}",
            style.bold(&pad_display(&t.name, name_w)),
            style.dim(&pad_display(meta_str, meta_w)),
            statuses
        );
    }
    if !templates.is_empty() {
        let tpls = templates
            .iter()
            .map(|t| format!("/{t}"))
            .collect::<Vec<_>>()
            .join("  ");
        let _ = writeln!(out, "  {}  {tpls}", style.dim("Templates:"));
    }

    // 3. Signals, Indicators & Color Semantics
    let _ = writeln!(out, "\n{}", style.bold("Signals, Indicators & Color"));
    let _ = writeln!(
        out,
        "  {} {}   {} {}   {} {}   {} {}   {} {}   {} {}",
        style.bold_yellow("★"),
        "focus",
        style.bold_red("!"),
        "high",
        style.dim("↓"),
        "low",
        style.bold_red("⊘"),
        "blocked (blocked_by)",
        style.magenta("≡"),
        "KB link",
        style.dim("↻"),
        "repeats"
    );
    let swatches: Vec<String> = COLORS
        .iter()
        .map(|c| style.bold_named(Some(c), c))
        .collect();
    let _ = writeln!(out, "  {}  {}", style.dim("Area colors:"), swatches.join("  "));
    let _ = writeln!(
        out,
        "  {}  {}",
        style.dim("How color is used:"),
        "Area color tints non-terminal containers (areas & projects) and leaf type marks (◆, ◷)."
    );
    let _ = writeln!(
        out,
        "                      {}",
        style.dim("Semantic colors (1:1 across Tasks & KB): cyan=active/reading/today,")
    );
    let _ = writeln!(
        out,
        "                      {}",
        style.dim("yellow=waiting/focus, red=high/overdue/blocked, green=done/read, magenta=KB link/scope.")
    );

    // 4. Plane 2 Knowledge Base (dynamically from enums + live scopes)
    let _ = writeln!(out, "\n{}", style.bold("Plane 2 — Knowledge Base"));
    let doc_states: Vec<String> = DocStatus::ALL
        .iter()
        .map(|s| {
            let styled_mark = match s {
                DocStatus::Active => style.bold_cyan(s.mark()),
                DocStatus::Waiting => style.yellow(s.mark()),
                DocStatus::Done => style.green(s.mark()),
                DocStatus::Todo | DocStatus::Archived => style.dim(s.mark()),
            };
            format!("{styled_mark} {}", s.as_str())
        })
        .chain(std::iter::once(format!(
            "{} note (none)",
            style.dim(PLAIN_NOTE_MARK)
        )))
        .collect();
    let read_states: Vec<String> = ReadingStatus::ALL
        .iter()
        .map(|s| {
            let styled_mark = match s {
                ReadingStatus::Reading => style.bold_cyan(s.mark()),
                ReadingStatus::Read => style.green(s.mark()),
                ReadingStatus::Unread | ReadingStatus::Archived => style.dim(s.mark()),
            };
            format!("{styled_mark} {}", s.as_str())
        })
        .collect();
    let src_kinds: Vec<&str> = SourceKind::ALL.iter().map(|k| k.as_str()).collect();
    let _ = writeln!(
        out,
        "  {}  {}",
        style.dim(&pad_display("Doc statuses:", 17)),
        doc_states.join("   ")
    );
    let _ = writeln!(
        out,
        "  {}  {}",
        style.dim(&pad_display("Reading statuses:", 17)),
        read_states.join("   ")
    );
    let _ = writeln!(
        out,
        "  {}  {}",
        style.dim(&pad_display("Source kinds:", 17)),
        src_kinds.join("  ·  ")
    );
    if !scopes.is_empty() {
        let scope_names: Vec<&str> = scopes.iter().map(|s| s.scope.as_str()).collect();
        let _ = writeln!(
            out,
            "  {}  {}",
            style.dim(&pad_display("Active scopes:", 17)),
            style.magenta(&scope_names.join("  ·  "))
        );
    }

    out
}

/// Render cross-plane `bn doctor` report.
pub fn render_doctor(report: &DoctorReport, style: &Style) -> String {
    if report.is_clean() {
        return format!(
            "{} Everything looks clean (Plane 1, Plane 2, and cross-plane links).\n",
            style.green("✓")
        );
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{}",
        style.bold_red(&format!(
            "Found {} problem(s):",
            report.total_count()
        ))
    );

    if !report.task_problems.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            style.bold(&format!(
                "Plane 1 — Tasks ({})",
                report.task_problems.len()
            ))
        );
        for p in &report.task_problems {
            let loc = p
                .path
                .as_deref()
                .or(p.id.as_deref())
                .unwrap_or("notebook");
            let _ = writeln!(out, "  {}  {}", style.yellow(loc), p.message);
        }
    }

    if !report.kb_problems.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            style.bold(&format!(
                "Plane 2 — Knowledge Base ({})",
                report.kb_problems.len()
            ))
        );
        for p in &report.kb_problems {
            let loc = p.path.as_deref().unwrap_or("kb");
            let _ = writeln!(out, "  {}  {}", style.yellow(loc), p.message);
        }
    }

    if !report.bridge_problems.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            style.bold(&format!(
                "Cross-Plane Links ({})",
                report.bridge_problems.len()
            ))
        );
        for p in &report.bridge_problems {
            let _ = writeln!(
                out,
                "  {}  {}  {}",
                style.yellow(&p.task_id),
                style.magenta(&p.kb_ref),
                p.message
            );
        }
    }

    out
}

// ============================================================================
// Plane 2 (KB) Renderers
// ============================================================================

/// Render a vertically aligned list of KB entries (`bn kb ls`).
pub fn render_kb_list(entries: &[KbEntry], show_ids: bool, style: &Style) -> String {
    if entries.is_empty() {
        return format!("{}\n", style.dim("No matching KB entries."));
    }

    let line_width = layout_width();
    const STATUS_W: usize = 10; // fits `◌ archived` (10 cells) without truncation

    // Measure kind column across all entries so Doc and Source titles align vertically.
    let kind_w = entries
        .iter()
        .map(|e| match e {
            KbEntry::Doc(d) => d.kind.as_deref().unwrap_or("").width(),
            KbEntry::Source(s) => s.kind.as_str().width(),
        })
        .max()
        .unwrap_or(0)
        .clamp(5, if line_width >= 100 { 10 } else { 8 });

    // Scale auxiliary right-column caps to terminal width so titles stay readable even at 80 cols.
    let max_doc_path = (line_width * 36 / 100).clamp(22, 38);
    let doc_path_w = entries
        .iter()
        .filter_map(|e| match e {
            KbEntry::Doc(d) => Some(d.path.width()),
            KbEntry::Source(_) => None,
        })
        .max()
        .unwrap_or(0)
        .min(max_doc_path);

    let max_byline = if line_width >= 100 { 18 } else { 14 };
    let src_byline_w = entries
        .iter()
        .filter_map(|e| match e {
            KbEntry::Source(s) => Some(s.byline().width()),
            KbEntry::Doc(_) => None,
        })
        .max()
        .unwrap_or(0)
        .min(max_byline);

    let max_topics = if line_width >= 100 { 26 } else { 18 };
    let src_topics_w = entries
        .iter()
        .filter_map(|e| match e {
            KbEntry::Source(s) => {
                let t = if s.topics.is_empty() {
                    "(unfiled)".to_string()
                } else {
                    s.topics.join(", ")
                };
                Some(t.width())
            }
            KbEntry::Doc(_) => None,
        })
        .max()
        .unwrap_or(0)
        .min(max_topics);

    let src_slug_w = if show_ids {
        entries
            .iter()
            .filter_map(|e| match e {
                KbEntry::Source(s) => Some(s.slug.width()),
                KbEntry::Doc(_) => None,
            })
            .max()
            .unwrap_or(0)
            .min(24)
    } else {
        0
    };

    let left_prefix_w = STATUS_W + 1 + kind_w + 2;

    let doc_count = entries
        .iter()
        .filter(|e| matches!(e, KbEntry::Doc(_)))
        .count();
    let src_count = entries.len() - doc_count;
    let show_headers = doc_count > 0 && src_count > 0;

    let mut out = String::new();
    let mut prev_was_doc: Option<bool> = None;

    for entry in entries {
        let is_doc = matches!(entry, KbEntry::Doc(_));
        if prev_was_doc != Some(is_doc) {
            if prev_was_doc.is_some() {
                out.push('\n');
            }
            if show_headers {
                if is_doc {
                    let _ = writeln!(out, "{}", style.bold(&format!("Notes & Docs ({doc_count})")));
                } else {
                    let _ = writeln!(out, "{}", style.bold(&format!("Sources ({src_count})")));
                }
            }
            prev_was_doc = Some(is_doc);
        }

        match entry {
            KbEntry::Doc(d) => {
                let (glyph, label) = match d.status {
                    Some(st) => (st.mark(), st.as_str()),
                    None => (PLAIN_NOTE_MARK, "note"),
                };
                let status_plain = pad_display(
                    &truncate_display(&format!("{glyph} {label}"), STATUS_W),
                    STATUS_W,
                );
                let status_styled = match d.status {
                    Some(DocStatus::Active) => style.bold_cyan(&status_plain),
                    Some(DocStatus::Todo) => style.dim(&status_plain),
                    Some(DocStatus::Waiting) => style.yellow(&status_plain),
                    Some(DocStatus::Done) => style.green(&status_plain),
                    Some(DocStatus::Archived) | None => style.dim(&status_plain),
                };

                let kind_raw = truncate_display(d.kind.as_deref().unwrap_or(""), kind_w);
                let kind_pad = pad_display(&kind_raw, kind_w);
                let kind_styled = if kind_raw.is_empty() {
                    kind_pad
                } else {
                    style.dim(&kind_pad)
                };

                let path_trunc = truncate_display(&d.path, doc_path_w);
                let row_right_w = path_trunc.width();
                // Allow a longer title when this row's actual path is shorter than the column max.
                let title_budget = line_width
                    .saturating_sub(left_prefix_w + row_right_w + 2)
                    .max(18);
                let title_plain = truncate_display(&d.title, title_budget);
                let title_w = title_plain.width();
                let gap = line_width
                    .saturating_sub(left_prefix_w + title_w + row_right_w)
                    .max(2);

                let title_styled = match d.status {
                    Some(DocStatus::Active) => style.bold(&title_plain),
                    Some(DocStatus::Archived) => style.dim(&title_plain),
                    _ => title_plain,
                };

                let _ = writeln!(
                    out,
                    "{status_styled} {kind_styled}  {title_styled}{}{}",
                    " ".repeat(gap),
                    style.dim(&path_trunc)
                );
            }
            KbEntry::Source(s) => {
                let status_plain = pad_display(
                    &truncate_display(&format!("{} {}", s.status.mark(), s.status.as_str()), STATUS_W),
                    STATUS_W,
                );
                let status_styled = match s.status {
                    ReadingStatus::Reading => style.bold_cyan(&status_plain),
                    ReadingStatus::Unread | ReadingStatus::Archived => style.dim(&status_plain),
                    ReadingStatus::Read => style.green(&status_plain),
                };

                let kind_pad = pad_display(&truncate_display(s.kind.as_str(), kind_w), kind_w);
                let kind_styled = style.dim(&kind_pad);

                let mut right_w = src_byline_w + 2 + src_topics_w;
                if src_slug_w > 0 {
                    right_w += 2 + src_slug_w;
                }
                let title_budget = line_width
                    .saturating_sub(left_prefix_w + right_w + 2)
                    .max(18);
                let title_plain = truncate_display(&s.title, title_budget);
                let title_w = title_plain.width();
                let title_styled = match s.status {
                    ReadingStatus::Reading => style.bold(&title_plain),
                    ReadingStatus::Archived => style.dim(&title_plain),
                    _ => title_plain,
                };
                let gap = line_width
                    .saturating_sub(left_prefix_w + title_w + right_w)
                    .max(2);

                let byline_trunc = truncate_display(&s.byline(), src_byline_w);
                let byline_styled = style.dim(&pad_display(&byline_trunc, src_byline_w));

                let topics_raw = if s.topics.is_empty() {
                    "(unfiled)".to_string()
                } else {
                    s.topics.join(", ")
                };
                let topics_trunc = truncate_display(&topics_raw, src_topics_w);
                let topics_pad = pad_display(&topics_trunc, src_topics_w);
                let topics_styled = if s.topics.is_empty() {
                    style.dim(&topics_pad)
                } else {
                    style.magenta(&topics_pad)
                };

                let slug_tail = if src_slug_w > 0 {
                    let st = truncate_display(&s.slug, src_slug_w);
                    format!("  {}", style.dim(&pad_display(&st, src_slug_w)))
                } else {
                    String::new()
                };

                let line = format!(
                    "{status_styled} {kind_styled}  {title_styled}{}{byline_styled}  {topics_styled}{slug_tail}",
                    " ".repeat(gap)
                );
                let _ = writeln!(out, "{}", line.trim_end());
            }
        }
    }
    let _ = writeln!(out, "\n{}", format_kb_footer(style));
    out
}

/// Render KB scopes summary (`bn kb ls --scopes`).
pub fn render_kb_scopes(scopes: &[ScopeSummary], style: &Style) -> String {
    if scopes.is_empty() {
        return format!("{}\n", style.dim("No KB scopes yet."));
    }
    let scope_w = scopes
        .iter()
        .map(|s| s.scope.width())
        .max()
        .unwrap_or(10)
        .clamp(12, 32);

    let mut out = String::new();
    let _ = writeln!(out, "{}", style.bold("KB Scopes"));
    for sc in scopes {
        let name = pad_display(&truncate_display(&sc.scope, scope_w), scope_w);
        let doc_word = if sc.doc_count == 1 { "doc " } else { "docs" };
        let docs_col = left_pad_display(&format!("{} {doc_word}", sc.doc_count), 8);
        let act_raw = left_pad_display(&format!("{} active", sc.active_count), 9);
        let act_styled = if sc.active_count > 0 {
            style.cyan(&act_raw)
        } else {
            style.dim(&act_raw)
        };
        let src_word = if sc.source_count == 1 {
            "source "
        } else {
            "sources"
        };
        let src_col = left_pad_display(&format!("{} {src_word}", sc.source_count), 11);
        let _ = writeln!(
            out,
            "  {}  {}  {}  {}",
            style.bold(&name),
            docs_col,
            act_styled,
            style.dim(&src_col)
        );
    }
    out
}

/// Render KB full-text search results (`bn kb search`).
pub fn render_kb_search(hits: &[SearchHit], show_ids: bool, style: &Style) -> String {
    if hits.is_empty() {
        return format!("{}\n", style.dim("No search matches."));
    }
    let line_width = layout_width();
    const BADGE_W: usize = 9;
    let path_w = hits
        .iter()
        .map(|h| h.path.width())
        .max()
        .unwrap_or(0)
        .min(34);

    let mut out = String::new();
    for (idx, hit) in hits.iter().enumerate() {
        let rank = format!("{:>2}.", idx + 1);
        let raw_badge = if hit.entry_type == "source" {
            hit.kind.clone()
        } else if let Some(ref st) = hit.status {
            st.clone()
        } else {
            "note".to_string()
        };
        let badge_pad = pad_display(&truncate_display(&raw_badge, BADGE_W), BADGE_W);
        let kind_badge = if hit.entry_type == "source" {
            style.magenta(&badge_pad)
        } else if hit.status.is_some() {
            style.cyan(&badge_pad)
        } else {
            style.dim(&badge_pad)
        };

        let ft_plain = if hit.matched_full_text { " [full-text]" } else { "" };
        if show_ids {
            let id_tail = format!("{}  [{}]", hit.path, hit.slug);
            let _ = writeln!(
                out,
                "{}  {}  {}{}  {}",
                style.dim(&rank),
                kind_badge,
                style.bold(&hit.title),
                style.dim(ft_plain),
                style.dim(&id_tail)
            );
        } else {
            let left_w = 3 + 2 + BADGE_W + 2;
            let title_budget = line_width
                .saturating_sub(left_w + ft_plain.width() + path_w + 2)
                .max(16);
            let title_plain = truncate_display(&hit.title, title_budget);
            let gap = line_width
                .saturating_sub(left_w + title_plain.width() + ft_plain.width() + path_w)
                .max(2);
            let path_aligned = left_pad_display(&truncate_display(&hit.path, path_w), path_w);

            let _ = writeln!(
                out,
                "{}  {}  {}{}{}{}",
                style.dim(&rank),
                kind_badge,
                style.bold(&title_plain),
                style.dim(ft_plain),
                " ".repeat(gap),
                style.dim(&path_aligned)
            );
        }
        if !hit.snippet.trim().is_empty() {
            let clean_snip = hit.snippet.replace(['\r', '\n'], " ");
            let snip_trunc = truncate_display(clean_snip.trim(), line_width.saturating_sub(5));
            let _ = writeln!(out, "     {}", style.dim(&snip_trunc));
        }
    }
    out
}

/// Render detailed KB entry (`bn kb show`).
pub fn render_kb_show(
    entry: &KbEntry,
    outgoing: &[(String, Option<KbEntry>)],
    backlinks: &[KbEntry],
    tasks: &[ItemView],
    extracted: Option<&str>,
    style: &Style,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{}  {}",
        style.bold(entry.title()),
        style.dim(entry.path())
    );

    match entry {
        KbEntry::Source(s) => {
            let _ = writeln!(
                out,
                "{}  {}  •  reading: {}",
                style.dim("Source:   "),
                s.kind,
                s.status
            );
            if !s.authors.is_empty() {
                let _ = writeln!(
                    out,
                    "{}  {}",
                    style.dim("Authors:  "),
                    s.authors.join("; ")
                );
            }
            let mut pub_bits = Vec::new();
            if let Some(y) = s.year {
                pub_bits.push(y.to_string());
            }
            if let Some(ref v) = s.venue {
                pub_bits.push(v.clone());
            }
            if !pub_bits.is_empty() {
                let _ = writeln!(
                    out,
                    "{}  {}",
                    style.dim("Venue:    "),
                    pub_bits.join(" • ")
                );
            }
            if let Some(ref url) = s.url {
                let _ = writeln!(out, "{}  {url}", style.dim("URL:      "));
            }
            if let Some(ref arxiv) = s.arxiv {
                let _ = writeln!(out, "{}  {arxiv}", style.dim("arXiv:    "));
            }
            if let Some(ref doi) = s.doi {
                let _ = writeln!(out, "{}  {doi}", style.dim("DOI:      "));
            }
            if let Some(ref f) = s.file {
                let _ = writeln!(out, "{}  {f}", style.dim("File:     "));
            }
            if !s.topics.is_empty() {
                let _ = writeln!(
                    out,
                    "{}  {}",
                    style.dim("Topics:   "),
                    style.magenta(&s.topics.join(", "))
                );
            }
            if !s.tags.is_empty() {
                let tags_str = s
                    .tags
                    .iter()
                    .map(|t| format!("#{t}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let _ = writeln!(out, "{}  {tags_str}", style.dim("Tags:     "));
            }
        }
        KbEntry::Doc(d) => {
            if !d.scope.is_empty() {
                let _ = writeln!(
                    out,
                    "{}  {}",
                    style.dim("Scope:    "),
                    style.magenta(&d.scope)
                );
            }
            if let Some(st) = d.status {
                let _ = writeln!(out, "{}  {st}", style.dim("Status:   "));
            }
            if let Some(ref k) = d.kind {
                let _ = writeln!(out, "{}  {k}", style.dim("Kind:     "));
            }
            if let Some(ref r) = d.repo {
                let _ = writeln!(out, "{}  {r}", style.dim("Repo:     "));
            }
            if !d.topics.is_empty() {
                let _ = writeln!(
                    out,
                    "{}  {}",
                    style.dim("Topics:   "),
                    d.topics.join(", ")
                );
            }
            if !d.tags.is_empty() {
                let tags_str = d
                    .tags
                    .iter()
                    .map(|t| format!("#{t}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let _ = writeln!(out, "{}  {tags_str}", style.dim("Tags:     "));
            }
        }
    }

    if !outgoing.is_empty() {
        let _ = writeln!(out, "\n{}", style.bold("Links"));
        for (raw, resolved) in outgoing {
            match resolved {
                Some(target) => {
                    let _ = writeln!(
                        out,
                        "  → {}  {}",
                        target.title(),
                        style.dim(target.path())
                    );
                }
                None => {
                    let _ = writeln!(
                        out,
                        "  → [[{raw}]]  {}",
                        style.yellow("(unresolved)")
                    );
                }
            }
        }
    }

    if !backlinks.is_empty() {
        let _ = writeln!(out, "\n{}", style.bold("Backlinks"));
        for bl in backlinks {
            let _ = writeln!(out, "  ← {}  {}", bl.title(), style.dim(bl.path()));
        }
    }

    if !tasks.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            style.bold(&format!("Linked Tasks ({})", tasks.len()))
        );
        for t in tasks {
            let star = if t.focus {
                format!("{} ", style.bold_yellow("★"))
            } else {
                String::new()
            };
            let when = t
                .when
                .as_deref()
                .map(|w| format!("  {}", style.dim(w)))
                .unwrap_or_default();
            let blocked = if t.is_blocked {
                format!("  {}", style.yellow("⊘"))
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "  {} {star}{}  {}{when}{blocked}  {}",
                style.state_mark(t.state, &t.mark),
                t.title,
                style.dim(&format!("[{}]", t.status)),
                style.dim(&format!("[{}]", t.id))
            );
        }
    }

    if let Some(ext_text) = extracted {
        let _ = writeln!(out, "\n{}", style.bold("Extracted Text"));
        let _ = writeln!(out, "{ext_text}");
    } else if !entry.body().trim().is_empty() {
        let _ = writeln!(out, "\n{}", style.bold("Notes"));
        let _ = writeln!(out, "{}", entry.body().trim());
    }

    out
}

fn short_timestamp(ts: &str) -> String {
    if ts.get(..16).is_some_and(str::is_ascii) && ts.as_bytes().get(10) == Some(&b'T') {
        format!("{} {}", &ts[..10], &ts[11..16])
    } else {
        ts.to_string()
    }
}

fn looks_like_uri_scheme(s: &str) -> Option<&str> {
    let (scheme, rest) = s.split_once(':')?;
    if scheme.is_empty() {
        return None;
    }
    let bytes = scheme.as_bytes();
    if !bytes[0].is_ascii_alphabetic()
        || !bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    // Allow Windows drive letters like `C:\...` or `C:/...`.
    if scheme.len() == 1 && (rest.starts_with('\\') || rest.starts_with('/')) {
        return None;
    }
    Some(scheme)
}

/// Validate a target string before handing it to the OS native opener.
pub fn validate_open_target(target: &str) -> Result<String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(BnError::invalid("cannot open empty target"));
    }
    if trimmed.starts_with('-') {
        return Err(BnError::invalid(format!(
            "refusing to open target starting with '-': “{trimmed}”"
        )));
    }
    if trimmed.contains("://") {
        let low = trimmed.to_ascii_lowercase();
        if !low.starts_with("http://") && !low.starts_with("https://") {
            return Err(BnError::invalid(format!(
                "refusing to open non-HTTP(S) URL “{trimmed}”"
            )));
        }
        return Ok(trimmed.to_string());
    }
    if let Some(scheme) = looks_like_uri_scheme(trimmed) {
        let low = scheme.to_ascii_lowercase();
        let always_unsafe = matches!(low.as_str(), "file" | "javascript" | "data" | "mailto");
        if always_unsafe || !Path::new(trimmed).exists() {
            return Err(BnError::invalid(format!(
                "refusing to open non-HTTP(S) URI “{trimmed}”"
            )));
        }
    }
    Ok(trimmed.to_string())
}

// ============================================================================
// External Editor & OS Opener Helpers
// ============================================================================

/// Open a file path or URL using the platform's native opener (`open` on macOS, `xdg-open` on Linux).
pub fn open_natively(target: &str) -> Result<()> {
    let safe_target = validate_open_target(target)?;

    #[cfg(target_os = "macos")]
    let (prog, args): (&str, Vec<&str>) = ("open", vec![&safe_target]);

    #[cfg(target_os = "linux")]
    let (prog, args): (&str, Vec<&str>) = ("xdg-open", vec![&safe_target]);

    #[cfg(target_os = "windows")]
    let (prog, args): (&str, Vec<&str>) = {
        if safe_target.contains(['&', '|', '<', '>', '%', '^', '\n', '\r']) {
            return Err(BnError::invalid(
                "refusing to open target containing shell metacharacters",
            ));
        }
        ("rundll32", vec!["url.dll,FileProtocolHandler", &safe_target])
    };

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let (prog, args): (&str, Vec<&str>) = ("xdg-open", vec![&safe_target]);

    let status = Command::new(prog)
        .args(args)
        .status()
        .map_err(|e| BnError::io(format!("failed to launch `{prog}`: {e}")))?;
    if !status.success() {
        return Err(BnError::io(format!(
            "`{prog}` exited with status {status}"
        )));
    }
    Ok(())
}

/// Split an editor command string into executable + arguments with POSIX quote & escape awareness.
pub fn split_command_words(cmd: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            cur.push(chars.next().unwrap());
                        } else {
                            cur.push(ch);
                        }
                    } else {
                        return Err(BnError::invalid(format!(
                            "unterminated escape in editor command `{cmd}`"
                        )));
                    }
                } else {
                    cur.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                        in_token = true;
                    } else {
                        return Err(BnError::invalid(format!(
                            "trailing backslash in editor command `{cmd}`"
                        )));
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        words.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                c => {
                    cur.push(c);
                    in_token = true;
                }
            },
        }
    }

    if quote.is_some() {
        return Err(BnError::invalid(format!(
            "unterminated quote in editor command `{cmd}`"
        )));
    }
    if in_token {
        words.push(cur);
    }
    if words.is_empty() {
        return Err(BnError::invalid("editor command is empty"));
    }
    Ok(words)
}

/// Spawn `$VISUAL`, else `$EDITOR`, else `vi` on `path` and wait until it exits.
///
/// Refuses to launch the fallback interactive `vi` when stdin/stdout is not a terminal
/// (explicit `$VISUAL`/`$EDITOR` values are allowed for scripted wrappers and test harnesses).
pub fn spawn_editor(path: &Path) -> Result<()> {
    let explicit_editor = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });

    let editor = match explicit_editor {
        Some(cmd) => cmd,
        None => {
            if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                return Err(BnError::invalid(
                    "cannot launch default interactive editor `vi` without a terminal; set $VISUAL or $EDITOR",
                ));
            }
            "vi".to_string()
        }
    };

    let words = split_command_words(&editor)?;
    let prog = &words[0];
    let extra_args = &words[1..];

    let status = Command::new(prog)
        .args(extra_args)
        .arg(path)
        .status()
        .map_err(|e| BnError::io(format!("failed to launch editor `{editor}`: {e}")))?;
    if !status.success() {
        return Err(BnError::io(format!(
            "editor `{editor}` exited with status {status}"
        )));
    }
    Ok(())
}

/// Preserve an unsaved editor temp file on failure (with private permissions on Unix) and
/// annotate `err` with the recovery path while keeping the original [`BnError`] variant.
pub fn with_preserved_draft(err: BnError, tmp: tempfile::NamedTempFile) -> BnError {
    let suffix = match tmp.keep() {
        Ok((_, kept_path)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &kept_path,
                    std::fs::Permissions::from_mode(0o600),
                );
            }
            format!(" (your unsaved draft was preserved at {})", kept_path.display())
        }
        Err(_) => String::new(),
    };

    if suffix.is_empty() {
        return err;
    }

    match err {
        BnError::NotFound(m) => BnError::NotFound(format!("{m}{suffix}")),
        BnError::Ambiguous {
            message,
            candidates,
        } => BnError::Ambiguous {
            message: format!("{message}{suffix}"),
            candidates,
        },
        BnError::Invalid(m) => BnError::Invalid(format!("{m}{suffix}")),
        BnError::Conflict(m) => BnError::Conflict(format!("{m}{suffix}")),
        BnError::Git(m) => BnError::Git(format!("{m}{suffix}")),
        BnError::Io(m) => BnError::Io(format!("{m}{suffix}")),
        BnError::Kb(m) => BnError::Kb(format!("{m}{suffix}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::create_demo;
    use tempfile::TempDir;

    #[test]
    fn plain_style_emits_zero_ansi_codes() {
        let st = Style::plain();
        assert!(!st.bold("hello").contains('\x1b'));
        assert!(!st.bold_red("err").contains('\x1b'));
        assert!(!st.state_mark(State::Active, "=").contains('\x1b'));
    }

    #[test]
    fn truncate_and_pad_handle_unicode_cleanly() {
        assert_eq!(truncate_display("hello", 10), "hello");
        assert_eq!(truncate_display("hello world", 6), "hello…");
        assert_eq!(truncate_display("héllo wörld", 5), "héll…");
        assert_eq!(pad_display("hi", 5), "hi   ");
    }

    #[test]
    fn error_json_contains_error_and_candidates() {
        let err = BnError::not_found("missing item");
        let json_str = format_error_json(&err);
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["error"], "missing item");
        assert_eq!(parsed["candidates"], serde_json::json!([]));
    }

    #[test]
    fn bold_named_slate_uses_bright_black_without_dim_nesting() {
        let st = Style::colored();
        assert_eq!(st.bold_named(Some("slate"), "Archive"), "\x1b[1;90mArchive\x1b[0m");
        assert!(!st.bold_named(Some("slate"), "Archive").contains("\x1b[2m"));
    }

    #[test]
    fn validate_open_target_rejects_non_http_schemes_and_allows_local_paths() {
        assert!(validate_open_target("https://arxiv.org/abs/2503.14159").is_ok());
        assert!(validate_open_target("http://localhost:8080/doc").is_ok());
        assert!(validate_open_target("/tmp/paper.pdf").is_ok());
        assert!(validate_open_target(r"C:\Users\alice\paper.pdf").is_ok());
        assert!(validate_open_target("C:/Users/alice/paper.pdf").is_ok());

        for bad in [
            "",
            "   ",
            "-flag",
            "file:///etc/passwd",
            "file:/etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>x</h1>",
            "mailto:user@example.com",
            "ftp://example.com/file",
            "ssh:host",
        ] {
            assert!(
                validate_open_target(bad).is_err(),
                "expected validate_open_target to reject `{bad}`"
            );
        }
    }

    #[test]
    fn split_command_words_handles_quoted_paths_and_args() {
        let words = split_command_words(
            r#""/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code" --wait -c "set ft=markdown""#,
        )
        .unwrap();
        assert_eq!(
            words,
            vec![
                "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
                "--wait",
                "-c",
                "set ft=markdown",
            ]
        );

        let single = split_command_words("'/tmp/my editor/run.sh' --msg 'hello world'").unwrap();
        assert_eq!(single, vec!["/tmp/my editor/run.sh", "--msg", "hello world"]);

        let escaped = split_command_words(r"/tmp/my\ editor/run.sh --wait").unwrap();
        assert_eq!(escaped, vec!["/tmp/my editor/run.sh", "--wait"]);

        assert!(split_command_words(r#""unterminated"#).is_err());
        assert!(split_command_words("'unterminated").is_err());
        assert!(split_command_words("   ").is_err());
    }

    #[test]
    fn render_tree_respects_depth_with_explicit_root() {
        let tmp = TempDir::new().unwrap();
        let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
        let snap = bridge.notebook().snapshot().unwrap();
        let research = snap.place("Research").unwrap();
        let st = Style::plain();

        let d0 = render_tree(&snap, Some(&research.id), false, Some(0), false, &st);
        assert!(d0.contains("Research"));
        assert!(!d0.contains("Scify"), "depth 0 should only show root:\n{d0}");

        let d1 = render_tree(&snap, Some(&research.id), false, Some(1), false, &st);
        assert!(d1.contains("Research"));
        assert!(d1.contains("Scify"));
        assert!(
            !d1.contains("Focus on legibility thread"),
            "depth 1 should stop at direct children:\n{d1}"
        );
    }

    #[test]
    fn render_history_and_kb_search_honor_show_ids() {
        let st = Style::plain();
        let mut paths = BTreeMap::new();
        paths.insert("items/ab12.yaml".to_string(), (None, Some("sha".into())));
        let commit = Commit {
            rev: "0123456789abcdef0123456789abcdef01234567".into(),
            at: "2027-01-01T10:00:00Z".into(),
            actor: "alice".into(),
            summary: "Added task".into(),
            op: "add".into(),
            plane: "tasks".into(),
            undoes: None,
            paths,
        };
        let short_out = render_history(&[commit.clone()], false, &st);
        assert!(short_out.contains("0123456"));
        assert!(!short_out.contains("0123456789abcdef0123456789abcdef01234567"));
        let full_out = render_history(&[commit], true, &st);
        assert!(full_out.contains("0123456789abcdef0123456789abcdef01234567"));
        assert!(full_out.contains("items/ab12.yaml"));

        let hit = SearchHit {
            path: "very/deeply/nested/scope/hierarchy/experiment-notes-long-name.md".into(),
            slug: "experiment-notes-long-name".into(),
            title: "Long Experiment".into(),
            entry_type: "doc".into(),
            kind: "experiment".into(),
            status: Some("active".into()),
            topics: vec![],
            snippet: "matched text".into(),
            matched_full_text: false,
            score: -1.0,
        };
        let search_ids = render_kb_search(&[hit], true, &st);
        assert!(search_ids.contains("very/deeply/nested/scope/hierarchy/experiment-notes-long-name.md"));
        assert!(search_ids.contains("[experiment-notes-long-name]"));
    }

    #[test]
    fn renderers_produce_clean_output_on_demo_notebook() {
        let tmp = TempDir::new().unwrap();
        let mut bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
        let snap = bridge.notebook().snapshot().unwrap();
        let st = Style::plain();

        let agenda_txt = render_agenda(&snap, &snap.agenda(), true, false, &st);
        assert!(agenda_txt.contains("Focus"));
        assert!(agenda_txt.contains("Overdue"));
        assert!(!agenda_txt.contains('\x1b'));

        let tree_txt = render_tree(&snap, None, false, None, false, &st);
        assert!(tree_txt.contains("Research"));
        assert!(tree_txt.contains("├─") || tree_txt.contains("└─"));
        // IDs are hidden by default and shown when `show_ids = true`
        let sample_id = &snap.items().iter().find(|i| snap.is_live(i)).unwrap().id;
        assert!(!tree_txt.contains(sample_id));
        let tree_with_ids = render_tree(&snap, None, false, None, true, &st);
        assert!(tree_with_ids.contains(sample_id));

        let board_txt = render_board(&snap, &snap.board(), false, &st);
        assert!(board_txt.contains("TODO"));
        assert!(board_txt.contains("ACTIVE"));

        let today = snap.today();
        let cal = snap.calendar_month(today.year(), today.month());
        let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap();
        let last = dates::add_months(first, 1) - TimeDelta::days(1);
        let cal_txt = render_calendar(&snap, first, last, &cal, true, false, &st);
        assert!(cal_txt.contains("Su     Mo     Tu     We     Th     Fr     Sa"));

        let report = bridge.doctor().unwrap();
        let doc_txt = render_doctor(&report, &st);
        assert!(doc_txt.contains("Everything looks clean"));

        // Verify area color tints non-terminal containers (Research, Scify) and leaf type marks
        // (◆) without tinting leaf milestone titles.
        let colored = render_tree(&snap, None, false, None, false, &Style::colored());
        assert!(
            colored.contains("\x1b[34mResearch\x1b[0m"),
            "container area title should use area color"
        );
        assert!(
            colored.contains("\x1b[34mScify\x1b[0m"),
            "container project title should use area color"
        );
        assert!(
            colored.contains("\x1b[34m◆\x1b[0m"),
            "milestone glyph ◆ should use area color"
        );
        assert!(
            !colored.contains("\x1b[34mICML workshop abstract deadline\x1b[0m"),
            "leaf milestone title must NOT be tinted with area color"
        );

        // Verify dynamic legend reflects live config, all states, and KB statuses
        let cfg = bridge.notebook().config().unwrap();
        let tpls = bridge.notebook().template_names().unwrap();
        let scopes = bridge.vault_mut().scopes().unwrap();
        let legend_txt = render_legend(&cfg, &tpls, &scopes, false, &st);
        for needle in [
            "Lifecycle Glyphs",
            "Plane 1 — Configured Types",
            "area",
            "project",
            "task",
            "milestone",
            "event",
            "Plane 2 — Knowledge Base",
            "todo",
            "active",
            "waiting",
            "archived",
            "unread",
            "scify/legibility",
        ] {
            assert!(
                legend_txt.contains(needle),
                "legend missing `{needle}`:\n{legend_txt}"
            );
        }
    }
}
