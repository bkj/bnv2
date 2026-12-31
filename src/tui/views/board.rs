//! View 4 — 4-Column Kanban Board (`To do`, `In progress`, `Waiting`, `Done`, + `Dropped` when `a` toggled).

use std::collections::HashSet;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use crate::tasks::config::Role;
use crate::tasks::model::{Item, Priority, State};
use crate::tasks::snapshot::{Bucket, Snapshot};
use crate::tui::state::{Focus, HitTarget, InspectorState, LayoutRegions, LayoutTier, TasksState};
use crate::tui::theme::Theme;
use crate::tui::views::{
    is_within_zoom, item_matches_search, item_when_label, mark_style, pane_block, pane_title,
    render_scrollbar, truncate_width,
};

/// Build filtered board columns from `Snapshot::board_for`.
///
/// - Filters out `dropped` unless `tasks.show_closed` is enabled.
/// - For `done` (and `dropped`), limits to recent 14 days unless `tasks.show_closed` is true.
/// - Applies `tasks.focus_only` and `tasks.search_query`.
pub fn board_columns<'a>(snap: &'a Snapshot, tasks: &TasksState) -> Vec<(String, Vec<&'a Item>)> {
    let default_spec = snap.config().type_or_fallback(&snap.config().default_type);
    let mut cols = snap.board_for(tasks.zoom_root.as_deref(), None);

    // When `show_closed` is enabled, include older closed items (>14d) that `board_for` omitted.
    if tasks.show_closed {
        let mut seen: HashSet<&str> = HashSet::new();
        for (_, items) in &cols {
            for item in items {
                seen.insert(item.id.as_str());
            }
        }
        let zoom_root = tasks.zoom_root.as_deref();
        for item in snap.items() {
            if seen.contains(item.id.as_str()) || snap.is_buried(&item.id) {
                continue;
            }
            if !is_within_zoom(snap, item, zoom_root) {
                continue;
            }
            let st = snap.state(item);
            if !st.is_closed() {
                continue;
            }
            let kind = snap.effective_type(item);
            let eff_status = snap.status(item);
            if kind.role == Role::Group && !item.focus && eff_status == kind.default_status() {
                continue;
            }
            if let Some((_, list)) = cols.iter_mut().find(|(name, _)| *name == eff_status) {
                list.push(item);
                seen.insert(item.id.as_str());
            } else if let Some(mapped) = default_spec.status_for(st) {
                if let Some((_, list)) = cols.iter_mut().find(|(name, _)| name == mapped) {
                    list.push(item);
                    seen.insert(item.id.as_str());
                }
            }
        }
    } else {
        // Hide `dropped` columns unless `show_closed` is toggled on.
        cols.retain(|(name, _)| default_spec.state(name) != State::Dropped);
    }

    let has_search = !tasks.search_query.trim().is_empty();
    for (col_name, items) in &mut cols {
        let is_done_col = default_spec.state(col_name) == State::Done;
        items.retain(|item| {
            if !tasks.show_closed && is_done_col && !snap.is_recent(item, 14) {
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
    }

    cols
}

/// Render View 4 (`Board`) into `area`, using a 2-column sliding window on `Compact`
/// and full side-by-side columns on `Medium`/`Wide`.
#[allow(clippy::too_many_arguments)]
pub fn render_board(
    frame: &mut Frame,
    area: Rect,
    snap: &Snapshot,
    tasks: &mut TasksState,
    inspector: &InspectorState,
    focus: Focus,
    tier: LayoutTier,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::Main));

    let cols = board_columns(snap, tasks);
    if cols.is_empty() {
        let block = pane_block(pane_title("Board", focus == Focus::Main, theme), focus == Focus::Main, theme);
        frame.render_widget(block, area);
        return;
    }

    // Clamp active column & card row cleanly.
    if tasks.board_col >= cols.len() {
        tasks.board_col = cols.len() - 1;
    }
    let active_col_len = cols[tasks.board_col].1.len();
    if active_col_len == 0 {
        tasks.board_row = 0;
    } else if tasks.board_row >= active_col_len {
        tasks.board_row = active_col_len - 1;
    }

    let (cols_area, visible_range) = if tier == LayoutTier::Compact && cols.len() > 2 {
        let win = 2usize;
        if tasks.board_col < tasks.board_col_offset {
            tasks.board_col_offset = tasks.board_col;
        } else if tasks.board_col >= tasks.board_col_offset + win {
            tasks.board_col_offset = tasks.board_col + 1 - win;
        }
        let max_off = cols.len().saturating_sub(win);
        if tasks.board_col_offset > max_off {
            tasks.board_col_offset = max_off;
        }
        let start = tasks.board_col_offset;
        let end = (start + win).min(cols.len());

        if area.height >= 4 {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(1), Constraint::Min(1)])
                .split(area);
            let left_arrow = if start > 0 {
                Span::styled(" ◀ ", Style::default().fg(theme.accent))
            } else {
                Span::styled(" ◀ ", theme.dim())
            };
            let right_arrow = if end < cols.len() {
                Span::styled(" ▶", Style::default().fg(theme.accent))
            } else {
                Span::styled(" ▶", theme.dim())
            };
            let indicator = Line::from(vec![
                left_arrow,
                Span::styled(
                    format!("Columns {}–{} / {}", start + 1, end, cols.len()),
                    theme.muted(),
                ),
                right_arrow,
                Span::styled("  (←/→ switch · </> move card)", theme.dim()),
            ]);
            frame.render_widget(Paragraph::new(indicator), chunks[0]);
            (chunks[1], start..end)
        } else {
            (area, start..end)
        }
    } else {
        tasks.board_col_offset = 0;
        (area, 0..cols.len())
    };

    let visible_count = visible_range.len();
    if visible_count == 0 || cols_area.width == 0 || cols_area.height == 0 {
        return;
    }

    let col_rects = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(vec![Constraint::Fill(1); visible_count])
        .split(cols_area);

    let board_focused = focus == Focus::Main;

    for (slot_idx, col_idx) in visible_range.enumerate() {
        let col_rect = col_rects[slot_idx];
        if col_rect.width < 3 || col_rect.height < 3 {
            continue;
        }
        let (col_name, items) = &cols[col_idx];
        let col_focused = board_focused && col_idx == tasks.board_col;

        let header = format!("{} ({})", col_name, items.len());
        let block = pane_block(pane_title(header, col_focused, theme), col_focused, theme);
        let inner = block.inner(col_rect);
        frame.render_widget(block, col_rect);

        if inner.width == 0 || inner.height == 0 {
            continue;
        }

        if items.is_empty() {
            let empty_text = truncate_width(" (empty)", inner.width as usize);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(empty_text, theme.dim()))),
                Rect {
                    x: inner.x,
                    y: inner.y,
                    width: inner.width,
                    height: 1,
                },
            );
            continue;
        }

        let stride: usize = if inner.height >= 6 { 3 } else { 2 };
        let cards_per_page = ((inner.height as usize + (stride - 2)) / stride).max(1);
        let scroll = if col_idx == tasks.board_col && tasks.board_row >= cards_per_page {
            tasks
                .board_row
                .saturating_add(1)
                .saturating_sub(cards_per_page)
        } else {
            0
        };

        let width = inner.width as usize;

        for (vis_idx, base_item) in items
            .iter()
            .enumerate()
            .skip(scroll)
            .take(cards_per_page)
        {
            let card_idx = vis_idx;
            let rel_y = ((card_idx - scroll) * stride) as u16;
            if rel_y >= inner.height {
                break;
            }
            let card_h = (inner.height.saturating_sub(rel_y)).min(2);
            let card_rect = Rect {
                x: inner.x,
                y: inner.y.saturating_add(rel_y),
                width: inner.width,
                height: card_h,
            };
            regions.push(
                card_rect,
                HitTarget::BoardCard {
                    col: col_idx,
                    row: card_idx,
                },
            );

            let is_selected = col_idx == tasks.board_col && card_idx == tasks.board_row;
            let preview_owned = if is_selected {
                inspector.live_preview_task(snap, base_item, focus)
            } else {
                None
            };
            let item = preview_owned.as_ref().unwrap_or(base_item);
            let row_bg = if is_selected {
                if board_focused {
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

            // Line 1: bar + mark + title + ★/!
            let mut l1_spans: Vec<Span<'static>> = Vec::new();
            let (bar, bar_style) = if is_selected && board_focused {
                ("▎", Style::default().fg(theme.accent).bg(row_bg))
            } else if is_selected {
                ("▏", Style::default().fg(theme.fg_dim).bg(row_bg))
            } else {
                (" ", base_bg)
            };
            l1_spans.push(Span::styled(bar, bar_style));

            let mark_raw = snap.mark(item);
            let mark_w = if mark_raw.is_empty() {
                0
            } else {
                let mark = format!("{mark_raw} ");
                let w = mark.width();
                l1_spans.push(Span::styled(mark, mark_style(snap, item, theme).patch(base_bg)));
                w
            };

            let mut l1_right: Vec<Span<'static>> = Vec::new();
            let mut l1_right_w = 0usize;
            if item.focus {
                l1_right.push(Span::styled(
                    " ★",
                    Style::default()
                        .fg(theme.star)
                        .add_modifier(Modifier::BOLD)
                        .patch(base_bg),
                ));
                l1_right_w += 2;
            }
            if item.priority == Priority::High {
                l1_right.push(Span::styled(
                    " !",
                    Style::default()
                        .fg(theme.alarm)
                        .add_modifier(Modifier::BOLD)
                        .patch(base_bg),
                ));
                l1_right_w += 2;
            }

            let title_budget = width.saturating_sub(1 + mark_w + l1_right_w);
            let title_text = truncate_width(&item.title, title_budget);
            let title_w = title_text.width();
            let title_style = if !snap.is_live(item) {
                theme.dim().add_modifier(Modifier::CROSSED_OUT).patch(base_bg)
            } else if is_selected {
                theme.bold().patch(base_bg)
            } else {
                theme.text()
            };
            l1_spans.push(Span::styled(title_text, title_style));

            let pad1 = width.saturating_sub(1 + mark_w + title_w + l1_right_w);
            if pad1 > 0 {
                l1_spans.push(Span::styled(" ".repeat(pad1), base_bg));
            }
            l1_spans.extend(l1_right);

            let mut card_lines = vec![Line::from(l1_spans)];

            // Line 2: muted parent breadcrumb + date + ≡/⊘
            if card_h >= 2 {
                let mut l2_spans: Vec<Span<'static>> = Vec::new();
                let bar2 = if is_selected && board_focused {
                    Span::styled("▎ ", Style::default().fg(theme.accent).bg(row_bg))
                } else if is_selected {
                    Span::styled("▏ ", Style::default().fg(theme.fg_dim).bg(row_bg))
                } else {
                    Span::styled("  ", base_bg)
                };
                l2_spans.push(bar2);

                let mut l2_right: Vec<Span<'static>> = Vec::new();
                let mut l2_right_w = 0usize;

                if let Some((when_text, when_style)) = item_when_label(snap, item, theme) {
                    l2_right_w += when_text.width();
                    l2_right.push(Span::styled(when_text, when_style.patch(base_bg)));
                }
                if item.kb_ref.is_some() {
                    l2_right.push(Span::styled(
                        " ≡",
                        Style::default().fg(theme.kb_badge).patch(base_bg),
                    ));
                    l2_right_w += 2;
                }
                if snap.is_blocked(item) {
                    l2_right.push(Span::styled(
                        " ⊘",
                        Style::default().fg(theme.alarm).patch(base_bg),
                    ));
                    l2_right_w += 2;
                }

                let crumb_raw = snap.path_titles(&item.id).join(" › ");
                let crumb_budget = width.saturating_sub(2 + l2_right_w + usize::from(l2_right_w > 0));
                let crumb_text = truncate_width(&crumb_raw, crumb_budget);
                let crumb_w = crumb_text.width();
                if crumb_w > 0 {
                    l2_spans.push(Span::styled(crumb_text, theme.dim().patch(base_bg)));
                }

                let pad2 = width.saturating_sub(2 + crumb_w + l2_right_w);
                if pad2 > 0 {
                    l2_spans.push(Span::styled(" ".repeat(pad2), base_bg));
                }
                l2_spans.extend(l2_right);
                card_lines.push(Line::from(l2_spans));
            }

            frame.render_widget(Paragraph::new(card_lines).style(base_bg), card_rect);
        }

        render_scrollbar(frame, col_rect, items.len(), cards_per_page, scroll, theme);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{Local, TimeZone};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tasks::config::{DEFAULT_CONFIG, parse_config};

    fn make_item(id: &str, title: &str, status: &str) -> Item {
        Item {
            id: id.into(),
            item_type: "task".into(),
            title: title.into(),
            status: status.into(),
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
            created: String::new(),
            created_by: String::new(),
            updated: "2026-12-30".into(),
            updated_by: String::new(),
            closed: None,
            extra: BTreeMap::new(),
            body: String::new(),
            notes: Vec::new(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn board_columns_hides_dropped_unless_show_closed() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
        let snap = Snapshot::new(
            vec![
                make_item("t1", "Open work", "todo"),
                make_item("t2", "Active work", "active"),
                make_item("t3", "Archived work", "archived"),
            ],
            cfg,
            now,
        );
        let mut tasks = TasksState::default();
        let cols = board_columns(&snap, &tasks);
        assert_eq!(cols.len(), 4);
        assert!(!cols.iter().any(|(name, _)| name == "archived"));

        tasks.show_closed = true;
        let cols_all = board_columns(&snap, &tasks);
        assert_eq!(cols_all.len(), 5);
        assert!(cols_all.iter().any(|(name, _)| name == "archived"));
    }

    #[test]
    fn render_board_handles_compact_and_wide_safely() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
        let snap = Snapshot::new(
            vec![
                make_item("t1", "Card one", "todo"),
                make_item("t2", "Card two", "active"),
            ],
            cfg,
            now,
        );
        let mut tasks = TasksState::default();
        let theme = Theme::dark();

        for (w, h, tier) in [
            (0, 0, LayoutTier::Compact),
            (60, 18, LayoutTier::Compact),
            (100, 24, LayoutTier::Medium),
            (140, 32, LayoutTier::Wide),
        ] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut regions = LayoutRegions::default();
            let inspector = InspectorState::default();
            terminal
                .draw(|frame| {
                    render_board(
                        frame,
                        frame.area(),
                        &snap,
                        &mut tasks,
                        &inspector,
                        Focus::Main,
                        tier,
                        &theme,
                        &mut regions,
                    );
                })
                .unwrap();
        }
    }
}
