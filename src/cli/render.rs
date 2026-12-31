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
use crate::kb::model::{KbEntry, ScopeSummary, SearchHit};
use crate::tasks::config::Config;
use crate::tasks::dates;
use crate::tasks::history::Commit;
use crate::tasks::model::{AttachmentKind, Item, Priority, State};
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

    pub fn state_mark(&self, state: State, mark: &str) -> String {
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
    100
}

// ============================================================================
// Plane 1 Renderers
// ============================================================================

/// Render the `bn` / `bn now` focus & upcoming agenda view.
pub fn render_agenda(
    snap: &Snapshot,
    agenda: &Agenda,
    include_undated: bool,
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
            let _ = writeln!(out, "  {}", format_item_row(snap, item, true, style));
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
    }

    out
}

fn format_item_row(snap: &Snapshot, item: &Item, show_path: bool, style: &Style) -> String {
    let state = snap.state(item);
    let mark = style.state_mark(state, &snap.mark(item));

    let mut badges = String::new();
    if item.focus {
        badges.push_str(&style.bold_yellow("★"));
        badges.push(' ');
    }
    if item.priority == Priority::High {
        badges.push_str(&style.bold_red("!"));
        badges.push(' ');
    }
    if snap.is_blocked(item) {
        badges.push_str(&style.yellow("⊘"));
        badges.push(' ');
    }

    let title = if state.is_closed() {
        style.dim(&item.title)
    } else if snap.is_place(item) {
        style.bold(&style.named(snap.color(item).as_deref(), &item.title))
    } else {
        item.title.clone()
    };

    let mut tail = Vec::new();
    if item.kb_ref.is_some() {
        tail.push(style.magenta("≡"));
    }
    let prog = snap.progress(&item.id);
    if prog.total > 0 {
        tail.push(style.dim(&format!("{}/{}", prog.done, prog.total)));
    }
    if let Some(when) = snap.when(item) {
        let styled_when = if snap.bucket(item) == Some(Bucket::Overdue) {
            style.red(&when)
        } else if snap.bucket(item) == Some(Bucket::Today) {
            style.cyan(&when)
        } else {
            style.dim(&when)
        };
        tail.push(styled_when);
    }
    if item.repeat.is_some() {
        tail.push(style.dim("↻"));
    }
    if !item.tags.is_empty() {
        let tags_str = item
            .tags
            .iter()
            .map(|t| format!("#{t}"))
            .collect::<Vec<_>>()
            .join(" ");
        tail.push(style.dim(&tags_str));
    }
    if show_path {
        let parents = snap.path_titles(&item.id);
        if !parents.is_empty() {
            tail.push(style.dim(&format!("@{}", parents.join("/"))));
        }
    }
    tail.push(style.dim(&format!("[{}]", item.id)));

    if tail.is_empty() {
        format!("{mark} {badges}{title}")
    } else {
        format!("{mark} {badges}{title}  {}", tail.join("  "))
    }
}

/// Render an indented hierarchical tree with box-drawing guides.
pub fn render_tree(
    snap: &Snapshot,
    root: Option<&str>,
    include_closed: bool,
    max_depth: Option<usize>,
    style: &Style,
) -> String {
    let mut out = String::new();

    if let Some(rid) = root {
        if let Some(root_item) = snap.get(rid) {
            let _ = writeln!(out, "{}", format_item_row(snap, root_item, false, style));
        }
    }

    let top_children: Vec<&Item> = snap
        .children(root)
        .into_iter()
        .filter(|i| include_closed || snap.is_live(i))
        .collect();

    if top_children.is_empty() && root.is_none() {
        let _ = writeln!(
            out,
            "{}",
            style.dim("Nothing here yet. Start with: bn add \"Projects /area\"")
        );
        return out;
    }

    render_tree_children(
        snap,
        &top_children,
        include_closed,
        max_depth,
        0,
        "",
        root.is_some(),
        style,
        &mut out,
    );

    out
}

#[allow(clippy::too_many_arguments)]
fn render_tree_children(
    snap: &Snapshot,
    children: &[&Item],
    include_closed: bool,
    max_depth: Option<usize>,
    depth: usize,
    prefix: &str,
    draw_branch_at_zero: bool,
    style: &Style,
    out: &mut String,
) {
    let len = children.len();
    for (idx, item) in children.iter().enumerate() {
        let is_last = idx + 1 == len;
        let (connector, child_prefix) = if depth == 0 && !draw_branch_at_zero {
            (String::new(), String::new())
        } else {
            let conn = if is_last { "└─ " } else { "├─ " };
            let next_pre = format!("{prefix}{}", if is_last { "   " } else { "│  " });
            (format!("{prefix}{}", style.dim(conn)), next_pre)
        };

        let _ = writeln!(
            out,
            "{connector}{}",
            format_item_row(snap, item, false, style)
        );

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
                render_tree_children(
                    snap,
                    &sub,
                    include_closed,
                    max_depth,
                    depth + 1,
                    &next_prefix,
                    true,
                    style,
                    out,
                );
            }
        }
    }
}

/// Render a flat filtered list of items.
pub fn render_list(snap: &Snapshot, items: &[&Item], style: &Style) -> String {
    if items.is_empty() {
        return format!("{}\n", style.dim("No matching items."));
    }
    let mut out = String::new();
    for item in items {
        let _ = writeln!(out, "{}", format_item_row(snap, item, true, style));
    }
    out
}

/// Render a clean multi-column terminal Kanban board.
pub fn render_board(snap: &Snapshot, cols: &[(String, Vec<&Item>)], style: &Style) -> String {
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

                    let mut meta_parts = vec![item.id.clone()];
                    if let Some(when) = snap.when(item) {
                        meta_parts.push(when);
                    }
                    if let Some(parent) = snap.parent(item) {
                        meta_parts.push(parent.title.clone());
                    }
                    if item.kb_ref.is_some() {
                        meta_parts.push("≡".to_string());
                    }
                    let meta_str = format!("  {}", meta_parts.join(" · "));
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

/// Render a Mon–Sun terminal calendar grid followed by the chronological schedule list.
pub fn render_calendar(
    snap: &Snapshot,
    start: NaiveDate,
    end: NaiveDate,
    entries: &BTreeMap<NaiveDate, Vec<CalendarEntry>>,
    is_month_grid: bool,
    style: &Style,
) -> String {
    let mut out = String::new();
    let today = snap.today();

    let title = if is_month_grid {
        format!("{} {}", start.format("%B"), start.year())
    } else {
        format!(
            "{} – {}",
            start.format("%b %-d, %Y"),
            end.format("%b %-d, %Y")
        )
    };
    let _ = writeln!(out, "{}", style.bold(&title));
    let _ = writeln!(
        out,
        "{}",
        style.dim("  Mo     Tu     We     Th     Fr     Sa     Su")
    );

    // Align grid start to Monday on or before `start`, and grid end to Sunday on or after `end`.
    let lead = i64::from(start.weekday().num_days_from_monday());
    let grid_start = start - TimeDelta::days(lead);
    let trail = 6 - i64::from(end.weekday().num_days_from_monday());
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
            let time_col = entry
                .time_label
                .as_deref()
                .map(|t| format!("{}  ", style.cyan(t)))
                .unwrap_or_default();
            let occ_badge = if entry.is_occurrence {
                format!(" {}", style.dim("↻"))
            } else {
                String::new()
            };
            let span_badge = entry
                .span_end
                .filter(|&se| se > *day)
                .map(|se| format!(" {}", style.dim(&format!("→ {}", se.format("%b %-d")))))
                .unwrap_or_default();
            let mark = style.state_mark(snap.state(item), &snap.mark(item));
            let star = if item.focus {
                format!("{} ", style.bold_yellow("★"))
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "  {mark} {time_col}{star}{}{occ_badge}{span_badge}  {}",
                item.title,
                style.dim(&format!("[{}]", item.id))
            );
        }
    }

    out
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
pub fn render_history(commits: &[Commit], style: &Style) -> String {
    if commits.is_empty() {
        return format!("{}\n", style.dim("No history commits found."));
    }
    let mut out = String::new();
    for c in commits {
        let short = &c.rev[..7.min(c.rev.len())];
        let plane_badge = match c.plane.as_str() {
            "tasks" => style.cyan("tasks"),
            "kb" => style.magenta("kb   "),
            other => style.dim(&pad_display(other, 5)),
        };
        let _ = writeln!(
            out,
            "{}  {}  {}  {}  {}",
            style.yellow(short),
            plane_badge,
            style.dim(&short_timestamp(&c.at)),
            style.dim(&pad_display(&c.actor, 10)),
            c.summary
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

/// Render a list of KB entries (`bn kb ls`).
pub fn render_kb_list(entries: &[KbEntry], style: &Style) -> String {
    if entries.is_empty() {
        return format!("{}\n", style.dim("No matching KB entries."));
    }
    let mut out = String::new();
    for entry in entries {
        match entry {
            KbEntry::Doc(d) => {
                let badge = match d.status {
                    Some(st) => {
                        let s = format!("[{st}]");
                        match st {
                            crate::kb::model::DocStatus::Active => style.bold_cyan(&s),
                            crate::kb::model::DocStatus::Planned => style.blue(&s),
                            crate::kb::model::DocStatus::Pending => style.yellow(&s),
                            crate::kb::model::DocStatus::Done => style.green(&s),
                            crate::kb::model::DocStatus::Parked => style.dim(&s),
                        }
                    }
                    None => style.dim("[note]"),
                };
                let kind = d
                    .kind
                    .as_deref()
                    .map(|k| format!(" {}", style.dim(&format!("({k})"))))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "{}  {}{kind}  {}",
                    badge,
                    style.bold(&d.title),
                    style.dim(&d.path)
                );
            }
            KbEntry::Source(s) => {
                let badge = match s.status {
                    crate::kb::model::ReadingStatus::Reading => {
                        style.bold_cyan(&format!("[{}]", s.status))
                    }
                    crate::kb::model::ReadingStatus::Unread
                    | crate::kb::model::ReadingStatus::Inbox => {
                        style.yellow(&format!("[{}]", s.status))
                    }
                    crate::kb::model::ReadingStatus::Read => {
                        style.green(&format!("[{}]", s.status))
                    }
                    crate::kb::model::ReadingStatus::Archived => {
                        style.dim(&format!("[{}]", s.status))
                    }
                };
                let topics = if s.topics.is_empty() {
                    style.dim("(unfiled)")
                } else {
                    style.magenta(&s.topics.join(", "))
                };
                let _ = writeln!(
                    out,
                    "{}  {}  {}  {}  {}",
                    badge,
                    s.title,
                    style.dim(&format!("({})", s.byline())),
                    topics,
                    style.dim(&s.slug)
                );
            }
        }
    }
    out
}

/// Render KB scopes summary (`bn kb ls --scopes`).
pub fn render_kb_scopes(scopes: &[ScopeSummary], style: &Style) -> String {
    if scopes.is_empty() {
        return format!("{}\n", style.dim("No KB scopes yet."));
    }
    let mut out = String::new();
    let _ = writeln!(out, "{}", style.bold("KB Scopes"));
    for sc in scopes {
        let active_str = if sc.active_count > 0 {
            style.cyan(&format!("{} active", sc.active_count))
        } else {
            style.dim("0 active")
        };
        let _ = writeln!(
            out,
            "  {}  {} docs ({})  •  {} sources",
            style.bold(&pad_display(&sc.scope, 26)),
            sc.doc_count,
            active_str,
            sc.source_count
        );
    }
    out
}

/// Render KB full-text search results (`bn kb search`).
pub fn render_kb_search(hits: &[SearchHit], style: &Style) -> String {
    if hits.is_empty() {
        return format!("{}\n", style.dim("No search matches."));
    }
    let mut out = String::new();
    for (idx, hit) in hits.iter().enumerate() {
        let kind_badge = if hit.entry_type == "source" {
            style.magenta(&format!("[{}]", hit.kind))
        } else if let Some(ref st) = hit.status {
            style.cyan(&format!("[{st}]"))
        } else {
            style.dim("[doc]")
        };
        let ft = if hit.matched_full_text {
            format!(" {}", style.dim("[full-text]"))
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "{}. {} {}{ft}  {}",
            idx + 1,
            kind_badge,
            style.bold(&hit.title),
            style.dim(&hit.path)
        );
        if !hit.snippet.trim().is_empty() {
            let clean_snip = hit.snippet.replace('\n', " ");
            let _ = writeln!(out, "   {}", style.dim(&clean_snip));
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

/// Spawn `$VISUAL`, else `$EDITOR`, else `vi` on `path` and wait until it exits.
pub fn spawn_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "vi".to_string());

    let mut parts = editor.split_whitespace();
    let prog = parts.next().unwrap_or("vi");
    let extra_args: Vec<&str> = parts.collect();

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
    fn renderers_produce_clean_output_on_demo_notebook() {
        let tmp = TempDir::new().unwrap();
        let mut bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
        let snap = bridge.notebook().snapshot().unwrap();
        let st = Style::plain();

        let agenda_txt = render_agenda(&snap, &snap.agenda(), true, &st);
        assert!(agenda_txt.contains("Focus"));
        assert!(agenda_txt.contains("Overdue"));
        assert!(!agenda_txt.contains('\x1b'));

        let tree_txt = render_tree(&snap, None, false, None, &st);
        assert!(tree_txt.contains("Research"));
        assert!(tree_txt.contains("├─") || tree_txt.contains("└─"));

        let board_txt = render_board(&snap, &snap.board(), &st);
        assert!(board_txt.contains("TODO"));
        assert!(board_txt.contains("DOING"));

        let today = snap.today();
        let cal = snap.calendar_month(today.year(), today.month());
        let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap();
        let last = dates::add_months(first, 1) - TimeDelta::days(1);
        let cal_txt = render_calendar(&snap, first, last, &cal, true, &st);
        assert!(cal_txt.contains("Mo     Tu     We     Th     Fr     Sa     Su"));

        let report = bridge.doctor().unwrap();
        let doc_txt = render_doctor(&report, &st);
        assert!(doc_txt.contains("Everything looks clean"));
    }
}
