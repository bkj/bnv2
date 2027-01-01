//! TUI view modules and shared layout/rendering primitives.

pub mod board;
pub mod calendar;
pub mod capture_bar;
pub mod chrome;
pub mod history;
pub mod inspector;
pub mod kb;
pub mod now;
pub mod tree;

use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::tasks::dates;
use crate::tasks::model::{Item, State};
use crate::tasks::snapshot::Snapshot;
use crate::tui::state::CaptureState;
use crate::tui::theme::Theme;

/// Safely truncate a UTF-8 string to fit within `max_width` terminal columns,
/// appending `…` when truncated. Never slices bytes mid-character and never panics.
pub fn truncate_width(s: &str, max_width: usize) -> String {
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
    let mut used = 0usize;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > limit {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

/// Standard rounded pane container following the bn v2 visual design system.
pub fn pane_block<'a>(title: impl Into<Line<'a>>, focused: bool, theme: &Theme) -> Block<'a> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_style(focused))
}

/// Styled pane title line (`theme.accent` bold when focused, `theme.fg_muted` when unfocused).
pub(crate) fn pane_title(label: impl Into<String>, focused: bool, theme: &Theme) -> Line<'static> {
    let style = if focused {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        theme.muted()
    };
    Line::from(Span::styled(format!(" {} ", label.into()), style))
}

/// Compute exact rendered row count for `lines` wrapped with Ratatui `Wrap { trim: false }`
/// at `max_width` columns (mirrors Ratatui's `WordWrapper` so scroll clamping never overshoots).
pub(crate) fn wrapped_line_count(lines: &[Line<'_>], max_width: u16) -> usize {
    if max_width == 0 {
        return 0;
    }
    let mut total = 0usize;
    let mut pending_ws: VecDeque<u16> = VecDeque::new();

    for line in lines {
        let mut line_non_empty = false;
        let mut line_width: u16 = 0;
        let mut word_non_empty = false;
        let mut word_width: u16 = 0;
        let mut ws_width: u16 = 0;
        let mut non_ws_prev = false;
        let mut emitted: usize = 0;
        pending_ws.clear();

        for span in &line.spans {
            for ch in span.content.chars() {
                let is_ws = ch.is_whitespace() && ch != '\u{00a0}';
                let sym_w = ch.width().unwrap_or(0) as u16;
                if sym_w > max_width {
                    continue;
                }

                let word_found = non_ws_prev && is_ws;
                let untrimmed_overflow =
                    !line_non_empty && word_width + ws_width + sym_w > max_width;

                if word_found || untrimmed_overflow {
                    if !pending_ws.is_empty() {
                        line_non_empty = true;
                        line_width = line_width.saturating_add(ws_width);
                        pending_ws.clear();
                        ws_width = 0;
                    }
                    if word_non_empty {
                        line_non_empty = true;
                        line_width = line_width.saturating_add(word_width);
                        word_non_empty = false;
                        word_width = 0;
                    }
                }

                let line_full = line_width >= max_width;
                let pending_word_overflow =
                    sym_w > 0 && line_width + ws_width + word_width >= max_width;

                if line_full || pending_word_overflow {
                    let mut rem = max_width.saturating_sub(line_width);
                    emitted += 1;
                    line_non_empty = false;
                    line_width = 0;

                    while let Some(&w) = pending_ws.front() {
                        if w > rem {
                            break;
                        }
                        ws_width = ws_width.saturating_sub(w);
                        rem = rem.saturating_sub(w);
                        pending_ws.pop_front();
                    }

                    if is_ws && pending_ws.is_empty() {
                        continue;
                    }
                }

                if is_ws {
                    ws_width = ws_width.saturating_add(sym_w);
                    pending_ws.push_back(sym_w);
                } else {
                    word_width = word_width.saturating_add(sym_w);
                    word_non_empty = true;
                }
                non_ws_prev = !is_ws;
            }
        }

        if !line_non_empty && !word_non_empty && !pending_ws.is_empty() {
            emitted += 1;
        }
        if !pending_ws.is_empty() || word_non_empty {
            line_non_empty = true;
        }
        if line_non_empty {
            emitted += 1;
        }
        if emitted == 0 {
            emitted = 1;
        }
        total += emitted;
    }

    total
}

/// Render a thin vertical scrollbar on the right border when content overflows viewport.
pub(crate) fn render_scrollbar(
    frame: &mut Frame,
    area: Rect,
    total: usize,
    viewport: usize,
    offset: usize,
    theme: &Theme,
) {
    if total <= viewport || viewport == 0 || area.height < 3 || area.width < 2 {
        return;
    }
    let max_scroll = total.saturating_sub(viewport);
    let mut state = ScrollbarState::new(max_scroll.saturating_add(1))
        .position(offset.min(max_scroll))
        .viewport_content_length(viewport);
    let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .thumb_symbol("┃")
        .track_symbol(Some("│"))
        .begin_symbol(None)
        .end_symbol(None)
        .thumb_style(Style::default().fg(theme.fg_dim))
        .track_style(Style::default().fg(theme.border));
    let sb_area = Rect {
        x: area.x,
        y: area.y.saturating_add(1),
        width: area.width,
        height: area.height.saturating_sub(2),
    };
    frame.render_stateful_widget(sb, sb_area, &mut state);
}

/// Whether `item` matches a whitespace-tokenized case-insensitive search query.
pub(crate) fn item_matches_search(item: &Item, query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    let words: Vec<String> = q.split_whitespace().map(|w| w.to_lowercase()).collect();
    let mut haystack = String::with_capacity(item.title.len() + item.body.len() + 64);
    haystack.push_str(&item.title.to_lowercase());
    haystack.push('\n');
    haystack.push_str(&item.body.to_lowercase());
    haystack.push('\n');
    haystack.push_str(&item.id.to_lowercase());
    for tag in &item.tags {
        haystack.push('\n');
        haystack.push_str(&tag.to_lowercase());
    }
    if let Some(ref r) = item.kb_ref {
        haystack.push('\n');
        haystack.push_str(&r.to_lowercase());
    }
    for note in &item.notes {
        haystack.push('\n');
        haystack.push_str(&note.text.to_lowercase());
    }
    words.iter().all(|w| haystack.contains(w.as_str()))
}

/// True if `zoom_root` is `None`, or `item` is a strict descendant of `zoom_root`.
pub(crate) fn is_within_zoom(snap: &Snapshot, item: &Item, zoom_root: Option<&str>) -> bool {
    let Some(root_id) = zoom_root else {
        return true;
    };
    snap.ancestors(&item.id).iter().any(|a| a.id == root_id)
}

/// True when `item` is live and its effective end day (or start/due day) is strictly before today.
///
/// Properly accounts for multi-day spans so active spans are NOT flagged overdue.
pub(crate) fn is_item_overdue(snap: &Snapshot, item: &Item) -> bool {
    if !snap.is_live(item) {
        return false;
    }
    let (Some(cur_s), cur_e) = snap.current_span(item) else {
        return false;
    };
    let end_day = cur_e
        .as_deref()
        .and_then(|e| dates::day(e).ok())
        .or_else(|| dates::day(&cur_s).ok());
    end_day.is_some_and(|d| d < snap.today())
}

/// True when `item` is live and covers today (either starting/due today or an active span).
pub(crate) fn is_item_today(snap: &Snapshot, item: &Item) -> bool {
    if !snap.is_live(item) {
        return false;
    }
    let (Some(cur_s), cur_e) = snap.current_span(item) else {
        return false;
    };
    let Ok(start_day) = dates::day(&cur_s) else {
        return false;
    };
    let end_day = cur_e
        .as_deref()
        .and_then(|e| dates::day(e).ok())
        .unwrap_or(start_day);
    let today = snap.today();
    start_day <= today && today <= end_day
}

/// Split an item's date into two vertically alignable columns:
/// `(modifier, mod_style, actual_date, date_style)`.
pub(crate) fn item_when_parts(
    snap: &Snapshot,
    item: &Item,
    theme: &Theme,
) -> Option<(String, Style, String, Style)> {
    let (Some(cur_s), cur_e) = snap.current_span(item) else {
        return None;
    };
    let is_live = snap.is_live(item);
    let (mod_str, date_str) =
        dates::split_when(&cur_s, cur_e.as_deref(), snap.today(), is_live);

    if !is_live {
        return Some((mod_str, theme.dim(), date_str, theme.dim()));
    }

    let today = snap.today();
    let end_day = cur_e
        .as_deref()
        .and_then(|e| dates::day(e).ok())
        .or_else(|| dates::day(&cur_s).ok());

    if end_day.is_some_and(|ed| ed < today) {
        return Some((
            mod_str,
            Style::default()
                .fg(theme.alarm)
                .add_modifier(Modifier::BOLD),
            date_str,
            Style::default().fg(theme.alarm),
        ));
    }

    if is_item_today(snap, item) {
        return Some((
            mod_str,
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
            date_str,
            Style::default().fg(theme.accent),
        ));
    }

    let mod_style = if !mod_str.is_empty() {
        theme.text()
    } else {
        theme.muted()
    };
    Some((mod_str, mod_style, date_str, theme.dim()))
}

/// Humanized date string + semantic style for an item.
pub(crate) fn item_when_label(snap: &Snapshot, item: &Item, theme: &Theme) -> Option<(String, Style)> {
    let when = snap.when(item)?;
    if !snap.is_live(item) {
        return Some((when, theme.dim()));
    }
    let (Some(cur_s), cur_e) = snap.current_span(item) else {
        return Some((when, theme.muted()));
    };
    let today = snap.today();
    let end_day = cur_e
        .as_deref()
        .and_then(|e| dates::day(e).ok())
        .or_else(|| dates::day(&cur_s).ok());

    if let Some(ed) = end_day {
        if ed < today {
            let late_days = (today - ed).num_days();
            let label = if late_days <= 13 {
                format!("{late_days}d late")
            } else {
                when
            };
            return Some((
                label,
                Style::default()
                    .fg(theme.alarm)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }

    if is_item_today(snap, item) {
        return Some((
            when,
            Style::default()
                .fg(theme.warn)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if let Ok(sd) = dates::day(&cur_s) {
        let away = (sd - today).num_days();
        if away <= 6 {
            return Some((when, theme.text()));
        }
    }

    Some((when, theme.muted()))
}

/// Semantic style for an item's status/type mark glyph.
pub(crate) fn mark_style(snap: &Snapshot, item: &Item, theme: &Theme) -> Style {
    let state = snap.state(item);
    match state {
        State::Done => Style::default().fg(theme.ok).add_modifier(Modifier::DIM),
        State::Dropped => theme.dim(),
        _ => {
            if snap.is_blocked(item) {
                return Style::default()
                    .fg(theme.alarm)
                    .add_modifier(Modifier::BOLD);
            }
            let type_mark = &snap.effective_type(item).mark;
            if !type_mark.is_empty() {
                let color = snap
                    .color(item)
                    .map(|c| theme.area_color(&c))
                    .unwrap_or(theme.accent);
                return Style::default().fg(color).add_modifier(Modifier::BOLD);
            }
            match state {
                State::Active => Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
                State::Waiting => Style::default().fg(theme.warn),
                State::Open => theme.muted(),
                State::Done | State::Dropped => theme.dim(),
            }
        }
    }
}

/// Render an inline single-line text editor with a visible block cursor,
/// scrolling horizontally so the cursor always stays inside `max_width`.
pub(crate) fn render_inline_editor_spans(
    editor: &CaptureState,
    max_width: usize,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let chars: Vec<char> = editor.input.chars().collect();
    let cursor = editor.cursor.min(chars.len());

    // Compute visible window [start_idx..end_idx] that keeps `cursor` in view.
    let mut start_idx = 0usize;
    let width_of = |slice: &[char]| -> usize {
        slice.iter().map(|c| c.width().unwrap_or(0)).sum()
    };

    // Ensure width up to cursor (+1 for cursor cell) fits within max_width.
    let cursor_cell_w = chars
        .get(cursor)
        .map(|c| c.width().unwrap_or(1).max(1))
        .unwrap_or(1);
    while start_idx < cursor
        && width_of(&chars[start_idx..cursor]) + cursor_cell_w > max_width
    {
        start_idx += 1;
    }

    let mut used = 0usize;
    let mut before = String::new();
    let mut cursor_str = String::new();
    let mut after = String::new();

    for (idx, &ch) in chars.iter().enumerate().skip(start_idx) {
        let cw = ch.width().unwrap_or(0);
        if idx < cursor {
            if used + cw > max_width {
                break;
            }
            before.push(ch);
            used += cw;
        } else if idx == cursor {
            let need = cw.max(1);
            if used + need > max_width {
                break;
            }
            cursor_str.push(ch);
            used += need;
        } else {
            if used + cw > max_width {
                break;
            }
            after.push(ch);
            used += cw;
        }
    }

    if cursor == chars.len() && used < max_width {
        cursor_str.push(' ');
    }

    let mut spans = Vec::new();
    if !before.is_empty() {
        spans.push(Span::styled(before, theme.text()));
    }
    if !cursor_str.is_empty() {
        spans.push(Span::styled(
            cursor_str,
            Style::default()
                .bg(theme.accent)
                .fg(theme.bg)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if !after.is_empty() {
        spans.push(Span::styled(after, theme.text()));
    }
    spans
}

/// Format an RFC3339 or YYYY-MM-DD timestamp into a compact short date (`Dec 31` or `14:20`).
pub(crate) fn short_timestamp(raw: &str, today: chrono::NaiveDate) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(d) = dates::day(trimmed) {
        if d == today {
            let clk = dates::clock(trimmed);
            if !clk.is_empty() {
                return clk;
            }
            return "today".to_string();
        }
        return dates::humanize(&d.format("%Y-%m-%d").to_string(), today);
    }
    truncate_width(trimmed, 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_width_handles_zero_unicode_and_wide_chars() {
        assert_eq!(truncate_width("hello", 0), "");
        assert_eq!(truncate_width("hello", 1), "…");
        assert_eq!(truncate_width("hello", 5), "hello");
        assert_eq!(truncate_width("hello world", 5), "hell…");
        assert_eq!(truncate_width("café☕test", 5), "café…");
        // Wide CJK chars (width 2 each)
        let trunc = truncate_width("日本語テスト", 5);
        assert!(trunc.width() <= 5);
        assert!(trunc.ends_with('…'));
    }

    #[test]
    fn inline_editor_spans_scroll_with_cursor_and_never_panic() {
        let theme = Theme::dark();
        let mut ed = CaptureState::default();
        ed.set_text("hello world from rust");
        let spans = render_inline_editor_spans(&ed, 8, &theme);
        let rendered: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(rendered.width() <= 8);
        assert!(render_inline_editor_spans(&ed, 0, &theme).is_empty());
    }
}
