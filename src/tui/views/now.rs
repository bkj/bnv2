//! View 2 — Time-sorted execution agenda (`Now`).

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::tasks::model::Priority;
use crate::tasks::snapshot::{Bucket, Snapshot};
use crate::tui::state::{
    Focus, HitTarget, InspectorState, LayoutRegions, NowRow, TaskField, TasksState,
};
use crate::tui::theme::Theme;
use crate::tui::views::{
    is_within_zoom, item_matches_search, item_when_parts, mark_style, pane_block, pane_title,
    render_scrollbar, truncate_width,
};

/// Build flattened section headers and item rows for View 2 (`Now`),
/// scoped by `tasks.zoom_root`, `tasks.focus_only`, and `tasks.search_query`.
pub fn build_now_rows(snap: &Snapshot, tasks: &TasksState) -> Vec<NowRow> {
    let agenda = snap.agenda();
    let zoom_root = tasks.zoom_root.as_deref();
    let has_search = !tasks.search_query.trim().is_empty();
    let mut rows = Vec::new();

    for bucket in Bucket::ALL {
        if tasks.focus_only && bucket != Bucket::Focus {
            continue;
        }
        let ids: Vec<String> = agenda
            .bucket_ids(bucket)
            .iter()
            .filter(|id| {
                let Some(item) = snap.get(id) else {
                    return false;
                };
                if !is_within_zoom(snap, item, zoom_root) {
                    return false;
                }
                if tasks.focus_only && bucket != Bucket::Focus && !item.focus {
                    return false;
                }
                if has_search && !item_matches_search(item, &tasks.search_query) {
                    return false;
                }
                true
            })
            .cloned()
            .collect();

        if ids.is_empty() {
            continue;
        }

        let foldable = bucket == Bucket::Undated;
        let folded = foldable && tasks.undated_folded && !has_search;
        rows.push(NowRow::Header {
            bucket,
            count: ids.len(),
            foldable,
            folded,
        });
        if !folded {
            for id in ids {
                rows.push(NowRow::Item { id, bucket });
            }
        }
    }

    rows
}

/// Render View 2 (`Now`) into `area`, updating `tasks.now_scroll` and populating mouse `regions`.
#[allow(clippy::too_many_arguments)]
pub fn render_now(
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
    regions.push(area, HitTarget::Pane(Focus::Main));

    let focused = focus == Focus::Main;
    let rows = build_now_rows(snap, tasks);
    let item_count: usize = rows
        .iter()
        .map(|r| match r {
            NowRow::Header { count, .. } => *count,
            NowRow::Item { .. } => 0,
        })
        .sum();

    let title = format!("Now ({item_count})");
    let block = pane_block(pane_title(title, focused, theme), focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if rows.is_empty() {
        let msg = if tasks.focus_only || !tasks.search_query.trim().is_empty() {
            "No agenda items match current filters. Press Esc to clear."
        } else if tasks.zoom_root.is_some() {
            "Nothing scheduled inside this branch. Press n to add an item or Backspace to zoom out."
        } else {
            "Clear horizon — nothing open in Now. Press n to capture a new task."
        };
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
    let selected_row_idx = tasks.selected_id.as_deref().and_then(|sid| {
        rows.iter().position(|r| matches!(r, NowRow::Item { id, .. } if id == sid))
    });

    if let Some(sel) = selected_row_idx {
        if sel < tasks.now_scroll {
            tasks.now_scroll = sel;
        } else if sel >= tasks.now_scroll.saturating_add(viewport) {
            tasks.now_scroll = sel.saturating_add(1).saturating_sub(viewport);
        }
    }
    let max_scroll = rows.len().saturating_sub(viewport);
    if tasks.now_scroll > max_scroll {
        tasks.now_scroll = max_scroll;
    }

    let width = inner.width as usize;

    for (vis_idx, row) in rows
        .iter()
        .enumerate()
        .skip(tasks.now_scroll)
        .take(viewport)
    {
        let abs_idx = vis_idx;
        let y = inner.y.saturating_add((abs_idx - tasks.now_scroll) as u16);
        let row_rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: 1,
        };
        regions.push(row_rect, HitTarget::NowRow { idx: abs_idx });

        match row {
            NowRow::Header {
                bucket,
                count,
                foldable,
                folded,
            } => {
                let (glyph, style) = header_visual(*bucket, *folded, theme);
                let label = format!(" {glyph} {} ({count})", bucket.title());
                let mut spans = vec![Span::styled(truncate_width(&label, width), style)];
                if *foldable && *folded {
                    let hint = " · → expand";
                    let used = label.width();
                    if used + hint.width() < width {
                        spans.push(Span::styled(hint, theme.dim()));
                    }
                }
                frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
            }
            NowRow::Item { id, .. } => {
                let Some(base_item) = snap.get(id) else {
                    continue;
                };
                let is_selected = tasks.selected_id.as_deref() == Some(id.as_str());
                let preview_owned = if is_selected {
                    inspector.live_preview_task(snap, base_item, focus)
                } else {
                    None
                };
                let item = preview_owned.as_ref().unwrap_or(base_item);
                let cell_field = if is_selected && focus.is_inspector_edit() {
                    Some(TaskField::ALL[inspector.field_idx.min(TaskField::ALL.len() - 1)])
                } else {
                    None
                };
                let is_live_editing = is_selected
                    && matches!(focus, Focus::InspectorDropdown | Focus::InspectorFieldEdit);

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
                let cell_underline = Style::default()
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                    .patch(base_bg);
                let placeholder_underline = Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::UNDERLINED)
                    .patch(base_bg);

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

                // Fixed far-left signal gutter (Option A: ★, !/↓)
                let wide_gutter = width >= 76;
                if width >= 26 {
                    let focus_span = if cell_field == Some(TaskField::Focus) {
                        if item.focus {
                            Span::styled("★", Style::default().fg(theme.star).patch(cell_underline))
                        } else {
                            Span::styled("☆", placeholder_underline)
                        }
                    } else if item.focus {
                        Span::styled(
                            "★",
                            Style::default()
                                .fg(theme.star)
                                .add_modifier(Modifier::BOLD)
                                .patch(base_bg),
                        )
                    } else {
                        Span::styled(" ", base_bg)
                    };
                    let prio_span = if cell_field == Some(TaskField::Priority) {
                        match item.priority {
                            Priority::High => Span::styled(
                                "!",
                                Style::default().fg(theme.alarm).patch(cell_underline),
                            ),
                            Priority::Low => Span::styled(
                                "↓",
                                Style::default().fg(theme.fg_muted).patch(cell_underline),
                            ),
                            Priority::Normal => Span::styled("·", placeholder_underline),
                        }
                    } else {
                        match item.priority {
                            Priority::High => Span::styled(
                                "!",
                                Style::default()
                                    .fg(theme.alarm)
                                    .add_modifier(Modifier::BOLD)
                                    .patch(base_bg),
                            ),
                            Priority::Low => Span::styled("↓", theme.dim().patch(base_bg)),
                            Priority::Normal => Span::styled(" ", base_bg),
                        }
                    };
                    spans.push(focus_span);
                    if wide_gutter {
                        spans.push(Span::styled(" ", base_bg));
                    }
                    spans.push(prio_span);
                    spans.push(Span::styled(" ", base_bg));
                    left_w += if wide_gutter { 4 } else { 3 };
                }

                let mark_raw = snap.mark(item);
                let mark_outlined = matches!(
                    cell_field,
                    Some(TaskField::Status | TaskField::Type | TaskField::BlockedBy)
                );
                if !mark_raw.is_empty() || mark_outlined {
                    let g = if mark_raw.is_empty() {
                        snap.state(item).mark().to_string()
                    } else {
                        mark_raw
                    };
                    left_w += g.width() + 1;
                    spans.push(Span::styled(
                        g,
                        if mark_outlined {
                            mark_style(snap, item, theme).patch(cell_underline)
                        } else {
                            mark_style(snap, item, theme).patch(base_bg)
                        },
                    ));
                    spans.push(Span::styled(" ", base_bg));
                }

                // Right-aligned tabular metadata: optional path + indicators (`≡`/`↻`) + date
                let mut right_spans: Vec<Span<'static>> = Vec::new();
                let mut right_w = 0usize;

                let ancestors = if item.parent != base_item.parent {
                    match item.parent.as_deref() {
                        Some(pid) => {
                            let mut parts = snap.path_titles(pid);
                            if let Some(p) = snap.get(pid) {
                                parts.push(p.title.clone());
                            }
                            parts
                        }
                        None => Vec::new(),
                    }
                } else {
                    snap.path_titles(&item.id)
                };
                if width >= 66 {
                    let crumb_col_w = 16usize;
                    let joined = if ancestors.is_empty() && cell_field == Some(TaskField::Parent) {
                        "(root)".to_string()
                    } else {
                        ancestors.join(" › ")
                    };
                    let trunc = truncate_width(&joined, crumb_col_w);
                    let pad_c = crumb_col_w.saturating_sub(trunc.width());
                    let crumb_style = if cell_field == Some(TaskField::Parent) {
                        Style::default().fg(theme.warn).patch(cell_underline)
                    } else {
                        theme.dim().patch(base_bg)
                    };
                    right_spans.push(Span::styled(trunc, crumb_style));
                    right_spans.push(Span::styled(" ".repeat(pad_c + 2), base_bg));
                    right_w += crumb_col_w + 2;
                }

                let kb_span = if cell_field == Some(TaskField::KbRef) {
                    if item.kb_ref.is_some() {
                        Span::styled("≡", Style::default().fg(theme.kb_badge).patch(cell_underline))
                    } else {
                        Span::styled("·", placeholder_underline)
                    }
                } else if item.kb_ref.is_some() {
                    Span::styled("≡", Style::default().fg(theme.kb_badge).patch(base_bg))
                } else {
                    Span::styled(" ", base_bg)
                };
                let rep_span = if cell_field == Some(TaskField::Repeat) {
                    if item.repeat.is_some() {
                        Span::styled("↻", Style::default().fg(theme.accent).patch(cell_underline))
                    } else {
                        Span::styled("·", placeholder_underline)
                    }
                } else if item.repeat.is_some() {
                    Span::styled("↻", theme.muted().patch(base_bg))
                } else {
                    Span::styled(" ", base_bg)
                };
                right_spans.push(kb_span);
                right_spans.push(rep_span);
                right_w += 2;

                let when_outlined = cell_field == Some(TaskField::When);
                let split_dates = width >= 54;
                if split_dates {
                    const MOD_COL_W: usize = 9;
                    const DATE_COL_W: usize = 6;
                    const FULL_WHEN_W: usize = MOD_COL_W + 2 + DATE_COL_W;
                    if let Some((mod_text, mod_style, date_text, date_style)) =
                        item_when_parts(snap, item, theme)
                    {
                        let m_trunc = truncate_width(&mod_text, MOD_COL_W);
                        let m_pad = MOD_COL_W.saturating_sub(m_trunc.width());
                        let d_trunc = truncate_width(&date_text, DATE_COL_W);
                        let d_pad = DATE_COL_W.saturating_sub(d_trunc.width());
                        if when_outlined {
                            right_spans.push(Span::styled(" ".repeat(2 + m_pad), base_bg));
                            right_spans.push(Span::styled(m_trunc, mod_style.patch(cell_underline)));
                            right_spans.push(Span::styled(" ".repeat(2 + d_pad), base_bg));
                            right_spans.push(Span::styled(d_trunc, date_style.patch(cell_underline)));
                            right_spans.push(Span::styled(" ", base_bg));
                        } else {
                            right_spans.push(Span::styled(" ".repeat(2 + m_pad), base_bg));
                            right_spans.push(Span::styled(m_trunc, mod_style.patch(base_bg)));
                            right_spans.push(Span::styled(" ".repeat(2 + d_pad), base_bg));
                            right_spans.push(Span::styled(d_trunc, date_style.patch(base_bg)));
                            right_spans.push(Span::styled(" ", base_bg));
                        }
                    } else if when_outlined {
                        right_spans.push(Span::styled("  ", base_bg));
                        let lbl = "(no date)";
                        let pad_w = FULL_WHEN_W.saturating_sub(lbl.width());
                        right_spans.push(Span::styled(" ".repeat(pad_w), base_bg));
                        right_spans.push(Span::styled(lbl, placeholder_underline));
                        right_spans.push(Span::styled(" ", base_bg));
                    } else {
                        right_spans.push(Span::styled(" ".repeat(2 + FULL_WHEN_W + 1), base_bg));
                    }
                    right_w += 2 + FULL_WHEN_W + 1;
                } else {
                    const COMPACT_W: usize = 8;
                    if let Some((mod_text, mod_style, date_text, date_style)) =
                        item_when_parts(snap, item, theme)
                    {
                        let (txt, st) = if !mod_text.is_empty() {
                            (mod_text, mod_style)
                        } else {
                            (date_text, date_style)
                        };
                        let trunc = truncate_width(&txt, COMPACT_W);
                        let pad_d = COMPACT_W.saturating_sub(trunc.width());
                        right_spans.push(Span::styled(" ".repeat(1 + pad_d), base_bg));
                        right_spans.push(Span::styled(
                            trunc,
                            if when_outlined {
                                st.patch(cell_underline)
                            } else {
                                st.patch(base_bg)
                            },
                        ));
                        right_spans.push(Span::styled(" ", base_bg));
                    } else {
                        right_spans.push(Span::styled(" ".repeat(1 + COMPACT_W + 1), base_bg));
                    }
                    right_w += 1 + COMPACT_W + 1;
                }

                let reserve_right = if left_w + right_w + 6 <= width {
                    right_w
                } else {
                    right_spans.clear();
                    0
                };
                let title_budget = width.saturating_sub(left_w + reserve_right + 1);
                let title_text = truncate_width(&item.title, title_budget);
                let title_w = title_text.width();
                let base_title_style = if snap.state(item).is_closed() {
                    theme
                        .dim()
                        .add_modifier(Modifier::CROSSED_OUT)
                        .patch(base_bg)
                } else if is_selected {
                    theme.bold().patch(base_bg)
                } else {
                    theme.text()
                };
                let title_style = if cell_field == Some(TaskField::Color) {
                    if let Some(c) = snap.color(item) {
                        Style::default()
                            .fg(theme.area_color(&c))
                            .patch(cell_underline)
                    } else {
                        base_title_style.patch(cell_underline)
                    }
                } else if cell_field == Some(TaskField::Title) {
                    if is_live_editing {
                        Style::default().fg(theme.warn).patch(cell_underline)
                    } else {
                        base_title_style.patch(cell_underline)
                    }
                } else {
                    base_title_style
                };

                spans.push(Span::styled(title_text, title_style));

                let used = left_w + title_w + reserve_right;
                let pad = width.saturating_sub(used);
                if pad > 0 {
                    spans.push(Span::styled(" ".repeat(pad), base_bg));
                }
                spans.extend(right_spans);

                frame.render_widget(Paragraph::new(Line::from(spans)).style(base_bg), row_rect);
            }
        }
    }

    render_scrollbar(frame, area, rows.len(), viewport, tasks.now_scroll, theme);
}

fn header_visual(bucket: Bucket, folded: bool, theme: &Theme) -> (&'static str, Style) {
    match bucket {
        Bucket::Focus => (
            "★",
            Style::default()
                .fg(theme.star)
                .add_modifier(Modifier::BOLD),
        ),
        Bucket::Overdue => (
            "!",
            Style::default()
                .fg(theme.alarm)
                .add_modifier(Modifier::BOLD),
        ),
        Bucket::Today => (
            "●",
            Style::default()
                .fg(theme.warn)
                .add_modifier(Modifier::BOLD),
        ),
        Bucket::ThisWeek => ("▸", theme.bold()),
        Bucket::NextWeek => ("▸", theme.muted()),
        Bucket::Later => ("▸", theme.dim()),
        Bucket::Undated => (if folded { "▸" } else { "▾" }, theme.dim()),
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
    use crate::tasks::model::Item;

    fn make_item(id: &str, title: &str, due: Option<&str>, focus: bool) -> Item {
        Item {
            id: id.into(),
            item_type: "task".into(),
            title: title.into(),
            status: String::new(),
            parent: None,
            priority: Priority::Normal,
            focus,
            due: due.map(str::to_string),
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
        }
    }

    #[test]
    fn build_now_rows_groups_buckets_and_respects_undated_fold() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
        let snap = Snapshot::new(
            vec![
                make_item("f1", "Starred", None, true),
                make_item("o1", "Late", Some("2026-12-28"), false),
                make_item("u1", "Backlog", None, false),
            ],
            cfg,
            now,
        );

        let mut tasks = TasksState::default();
        tasks.undated_folded = true;
        let rows = build_now_rows(&snap, &tasks);
        // Focus header + f1 + Overdue header + o1 + Undated header (folded) = 5
        assert_eq!(rows.len(), 5);
        assert!(matches!(
            rows.last(),
            Some(NowRow::Header {
                bucket: Bucket::Undated,
                folded: true,
                ..
            })
        ));

        tasks.undated_folded = false;
        let rows_open = build_now_rows(&snap, &tasks);
        assert_eq!(rows_open.len(), 6);
    }

    #[test]
    fn render_now_handles_tiny_and_normal_terminals() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
        let snap = Snapshot::new(vec![make_item("f1", "Focus task", None, true)], cfg, now);
        let mut tasks = TasksState::default();
        tasks.selected_id = Some("f1".into());
        let theme = Theme::dark();

        let insp = InspectorState::default();
        for (w, h) in [(0, 0), (6, 3), (80, 24)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut regions = LayoutRegions::default();
            terminal
                .draw(|frame| {
                    render_now(
                        frame,
                        frame.area(),
                        &snap,
                        &mut tasks,
                        &insp,
                        Focus::Main,
                        &theme,
                        &mut regions,
                    );
                })
                .unwrap();
        }
    }
}
