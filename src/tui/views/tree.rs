//! View 1 — Unified Tree outline builder and renderer.

use std::collections::{HashMap, HashSet};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::tasks::config::Role;
use crate::tasks::model::{Item, Priority};
use crate::tasks::snapshot::{Bucket, Snapshot};
use crate::tui::state::{
    Focus, HitTarget, InspectorState, LayoutRegions, TaskField, TasksState, TreeRow,
};
use crate::tui::theme::Theme;
use crate::tui::views::{
    item_matches_search, item_when_parts, mark_style, pane_block, pane_title, render_scrollbar,
    truncate_width,
};

/// Flatten the visible hierarchy starting beneath `tasks.zoom_root` into renderable rows.
///
/// When `focus_only` or `search_query` is active, ancestor branches leading to any matching
/// descendant are kept visible and unfolded so matching leaves are never dropped.
pub fn build_tree_rows(snap: &Snapshot, tasks: &TasksState) -> Vec<TreeRow> {
    let has_filter = tasks.focus_only || !tasks.search_query.trim().is_empty();
    let zoom_root = tasks.zoom_root.as_deref();

    // Precompute which nodes should be included when a filter is active.
    let mut keep_cache: HashMap<String, bool> = HashMap::new();
    if has_filter {
        let mut visiting = HashSet::new();
        for child in snap.children(zoom_root) {
            compute_filter_keep(snap, child, tasks, &mut keep_cache, &mut visiting);
        }
    }

    let mut rows = Vec::new();
    let mut visited = HashSet::new();
    if let Some(root_id) = zoom_root {
        visited.insert(root_id.to_string());
    }

    let root_children = visible_children(snap, zoom_root, tasks, has_filter, &keep_cache);
    let total_roots = root_children.len();
    for (idx, item) in root_children.into_iter().enumerate() {
        let is_last = idx + 1 == total_roots;
        emit_tree_node(
            snap,
            item,
            0,
            &[],
            is_last,
            tasks,
            has_filter,
            &keep_cache,
            &mut visited,
            &mut rows,
        );
    }

    rows
}

fn item_directly_matches(snap: &Snapshot, item: &Item, tasks: &TasksState) -> bool {
    if !tasks.show_closed && !snap.is_live(item) {
        return false;
    }
    if tasks.focus_only && snap.bucket(item) != Some(Bucket::Focus) && !item.focus {
        return false;
    }
    if !tasks.search_query.trim().is_empty() && !item_matches_search(item, &tasks.search_query) {
        return false;
    }
    true
}

fn compute_filter_keep(
    snap: &Snapshot,
    item: &Item,
    tasks: &TasksState,
    cache: &mut HashMap<String, bool>,
    visiting: &mut HashSet<String>,
) -> bool {
    if let Some(&cached) = cache.get(&item.id) {
        return cached;
    }
    if !visiting.insert(item.id.clone()) {
        return false;
    }
    if !tasks.show_closed && !snap.is_live(item) {
        cache.insert(item.id.clone(), false);
        visiting.remove(&item.id);
        return false;
    }
    let self_matches = item_directly_matches(snap, item, tasks);
    let mut any_child = false;
    for child in snap.children(Some(&item.id)) {
        if compute_filter_keep(snap, child, tasks, cache, visiting) {
            any_child = true;
        }
    }
    let keep = self_matches || any_child;
    cache.insert(item.id.clone(), keep);
    visiting.remove(&item.id);
    keep
}

fn visible_children<'a>(
    snap: &'a Snapshot,
    parent: Option<&str>,
    tasks: &TasksState,
    has_filter: bool,
    keep_cache: &HashMap<String, bool>,
) -> Vec<&'a Item> {
    snap.children(parent)
        .into_iter()
        .filter(|child| {
            if !tasks.show_closed && !snap.is_live(child) {
                return false;
            }
            if has_filter {
                keep_cache.get(&child.id).copied().unwrap_or(false)
            } else {
                true
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn emit_tree_node(
    snap: &Snapshot,
    item: &Item,
    depth: usize,
    guides: &[bool],
    is_last_sibling: bool,
    tasks: &TasksState,
    has_filter: bool,
    keep_cache: &HashMap<String, bool>,
    visited: &mut HashSet<String>,
    out: &mut Vec<TreeRow>,
) {
    if !visited.insert(item.id.clone()) {
        return;
    }
    let children = visible_children(snap, Some(&item.id), tasks, has_filter, keep_cache);
    let has_children = !children.is_empty();
    let is_folded = !has_filter && has_children && tasks.folded.contains(&item.id);

    out.push(TreeRow {
        id: item.id.clone(),
        depth,
        has_children,
        is_folded,
        guides: guides.to_vec(),
        is_last_sibling,
    });

    if !is_folded && has_children {
        let mut child_guides = guides.to_vec();
        if depth > 0 {
            child_guides.push(!is_last_sibling);
        }
        let child_count = children.len();
        for (idx, child) in children.into_iter().enumerate() {
            let child_is_last = idx + 1 == child_count;
            emit_tree_node(
                snap,
                child,
                depth + 1,
                &child_guides,
                child_is_last,
                tasks,
                has_filter,
                keep_cache,
                visited,
                out,
            );
        }
    }
}

/// Render View 1 (`Tree`) into `area`, updating `tasks.tree_scroll` and populating mouse `regions`.
#[allow(clippy::too_many_arguments)]
pub fn render_tree(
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

    let focused = matches!(focus, Focus::Main | Focus::TreeCellEdit);
    let rows = build_tree_rows(snap, tasks);

    let active_field: Option<TaskField> = if focus == Focus::TreeCellEdit {
        Some(tasks.tree_cell.to_task_field())
    } else if focus.is_inspector_edit() {
        Some(TaskField::ALL[inspector.field_idx.min(TaskField::ALL.len() - 1)])
    } else {
        None
    };

    // If the user is inspecting/editing the Parent field, remember the selected item's
    // effective parent ID so we can visually accent that parent branch in the Tree!
    let highlighted_parent_id: Option<String> = if active_field == Some(TaskField::Parent) {
        tasks.selected_id.as_deref().and_then(|sid| {
            if let Some(d) = inspector.task_draft_for(sid) {
                if let Some(ref staged_p) = d.parent {
                    return staged_p.clone();
                }
            }
            snap.parent_id(sid).map(str::to_string)
        })
    } else {
        None
    };

    let title_line = if focus == Focus::TreeCellEdit {
        let mut spans = vec![
            Span::styled(
                format!(" Tree ({}) ", rows.len()),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("[CELL: {}] ", tasks.tree_cell.label()),
                Style::default()
                    .fg(theme.warn)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if inspector.has_unsaved_edits() {
            spans.push(Span::styled(
                "· unsaved ",
                Style::default()
                    .fg(theme.warn)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        Line::from(spans)
    } else {
        pane_title(format!("Tree ({})", rows.len()), focused, theme)
    };
    let block = pane_block(title_line, focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if rows.is_empty() {
        let empty_msg = if snap.items().is_empty() {
            "No tasks yet. Press n to capture your first task (e.g. 'Draft memo fri !high @work')."
                .to_string()
        } else if tasks.focus_only || !tasks.search_query.trim().is_empty() {
            "No items match current filters. Press Esc to clear.".to_string()
        } else if let Some(ref zid) = tasks.zoom_root {
            let name = snap
                .get(zid)
                .map(|i| i.title.as_str())
                .unwrap_or("branch");
            format!("Nothing inside {name} yet. Press N to add a child or Backspace to zoom out.")
        } else {
            "All tasks are finished! Press a to show completed items or n to add a new task."
                .to_string()
        };

        let p = Paragraph::new(Line::from(Span::styled(format!("  {empty_msg}"), theme.muted())))
            .wrap(Wrap { trim: true });
        let y_off = (inner.height / 3).min(inner.height.saturating_sub(1));
        let msg_area = Rect {
            x: inner.x,
            y: inner.y.saturating_add(y_off),
            width: inner.width,
            height: inner.height.saturating_sub(y_off),
        };
        frame.render_widget(p, msg_area);
        return;
    }

    let viewport = inner.height as usize;
    let selected_idx = tasks
        .selected_id
        .as_deref()
        .and_then(|sid| rows.iter().position(|r| r.id == sid));

    if let Some(sel) = selected_idx {
        if sel < tasks.tree_scroll {
            tasks.tree_scroll = sel;
        } else if sel >= tasks.tree_scroll.saturating_add(viewport) {
            tasks.tree_scroll = sel.saturating_add(1).saturating_sub(viewport);
        }
    }
    let max_scroll = rows.len().saturating_sub(viewport);
    if tasks.tree_scroll > max_scroll {
        tasks.tree_scroll = max_scroll;
    }

    let width = inner.width as usize;
    let show_bar = width >= 68;

    for (vis_idx, row) in rows
        .iter()
        .skip(tasks.tree_scroll)
        .take(viewport)
        .enumerate()
    {
        let y = inner.y.saturating_add(vis_idx as u16);
        let row_rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: 1,
        };
        let Some(base_item) = snap.get(&row.id) else {
            continue;
        };

        let is_selected = tasks.selected_id.as_deref() == Some(row.id.as_str());
        let is_highlighted_parent = !is_selected
            && highlighted_parent_id.as_deref() == Some(row.id.as_str());

        // Overlay staged Inspector draft onto the selected row so edits preview LIVE on LHS!
        let draft_for_row = if is_selected {
            inspector.task_draft_for(&base_item.id)
        } else {
            None
        };
        let preview_owned = draft_for_row.map(|d| d.apply_to_item(base_item));
        let item = preview_owned.as_ref().unwrap_or(base_item);
        let staged_when = draft_for_row.and_then(|d| d.when_display.as_deref());

        let cell_field = if is_selected { active_field } else { None };
        let outline_style = Style::default()
            .bg(theme.accent)
            .fg(theme.bg)
            .add_modifier(Modifier::BOLD);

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

        // Register full row hit target first, then chevron target on top.
        regions.push(
            row_rect,
            HitTarget::TreeRow {
                id: row.id.clone(),
                on_chevron: false,
            },
        );

        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut left_w = 0usize;

        // 1. Selection / parent-link bar
        let (bar_glyph, bar_style) = if is_selected && focused {
            ("▎", Style::default().fg(theme.accent).bg(row_bg))
        } else if is_selected {
            ("▏", Style::default().fg(theme.fg_dim).bg(row_bg))
        } else if is_highlighted_parent {
            (
                "↳",
                Style::default()
                    .fg(theme.warn)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (" ", base_bg)
        };
        spans.push(Span::styled(bar_glyph, bar_style));
        left_w += 1;

        // 2. Fixed far-left signal gutter (Option A: Focus ★, Priority !/↓)
        let wide_gutter = width >= 76;
        if width >= 26 {
            let focus_outlined = cell_field == Some(TaskField::Focus);
            let focus_span = if focus_outlined {
                Span::styled(if item.focus { "★" } else { "☆" }, outline_style)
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

            let prio_outlined = cell_field == Some(TaskField::Priority);
            let prio_span = if prio_outlined {
                let g = match item.priority {
                    Priority::High => "!",
                    Priority::Low => "↓",
                    Priority::Normal => "·",
                };
                Span::styled(g, outline_style)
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

        // 3. Tree box-drawing guides
        if row.depth > 0 {
            let guide_style = if is_selected {
                Style::default().fg(theme.border).bg(row_bg)
            } else {
                Style::default().fg(theme.border)
            };
            for &continues in &row.guides {
                let seg = if continues { "│ " } else { "  " };
                spans.push(Span::styled(seg, guide_style));
                left_w += 2;
            }
            let conn = if row.is_last_sibling { "└ " } else { "├ " };
            spans.push(Span::styled(conn, guide_style));
            left_w += 2;
        }

        // 4. Fold chevron (+ hitbox)
        let chevron_x = inner.x.saturating_add(left_w as u16);
        let chev = if row.has_children {
            if row.is_folded { "▸ " } else { "▾ " }
        } else {
            "  "
        };
        if row.has_children && chevron_x < inner.x.saturating_add(inner.width) {
            let avail = inner
                .x
                .saturating_add(inner.width)
                .saturating_sub(chevron_x);
            regions.push(
                Rect {
                    x: chevron_x,
                    y,
                    width: 2u16.min(avail),
                    height: 1,
                },
                HitTarget::TreeRow {
                    id: row.id.clone(),
                    on_chevron: true,
                },
            );
        }
        spans.push(Span::styled(
            chev,
            if is_selected {
                theme.dim().bg(row_bg)
            } else {
                theme.dim()
            },
        ));
        left_w += 2;

        // 5. Mark glyph (omitted cleanly on non-terminal containers unless outlined during edit)
        let mark = snap.mark(item);
        let mark_outlined = matches!(
            cell_field,
            Some(TaskField::Status | TaskField::Type | TaskField::BlockedBy)
        );
        if !mark.is_empty() || mark_outlined {
            let glyph_display = if mark.is_empty() {
                snap.state(item).mark().to_string()
            } else {
                mark.clone()
            };
            let m_style = if mark_outlined {
                outline_style
            } else if is_selected {
                mark_style(snap, item, theme).bg(row_bg)
            } else {
                mark_style(snap, item, theme)
            };
            left_w += glyph_display.width() + 1;
            spans.push(Span::styled(glyph_display, m_style));
            spans.push(Span::styled(" ", base_bg));
        }

        // 6. Right-aligned tabular metadata: indicators (`≡`/`↻`) + two aligned date columns (modifier + date)
        let mut right_spans: Vec<Span<'static>> = Vec::new();
        let mut right_w = 0usize;

        // Compact fixed 2-cell indicators slot (`≡` KB link, `↻` repeat)
        let kb_outlined = cell_field == Some(TaskField::KbRef);
        let kb_span = if kb_outlined {
            Span::styled(if item.kb_ref.is_some() { "≡" } else { "·" }, outline_style)
        } else if item.kb_ref.is_some() {
            Span::styled("≡", Style::default().fg(theme.kb_badge).patch(base_bg))
        } else {
            Span::styled(" ", base_bg)
        };
        let rep_outlined = cell_field == Some(TaskField::Repeat);
        let rep_span = if rep_outlined {
            Span::styled(if item.repeat.is_some() { "↻" } else { "·" }, outline_style)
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
            if let Some(staged) = staged_when {
                let txt = if staged.is_empty() { "(no date)" } else { staged };
                let trunc = truncate_width(txt, FULL_WHEN_W);
                let pad_w = FULL_WHEN_W.saturating_sub(trunc.width());
                right_spans.push(Span::styled("  ", base_bg));
                let st = if when_outlined {
                    outline_style
                } else {
                    Style::default().fg(theme.warn).patch(base_bg)
                };
                right_spans.push(Span::styled(format!("{}{trunc}", " ".repeat(pad_w)), st));
                right_spans.push(Span::styled(" ", base_bg));
            } else if let Some((mod_text, mod_style, date_text, date_style)) =
                item_when_parts(snap, item, theme)
            {
                let m_trunc = truncate_width(&mod_text, MOD_COL_W);
                let m_pad = MOD_COL_W.saturating_sub(m_trunc.width());
                let d_trunc = truncate_width(&date_text, DATE_COL_W);
                let d_pad = DATE_COL_W.saturating_sub(d_trunc.width());
                if when_outlined {
                    right_spans.push(Span::styled("  ", base_bg));
                    let combined = format!(
                        "{}{m_trunc}  {}{d_trunc}",
                        " ".repeat(m_pad),
                        " ".repeat(d_pad)
                    );
                    right_spans.push(Span::styled(combined, outline_style));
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
                right_spans.push(Span::styled(
                    format!("{}{lbl}", " ".repeat(pad_w)),
                    outline_style,
                ));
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
                        outline_style
                    } else {
                        st.patch(base_bg)
                    },
                ));
                right_spans.push(Span::styled(" ", base_bg));
            } else if when_outlined {
                right_spans.push(Span::styled(" ", base_bg));
                right_spans.push(Span::styled("  (date)", outline_style));
                right_spans.push(Span::styled(" ", base_bg));
            } else {
                right_spans.push(Span::styled(" ".repeat(1 + COMPACT_W + 1), base_bg));
            }
            right_w += 1 + COMPACT_W + 1;
        }

        // 7. Title + inline container progress (`1/6`, keeping the Date column 100% pure dates)
        let reserve_right = if left_w + right_w + 6 <= width {
            right_w
        } else {
            right_spans.clear();
            0
        };

        let progress = snap.progress(&item.id);
        let mut prog_spans: Vec<Span<'static>> = Vec::new();
        let mut prog_w = 0usize;
        if progress.total > 0 {
            let avail_after_left = width.saturating_sub(left_w + reserve_right + 1);
            let ratio = format!("{}/{}", progress.done, progress.total);
            let ratio_style = if progress.done == progress.total {
                Style::default().fg(theme.ok).patch(base_bg)
            } else {
                theme.dim().patch(base_bg)
            };
            if show_bar && avail_after_left >= item.title.width() + 8 + ratio.width() {
                let filled = ((progress.done * 5) + (progress.total / 2)) / progress.total;
                let filled = filled.min(5);
                let empty = 5 - filled;
                prog_spans.push(Span::styled("  ", base_bg));
                if filled > 0 {
                    prog_spans.push(Span::styled(
                        "█".repeat(filled),
                        Style::default().fg(theme.ok).patch(base_bg),
                    ));
                }
                if empty > 0 {
                    prog_spans.push(Span::styled(
                        "░".repeat(empty),
                        Style::default().fg(theme.border).patch(base_bg),
                    ));
                }
                prog_spans.push(Span::styled(format!(" {ratio}"), ratio_style));
                prog_w = 2 + 5 + 1 + ratio.width();
            } else if avail_after_left >= 10 + 2 + ratio.width() {
                prog_spans.push(Span::styled(format!("  {ratio}"), ratio_style));
                prog_w = 2 + ratio.width();
            }
        }

        let title_budget = width.saturating_sub(left_w + prog_w + reserve_right + 1);
        let title_text = truncate_width(&item.title, title_budget);
        let title_w = title_text.width();

        let state = snap.state(item);
        let role = snap.effective_type(item).role;
        let title_outlined = matches!(cell_field, Some(TaskField::Title | TaskField::Color));
        let title_style = if title_outlined {
            outline_style
        } else if is_highlighted_parent {
            Style::default()
                .fg(theme.warn)
                .add_modifier(Modifier::BOLD)
        } else if state.is_closed() {
            theme
                .dim()
                .add_modifier(Modifier::CROSSED_OUT)
                .patch(base_bg)
        } else if matches!(role, Role::Group | Role::Track) && mark.is_empty() {
            if let Some(c) = snap.color(item) {
                Style::default()
                    .fg(theme.area_color(&c))
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg)
            } else {
                theme.bold().patch(base_bg)
            }
        } else if is_selected {
            theme.bold().patch(base_bg)
        } else if matches!(role, Role::Group | Role::Track) {
            theme.bold()
        } else {
            theme.text()
        };

        spans.push(Span::styled(title_text, title_style));
        spans.extend(prog_spans);

        let used = left_w + title_w + prog_w + reserve_right;
        let pad = width.saturating_sub(used);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), base_bg));
        }
        spans.extend(right_spans);

        frame.render_widget(Paragraph::new(Line::from(spans)).style(base_bg), row_rect);
    }

    render_scrollbar(frame, area, rows.len(), viewport, tasks.tree_scroll, theme);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{Local, TimeZone};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tasks::config::{DEFAULT_CONFIG, parse_config};

    fn make_item(id: &str, item_type: &str, title: &str, parent: Option<&str>) -> Item {
        Item {
            id: id.into(),
            item_type: item_type.into(),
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
        }
    }

    fn sample_snap() -> Snapshot {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
        let mut t1 = make_item("t1", "task", "Sweep sensors", Some("p1"));
        t1.focus = true;
        t1.due = Some("2026-12-31".into());
        let mut t2 = make_item("t2", "task", "Archived work", Some("p1"));
        t2.status = "done".into();
        Snapshot::new(
            vec![
                make_item("a1", "area", "Research", None),
                make_item("p1", "project", "Scify", Some("a1")),
                t1,
                t2,
            ],
            cfg,
            now,
        )
    }

    #[test]
    fn build_tree_rows_respects_zoom_fold_and_filter_ancestors() {
        let snap = sample_snap();
        let mut tasks = TasksState::default();

        // Default: closed t2 excluded
        let rows = build_tree_rows(&snap, &tasks);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].id, "a1");
        assert_eq!(rows[1].id, "p1");
        assert_eq!(rows[2].id, "t1");
        assert_eq!(rows[2].depth, 2);

        // Folding a1 hides children when unfiltered
        tasks.folded.insert("a1".into());
        let folded_rows = build_tree_rows(&snap, &tasks);
        assert_eq!(folded_rows.len(), 1);
        assert!(folded_rows[0].is_folded);

        // Search forces ancestors open so matching leaf appears
        tasks.search_query = "sweep".into();
        let search_rows = build_tree_rows(&snap, &tasks);
        assert_eq!(search_rows.len(), 3);
        assert!(!search_rows[0].is_folded);

        // Zoom into p1 starts its children at depth 0
        tasks.search_query.clear();
        tasks.folded.clear();
        tasks.zoom_root = Some("p1".into());
        let zoomed = build_tree_rows(&snap, &tasks);
        assert_eq!(zoomed.len(), 1);
        assert_eq!(zoomed[0].id, "t1");
        assert_eq!(zoomed[0].depth, 0);
    }

    #[test]
    fn render_tree_handles_tiny_and_standard_areas() {
        let snap = sample_snap();
        let mut tasks = TasksState::default();
        tasks.selected_id = Some("t1".into());
        let theme = Theme::dark();

        let insp = InspectorState::default();
        for (w, h) in [(0, 0), (5, 3), (40, 12), (80, 24)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut regions = LayoutRegions::default();
            terminal
                .draw(|frame| {
                    render_tree(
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
