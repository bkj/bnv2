//! Global TUI chrome: Top Bar, conditional Breadcrumb & Filter Bar, Bottom Status Bar,
//! tiny-terminal guard, and `bn doctor` overlay.

use std::time::Duration;

use chrono::Datelike;
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::kb::model::{DocStatus, PLAIN_NOTE_MARK, ReadingStatus};
use crate::tasks::config::Config;
use crate::tasks::model::State;
use crate::tasks::snapshot::{Bucket, Snapshot};
use crate::tui::help::centered_rect;
use crate::tui::state::{
    BgJob, Focus, HistoryPlaneFilter, HitTarget, KbLens, KbScopeFilter, KbState, LayoutRegions,
    PinnedPane, SplitState, TasksState, TasksView, Toast, ToastLevel, Workspace, zoom_breadcrumbs,
};
use crate::tui::theme::Theme;
use crate::tui::views::{
    is_item_overdue, pane_block, pane_title, render_scrollbar, truncate_width, wrapped_line_count,
};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const TOAST_TTL: Duration = Duration::from_secs(4);

/// Whether the conditional Row 1 Breadcrumb & Filter Bar should be shown.
pub fn has_breadcrumb_bar(
    workspace: Workspace,
    tasks: &TasksState,
    kb: &KbState,
    split: &SplitState,
) -> bool {
    match workspace {
        Workspace::Tasks => {
            tasks.zoom_root.is_some()
                || !tasks.search_query.trim().is_empty()
                || tasks.focus_only
                || tasks.show_closed
                || (tasks.view == TasksView::History
                    && tasks.history_plane != HistoryPlaneFilter::All)
        }
        Workspace::Kb => {
            kb.selected_scope.is_some()
                || !kb.search_query.trim().is_empty()
                || kb.scope_filter != KbScopeFilter::All
                || !kb.include_full_text
                || split.pinned.is_some()
                || split.zen_maximized
                || split.awaiting_ctrl_w
        }
    }
}

/// Render Row 0 Top Bar: workspace pills, view/lens tabs, spinner, overdue count, date, and `?`.
#[allow(clippy::too_many_arguments)]
pub fn render_top_bar(
    frame: &mut Frame,
    area: Rect,
    workspace: Workspace,
    tasks: &TasksState,
    kb: &KbState,
    snap: &Snapshot,
    bg_job: Option<&BgJob>,
    spinner_tick: usize,
    sound_enabled: bool,
    legend_open: bool,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let bg_style = Style::default().bg(theme.surface);
    let mut left_spans: Vec<Span<'static>> = Vec::new();
    let mut cursor_x = area.x;

    let push_clickable = |spans: &mut Vec<Span<'static>>,
                          cx: &mut u16,
                          text: String,
                          style: Style,
                          target: Option<HitTarget>,
                          regions: &mut LayoutRegions| {
        let w = text.width() as u16;
        if let Some(t) = target {
            if *cx < area.x.saturating_add(area.width) && w > 0 {
                let avail = area.x.saturating_add(area.width).saturating_sub(*cx);
                regions.push(
                    Rect {
                        x: *cx,
                        y: area.y,
                        width: w.min(avail),
                        height: 1,
                    },
                    t,
                );
            }
        }
        *cx = cx.saturating_add(w);
        spans.push(Span::styled(text, style));
    };

    // Leading pad
    push_clickable(&mut left_spans, &mut cursor_x, " ".into(), bg_style, None, regions);

    // Workspace pills
    let tasks_style = if workspace == Workspace::Tasks {
        theme.tab_active()
    } else {
        theme.tab_inactive().bg(theme.surface)
    };
    let kb_style = if workspace == Workspace::Kb {
        theme.tab_active()
    } else {
        theme.tab_inactive().bg(theme.surface)
    };
    push_clickable(
        &mut left_spans,
        &mut cursor_x,
        " Tasks ".into(),
        tasks_style,
        Some(HitTarget::WorkspaceTab(Workspace::Tasks)),
        regions,
    );
    push_clickable(&mut left_spans, &mut cursor_x, " ".into(), bg_style, None, regions);
    push_clickable(
        &mut left_spans,
        &mut cursor_x,
        " KB ".into(),
        kb_style,
        Some(HitTarget::WorkspaceTab(Workspace::Kb)),
        regions,
    );
    push_clickable(
        &mut left_spans,
        &mut cursor_x,
        " (Tab)".into(),
        theme.dim().bg(theme.surface),
        None,
        regions,
    );

    // Separator
    push_clickable(
        &mut left_spans,
        &mut cursor_x,
        " │ ".into(),
        theme.dim().bg(theme.surface),
        None,
        regions,
    );

    // View tabs (Tasks) or Lens tabs (KB)
    match workspace {
        Workspace::Tasks => {
            for (idx, view) in TasksView::ALL.iter().copied().enumerate() {
                if idx > 0 {
                    push_clickable(
                        &mut left_spans,
                        &mut cursor_x,
                        " ".into(),
                        bg_style,
                        None,
                        regions,
                    );
                }
                let active = tasks.view == view;
                let style = if active {
                    Style::default()
                        .fg(theme.accent)
                        .bg(theme.surface)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                } else {
                    theme.muted().bg(theme.surface)
                };
                let label = format!("{} {}", view.number(), view.label());
                push_clickable(
                    &mut left_spans,
                    &mut cursor_x,
                    label,
                    style,
                    Some(HitTarget::TasksViewTab(view)),
                    regions,
                );
            }
        }
        Workspace::Kb => {
            for (idx, lens) in KbLens::ALL.iter().copied().enumerate() {
                if idx > 0 {
                    push_clickable(
                        &mut left_spans,
                        &mut cursor_x,
                        " ".into(),
                        bg_style,
                        None,
                        regions,
                    );
                }
                let active = kb.selected_scope.is_none() && kb.lens == lens;
                let style = if active {
                    Style::default()
                        .fg(theme.accent)
                        .bg(theme.surface)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                } else {
                    theme.muted().bg(theme.surface)
                };
                let label = format!("{} {}", lens.number(), lens.label());
                push_clickable(
                    &mut left_spans,
                    &mut cursor_x,
                    label,
                    style,
                    Some(HitTarget::KbLensTab(lens)),
                    regions,
                );
            }
        }
    }

    let left_used = cursor_x.saturating_sub(area.x) as usize;
    let total_w = area.width as usize;

    // Build right-side items with progressive auto-elision for narrow widths (<100 or tight space).
    let overdue_count = snap
        .items()
        .iter()
        .filter(|i| is_item_overdue(snap, i))
        .count();

    let today = snap.today();
    let date_str = format!("{} {}", today.format("%a %b"), today.day());

    let mut right_parts: Vec<Span<'static>> = Vec::new();
    let mut right_w = 0usize;
    let budget = total_w.saturating_sub(left_used.saturating_add(2));

    // Always try to show active spinner first if a background job is running.
    if let Some(job) = bg_job {
        let frame_glyph = SPINNER_FRAMES[spinner_tick % SPINNER_FRAMES.len()];
        let max_job_w = budget.saturating_sub(14).min(32);
        if max_job_w >= 6 {
            let text = format!("{frame_glyph} {}", truncate_width(&job.label, max_job_w));
            let w = text.width();
            if right_w + w <= budget {
                right_parts.push(Span::styled(
                    text,
                    Style::default()
                        .fg(theme.accent)
                        .bg(theme.surface)
                        .add_modifier(Modifier::BOLD),
                ));
                right_w += w;
            }
        }
    }

    if overdue_count > 0 {
        let sep = if right_parts.is_empty() { "" } else { "  " };
        let text = format!("{sep}{overdue_count} late");
        let w = text.width();
        if right_w + w <= budget {
            right_parts.push(Span::styled(
                text,
                Style::default()
                    .fg(theme.alarm)
                    .bg(theme.surface)
                    .add_modifier(Modifier::BOLD),
            ));
            right_w += w;
        }
    }

    // Show today's date when >= 92 cols (or plenty of space)
    if total_w >= 92 {
        let sep = if right_parts.is_empty() { "" } else { "  " };
        let text = format!("{sep}{date_str}");
        let w = text.width();
        if right_w + w + 3 <= budget {
            right_parts.push(Span::styled(text, theme.muted().bg(theme.surface)));
            right_w += w;
        }
    }

    // Trailing clickable `♪` sound toggle + `L` legend toggle + `?` help cue
    let sep = if right_parts.is_empty() { "" } else { "  " };
    let sound_text = format!("{sep}♪");
    let legend_text = "  L";
    let help_text = "  ? ";
    let mut sound_x_offset: Option<(usize, usize)> = None;
    let mut legend_x_offset: Option<(usize, usize)> = None;
    if right_w + sound_text.width() + legend_text.width() + help_text.width() <= budget {
        let s_style = if sound_enabled {
            Style::default()
                .fg(theme.accent)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD)
        } else {
            theme
                .dim()
                .bg(theme.surface)
                .add_modifier(Modifier::CROSSED_OUT)
        };
        if !sep.is_empty() {
            right_parts.push(Span::styled(sep, bg_style));
            right_w += sep.width();
        }
        sound_x_offset = Some((right_w, 1));
        right_parts.push(Span::styled("♪", s_style));
        right_w += 1;

        let l_style = if legend_open {
            Style::default()
                .fg(theme.accent)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD)
        } else {
            theme.dim().bg(theme.surface)
        };
        legend_x_offset = Some((right_w, legend_text.width()));
        right_parts.push(Span::styled(legend_text, l_style));
        right_w += legend_text.width();
        right_parts.push(Span::styled(help_text, theme.dim().bg(theme.surface)));
        right_w += help_text.width();
    } else if right_w + 2 <= budget {
        right_parts.push(Span::styled("? ", theme.dim().bg(theme.surface)));
        right_w += 2;
    }

    let pad_w = total_w.saturating_sub(left_used.saturating_add(right_w));
    if let Some((offset_in_right, s_w)) = sound_x_offset {
        let sx = area
            .x
            .saturating_add((left_used + pad_w + offset_in_right) as u16);
        regions.push(
            Rect {
                x: sx,
                y: area.y,
                width: s_w as u16,
                height: 1,
            },
            HitTarget::ToggleSound,
        );
    }
    if let Some((offset_in_right, l_w)) = legend_x_offset {
        let lx = area
            .x
            .saturating_add((left_used + pad_w + offset_in_right) as u16);
        regions.push(
            Rect {
                x: lx,
                y: area.y,
                width: l_w as u16,
                height: 1,
            },
            HitTarget::ToggleLegend,
        );
    }
    let mut all_spans = left_spans;
    if pad_w > 0 {
        all_spans.push(Span::styled(" ".repeat(pad_w), bg_style));
    }
    all_spans.extend(right_parts);

    frame.render_widget(Paragraph::new(Line::from(all_spans)).style(bg_style), area);
}

/// Render a compact, config-driven Legend popup anchored to the lower-right corner above the status bar.
pub fn render_legend_popup(
    frame: &mut Frame,
    area: Rect,
    config: &Config,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width < 32 || area.height < 12 {
        return;
    }

    let default_spec = config.type_or_fallback(&config.default_type);
    let label_for = |st: State, doc: DocStatus| -> String {
        let tw = default_spec.status_for(st).unwrap_or(doc.as_str());
        if tw == doc.as_str() {
            tw.to_string()
        } else {
            format!("{tw}/{}", doc.as_str())
        }
    };

    let mut lines: Vec<Line<'static>> = vec![
        Line::from(Span::styled(
            " Lifecycle (Tasks/Docs · Sources)",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(vec![
            Span::styled(format!("  {} ", State::Open.mark()), theme.dim()),
            Span::styled(format!("{:<10}", label_for(State::Open, DocStatus::Todo)), theme.text()),
            Span::styled("· ", theme.dim()),
            Span::styled(ReadingStatus::Unread.as_str(), theme.muted()),
        ]),
        Line::from(vec![
            Span::styled(
                format!("  {} ", State::Active.mark()),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{:<10}", label_for(State::Active, DocStatus::Active)), theme.text()),
            Span::styled("· ", theme.dim()),
            Span::styled(ReadingStatus::Reading.as_str(), Style::default().fg(theme.accent)),
        ]),
        Line::from(vec![
            Span::styled(format!("  {} ", State::Waiting.mark()), Style::default().fg(theme.warn)),
            Span::styled(label_for(State::Waiting, DocStatus::Waiting), theme.text()),
        ]),
        Line::from(vec![
            Span::styled(format!("  {} ", State::Done.mark()), Style::default().fg(theme.ok)),
            Span::styled(format!("{:<10}", label_for(State::Done, DocStatus::Done)), theme.text()),
            Span::styled("· ", theme.dim()),
            Span::styled(ReadingStatus::Read.as_str(), Style::default().fg(theme.ok)),
        ]),
        Line::from(vec![
            Span::styled(format!("  {} ", State::Dropped.mark()), theme.dim()),
            Span::styled(format!("{:<10}", label_for(State::Dropped, DocStatus::Archived)), theme.text()),
            Span::styled("· ", theme.dim()),
            Span::styled(ReadingStatus::Archived.as_str(), theme.dim()),
        ]),
        Line::from(vec![
            Span::styled(format!("  {PLAIN_NOTE_MARK} "), theme.dim()),
            Span::styled("note (evergreen, no status)", theme.muted()),
        ]),
        Line::default(),
        Line::from(Span::styled(
            " Signals & Types",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(vec![
            Span::styled("  ★ ", Style::default().fg(theme.star).add_modifier(Modifier::BOLD)),
            Span::styled("focus  ", theme.text()),
            Span::styled("! ", Style::default().fg(theme.alarm).add_modifier(Modifier::BOLD)),
            Span::styled("high  ", theme.text()),
            Span::styled("↓ ", theme.dim()),
            Span::styled("low  ", theme.text()),
            Span::styled("⊘ ", Style::default().fg(theme.alarm).add_modifier(Modifier::BOLD)),
            Span::styled("blocked", theme.text()),
        ]),
        Line::from(vec![
            Span::styled("  ≡ ", Style::default().fg(theme.kb_badge)),
            Span::styled("KB link  ", theme.text()),
            Span::styled("↻ ", theme.muted()),
            Span::styled("repeats", theme.text()),
        ]),
    ];

    let mut type_spans = vec![Span::raw("  ")];
    let mut has_marked = false;
    for t in &config.types {
        if !t.mark.is_empty() {
            if has_marked {
                type_spans.push(Span::raw("  "));
            }
            type_spans.push(Span::styled(
                format!("{} ", t.mark),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ));
            type_spans.push(Span::styled(t.label.to_lowercase(), theme.text()));
            has_marked = true;
        }
    }
    if has_marked {
        lines.push(Line::from(type_spans));
    }
    lines.push(Line::from(Span::styled(
        "  Area color: containers & ◆/◷",
        theme.dim(),
    )));

    let content_w = lines.iter().map(|l| l.width()).max().unwrap_or(32);
    let popup_w = ((content_w + 3) as u16).clamp(32, area.width.saturating_sub(2));
    let popup_h = ((lines.len() + 2) as u16).min(area.height.saturating_sub(2));

    // Anchor cleanly in the lower-right corner just above the 1-row bottom status bar.
    let popup_x = area.x.saturating_add(area.width).saturating_sub(popup_w + 1).max(area.x);
    let popup_y = area.y.saturating_add(area.height).saturating_sub(popup_h + 1).max(area.y);
    let popup = Rect {
        x: popup_x,
        y: popup_y,
        width: popup_w,
        height: popup_h,
    };

    frame.render_widget(Clear, popup);
    regions.push(popup, HitTarget::ToggleLegend);

    let block = pane_block(
        pane_title("Legend (l / Esc)", true, theme),
        true,
        theme,
    )
    .style(Style::default().bg(theme.surface));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme.surface)),
        inner,
    );
}

/// Render conditional Row 1 Breadcrumb & Active Filter Pills bar.
#[allow(clippy::too_many_arguments)]
pub fn render_breadcrumb_bar(
    frame: &mut Frame,
    area: Rect,
    workspace: Workspace,
    tasks: &TasksState,
    kb: &KbState,
    split: &SplitState,
    pinned_entry_title: Option<&str>,
    snap: &Snapshot,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let bg_style = Style::default().bg(theme.panel);
    let mut left_spans: Vec<Span<'static>> = Vec::new();
    let mut cursor_x = area.x;
    let right_limit = area.x.saturating_add(area.width);

    let push_seg = |spans: &mut Vec<Span<'static>>,
                    cx: &mut u16,
                    text: String,
                    style: Style,
                    target: Option<HitTarget>,
                    regions: &mut LayoutRegions| {
        if *cx >= right_limit {
            return;
        }
        let avail = right_limit.saturating_sub(*cx) as usize;
        let fitted = truncate_width(&text, avail);
        let w = fitted.width() as u16;
        if w == 0 {
            return;
        }
        if let Some(t) = target {
            regions.push(
                Rect {
                    x: *cx,
                    y: area.y,
                    width: w,
                    height: 1,
                },
                t,
            );
        }
        *cx = cx.saturating_add(w);
        spans.push(Span::styled(fitted, style));
    };

    push_seg(&mut left_spans, &mut cursor_x, " ".into(), bg_style, None, regions);

    let mut has_crumbs = false;

    match workspace {
        Workspace::Tasks => {
            if tasks.zoom_root.is_some() {
                has_crumbs = true;
                let dimmed = tasks.view == TasksView::History;
                let root_style = if dimmed {
                    theme.dim().bg(theme.panel)
                } else {
                    theme.muted().bg(theme.panel)
                };
                push_seg(
                    &mut left_spans,
                    &mut cursor_x,
                    "Everything".into(),
                    root_style,
                    Some(HitTarget::BreadcrumbRoot),
                    regions,
                );
                let crumbs = zoom_breadcrumbs(snap, tasks.zoom_root.as_deref());
                let last_idx = crumbs.len().saturating_sub(1);
                for (idx, (id, title)) in crumbs.into_iter().enumerate() {
                    push_seg(
                        &mut left_spans,
                        &mut cursor_x,
                        " › ".into(),
                        theme.dim().bg(theme.panel),
                        None,
                        regions,
                    );
                    let st = if dimmed {
                        theme.dim().bg(theme.panel)
                    } else if idx == last_idx {
                        theme.bold().bg(theme.panel)
                    } else {
                        theme.muted().bg(theme.panel)
                    };
                    push_seg(
                        &mut left_spans,
                        &mut cursor_x,
                        truncate_width(&title, 24),
                        st,
                        Some(HitTarget::BreadcrumbItem(id)),
                        regions,
                    );
                }
            }

            // Active filter pills
            let mut pills: Vec<(String, Style)> = Vec::new();
            if !tasks.search_query.trim().is_empty() {
                pills.push((
                    format!("[/ {} ×]", truncate_width(tasks.search_query.trim(), 18)),
                    Style::default().fg(theme.accent).bg(theme.panel),
                ));
            }
            if tasks.focus_only {
                pills.push((
                    "[★ focus ×]".into(),
                    Style::default().fg(theme.star).bg(theme.panel),
                ));
            }
            if tasks.show_closed {
                pills.push((
                    "[+done ×]".into(),
                    theme.muted().bg(theme.panel),
                ));
            }
            if tasks.view == TasksView::History && tasks.history_plane != HistoryPlaneFilter::All {
                pills.push((
                    format!("[plane: {} ×]", tasks.history_plane.label()),
                    Style::default().fg(theme.kb_badge).bg(theme.panel),
                ));
            }

            if !pills.is_empty() {
                if has_crumbs {
                    push_seg(
                        &mut left_spans,
                        &mut cursor_x,
                        "  │ ".into(),
                        theme.dim().bg(theme.panel),
                        None,
                        regions,
                    );
                }
                for (idx, (label, style)) in pills.into_iter().enumerate() {
                    if idx > 0 {
                        push_seg(&mut left_spans, &mut cursor_x, " ".into(), bg_style, None, regions);
                    }
                    push_seg(
                        &mut left_spans,
                        &mut cursor_x,
                        label,
                        style,
                        Some(HitTarget::ClearFilters),
                        regions,
                    );
                }
            }
        }
        Workspace::Kb => {
            if let Some(ref scope) = kb.selected_scope {
                has_crumbs = true;
                push_seg(
                    &mut left_spans,
                    &mut cursor_x,
                    "Scopes".into(),
                    theme.muted().bg(theme.panel),
                    Some(HitTarget::BreadcrumbRoot),
                    regions,
                );
                let parts: Vec<&str> = scope.split('/').filter(|s| !s.is_empty()).collect();
                let mut acc = String::new();
                for (idx, seg) in parts.iter().enumerate() {
                    if !acc.is_empty() {
                        acc.push('/');
                    }
                    acc.push_str(seg);
                    push_seg(
                        &mut left_spans,
                        &mut cursor_x,
                        " › ".into(),
                        theme.dim().bg(theme.panel),
                        None,
                        regions,
                    );
                    let st = if idx + 1 == parts.len() {
                        theme.bold().bg(theme.panel)
                    } else {
                        theme.muted().bg(theme.panel)
                    };
                    push_seg(
                        &mut left_spans,
                        &mut cursor_x,
                        truncate_width(seg, 24),
                        st,
                        Some(HitTarget::BreadcrumbItem(acc.clone())),
                        regions,
                    );
                }
            }

            let mut pills: Vec<(String, Style, Option<HitTarget>)> = Vec::new();
            if !kb.search_query.trim().is_empty() {
                pills.push((
                    format!("[/ {} ×]", truncate_width(kb.search_query.trim(), 18)),
                    Style::default().fg(theme.accent).bg(theme.panel),
                    Some(HitTarget::ClearFilters),
                ));
            }
            if kb.scope_filter != KbScopeFilter::All {
                pills.push((
                    format!("[type: {} ×]", kb.scope_filter.label()),
                    Style::default().fg(theme.kb_badge).bg(theme.panel),
                    Some(HitTarget::ClearFilters),
                ));
            }
            if !kb.include_full_text {
                pills.push((
                    "[notes only ×]".into(),
                    Style::default().fg(theme.warn).bg(theme.panel),
                    Some(HitTarget::ClearFilters),
                ));
            }
            if let Some(ref pin) = split.pinned {
                let split_label = match pin {
                    PinnedPane::Sources { .. } => "[SPLIT: Sources]".to_string(),
                    PinnedPane::Tasks { .. } => "[SPLIT: Tasks]".to_string(),
                    PinnedPane::Entry { path, .. } => {
                        let fallback = path
                            .rsplit('/')
                            .next()
                            .unwrap_or(path)
                            .strip_suffix(".md")
                            .unwrap_or(path);
                        let lbl = pinned_entry_title.unwrap_or(fallback);
                        format!("[SPLIT: {}]", truncate_width(lbl, 18))
                    }
                };
                pills.push((
                    split_label,
                    Style::default()
                        .fg(theme.kb_badge)
                        .bg(theme.panel)
                        .add_modifier(Modifier::BOLD),
                    None,
                ));
            }
            if split.zen_maximized {
                pills.push((
                    "[ZEN]".into(),
                    Style::default()
                        .fg(theme.accent)
                        .bg(theme.panel)
                        .add_modifier(Modifier::BOLD),
                    None,
                ));
            }
            if split.awaiting_ctrl_w {
                pills.push((
                    "[Ctrl-w…]".into(),
                    Style::default()
                        .fg(theme.warn)
                        .bg(theme.panel)
                        .add_modifier(Modifier::BOLD),
                    None,
                ));
            }

            if !pills.is_empty() {
                if has_crumbs {
                    push_seg(
                        &mut left_spans,
                        &mut cursor_x,
                        "  │ ".into(),
                        theme.dim().bg(theme.panel),
                        None,
                        regions,
                    );
                }
                for (idx, (label, style, target)) in pills.into_iter().enumerate() {
                    if idx > 0 {
                        push_seg(&mut left_spans, &mut cursor_x, " ".into(), bg_style, None, regions);
                    }
                    push_seg(
                        &mut left_spans,
                        &mut cursor_x,
                        label,
                        style,
                        target,
                        regions,
                    );
                }
            }
        }
    }

    // Far-right `Esc clear` button — ONLY shown when `Esc` will actually clear something.
    let esc_will_clear = match workspace {
        Workspace::Tasks => {
            tasks.zoom_root.is_some()
                || !tasks.search_query.trim().is_empty()
                || tasks.focus_only
                || tasks.show_closed
                || (tasks.view == TasksView::History
                    && tasks.history_plane != HistoryPlaneFilter::All)
        }
        Workspace::Kb => {
            !kb.search_query.trim().is_empty()
                || (kb.selected_scope.is_some() && kb.scope_filter != KbScopeFilter::All)
                || !kb.include_full_text
                || split.zen_maximized
                || split.awaiting_ctrl_w
        }
    };

    let left_used = cursor_x.saturating_sub(area.x) as usize;
    let total_w = area.width as usize;
    let esc_label = "Esc clear ";
    let esc_w = esc_label.width();

    let mut all_spans = left_spans;
    if esc_will_clear && left_used + esc_w + 1 <= total_w {
        let pad = total_w.saturating_sub(left_used + esc_w);
        if pad > 0 {
            all_spans.push(Span::styled(" ".repeat(pad), bg_style));
        }
        let esc_x = area.x.saturating_add((left_used + pad) as u16);
        regions.push(
            Rect {
                x: esc_x,
                y: area.y,
                width: esc_w as u16,
                height: 1,
            },
            HitTarget::ClearFilters,
        );
        all_spans.push(Span::styled(esc_label, theme.dim().bg(theme.panel)));
    } else if left_used < total_w {
        all_spans.push(Span::styled(" ".repeat(total_w - left_used), bg_style));
    }

    frame.render_widget(Paragraph::new(Line::from(all_spans)).style(bg_style), area);
}

/// Render Bottom Status Bar (1 row): contextual key hints on left, Toast or count summary on right.
#[allow(clippy::too_many_arguments)]
pub fn render_status_bar(
    frame: &mut Frame,
    area: Rect,
    workspace: Workspace,
    tasks: &TasksState,
    kb: &KbState,
    split: &SplitState,
    focus: Focus,
    inspector_unsaved: bool,
    snap: &Snapshot,
    toast: Option<&Toast>,
    theme: &Theme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let bg_style = Style::default().bg(theme.surface);
    let total_w = area.width as usize;

    // Right side: active toast (within 4s) or count summary
    let active_toast = toast.filter(|t| t.created.elapsed() < TOAST_TTL);
    let (right_text, right_style) = if let Some(t) = active_toast {
        let (glyph, color) = match t.level {
            ToastLevel::Ok => ("✓", theme.ok),
            ToastLevel::Warn => ("!", theme.warn),
            ToastLevel::Error => ("✗", theme.alarm),
            ToastLevel::Info => ("·", theme.accent),
        };
        let max_toast_w = (total_w / 3).max(20).min(total_w.saturating_sub(2));
        let msg = truncate_width(&format!("{glyph} {}", t.text), max_toast_w);
        (
            format!("{msg} "),
            Style::default()
                .fg(color)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        let summary = match workspace {
            Workspace::Tasks => {
                let live_count = snap.items().iter().filter(|i| snap.is_live(i)).count();
                let focus_count = snap
                    .items()
                    .iter()
                    .filter(|i| snap.bucket(i) == Some(Bucket::Focus))
                    .count();
                if focus_count > 0 {
                    format!("{live_count} items · {focus_count} focus ")
                } else {
                    format!("{live_count} items ")
                }
            }
            Workspace::Kb => {
                let count = if !kb.search_query.trim().is_empty() {
                    kb.search_hits.len()
                } else {
                    kb.entries.len()
                };
                let noun = if count == 1 { "entry" } else { "entries" };
                format!("{count} {noun} ")
            }
        };
        (summary, theme.dim().bg(theme.surface))
    };

    let (mode_pill_text, mode_pill_style) = match focus {
        Focus::TreeCellEdit => (
            " CELL EDIT ",
            Style::default()
                .fg(theme.bg)
                .bg(theme.warn)
                .add_modifier(Modifier::BOLD),
        ),
        Focus::InspectorFieldSelect => (
            " EDIT ",
            Style::default()
                .fg(theme.bg)
                .bg(theme.warn)
                .add_modifier(Modifier::BOLD),
        ),
        Focus::InspectorDropdown => (
            " EDIT · PICK ",
            Style::default()
                .fg(theme.bg)
                .bg(theme.warn)
                .add_modifier(Modifier::BOLD),
        ),
        Focus::InspectorFieldEdit => (
            " EDIT · TYPE ",
            Style::default()
                .fg(theme.bg)
                .bg(theme.warn)
                .add_modifier(Modifier::BOLD),
        ),
        Focus::TaskDescEditor => (
            " DESC EDIT ",
            Style::default()
                .fg(theme.bg)
                .bg(theme.warn)
                .add_modifier(Modifier::BOLD),
        ),
        Focus::KbEditor => (
            " MD EDIT ",
            Style::default()
                .fg(theme.bg)
                .bg(theme.warn)
                .add_modifier(Modifier::BOLD),
        ),
        _ => (
            " NORMAL ",
            Style::default()
                .fg(theme.fg_muted)
                .bg(theme.panel)
                .add_modifier(Modifier::BOLD),
        ),
    };

    let right_w = right_text.width();
    let show_pill = mode_pill_text.width() + right_w + 4 <= total_w;
    let pill_w = if show_pill { mode_pill_text.width() } else { 0 };
    let left_budget = total_w.saturating_sub(pill_w.saturating_add(right_w).saturating_add(2));

    let (hints, left_style) = if workspace == Workspace::Kb && split.awaiting_ctrl_w {
        (
            "[Ctrl-w…] w/←/→ switch · s sources · t tasks · p pin · z zen · q close · Esc cancel"
                .to_string(),
            Style::default()
                .fg(theme.warn)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        )
    } else if focus.is_any_task_edit() && inspector_unsaved {
        (
            match focus {
                Focus::InspectorDropdown => {
                    "UNSAVED · ↑/↓/←/→ choose · Enter save · Ctrl-S save · Esc back".to_string()
                }
                Focus::InspectorFieldEdit => {
                    "UNSAVED · Enter save · Ctrl-S save all · Tab complete · Esc cancel"
                        .to_string()
                }
                Focus::TreeCellEdit => {
                    "UNSAVED · ←/→ cell · ↑/↓ save & row · Enter edit · Ctrl-S save · Esc discard"
                        .to_string()
                }
                _ => {
                    "UNSAVED · Ctrl-S save · ↑/↓ field · Enter edit · Esc discard".to_string()
                }
            },
            Style::default()
                .fg(theme.warn)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (
            contextual_hints(workspace, tasks, focus),
            theme.muted().bg(theme.surface),
        )
    };
    let left_text = if left_budget > 0 {
        format!(" {}", truncate_width(&hints, left_budget.saturating_sub(1)))
    } else {
        String::new()
    };
    let left_w = left_text.width();

    let pad = total_w.saturating_sub(pill_w.saturating_add(left_w).saturating_add(right_w));
    let mut spans = Vec::with_capacity(4);
    if show_pill {
        spans.push(Span::styled(mode_pill_text, mode_pill_style));
    }
    spans.push(Span::styled(left_text, left_style));
    spans.push(Span::styled(" ".repeat(pad), bg_style));
    spans.push(Span::styled(right_text, right_style));
    let line = Line::from(spans);

    frame.render_widget(Paragraph::new(line).style(bg_style), area);
}

fn contextual_hints(workspace: Workspace, tasks: &TasksState, focus: Focus) -> String {
    let closed_hint = if tasks.show_closed {
        "a hide closed"
    } else {
        "a show closed"
    };
    let focus_hint = if tasks.focus_only {
        "f show all"
    } else {
        "f only focus"
    };
    match focus {
        Focus::TreeCellEdit => {
            "←/→ cell · ↑/↓ row · Enter edit · Tab card · l legend · Esc exit".into()
        }
        Focus::InspectorDropdown => "↑/↓/←/→ choose · Enter save · Esc cancel".into(),
        Focus::InspectorFieldEdit => {
            "Enter save · Tab complete · Esc cancel".into()
        }
        Focus::InspectorFieldSelect => {
            if workspace == Workspace::Tasks && tasks.view == TasksView::Tree {
                "↑/↓ field · Enter edit · c cells · l legend · Esc done".into()
            } else {
                "↑/↓ field · Enter edit · l legend · Esc done".into()
            }
        }
        Focus::InspectorView => "Enter edit · E vim · x done · * focus · g log · o open · Esc back".into(),
        Focus::HistoryDiff => "↑/↓ scroll · Ctrl-d/u page · ←/Esc back to commits".into(),
        Focus::CalendarGrid => "←/→/↑/↓ day · [/] month · t today · Enter agenda · n add on day".into(),
        Focus::CalendarAgenda => "↑/↓ item · Enter edit · x done · * focus · n add · ←/Esc grid".into(),
        Focus::KbScopes => "↑/↓ scope · ←/→ fold/entries · Enter entries · n note · A source · / fts".into(),
        Focus::KbEntries => {
            "i edit · n note · o open · T task · e meta · | split · A source · / fts".into()
        }
        Focus::KbPreview => {
            "i edit · ↑/↓ scroll · e meta · E vim · v text · P pin · F zen · c links".into()
        }
        Focus::KbConnections => "↑/↓ link · Enter jump · Ctrl-o back · Esc preview".into(),
        Focus::TaskDescEditor => "[[ link · Ctrl-S save · Esc close".into(),
        Focus::KbEditor => {
            "[[ link · Ctrl-S save · Ctrl-] cite pin · Ctrl-w w switch · Ctrl-w z zen · Esc done"
                .into()
        }
        Focus::PinnedPane => {
            "↑/↓ scroll · y cite into editor · v txt · Ctrl-w w editor · Ctrl-w q close".into()
        }
        Focus::Main if workspace == Workspace::Kb => {
            "i edit · n note · o open · T task · e meta · | split · A source · / fts".into()
        }
        Focus::Main => match tasks.view {
            TasksView::Tree => format!(
                "n new · Enter edit · c cells · z zoom · {closed_hint} · {focus_hint}"
            ),
            TasksView::Now => format!(
                "↑/↓ item · Enter edit · x done · * focus · {closed_hint} · {focus_hint}"
            ),
            TasksView::Calendar => {
                "←/→/↑/↓ day · [/] month · t today · Enter agenda · n add on day".into()
            }
            TasksView::Board => format!(
                "←/→ col · ↑/↓ card · </> move · Enter edit · {closed_hint} · {focus_hint}"
            ),
            TasksView::History => {
                "↑/↓ commit · Enter diff · u undo · r restore · f plane · / find".into()
            }
        },
    }
}

/// Render centered guard card when terminal is below the `40×12` minimum size.
pub fn render_too_small(frame: &mut Frame, area: Rect, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let bg = Style::default().bg(theme.bg);
    let msg = if area.width >= 32 {
        format!(
            "Terminal too small (min 40×12)\nCurrent: {}×{}",
            area.width, area.height
        )
    } else {
        format!("{}×{} < 40×12", area.width, area.height)
    };
    let y_pad = area.height.saturating_sub(2) / 2;
    let mut lines = Vec::new();
    for _ in 0..y_pad {
        lines.push(Line::default());
    }
    for (idx, part) in msg.lines().enumerate() {
        let st = if idx == 0 {
            Style::default()
                .fg(theme.warn)
                .add_modifier(Modifier::BOLD)
        } else {
            theme.muted()
        };
        lines.push(Line::from(Span::styled(
            truncate_width(part, area.width as usize),
            st,
        )));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .alignment(Alignment::Center)
            .style(bg),
        area,
    );
}

/// Render centered scrollable `bn doctor` report overlay, clamping `*scroll` to wrapped bounds.
pub fn render_doctor_overlay(
    frame: &mut Frame,
    area: Rect,
    lines: &[String],
    scroll: &mut u16,
    theme: &Theme,
) {
    if area.width < 10 || area.height < 6 {
        return;
    }
    let popup = centered_rect(82, 82, area);
    frame.render_widget(Clear, popup);

    let block = pane_block(
        pane_title("bn doctor (↑/↓ scroll · Esc close)", true, theme),
        true,
        theme,
    )
    .style(Style::default().bg(theme.surface));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let styled: Vec<Line<'static>> = if lines.is_empty() {
        vec![Line::from(Span::styled(
            "✓ Everything looks healthy.",
            Style::default().fg(theme.ok).add_modifier(Modifier::BOLD),
        ))]
    } else {
        lines
            .iter()
            .map(|l| {
                let trimmed = l.trim_start();
                let st = if trimmed.starts_with('✓')
                    || trimmed.starts_with("OK")
                    || trimmed.contains("healthy")
                {
                    Style::default().fg(theme.ok)
                } else if trimmed.starts_with('✗')
                    || trimmed.starts_with("ERR")
                    || trimmed.starts_with("error")
                {
                    Style::default()
                        .fg(theme.alarm)
                        .add_modifier(Modifier::BOLD)
                } else if trimmed.starts_with('!')
                    || trimmed.starts_with('⚠')
                    || trimmed.starts_with("warn")
                {
                    Style::default().fg(theme.warn)
                } else if trimmed.starts_with('#') || trimmed.ends_with(':') {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    theme.text()
                };
                Line::from(Span::styled(format!(" {l}"), st))
            })
            .collect()
    };

    let total = wrapped_line_count(&styled, inner.width);
    let viewport = inner.height as usize;
    let clamped_scroll = (*scroll as usize).min(total.saturating_sub(viewport));
    *scroll = clamped_scroll as u16;

    frame.render_widget(
        Paragraph::new(styled)
            .wrap(Wrap { trim: false })
            .scroll((*scroll, 0)),
        inner,
    );
    render_scrollbar(frame, popup, total, viewport, clamped_scroll, theme);
}

#[cfg(test)]
mod tests {
    use chrono::{Local, TimeZone};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tasks::config::{DEFAULT_CONFIG, parse_config};

    fn empty_snap() -> Snapshot {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
        Snapshot::new(Vec::new(), cfg, now)
    }

    #[test]
    fn breadcrumb_bar_visibility_tracks_filters_and_zoom() {
        let mut tasks = TasksState::default();
        let mut kb = KbState::new();
        let mut split = SplitState::default();
        assert!(!has_breadcrumb_bar(Workspace::Tasks, &tasks, &kb, &split));
        assert!(!has_breadcrumb_bar(Workspace::Kb, &tasks, &kb, &split));

        tasks.focus_only = true;
        assert!(has_breadcrumb_bar(Workspace::Tasks, &tasks, &kb, &split));
        tasks.focus_only = false;
        tasks.zoom_root = Some("a1".into());
        assert!(has_breadcrumb_bar(Workspace::Tasks, &tasks, &kb, &split));

        kb.selected_scope = Some("scify".into());
        assert!(has_breadcrumb_bar(Workspace::Kb, &tasks, &kb, &split));
        kb.selected_scope = None;
        split.zen_maximized = true;
        assert!(has_breadcrumb_bar(Workspace::Kb, &tasks, &kb, &split));
    }

    #[test]
    fn chrome_renders_without_panicking_on_tiny_and_normal_sizes() {
        let snap = empty_snap();
        let tasks = TasksState::default();
        let kb = KbState::new();
        let split = SplitState::default();
        let theme = Theme::dark();

        for (w, h) in [(0, 0), (1, 1), (20, 5), (80, 24), (140, 40)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut regions = LayoutRegions::default();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    render_top_bar(
                        frame,
                        Rect::new(0, 0, area.width, area.height.min(1)),
                        Workspace::Tasks,
                        &tasks,
                        &kb,
                        &snap,
                        None,
                        0,
                        true,
                        false,
                        &theme,
                        &mut regions,
                    );
                    render_breadcrumb_bar(
                        frame,
                        Rect::new(0, 0, area.width, area.height.min(1)),
                        Workspace::Tasks,
                        &tasks,
                        &kb,
                        &split,
                        None,
                        &snap,
                        &theme,
                        &mut regions,
                    );
                    render_status_bar(
                        frame,
                        Rect::new(0, 0, area.width, area.height.min(1)),
                        Workspace::Tasks,
                        &tasks,
                        &kb,
                        &split,
                        Focus::Main,
                        false,
                        &snap,
                        None,
                        &theme,
                    );
                    render_too_small(frame, area, &theme);
                    let mut doc_scroll = 0u16;
                    render_doctor_overlay(frame, area, &["✓ OK".into()], &mut doc_scroll, &theme);
                })
                .unwrap();
        }
    }
}
