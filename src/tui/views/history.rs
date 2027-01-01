//! View 5 — Unified Git History timeline and live syntax-colored diff viewer.

use chrono::{DateTime, Local};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::tasks::history::Commit;
use crate::tui::state::{Focus, HistoryPlaneFilter, HitTarget, LayoutRegions, TasksState};
use crate::tui::theme::Theme;
use crate::tui::views::{
    pane_block, pane_title, render_scrollbar, short_timestamp, truncate_width, wrapped_line_count,
};

/// Filter `tasks.commits` by `tasks.history_plane` and `tasks.search_query`.
pub fn filtered_commits(tasks: &TasksState) -> Vec<&Commit> {
    let words: Vec<String> = tasks
        .search_query
        .split_whitespace()
        .map(|w| w.to_lowercase())
        .collect();

    tasks
        .commits
        .iter()
        .filter(|c| commit_matches(c, tasks.history_plane, &words))
        .collect()
}

fn commit_matches(c: &Commit, plane: HistoryPlaneFilter, words: &[String]) -> bool {
    match plane {
        HistoryPlaneFilter::All => {}
        HistoryPlaneFilter::Tasks => {
            if c.plane.eq_ignore_ascii_case("kb") {
                return false;
            }
        }
        HistoryPlaneFilter::Kb => {
            if !c.plane.eq_ignore_ascii_case("kb") {
                return false;
            }
        }
    }
    if words.is_empty() {
        return true;
    }
    let summary = c.summary.to_lowercase();
    let actor = c.actor.to_lowercase();
    let rev = c.rev.to_lowercase();
    let op = c.op.to_lowercase();
    let pl = c.plane.to_lowercase();

    words.iter().all(|w| {
        summary.contains(w.as_str())
            || actor.contains(w.as_str())
            || rev.contains(w.as_str())
            || op.contains(w.as_str())
            || pl.contains(w.as_str())
            || c.paths.keys().any(|p| p.to_lowercase().contains(w.as_str()))
    })
}

/// Format an RFC3339 commit timestamp as compact relative time (`4m ago`, `2h ago`, `Dec 30`).
fn format_commit_time(at: &str) -> String {
    let now = Local::now();
    if let Ok(dt) = DateTime::parse_from_rfc3339(at.trim()) {
        let secs = (now.timestamp() - dt.timestamp()).max(0);
        if secs < 60 {
            return "just now".to_string();
        }
        if secs < 3600 {
            return format!("{}m ago", secs / 60);
        }
        if secs < 86_400 {
            return format!("{}h ago", secs / 3600);
        }
        if secs < 7 * 86_400 {
            return format!("{}d ago", secs / 86_400);
        }
    }
    short_timestamp(at, now.date_naive())
}

/// Render left-hand commit list pane for View 5 (`History`).
#[allow(clippy::too_many_arguments)]
pub fn render_history_list(
    frame: &mut Frame,
    area: Rect,
    tasks: &mut TasksState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::Main));

    let focused = focus == Focus::Main;
    let words: Vec<String> = tasks
        .search_query
        .split_whitespace()
        .map(|w| w.to_lowercase())
        .collect();
    let matching_indices: Vec<usize> = tasks
        .commits
        .iter()
        .enumerate()
        .filter(|(_, c)| commit_matches(c, tasks.history_plane, &words))
        .map(|(i, _)| i)
        .collect();

    let title = if tasks.history_plane == HistoryPlaneFilter::All {
        format!("History ({})", matching_indices.len())
    } else {
        format!(
            "History · {} ({})",
            tasks.history_plane.label(),
            matching_indices.len()
        )
    };

    let block = pane_block(pane_title(title, focused, theme), focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if matching_indices.is_empty() {
        tasks.history_idx = 0;
        tasks.history_scroll = 0;
        let msg = if !tasks.search_query.trim().is_empty()
            || tasks.history_plane != HistoryPlaneFilter::All
        {
            "No commits match current filter. Press f to cycle plane or Esc to clear."
        } else {
            "No commits in history yet."
        };
        let y_off = (inner.height / 3).min(inner.height.saturating_sub(1));
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(format!("  {msg}"), theme.muted())))
                .wrap(Wrap { trim: true }),
            Rect {
                x: inner.x,
                y: inner.y.saturating_add(y_off),
                width: inner.width,
                height: inner.height.saturating_sub(y_off),
            },
        );
        return;
    }

    if tasks.history_idx >= matching_indices.len() {
        tasks.history_idx = matching_indices.len() - 1;
    }

    let viewport = inner.height as usize;
    if tasks.history_idx < tasks.history_scroll {
        tasks.history_scroll = tasks.history_idx;
    } else if tasks.history_idx >= tasks.history_scroll.saturating_add(viewport) {
        tasks.history_scroll = tasks.history_idx.saturating_add(1).saturating_sub(viewport);
    }
    let max_scroll = matching_indices.len().saturating_sub(viewport);
    if tasks.history_scroll > max_scroll {
        tasks.history_scroll = max_scroll;
    }

    let width = inner.width as usize;

    for (vis_pos, &commit_idx) in matching_indices
        .iter()
        .enumerate()
        .skip(tasks.history_scroll)
        .take(viewport)
    {
        let filtered_idx = vis_pos;
        let y = inner
            .y
            .saturating_add((filtered_idx - tasks.history_scroll) as u16);
        let row_rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: 1,
        };
        regions.push(row_rect, HitTarget::HistoryCommit { idx: filtered_idx });

        let c = &tasks.commits[commit_idx];
        let is_selected = filtered_idx == tasks.history_idx;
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

        // Plane pill (`tasks` vs `kb`)
        let is_kb = c.plane.eq_ignore_ascii_case("kb");
        let (pill_label, pill_fg) = if is_kb {
            (" kb ", theme.kb_badge)
        } else {
            ("tasks", theme.accent)
        };
        let pill_text = format!(" {pill_label} ");
        let pill_w = pill_text.width();
        spans.push(Span::styled(
            pill_text,
            Style::default()
                .fg(pill_fg)
                .bg(if is_selected { row_bg } else { theme.panel }),
        ));
        spans.push(Span::styled(" ", base_bg));
        left_w += pill_w + 1;

        // Undo glyph ONLY when `c.undoes.is_some() && c.summary.starts_with("Undid:")`
        let is_undo = c.undoes.is_some() && c.summary.starts_with("Undid:");
        if is_undo {
            spans.push(Span::styled(
                "↩ ",
                Style::default().fg(theme.warn).patch(base_bg),
            ));
            left_w += 2;
        }

        // Right side: relative time + file count
        let time_str = format_commit_time(&c.at);
        let file_count = c.paths.len();
        let right_text = if width >= 44 {
            format!(" {time_str} · {file_count}f ")
        } else {
            format!(" {time_str} ")
        };
        let right_w = right_text.width();

        let reserve_right = if left_w + right_w + 8 <= width {
            right_w
        } else {
            0
        };
        let summary_budget = width.saturating_sub(left_w + reserve_right);
        let summary_text = truncate_width(&c.summary, summary_budget);
        let summary_w = summary_text.width();
        let summary_style = if is_selected {
            theme.bold().patch(base_bg)
        } else {
            theme.text()
        };
        spans.push(Span::styled(summary_text, summary_style));

        let pad = width.saturating_sub(left_w + summary_w + reserve_right);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), base_bg));
        }
        if reserve_right > 0 {
            spans.push(Span::styled(right_text, theme.dim().patch(base_bg)));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)).style(base_bg), row_rect);
    }

    render_scrollbar(
        frame,
        area,
        matching_indices.len(),
        viewport,
        tasks.history_scroll,
        theme,
    );
}

/// Render right-hand live diff pane for View 5 (`History`), clamping `history_diff_scroll`
/// against true wrapped line counts.
#[allow(clippy::too_many_arguments)]
pub fn render_history_diff(
    frame: &mut Frame,
    area: Rect,
    tasks: &mut TasksState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::HistoryDiff));

    let focused = focus == Focus::HistoryDiff;
    let commits = filtered_commits(tasks);
    let selected = commits.get(tasks.history_idx).copied();

    let title = match selected {
        Some(c) => {
            let short: String = c.rev.chars().take(8).collect();
            format!("Diff · {short}")
        }
        None => "Diff".to_string(),
    };
    let block = pane_block(pane_title(title, focused, theme), focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let Some(commit) = selected else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  Select a commit to inspect its diff.",
                theme.muted(),
            ))),
            inner,
        );
        return;
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let short_sha: String = commit.rev.chars().take(8).collect();
    let plane_color = if commit.plane.eq_ignore_ascii_case("kb") {
        theme.kb_badge
    } else {
        theme.accent
    };

    // Metadata header
    lines.push(Line::from(vec![
        Span::styled(" ", Style::default()),
        Span::styled(commit.summary.clone(), theme.bold()),
    ]));
    lines.push(Line::from(vec![
        Span::styled(" ", Style::default()),
        Span::styled(short_sha, Style::default().fg(theme.accent)),
        Span::styled(" · ", theme.dim()),
        Span::styled(commit.at.clone(), theme.muted()),
        Span::styled(" · ", theme.dim()),
        Span::styled(commit.actor.clone(), theme.text()),
    ]));
    lines.push(Line::from(vec![
        Span::styled(" op: ", theme.dim()),
        Span::styled(commit.op.clone(), theme.text()),
        Span::styled("  plane: ", theme.dim()),
        Span::styled(commit.plane.clone(), Style::default().fg(plane_color)),
        Span::styled(format!("  files: {}", commit.paths.len()), theme.muted()),
    ]));

    if !commit.paths.is_empty() {
        let max_list = 4usize;
        let path_list: Vec<&str> = commit.paths.keys().take(max_list).map(String::as_str).collect();
        let more = commit.paths.len().saturating_sub(max_list);
        let suffix = if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        };
        lines.push(Line::from(Span::styled(
            format!(" {}{}", path_list.join(", "), suffix),
            theme.dim(),
        )));
    }

    let hr_w = (inner.width as usize).saturating_sub(2);
    lines.push(Line::from(Span::styled(
        format!(" {}", "─".repeat(hr_w)),
        Style::default().fg(theme.border),
    )));

    // Syntax-colored unified diff body
    if tasks.selected_diff.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            " (no textual diff available)",
            theme.dim(),
        )));
    } else {
        for raw_line in tasks.selected_diff.lines() {
            let styled = if raw_line.starts_with("=== ") {
                Line::from(Span::styled(
                    format!(" {raw_line}"),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if raw_line.starts_with("+++ ") || raw_line.starts_with("--- ") {
                Line::from(Span::styled(format!(" {raw_line}"), theme.bold()))
            } else if raw_line.starts_with("@@") {
                Line::from(Span::styled(
                    format!(" {raw_line}"),
                    Style::default().fg(theme.accent),
                ))
            } else if raw_line.starts_with('+') {
                Line::from(Span::styled(
                    format!(" {raw_line}"),
                    Style::default().fg(theme.ok),
                ))
            } else if raw_line.starts_with('-') {
                Line::from(Span::styled(
                    format!(" {raw_line}"),
                    Style::default().fg(theme.alarm),
                ))
            } else {
                Line::from(Span::styled(format!(" {raw_line}"), theme.muted()))
            };
            lines.push(styled);
        }
    }

    let total = wrapped_line_count(&lines, inner.width);
    let viewport = inner.height as usize;
    let clamped_scroll = (tasks.history_diff_scroll as usize).min(total.saturating_sub(viewport));
    tasks.history_diff_scroll = clamped_scroll as u16;

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((tasks.history_diff_scroll, 0)),
        inner,
    );
    render_scrollbar(frame, area, total, viewport, clamped_scroll, theme);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    fn make_commit(rev: &str, plane: &str, summary: &str, undoes: Option<&str>) -> Commit {
        let mut paths = BTreeMap::new();
        paths.insert("items/a1.yaml".into(), (None, Some("abc".into())));
        Commit {
            rev: rev.into(),
            at: "2026-12-31T10:00:00+00:00".into(),
            actor: "user".into(),
            summary: summary.into(),
            op: "add".into(),
            plane: plane.into(),
            undoes: undoes.map(str::to_string),
            paths,
        }
    }

    #[test]
    fn filtered_commits_filters_by_plane_and_query() {
        let mut tasks = TasksState::default();
        tasks.commits = vec![
            make_commit("11111111", "tasks", "Add sensor task", None),
            make_commit("22222222", "kb", "Add Ortiz paper", None),
            make_commit("33333333", "tasks", "Undid: Add sensor task", Some("11111111")),
        ];

        assert_eq!(filtered_commits(&tasks).len(), 3);
        tasks.history_plane = HistoryPlaneFilter::Kb;
        assert_eq!(filtered_commits(&tasks).len(), 1);
        assert_eq!(filtered_commits(&tasks)[0].rev, "22222222");

        tasks.history_plane = HistoryPlaneFilter::All;
        tasks.search_query = "undid sensor".into();
        assert_eq!(filtered_commits(&tasks).len(), 1);
        assert_eq!(filtered_commits(&tasks)[0].rev, "33333333");
    }

    #[test]
    fn history_views_render_cleanly_on_tiny_and_normal_sizes() {
        let mut tasks = TasksState::default();
        tasks.commits = vec![
            make_commit("11111111", "tasks", "Undid: Remove item", Some("00000000")),
            make_commit("22222222", "kb", "Redid: Update note", Some("11111111")),
        ];
        tasks.selected_diff = "=== items/a1.yaml\n@@ -1,2 +1,2 @@\n-old\n+new\n ctx\n".into();
        let theme = Theme::dark();

        for (w, h) in [(0, 0), (8, 4), (60, 20)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut regions = LayoutRegions::default();
            terminal
                .draw(|frame| {
                    render_history_list(
                        frame,
                        frame.area(),
                        &mut tasks,
                        Focus::Main,
                        &theme,
                        &mut regions,
                    );
                    render_history_diff(
                        frame,
                        frame.area(),
                        &mut tasks,
                        Focus::HistoryDiff,
                        &theme,
                        &mut regions,
                    );
                })
                .unwrap();
        }
    }
}
