//! View 3 — Interactive Month Calendar Grid & Selected Day Agenda.

use std::collections::BTreeMap;

use chrono::{Datelike, NaiveDate, TimeDelta};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::tasks::config::Role;
use crate::tasks::dates;
use crate::tasks::model::Priority;
use crate::tasks::snapshot::{Bucket, CalendarEntry, Snapshot};
use crate::tui::state::{Focus, HitTarget, InspectorState, LayoutRegions, TasksState};
use crate::tui::theme::Theme;
use crate::tui::views::{
    is_item_overdue, is_within_zoom, item_matches_search, mark_style, pane_block, pane_title,
    render_scrollbar, truncate_width,
};

const WEEKDAY_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

fn month_abbr_upper(month: u32) -> &'static str {
    match month {
        1 => "JAN",
        2 => "FEB",
        3 => "MAR",
        4 => "APR",
        5 => "MAY",
        6 => "JUN",
        7 => "JUL",
        8 => "AUG",
        9 => "SEP",
        10 => "OCT",
        11 => "NOV",
        12 => "DEC",
        _ => "???",
    }
}

fn format_visible_months_title(start: NaiveDate, end: NaiveDate) -> String {
    let sm = month_abbr_upper(start.month());
    let em = month_abbr_upper(end.month());
    if start.year() == end.year() && start.month() == end.month() {
        format!("{sm} {}", start.year())
    } else if start.year() == end.year() {
        format!("{sm} – {em} {}", start.year())
    } else {
        format!("{sm} {} – {em} {}", start.year(), end.year())
    }
}

/// Return filtered and sorted calendar entries for a single day (`timed` items first, then `all-day`).
pub fn day_entries_for(snap: &Snapshot, tasks: &TasksState, date: NaiveDate) -> Vec<CalendarEntry> {
    filtered_calendar_range(snap, tasks, date, date)
        .remove(&date)
        .unwrap_or_default()
}

fn filtered_calendar_range(
    snap: &Snapshot,
    tasks: &TasksState,
    start: NaiveDate,
    end: NaiveDate,
) -> BTreeMap<NaiveDate, Vec<CalendarEntry>> {
    let mut cal = snap.calendar_range(start, end);

    // Optionally include closed items when `tasks.show_closed` is enabled.
    if tasks.show_closed {
        for item in snap.items() {
            if snap.is_live(item) || snap.is_buried(&item.id) {
                continue;
            }
            let (Some(cur_s), cur_e) = snap.current_span(item) else {
                continue;
            };
            let Ok(base_day) = dates::day(&cur_s) else {
                continue;
            };
            let end_day = cur_e
                .as_deref()
                .and_then(|e| dates::day(e).ok())
                .unwrap_or(base_day)
                .max(base_day);
            if end_day < start || base_day > end {
                continue;
            }
            let time_label = if cur_s.contains('T') {
                let c = dates::clock(&cur_s);
                (!c.is_empty()).then_some(c)
            } else {
                None
            };
            let lo = base_day.max(start);
            let hi = end_day.min(end);
            let mut d = lo;
            while d <= hi {
                let list = cal.entry(d).or_default();
                if !list.iter().any(|e| e.id == item.id) {
                    list.push(CalendarEntry {
                        id: item.id.clone(),
                        date: d,
                        is_occurrence: false,
                        time_label: if d == base_day {
                            time_label.clone()
                        } else {
                            None
                        },
                        span_end: (end_day > base_day).then_some(end_day),
                    });
                }
                let Some(next) = d.checked_add_signed(TimeDelta::days(1)) else {
                    break;
                };
                d = next;
            }
        }
    }

    let zoom_root = tasks.zoom_root.as_deref();
    let has_search = !tasks.search_query.trim().is_empty();

    for entries in cal.values_mut() {
        entries.retain(|entry| {
            let Some(item) = snap.get(&entry.id) else {
                return false;
            };
            if !tasks.show_closed && !snap.is_live(item) {
                return false;
            }
            if !is_within_zoom(snap, item, zoom_root) {
                return false;
            }
            if tasks.focus_only && snap.bucket(item) != Some(Bucket::Focus) && !item.focus {
                return false;
            }
            if has_search && !item_matches_search(item, &tasks.search_query) {
                return false;
            }
            true
        });

        // Sort timed items first (by raw stored moment when available), then all-day items.
        entries.sort_by(|a, b| {
            let timed_ord = a.time_label.is_none().cmp(&b.time_label.is_none());
            if timed_ord != std::cmp::Ordering::Equal {
                return timed_ord;
            }
            let ia = snap.get(&a.id);
            let ib = snap.get(&b.id);
            let time_ord = match (ia.and_then(|i| snap.current(i)), ib.and_then(|i| snap.current(i))) {
                (Some(sa), Some(sb)) => {
                    let ta = sa.split_once('T').map(|(_, t)| t).unwrap_or("");
                    let tb = sb.split_once('T').map(|(_, t)| t).unwrap_or("");
                    ta.cmp(tb)
                }
                _ => a.time_label.cmp(&b.time_label),
            };
            time_ord
                .then_with(|| {
                    let pa = ia.map(|i| i.priority.rank()).unwrap_or(1);
                    let pb = ib.map(|i| i.priority.rank()).unwrap_or(1);
                    pa.cmp(&pb)
                })
                .then_with(|| {
                    let ta = ia.map(|i| i.title.as_str()).unwrap_or("");
                    let tb = ib.map(|i| i.title.as_str()).unwrap_or("");
                    ta.cmp(tb)
                })
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    cal
}

/// Render the 7-column Sun–Sat continuous week-rolling calendar grid with alternating
/// month shading, stair-stepped month boundary indicators, hatched weekends, and 3-letter
/// uppercase month labels (`JAN`, `FEB`, `MAR`, ...).
#[allow(clippy::too_many_arguments)]
pub fn render_calendar_grid(
    frame: &mut Frame,
    area: Rect,
    snap: &Snapshot,
    tasks: &mut TasksState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::CalendarGrid));

    let focused = focus == Focus::CalendarGrid;
    // Choose 6 weeks on normal terminals, 5 weeks on compact heights so each row stays legible.
    let inner_h_est = area.height.saturating_sub(3);
    let num_weeks: usize = if inner_h_est >= 18 { 6 } else { 5 };
    tasks.cal_visible_weeks = num_weeks;
    tasks.ensure_cal_date_visible();

    let grid_start = tasks.cal_top_week;
    let grid_end = grid_start + TimeDelta::days((num_weeks * 7 - 1) as i64);
    let month_title = format_visible_months_title(grid_start, grid_end);

    let title_line = if area.width >= 48 {
        Line::from(vec![
            Span::styled(
                format!(" {month_title} "),
                if focused {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    theme.muted()
                },
            ),
            Span::styled(" ↑/↓ week · [ prev · t today · ] next ", theme.dim()),
        ])
    } else {
        pane_title(month_title, focused, theme)
    };

    let block = pane_block(title_line, focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 7 || inner.height < 2 {
        return;
    }

    // Fetch entire visible rolling span once!
    let cal = filtered_calendar_range(snap, tasks, grid_start, grid_end);

    // Row 0: Weekday header (`Sun` .. `Sat`); remaining rows: continuous week rows.
    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(inner);

    let col_constraints = vec![Constraint::Fill(1); 7];
    let header_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(col_constraints.clone())
        .split(v_chunks[0]);

    for (dow, label) in WEEKDAY_SHORT.iter().enumerate() {
        let cell = header_cols[dow];
        if cell.width == 0 {
            continue;
        }
        let is_weekend = dow == 0 || dow == 6;
        let text = if cell.width >= 4 {
            format!(" {label}")
        } else {
            truncate_width(label, cell.width as usize)
        };
        let st = if is_weekend {
            theme.dim()
        } else {
            theme.muted()
        };
        frame.render_widget(Paragraph::new(Span::styled(text, st)), cell);
    }

    let week_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![Constraint::Fill(1); num_weeks])
        .split(v_chunks[1]);

    let today = snap.today();
    let active_month = (tasks.cal_year(), tasks.cal_month());

    for week in 0..num_weeks {
        let row_rect = week_rows[week];
        if row_rect.height == 0 {
            continue;
        }
        let day_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(col_constraints.clone())
            .split(row_rect);

        for dow in 0..7usize {
            let cell = day_cols[dow];
            if cell.width == 0 || cell.height == 0 {
                continue;
            }
            let offset = (week * 7 + dow) as i64;
            let date = grid_start + TimeDelta::days(offset);
            regions.push(cell, HitTarget::CalendarCell { date });

            let is_weekend = dow == 0 || dow == 6;
            let is_today = date == today;
            let is_selected = date == tasks.cal_date;
            let is_active_month = (date.year(), date.month()) == active_month;
            let alt_month = ((date.year() * 12 + date.month() as i32) & 1) != 0;
            let prev_week_date = date - TimeDelta::days(7);
            let month_changed_above = week > 0 && prev_week_date.month() != date.month();
            let month_changed_left = dow > 0 && date.day() == 1;
            let show_top_rule = month_changed_above && cell.height >= 3;

            let entries = cal.get(&date).map(Vec::as_slice).unwrap_or(&[]);

            let base_bg_color = if is_selected {
                if focused {
                    theme.selection
                } else {
                    theme.selection_inactive
                }
            } else if alt_month {
                theme.panel
            } else {
                theme.bg
            };
            let bg_style = Style::default().bg(base_bg_color);
            let hatch_style = Style::default().fg(theme.border).bg(base_bg_color);
            let boundary_style = Style::default().fg(theme.fg_muted).bg(base_bg_color);

            let has_sep = dow > 0 && cell.width >= 5;
            let content_w = (cell.width as usize).saturating_sub(usize::from(has_sep));
            let sep_span = |top_corner: bool| -> Span<'static> {
                if month_changed_left {
                    Span::styled(if top_corner { "┏" } else { "┃" }, boundary_style)
                } else if top_corner {
                    Span::styled("━", boundary_style)
                } else {
                    Span::styled("│", Style::default().fg(theme.border).bg(base_bg_color))
                }
            };
            let fill_empty = |n: usize| -> Span<'static> {
                if n == 0 {
                    Span::styled("", bg_style)
                } else if is_weekend && !is_selected {
                    Span::styled("░".repeat(n), hatch_style)
                } else {
                    Span::styled(" ".repeat(n), bg_style)
                }
            };

            let mut lines: Vec<Line<'static>> = Vec::with_capacity(cell.height as usize);

            // Optional stair-stepped month boundary indicator line across top of new month's first week.
            if show_top_rule {
                let mut rule_spans = Vec::new();
                if has_sep {
                    rule_spans.push(sep_span(true));
                }
                rule_spans.push(Span::styled("━".repeat(content_w), boundary_style));
                lines.push(Line::from(rule_spans));
            }

            // Day header line: show bold 3-letter month (`JAN 1`) on the 1st of every month
            // and on the top-left corner cell so the visible months are unmistakable.
            let show_month_badge = date.day() == 1 || (week == 0 && dow == 0);
            let day_label = if show_month_badge && content_w >= 6 {
                format!("{} {:>2}", month_abbr_upper(date.month()), date.day())
            } else {
                format!("{:>2}", date.day())
            };
            let day_style = if is_today {
                theme.tab_active()
            } else if is_selected {
                theme.bold().patch(bg_style)
            } else if show_month_badge {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
                    .patch(bg_style)
            } else if is_active_month {
                theme.text().patch(bg_style)
            } else {
                theme.muted().patch(bg_style)
            };

            let remaining_h = (cell.height as usize).saturating_sub(lines.len());
            let mut hdr_spans: Vec<Span<'static>> = Vec::new();
            if has_sep {
                hdr_spans.push(sep_span(false));
            }
            let mut hdr_used = 0usize;
            if content_w >= 3 {
                hdr_spans.push(Span::styled(" ", bg_style));
                hdr_used += 1;
            }
            let num_text = truncate_width(&day_label, content_w.saturating_sub(hdr_used));
            hdr_used += num_text.width();
            hdr_spans.push(Span::styled(num_text, day_style));

            if remaining_h == 1 && !entries.is_empty() && hdr_used + 1 < content_w {
                hdr_spans.push(Span::styled(" ", bg_style));
                hdr_used += 1;
                for entry in entries {
                    if hdr_used >= content_w {
                        break;
                    }
                    let color = entry_indicator_color(snap, entry, theme);
                    hdr_spans.push(Span::styled("●", Style::default().fg(color).patch(bg_style)));
                    hdr_used += 1;
                }
            }
            if hdr_used < content_w {
                if is_weekend && !is_selected && content_w.saturating_sub(hdr_used) >= 2 {
                    hdr_spans.push(Span::styled(" ", bg_style));
                    hdr_spans.push(fill_empty(content_w.saturating_sub(hdr_used + 1)));
                } else {
                    hdr_spans.push(Span::styled(
                        " ".repeat(content_w.saturating_sub(hdr_used)),
                        bg_style,
                    ));
                }
            }
            lines.push(Line::from(hdr_spans));

            // Subsequent lines: item indicators (up to remaining height)
            let slots = (cell.height as usize).saturating_sub(lines.len());
            if slots > 0 {
                let overflow = entries.len().saturating_sub(slots);
                let show_count = if overflow > 0 {
                    slots.saturating_sub(1)
                } else {
                    entries.len().min(slots)
                };

                for slot_idx in 0..slots {
                    let mut row_spans: Vec<Span<'static>> = Vec::new();
                    if has_sep {
                        row_spans.push(sep_span(false));
                    }
                    if slot_idx < show_count {
                        let entry = &entries[slot_idx];
                        let color = entry_indicator_color(snap, entry, theme);
                        let item = snap.get(&entry.id);

                        let prefix = if let Some(span_end) = entry.span_end {
                            let prev_has = (date - TimeDelta::days(1)) >= grid_start
                                && cal
                                    .get(&(date - TimeDelta::days(1)))
                                    .is_some_and(|v| v.iter().any(|e| e.id == entry.id));
                            if date == span_end {
                                "◂─"
                            } else if !prev_has {
                                "─▸"
                            } else {
                                "──"
                            }
                        } else if item.is_some_and(|i| i.focus) {
                            "★"
                        } else if item.is_some_and(|i| {
                            matches!(snap.effective_type(i).role, Role::Group | Role::Track)
                        }) {
                            "◆"
                        } else {
                            "●"
                        };

                        let prefix_w = prefix.width();
                        let title_raw = item.map(|i| i.title.as_str()).unwrap_or("");
                        let title_budget = content_w.saturating_sub(prefix_w);
                        let title = truncate_width(title_raw, title_budget);
                        let used = prefix_w + title.width();

                        let title_style = if item.is_some_and(|i| !snap.is_live(i)) {
                            theme.dim().add_modifier(Modifier::CROSSED_OUT).patch(bg_style)
                        } else if !is_active_month {
                            theme.muted().patch(bg_style)
                        } else {
                            theme.text().patch(bg_style)
                        };

                        row_spans.push(Span::styled(
                            prefix,
                            Style::default().fg(color).patch(bg_style),
                        ));
                        row_spans.push(Span::styled(title, title_style));
                        if used < content_w {
                            row_spans.push(Span::styled(
                                " ".repeat(content_w.saturating_sub(used)),
                                bg_style,
                            ));
                        }
                    } else if overflow > 0 && slot_idx == show_count {
                        let extra = entries.len().saturating_sub(show_count);
                        let lbl = truncate_width(&format!(" +{extra}"), content_w);
                        let used = lbl.width();
                        row_spans.push(Span::styled(lbl, theme.muted().patch(bg_style)));
                        if used < content_w {
                            row_spans.push(fill_empty(content_w.saturating_sub(used)));
                        }
                    } else {
                        row_spans.push(fill_empty(content_w));
                    }
                    lines.push(Line::from(row_spans));
                }
            }

            frame.render_widget(Paragraph::new(lines), cell);
        }
    }
}

fn entry_indicator_color(
    snap: &Snapshot,
    entry: &CalendarEntry,
    theme: &Theme,
) -> ratatui::style::Color {
    let Some(item) = snap.get(&entry.id) else {
        return theme.accent;
    };
    if !snap.is_live(item) {
        return theme.fg_dim;
    }
    if !entry.is_occurrence && is_item_overdue(snap, item) {
        return theme.alarm;
    }
    if item.focus {
        return theme.star;
    }
    snap.color(item)
        .map(|c| theme.area_color(&c))
        .unwrap_or(theme.accent)
}

/// Render the Selected Day Agenda pane (right top pane in Calendar view).
#[allow(clippy::too_many_arguments)]
pub fn render_calendar_agenda(
    frame: &mut Frame,
    area: Rect,
    snap: &Snapshot,
    tasks: &mut TasksState,
    inspector: &InspectorState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::CalendarAgenda));

    let focused = focus == Focus::CalendarAgenda;
    let entries = day_entries_for(snap, tasks, tasks.cal_date);

    if entries.is_empty() {
        tasks.cal_agenda_idx = 0;
    } else if tasks.cal_agenda_idx >= entries.len() {
        tasks.cal_agenda_idx = entries.len() - 1;
    }

    let day_heading = format!(
        "{}, {} {:02}",
        tasks.cal_date.format("%a"),
        month_abbr_upper(tasks.cal_date.month()),
        tasks.cal_date.day()
    );
    let count_noun = if entries.len() == 1 { "item" } else { "items" };
    let title = format!("{day_heading} · {} {count_noun}", entries.len());

    let block = pane_block(pane_title(title, focused, theme), focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if entries.is_empty() {
        let msg = format!(
            "Nothing scheduled on {day_heading}. Press n to add an item for this day."
        );
        let y_off = (inner.height / 3).min(inner.height.saturating_sub(1));
        let msg_area = Rect {
            x: inner.x,
            y: inner.y.saturating_add(y_off),
            width: inner.width,
            height: inner.height.saturating_sub(y_off),
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(format!("  {msg}"), theme.muted())))
                .wrap(Wrap { trim: true }),
            msg_area,
        );
        return;
    }

    let viewport = inner.height as usize;
    let scroll = if tasks.cal_agenda_idx >= viewport {
        tasks.cal_agenda_idx.saturating_add(1).saturating_sub(viewport)
    } else {
        0
    };
    let width = inner.width as usize;

    for (vis_idx, entry) in entries.iter().enumerate().skip(scroll).take(viewport) {
        let abs_idx = vis_idx;
        let y = inner.y.saturating_add((abs_idx - scroll) as u16);
        let row_rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: 1,
        };
        regions.push(row_rect, HitTarget::CalendarAgendaRow { idx: abs_idx });

        let Some(base_item) = snap.get(&entry.id) else {
            continue;
        };
        let is_selected = abs_idx == tasks.cal_agenda_idx;
        let preview_owned = if is_selected {
            inspector.live_preview_task(snap, base_item, focus)
        } else {
            None
        };
        let item = preview_owned.as_ref().unwrap_or(base_item);
        let row_bg = if is_selected {
            if focused {
                theme.selection
            } else {
                theme.selection_inactive
            }
        } else {
            theme.bg
        };
        let base_bg = if is_selected {
            Style::default().bg(row_bg)
        } else {
            Style::default()
        };

        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut left_w = 0usize;

        let (bar, bar_style) = if is_selected && focused {
            ("▎", Style::default().fg(theme.accent).bg(row_bg))
        } else if is_selected {
            ("▏", Style::default().fg(theme.fg_dim).bg(row_bg))
        } else {
            (" ", base_bg)
        };
        spans.push(Span::styled(bar, bar_style));
        left_w += 1;

        // Clock or `all-day`
        let time_col_w: usize = if width >= 36 { 11 } else { 8 };
        let (raw_clock, clock_style) = match entry.time_label.as_deref() {
            Some(lbl) => (
                lbl.to_string(),
                Style::default().fg(theme.accent).patch(base_bg),
            ),
            None => ("all-day".to_string(), theme.dim().patch(base_bg)),
        };
        let clock_trunc = truncate_width(&raw_clock, time_col_w.saturating_sub(1));
        let pad_clock = time_col_w.saturating_sub(clock_trunc.width());
        spans.push(Span::styled(clock_trunc, clock_style));
        spans.push(Span::styled(" ".repeat(pad_clock), base_bg));
        left_w += time_col_w;

        // Mark (omitted cleanly on non-terminal containers)
        let mark_raw = snap.mark(item);
        if !mark_raw.is_empty() {
            let mark = format!("{mark_raw} ");
            left_w += mark.width();
            spans.push(Span::styled(mark, mark_style(snap, item, theme).patch(base_bg)));
        }

        // Right badges
        let mut badges: Vec<Span<'static>> = Vec::new();
        let mut badge_w = 0usize;
        if entry.is_occurrence || item.repeat.is_some() {
            badges.push(Span::styled(" ↻", theme.muted().patch(base_bg)));
            badge_w += 2;
        }
        if item.focus {
            badges.push(Span::styled(
                " ★",
                Style::default()
                    .fg(theme.star)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg),
            ));
            badge_w += 2;
        }
        if item.priority == Priority::High {
            badges.push(Span::styled(
                " !",
                Style::default()
                    .fg(theme.alarm)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg),
            ));
            badge_w += 2;
        }
        if snap.is_blocked(item) {
            badges.push(Span::styled(
                " ⊘",
                Style::default().fg(theme.alarm).patch(base_bg),
            ));
            badge_w += 2;
        }
        if item.kb_ref.is_some() {
            badges.push(Span::styled(
                " ≡",
                Style::default().fg(theme.kb_badge).patch(base_bg),
            ));
            badge_w += 2;
        }
        if badge_w > 0 {
            badges.push(Span::styled(" ", base_bg));
            badge_w += 1;
        }

        let title_budget = width.saturating_sub(left_w + badge_w);
        let title_text = truncate_width(&item.title, title_budget);
        let title_w = title_text.width();
        let title_style = if !snap.is_live(item) {
            theme.dim().add_modifier(Modifier::CROSSED_OUT).patch(base_bg)
        } else if is_selected {
            theme.bold().patch(base_bg)
        } else {
            theme.text()
        };
        spans.push(Span::styled(title_text, title_style));

        let pad = width.saturating_sub(left_w + title_w + badge_w);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), base_bg));
        }
        spans.extend(badges);

        frame.render_widget(Paragraph::new(Line::from(spans)).style(base_bg), row_rect);
    }

    render_scrollbar(frame, area, entries.len(), viewport, scroll, theme);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{Local, TimeZone};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tasks::config::{DEFAULT_CONFIG, parse_config};
    use crate::tasks::model::Item;

    fn make_item(id: &str, title: &str, due: Option<&str>, start: Option<&str>, end: Option<&str>) -> Item {
        Item {
            id: id.into(),
            item_type: "task".into(),
            title: title.into(),
            status: String::new(),
            parent: None,
            priority: Priority::Normal,
            focus: false,
            due: due.map(str::to_string),
            start: start.map(str::to_string),
            end: end.map(str::to_string),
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
        }
    }

    #[test]
    fn day_entries_for_sorts_timed_before_all_day() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2027, 1, 15, 9, 0, 0).unwrap();
        let snap = Snapshot::new(
            vec![
                make_item("a1", "All day task", Some("2027-01-15"), None, None),
                make_item("t1", "Morning call", Some("2027-01-15T10:00"), None, None),
                make_item("t2", "Afternoon review", Some("2027-01-15T14:00"), None, None),
            ],
            cfg,
            now,
        );
        let tasks = TasksState::default();
        let d = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap();
        let entries = day_entries_for(&snap, &tasks, d);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].id, "t1");
        assert_eq!(entries[1].id, "t2");
        assert_eq!(entries[2].id, "a1");
    }

    #[test]
    fn calendar_renders_safely_on_tiny_and_normal_sizes() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2027, 1, 15, 9, 0, 0).unwrap();
        let snap = Snapshot::new(
            vec![make_item(
                "s1",
                "Conference",
                None,
                Some("2027-01-14"),
                Some("2027-01-16"),
            )],
            cfg,
            now,
        );
        let mut tasks = TasksState::default();
        tasks.cal_date = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap();
        let theme = Theme::dark();

        for (w, h) in [(0, 0), (8, 4), (40, 14), (90, 28)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut regions = LayoutRegions::default();
            let inspector = InspectorState::default();
            terminal
                .draw(|frame| {
                    render_calendar_grid(
                        frame,
                        frame.area(),
                        &snap,
                        &mut tasks,
                        Focus::CalendarGrid,
                        &theme,
                        &mut regions,
                    );
                    render_calendar_agenda(
                        frame,
                        frame.area(),
                        &snap,
                        &mut tasks,
                        &inspector,
                        Focus::CalendarAgenda,
                        &theme,
                        &mut regions,
                    );
                })
                .unwrap();
        }
    }
}
