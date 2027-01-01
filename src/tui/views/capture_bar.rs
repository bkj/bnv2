//! Docked bottom Capture / Search / Command / Confirm bar + anchored Tab-completion popup.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::tasks::capture::Captured;
use crate::tasks::model::{Priority, State};
use crate::tui::state::{CaptureKind, CaptureState, ConfirmAction, InputMode};
use crate::tui::theme::Theme;
use crate::tui::views::{pane_block, pane_title, render_inline_editor_spans, truncate_width};

/// Vertical height required for the bottom bar (`2` during Capture, `1` otherwise).
pub fn bottom_bar_height(input_mode: &InputMode) -> u16 {
    match input_mode {
        InputMode::Capture(_) => 2,
        InputMode::Normal
        | InputMode::Search
        | InputMode::Command
        | InputMode::Confirm(_)
        | InputMode::Help { .. }
        | InputMode::Doctor { .. } => 1,
    }
}

/// Render the docked bottom input bar for `Capture`, `Search`, `Command`, or `Confirm`.
pub fn render_bottom_bar(
    frame: &mut Frame,
    area: Rect,
    input_mode: &InputMode,
    capture: &CaptureState,
    theme: &Theme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let bg_style = Style::default().bg(theme.panel);
    let total_w = area.width as usize;

    match input_mode {
        InputMode::Capture(kind) => {
            let line1_rect = Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: 1,
            };
            let is_kb_kind = matches!(
                kind,
                CaptureKind::KbNote { .. }
                    | CaptureKind::KbActiveDoc { .. }
                    | CaptureKind::KbSource { .. }
                    | CaptureKind::KbIdea { .. }
                    | CaptureKind::MoveKb { .. }
            );
            let badge_bg = if is_kb_kind {
                theme.kb_badge
            } else {
                theme.accent
            };
            let badge_raw = format!("[{}]", kind.badge());
            let max_badge_w = (total_w / 2).max(6).min(total_w.saturating_sub(2));
            let badge_text = format!(" {} ", truncate_width(&badge_raw, max_badge_w));
            let badge_w = badge_text.width();

            let mut l1_spans = vec![
                Span::styled(
                    badge_text,
                    Style::default()
                        .bg(badge_bg)
                        .fg(theme.bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ", bg_style),
            ];
            let ed_budget = total_w.saturating_sub(badge_w + 1);
            for s in render_inline_editor_spans(capture, ed_budget, theme) {
                let st = if s.style.bg.is_none() {
                    s.style.patch(bg_style)
                } else {
                    s.style
                };
                l1_spans.push(Span::styled(s.content, st));
            }
            frame.render_widget(Paragraph::new(Line::from(l1_spans)).style(bg_style), line1_rect);

            // Line 2: error, live parsed chips, or contextual helper hint
            if area.height >= 2 {
                let line2_rect = Rect {
                    x: area.x,
                    y: area.y.saturating_add(1),
                    width: area.width,
                    height: 1,
                };
                let l2_line = if let Some(ref err) = capture.error {
                    Line::from(Span::styled(
                        truncate_width(&format!("  ✗ {err}"), total_w),
                        Style::default()
                            .fg(theme.alarm)
                            .bg(theme.panel)
                            .add_modifier(Modifier::BOLD),
                    ))
                } else if kind.is_task_capture() {
                    if let Some(ref cap) = capture.preview {
                        render_captured_chips(cap, kind, total_w, bg_style, theme)
                    } else {
                        Line::from(Span::styled(
                            truncate_width(
                                "  Type title + @place #tag fri 3pm !high * [[kb/ref]] · Tab complete",
                                total_w,
                            ),
                            theme.dim().patch(bg_style),
                        ))
                    }
                } else {
                    let hint = capture_kind_hint(kind);
                    Line::from(Span::styled(
                        truncate_width(&format!("  {hint}"), total_w),
                        theme.dim().patch(bg_style),
                    ))
                };
                frame.render_widget(Paragraph::new(l2_line).style(bg_style), line2_rect);
            }
        }
        InputMode::Search => {
            let prefix = " / ";
            let hint = " Enter keep · Esc clear ";
            let show_hint = total_w >= 44;
            let hint_w = if show_hint { hint.width() } else { 0 };
            let ed_budget = total_w.saturating_sub(prefix.width() + hint_w);

            let mut spans = vec![Span::styled(
                prefix,
                Style::default()
                    .fg(theme.accent)
                    .bg(theme.panel)
                    .add_modifier(Modifier::BOLD),
            )];
            let mut used = prefix.width();
            for s in render_inline_editor_spans(capture, ed_budget, theme) {
                used += s.content.width();
                let st = if s.style.bg.is_none() {
                    s.style.patch(bg_style)
                } else {
                    s.style
                };
                spans.push(Span::styled(s.content, st));
            }
            if show_hint {
                let pad = total_w.saturating_sub(used + hint_w);
                if pad > 0 {
                    spans.push(Span::styled(" ".repeat(pad), bg_style));
                }
                spans.push(Span::styled(hint, theme.dim().patch(bg_style)));
            }
            frame.render_widget(Paragraph::new(Line::from(spans)).style(bg_style), area);
        }
        InputMode::Command => {
            let prefix = " : ";
            let hint = " Tab complete · Enter run ";
            let show_hint = total_w >= 44;
            let hint_w = if show_hint { hint.width() } else { 0 };
            let ed_budget = total_w.saturating_sub(prefix.width() + hint_w);

            let mut spans = vec![Span::styled(
                prefix,
                Style::default()
                    .fg(theme.accent)
                    .bg(theme.panel)
                    .add_modifier(Modifier::BOLD),
            )];
            let mut used = prefix.width();
            for s in render_inline_editor_spans(capture, ed_budget, theme) {
                used += s.content.width();
                let st = if s.style.bg.is_none() {
                    s.style.patch(bg_style)
                } else {
                    s.style
                };
                spans.push(Span::styled(s.content, st));
            }
            if show_hint {
                let pad = total_w.saturating_sub(used + hint_w);
                if pad > 0 {
                    spans.push(Span::styled(" ".repeat(pad), bg_style));
                }
                spans.push(Span::styled(hint, theme.dim().patch(bg_style)));
            }
            frame.render_widget(Paragraph::new(Line::from(spans)).style(bg_style), area);
        }
        InputMode::Confirm(action) => {
            if let ConfirmAction::DiscardEditorChanges { title }
            | ConfirmAction::DiscardTaskDescChanges { title }
            | ConfirmAction::DiscardInspectorChanges { title } = action
            {
                let controls = " — [s] Save · [y] Discard · [Esc] Keep editing ";
                let prefix = " Unsaved edits in “";
                let suffix = "”";
                let title_budget = total_w
                    .saturating_sub(prefix.width() + suffix.width() + controls.width())
                    .max(6);
                let fitted_title = truncate_width(title, title_budget);
                let spans = vec![
                    Span::styled(
                        format!("{prefix}{fitted_title}{suffix}"),
                        Style::default()
                            .fg(theme.warn)
                            .bg(theme.panel)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" — ", theme.dim().patch(bg_style)),
                    Span::styled(
                        "[s]",
                        Style::default()
                            .fg(theme.ok)
                            .bg(theme.panel)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" Save · ", theme.text().patch(bg_style)),
                    Span::styled(
                        "[y]",
                        Style::default()
                            .fg(theme.alarm)
                            .bg(theme.panel)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" Discard · ", theme.text().patch(bg_style)),
                    Span::styled("[Esc]", theme.bold().patch(bg_style)),
                    Span::styled(" Keep editing ", theme.muted().patch(bg_style)),
                ];
                frame.render_widget(Paragraph::new(Line::from(spans)).style(bg_style), area);
                return;
            }

            let prompt = action.prompt();
            let controls = "  [y] Confirm  [n/Esc] Cancel ";
            let controls_w = controls.width();
            let prompt_budget = total_w.saturating_sub(controls_w + 1);
            let prompt_fitted = truncate_width(&prompt, prompt_budget);

            let spans = vec![
                Span::styled(
                    format!(" {prompt_fitted}"),
                    Style::default()
                        .fg(theme.alarm)
                        .bg(theme.panel)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("  ", bg_style),
                Span::styled(
                    "[y]",
                    Style::default()
                        .fg(theme.alarm)
                        .bg(theme.panel)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" Confirm  ", theme.text().patch(bg_style)),
                Span::styled("[n/Esc]", theme.bold().patch(bg_style)),
                Span::styled(" Cancel ", theme.muted().patch(bg_style)),
            ];
            frame.render_widget(Paragraph::new(Line::from(spans)).style(bg_style), area);
        }
        InputMode::Normal | InputMode::Help { .. } | InputMode::Doctor { .. } => {}
    }
}

fn capture_kind_hint(kind: &CaptureKind) -> String {
    match kind {
        CaptureKind::TaskLog { item_title, .. } => {
            format!("Log note on “{item_title}” · Enter save · Esc cancel")
        }
        CaptureKind::MoveTask { item_title, .. } => {
            format!("Move “{item_title}” to @place (empty = root) · Tab complete · Enter move")
        }
        CaptureKind::KbNote { .. } => {
            "Enter note title · Ctrl-E create & edit in $EDITOR · Esc cancel".to_string()
        }
        CaptureKind::KbActiveDoc { .. } => {
            "Enter active doc title · Ctrl-E create & edit in $EDITOR · Esc cancel".to_string()
        }
        CaptureKind::KbSource { .. } => {
            "Paste URL, arXiv ID, DOI, tweet URL, or local file path · Enter fetch async"
                .to_string()
        }
        CaptureKind::KbIdea { .. } => {
            "Quick idea bullet · Enter append · Esc cancel".to_string()
        }
        CaptureKind::MoveKb { old_path } => {
            format!("New relative path for {old_path} · Enter move · Esc cancel")
        }
        _ => "Enter save · Tab complete · Esc cancel".to_string(),
    }
}

fn render_captured_chips(
    cap: &Captured,
    kind: &CaptureKind,
    max_width: usize,
    bg_style: Style,
    theme: &Theme,
) -> Line<'static> {
    if let Some(ref unclear) = cap.unclear {
        return Line::from(Span::styled(
            truncate_width(&format!("  ! {unclear}"), max_width),
            Style::default()
                .fg(theme.alarm)
                .add_modifier(Modifier::BOLD)
                .patch(bg_style),
        ));
    }

    let mut spans: Vec<Span<'static>> = vec![Span::styled("  ↳ ", theme.dim().patch(bg_style))];
    let mut used = 4usize;

    if !cap.title.is_empty() {
        let title_cap = (max_width / 3).max(14);
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("“{}”", truncate_width(&cap.title, title_cap)),
            theme.text(),
        );
    }

    if let Some(ref pt) = cap.parent_title {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[@{}]", truncate_width(pt, 18)),
            Style::default().fg(theme.accent),
        );
    } else if let Some(ref pq) = cap.parent_query {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[@{pq}?]"),
            Style::default().fg(theme.warn),
        );
    } else if let CaptureKind::TaskFromKb {
        default_parent_title: Some(pt),
        ..
    } = kind
    {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[@{}]", truncate_width(pt, 18)),
            Style::default().fg(theme.accent),
        );
    }

    if let Some(ref d) = cap.due {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[due: {d}]"),
            Style::default().fg(theme.warn),
        );
    } else if let Some(ref s) = cap.start {
        let lbl = match cap.end.as_deref() {
            Some(e) => format!("[start: {s}–{e}]"),
            None => format!("[start: {s}]"),
        };
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            lbl,
            Style::default().fg(theme.warn),
        );
    }

    if let Some(ref rep) = cap.repeat {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[↻ {rep}]"),
            Style::default().fg(theme.accent),
        );
    }

    if let Some(ref ty) = cap.item_type {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[/{ty}]"),
            Style::default().fg(theme.accent),
        );
    } else if let Some(ref tpl) = cap.template {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[/{tpl}]"),
            Style::default().fg(theme.accent),
        );
    }

    if let Some(ref status) = cap.status {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[status: {status}]"),
            Style::default().fg(theme.accent),
        );
    }

    if cap.state == Some(State::Done) {
        let lbl = match cap.done_on.as_deref() {
            Some(d) => format!("[/done {d}]"),
            None => "[/done]".to_string(),
        };
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            lbl,
            Style::default().fg(theme.ok),
        );
    }

    for tag in &cap.tags {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[#{tag}]"),
            theme.muted(),
        );
    }

    match cap.priority {
        Some(Priority::High) => push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            "[!high]".into(),
            Style::default()
                .fg(theme.alarm)
                .add_modifier(Modifier::BOLD),
        ),
        Some(Priority::Low) => push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            "[!low]".into(),
            theme.dim(),
        ),
        _ => {}
    }

    if cap.focus {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            "[★]".into(),
            Style::default()
                .fg(theme.star)
                .add_modifier(Modifier::BOLD),
        );
    }

    if let Some(ref kb_ref) = cap.kb_ref {
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[≡ {}]", truncate_width(kb_ref, 22)),
            Style::default().fg(theme.kb_badge),
        );
    }

    if !cap.links.is_empty() {
        let noun = if cap.links.len() == 1 { "link" } else { "links" };
        push_chip(
            &mut spans,
            &mut used,
            max_width,
            bg_style,
            format!("[🔗 {} {noun}]", cap.links.len()),
            Style::default().fg(theme.accent),
        );
    }

    if let Some(warn) = cap.warnings.first() {
        let remain = max_width.saturating_sub(used + 3);
        if remain >= 8 {
            push_chip(
                &mut spans,
                &mut used,
                max_width,
                bg_style,
                format!("! {}", truncate_width(warn, remain)),
                Style::default().fg(theme.warn),
            );
        }
    }

    Line::from(spans)
}

fn push_chip(
    spans: &mut Vec<Span<'static>>,
    used: &mut usize,
    max_width: usize,
    bg_style: Style,
    text: String,
    style: Style,
) {
    let sep = if *used > 4 { " " } else { "" };
    let need = sep.width() + text.width();
    if *used + need > max_width {
        return;
    }
    if !sep.is_empty() {
        spans.push(Span::styled(sep, bg_style));
    }
    spans.push(Span::styled(text, style.patch(bg_style)));
    *used += need;
}

/// Render up to 6 completion candidates anchored directly ABOVE `anchor` (or flipping BELOW
/// when `anchor` is near the top of the frame, such as in an Inspector header field).
pub fn render_completions_popup(
    frame: &mut Frame,
    anchor: Rect,
    capture: &CaptureState,
    theme: &Theme,
) {
    if !capture.show_completions || capture.completions.is_empty() || anchor.width < 10 {
        return;
    }

    let bounds = frame.area();
    let desired_rows = capture.completions.len().min(6);
    let above_h = anchor.y.saturating_sub(bounds.y) as usize;
    let below_y = anchor.y.saturating_add(anchor.height);
    let below_h = bounds
        .y
        .saturating_add(bounds.height)
        .saturating_sub(below_y) as usize;

    let (popup_y, max_rows) = if above_h >= 3 && (above_h >= desired_rows + 2 || above_h >= below_h)
    {
        let rows = desired_rows.min(above_h.saturating_sub(2));
        let h = (rows + 2) as u16;
        (anchor.y.saturating_sub(h), rows)
    } else if below_h >= 3 {
        let rows = desired_rows.min(below_h.saturating_sub(2));
        (below_y, rows)
    } else {
        return;
    };
    if max_rows == 0 {
        return;
    }

    let popup_h = (max_rows + 2) as u16;
    let popup_w = anchor
        .width
        .min(76)
        .min(bounds.width.saturating_sub(anchor.x.saturating_sub(bounds.x)));
    if popup_w < 10 {
        return;
    }
    let popup_rect = Rect {
        x: anchor.x,
        y: popup_y,
        width: popup_w,
        height: popup_h,
    };

    frame.render_widget(Clear, popup_rect);
    let block = pane_block(
        pane_title("Completions (Tab cycle · Enter accept)", true, theme),
        true,
        theme,
    )
    .style(Style::default().bg(theme.surface));
    let inner = block.inner(popup_rect);
    frame.render_widget(block, popup_rect);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let sel = capture
        .completion_idx
        .min(capture.completions.len().saturating_sub(1));
    let scroll = if sel >= max_rows {
        sel.saturating_add(1).saturating_sub(max_rows)
    } else {
        0
    };
    let width = inner.width as usize;

    for (vis_idx, item) in capture
        .completions
        .iter()
        .enumerate()
        .skip(scroll)
        .take(max_rows)
    {
        let abs_idx = vis_idx;
        let y = inner.y.saturating_add((abs_idx - scroll) as u16);
        let row_rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: 1,
        };
        let is_selected = abs_idx == sel;
        let bg = if is_selected {
            Style::default().bg(theme.selection)
        } else {
            Style::default().bg(theme.surface)
        };

        let bar = if is_selected {
            Span::styled("▎", Style::default().fg(theme.accent).patch(bg))
        } else {
            Span::styled(" ", bg)
        };

        let label_budget = (width / 2).max(12).min(width.saturating_sub(2));
        let label = truncate_width(&item.label, label_budget);
        let label_w = label.width();
        let label_style = if is_selected {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
                .patch(bg)
        } else {
            theme.text().patch(bg)
        };

        let detail_budget = width.saturating_sub(1 + label_w + 2);
        let detail = if !item.detail.is_empty() && detail_budget >= 4 {
            truncate_width(&item.detail, detail_budget)
        } else {
            String::new()
        };
        let detail_w = detail.width();

        let gap = width.saturating_sub(1 + label_w + detail_w);
        let mut spans = vec![bar, Span::styled(label, label_style)];
        if !detail.is_empty() {
            spans.push(Span::styled("  ", bg));
            spans.push(Span::styled(detail, theme.dim().patch(bg)));
            let tail = gap.saturating_sub(2);
            if tail > 0 {
                spans.push(Span::styled(" ".repeat(tail), bg));
            }
        } else if gap > 0 {
            spans.push(Span::styled(" ".repeat(gap), bg));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)).style(bg), row_rect);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tui::state::{CompletionItem, ConfirmAction};

    #[test]
    fn bottom_bar_height_matches_mode() {
        assert_eq!(bottom_bar_height(&InputMode::Normal), 1);
        assert_eq!(bottom_bar_height(&InputMode::Search), 1);
        assert_eq!(bottom_bar_height(&InputMode::Command), 1);
        assert_eq!(
            bottom_bar_height(&InputMode::Capture(CaptureKind::TaskSibling {
                parent_id: None,
            })),
            2
        );
    }

    #[test]
    fn capture_bar_and_completions_render_safely_on_tiny_and_normal_sizes() {
        let mut cap = CaptureState::default();
        cap.set_text("Draft memo @scify fri *");
        cap.preview = Some(Captured {
            title: "Draft memo".into(),
            parent_title: Some("Scify".into()),
            due: Some("2027-01-01".into()),
            focus: true,
            priority: Some(Priority::High),
            tags: vec!["writing".into()],
            ..Default::default()
        });
        cap.show_completions = true;
        cap.completions = vec![
            CompletionItem {
                insert: "@scify".into(),
                label: "@scify".into(),
                detail: "Research › Scify".into(),
            },
            CompletionItem {
                insert: "@scify/legibility".into(),
                label: "@scify/legibility".into(),
                detail: "Research › Scify › Legibility".into(),
            },
        ];

        let theme = Theme::dark();
        let modes = [
            InputMode::Capture(CaptureKind::TaskSibling { parent_id: None }),
            InputMode::Search,
            InputMode::Command,
            InputMode::Confirm(ConfirmAction::DeleteTask {
                id: "a1".into(),
                title: "Scify".into(),
                child_count: 3,
            }),
        ];

        for mode in &modes {
            for (w, h) in [(0, 0), (8, 3), (80, 24)] {
                let backend = TestBackend::new(w, h);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        let bh = bottom_bar_height(mode).min(area.height);
                        let anchor = Rect {
                            x: 0,
                            y: area.height.saturating_sub(bh),
                            width: area.width,
                            height: bh,
                        };
                        render_bottom_bar(frame, anchor, mode, &cap, &theme);
                        render_completions_popup(frame, anchor, &cap, &theme);
                    })
                    .unwrap();
            }
        }
    }
}
