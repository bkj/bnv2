//! Inline Inspector for Plane 1 Tasks and Plane 2 KB metadata cards.

use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::kb::model::{Doc, DocStatus, KbEntry, ReadingStatus, Source, SourceKind};
use crate::tasks::model::{AttachmentKind, Item, Priority, State};
use crate::tasks::snapshot::Snapshot;
use crate::tui::markdown::render_markdown;
use crate::tui::state::{
    DropdownTone, Focus, HitTarget, InspectorDropdown, InspectorState, KbMetaField,
    LayoutRegions, TaskField,
};
use crate::tui::theme::Theme;
use crate::tui::views::{
    item_when_label, pane_block, render_inline_editor_spans, render_scrollbar, short_timestamp,
    truncate_width,
};

const SAVED_FLASH_TTL: Duration = Duration::from_millis(1500);

/// Render the Plane 1 RHS Inspector pane (auto-scrolling to keep the selected row visible).
#[allow(clippy::too_many_arguments)]
pub fn render_task_inspector(
    frame: &mut Frame,
    area: Rect,
    snap: &Snapshot,
    item: Option<&Item>,
    inspector: &mut InspectorState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::InspectorView));

    let focused = focus.is_inspector_edit();
    let title_line = build_inspector_title(item, inspector, focus, theme);
    let block = pane_block(title_line, focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let Some(item) = item else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  Select an item to inspect.",
                theme.muted(),
            ))),
            inner,
        );
        return;
    };

    let width = inner.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    // Maps (virtual_line_index, field_idx) so mouse clicks hit the exact field after scrolling.
    let mut field_lines: Vec<(usize, usize)> = Vec::new();

    // Overlay live ephemeral preview (draft + active dropdown highlight / text buffer)
    // so RHS and LHS stay 100% in sync while browsing/typing, reverting cleanly on Esc.
    let draft = inspector.task_draft_for(&item.id);
    let preview_owned = inspector.live_preview_task(snap, item, focus);
    let display_item = preview_owned.as_ref().unwrap_or(item);
    let staged_when = draft.and_then(|d| d.when_display.as_deref());

    // All 12 editable metadata rows (Parent field already displays full ancestor path)
    for (idx, field) in TaskField::METADATA.iter().copied().enumerate() {
        let is_selected = focus.is_any_task_edit() && inspector.field_idx == idx;
        let is_editing = focus == Focus::InspectorFieldEdit && inspector.field_idx == idx;
        let is_dirty = draft.is_some_and(|d| d.is_field_dirty(field));
        field_lines.push((lines.len(), idx));

        lines.push(render_task_field_row(
            snap,
            display_item,
            field,
            inspector,
            staged_when,
            is_selected,
            is_editing,
            is_dirty,
            width,
            theme,
        ));

        if is_editing {
            if let Some(ref hint) = inspector.live_hint {
                let text = truncate_width(&format!("            → {hint}"), width);
                lines.push(Line::from(Span::styled(
                    text,
                    Style::default().fg(theme.ok),
                )));
            }
            if let Some(ref err) = inspector.field_error {
                let text = truncate_width(&format!("            ✗ {err}"), width);
                lines.push(Line::from(Span::styled(
                    text,
                    Style::default()
                        .fg(theme.alarm)
                        .add_modifier(Modifier::BOLD),
                )));
            }
        }
    }

    // Generous vertical breathing room between Metadata and Description
    lines.push(Line::default());

    // Description section (selectable & clickable directly in RHS -> opens built-in Markdown editor!)
    let desc_idx = TaskField::Description.index();
    let desc_selected = focus.is_any_task_edit() && inspector.field_idx == desc_idx;
    field_lines.push((lines.len(), desc_idx));
    lines.push(render_section_action_divider(
        "Description",
        if desc_selected {
            "[Enter edit · E vim]"
        } else {
            "(Enter edit · E vim)"
        },
        desc_selected,
        width,
        theme,
    ));
    if item.body.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_width(" (no description — select Description & press Enter)", width),
            theme.dim(),
        )));
    } else {
        let md_w = width.saturating_sub(2).max(10);
        let rendered = render_markdown(&item.body, theme, md_w);
        for md_line in rendered.lines {
            for wrapped in wrap_styled_line(md_line, md_w) {
                let mut spans = vec![Span::raw(" ")];
                spans.extend(wrapped.spans);
                lines.push(Line::from(spans));
            }
        }
    }

    // Attachments section (only when non-empty)
    if !item.attachments.is_empty() {
        lines.push(Line::default());
        lines.push(section_divider("Attachments (o open)", width, theme));
        for att in &item.attachments {
            let icon = match att.kind {
                AttachmentKind::Link => "🔗",
                AttachmentKind::File => "📎",
            };
            let title_part = truncate_width(&att.title, width.saturating_sub(5));
            lines.push(Line::from(vec![
                Span::styled(format!(" {icon} "), Style::default().fg(theme.accent)),
                Span::styled(title_part, theme.text()),
            ]));
            if att.target != att.title {
                let target_part = truncate_width(&att.target, width.saturating_sub(5));
                lines.push(Line::from(Span::styled(
                    format!("    {target_part}"),
                    theme.dim(),
                )));
            }
        }
    }

    // Generous vertical breathing room between Description/Attachments and Log
    lines.push(Line::default());

    // Log section (with selectable `+ Add log entry` row right under the header!)
    lines.push(section_divider("Log", width, theme));
    let log_idx = TaskField::AddLog.index();
    let log_selected = focus.is_any_task_edit() && inspector.field_idx == log_idx;
    field_lines.push((lines.len(), log_idx));
    lines.push(render_add_log_row(log_selected, width, theme));

    if item.notes.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_width(" (no log entries yet)", width),
            theme.dim(),
        )));
    } else {
        let max_notes = 6usize;
        let today = snap.today();
        for note in item.notes.iter().rev().take(max_notes) {
            let stamp = short_timestamp(&note.at, today);
            let first_line = note.text.lines().next().unwrap_or("").trim();
            let prefix = if stamp.is_empty() {
                " · ".to_string()
            } else {
                format!(" {stamp} · ")
            };
            let remain = width.saturating_sub(prefix.width());
            let body_trunc = truncate_width(first_line, remain);
            lines.push(Line::from(vec![
                Span::styled(prefix, theme.dim()),
                Span::styled(body_trunc, theme.text()),
            ]));
        }
        if item.notes.len() > max_notes {
            let more = item.notes.len() - max_notes;
            lines.push(Line::from(Span::styled(
                format!(" … {more} more"),
                theme.dim(),
            )));
        }
    }

    let total = lines.len();
    let viewport = inner.height as usize;
    let max_scroll = total.saturating_sub(viewport);

    // Auto-scroll ONLY when keyboard navigation moved fields (`follow_field == true`) so
    // mouse-wheel / Ctrl-d / Ctrl-u scrolling is never snapped back on the next frame!
    if focus.is_inspector_edit() && inspector.follow_field && viewport > 0 {
        if let Some((sel_line, _)) = field_lines
            .iter()
            .copied()
            .find(|(_, fidx)| *fidx == inspector.field_idx)
        {
            let cur = (inspector.scroll as usize).min(max_scroll);
            if sel_line < cur {
                inspector.scroll = sel_line as u16;
            } else if sel_line >= cur.saturating_add(viewport) {
                inspector.scroll = sel_line.saturating_add(1).saturating_sub(viewport) as u16;
            }
        }
        inspector.follow_field = false;
    }
    let scroll = (inspector.scroll as usize).min(max_scroll);
    inspector.scroll = scroll as u16;

    // Register clickable HitTarget::InspectorField for every visible field row and remember
    // the screen row of the currently selected field so a dropdown or Tab-completion popup
    // anchors cleanly beside it.
    let mut selected_field_y: Option<u16> = None;
    for (line_idx, field_idx) in field_lines {
        if line_idx >= scroll && line_idx < scroll.saturating_add(viewport) {
            let y = inner.y.saturating_add((line_idx - scroll) as u16);
            let field_rect = Rect {
                x: inner.x,
                y,
                width: inner.width,
                height: 1,
            };
            if field_idx == inspector.field_idx {
                selected_field_y = Some(y);
                if focus == Focus::InspectorFieldEdit {
                    inspector.active_field_rect = Some(field_rect);
                }
            }
            regions.push(field_rect, HitTarget::InspectorField { idx: field_idx });
        }
    }

    let visible: Vec<Line<'static>> = lines.into_iter().skip(scroll).take(viewport).collect();
    frame.render_widget(Paragraph::new(visible), inner);
    render_scrollbar(frame, area, total, viewport, scroll, theme);

    if focus == Focus::InspectorDropdown {
        if let Some(ref dd) = inspector.dropdown {
            let anchor_y = selected_field_y.unwrap_or(inner.y);
            render_inspector_dropdown(
                frame,
                inner,
                inner.x.saturating_add(11),
                anchor_y,
                dd,
                theme,
                regions,
            );
        }
    }
}

/// Render a floating rounded dropdown picker anchored right below `anchor_y` (or flipped above
/// when near the bottom of `bounds`), registering clickable `HitTarget::DropdownOption` rows.
pub fn render_inspector_dropdown(
    frame: &mut Frame,
    bounds: Rect,
    anchor_x: u16,
    anchor_y: u16,
    dd: &InspectorDropdown,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if dd.options.is_empty() || bounds.width < 12 || bounds.height < 4 {
        return;
    }

    let max_visible = dd
        .options
        .len()
        .min(10)
        .min(bounds.height.saturating_sub(2) as usize)
        .max(1);
    let popup_h = (max_visible as u16).saturating_add(2);

    // Measure natural width from labels + details, clamped to the available pane width.
    let content_w = dd
        .options
        .iter()
        .map(|o| {
            let detail_w = if o.detail.is_empty() {
                0
            } else {
                2 + o.detail.width()
            };
            // `▎` + `✓ ` + glyph + ` ` + label + detail + right pad
            6 + o.glyph.width().max(1) + o.label.width() + detail_w
        })
        .max()
        .unwrap_or(18)
        .max(dd.title.width() + 8);

    let max_w = bounds.width.saturating_sub(1).max(12);
    let popup_w = ((content_w + 3) as u16).clamp(18.min(max_w), max_w);

    // Align under value column when it fits, otherwise slide left inside `bounds`.
    let right_edge = bounds.x.saturating_add(bounds.width);
    let popup_x = if anchor_x.saturating_add(popup_w) <= right_edge {
        anchor_x
    } else {
        right_edge.saturating_sub(popup_w).max(bounds.x)
    };

    let bottom_edge = bounds.y.saturating_add(bounds.height);
    let below_y = anchor_y.saturating_add(1);
    let popup_y = if below_y.saturating_add(popup_h) <= bottom_edge {
        below_y
    } else if anchor_y >= bounds.y.saturating_add(popup_h) {
        anchor_y.saturating_sub(popup_h)
    } else {
        bottom_edge.saturating_sub(popup_h).max(bounds.y)
    };

    let popup = Rect {
        x: popup_x,
        y: popup_y,
        width: popup_w,
        height: popup_h,
    };
    frame.render_widget(Clear, popup);
    regions.push(popup, HitTarget::Pane(Focus::InspectorDropdown));

    let block = Block::default()
        .title(Line::from(Span::styled(
            format!(" {} ", dd.title),
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_style(true))
        .style(Style::default().bg(theme.surface));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let visible_rows = inner.height as usize;
    let total = dd.options.len();
    let scroll = if dd.selected >= visible_rows {
        dd.selected + 1 - visible_rows
    } else {
        0
    }
    .min(total.saturating_sub(visible_rows));

    let row_w = inner.width as usize;

    for (vis_idx, (opt_idx, opt)) in dd
        .options
        .iter()
        .enumerate()
        .skip(scroll)
        .take(visible_rows)
        .enumerate()
    {
        let y = inner.y.saturating_add(vis_idx as u16);
        let row_rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: 1,
        };
        regions.push(row_rect, HitTarget::DropdownOption { idx: opt_idx });

        let is_sel = opt_idx == dd.selected;
        let bg = if is_sel { theme.selection } else { theme.surface };
        let base_bg = Style::default().bg(bg);

        let bar = if is_sel {
            Span::styled("▎", Style::default().fg(theme.accent).bg(bg))
        } else {
            Span::styled(" ", base_bg)
        };
        let check = if opt.is_current {
            Span::styled(
                "✓ ",
                Style::default()
                    .fg(theme.ok)
                    .add_modifier(Modifier::BOLD)
                    .bg(bg),
            )
        } else {
            Span::styled("  ", base_bg)
        };

        let glyph_fg = match opt.tone {
            DropdownTone::Normal => theme.fg,
            DropdownTone::Dim => theme.fg_dim,
            DropdownTone::Accent => theme.accent,
            DropdownTone::Warn => theme.warn,
            DropdownTone::Ok => theme.ok,
            DropdownTone::Alarm => theme.alarm,
            DropdownTone::AreaColor(c) => theme.area_color(c),
        };
        let glyph_str = format!("{} ", opt.glyph);
        let glyph_span = Span::styled(
            glyph_str.clone(),
            Style::default()
                .fg(glyph_fg)
                .add_modifier(Modifier::BOLD)
                .bg(bg),
        );

        let left_overhead = 1 + 2 + glyph_str.width();
        let detail_plain = if opt.detail.is_empty() || row_w <= left_overhead + 10 {
            String::new()
        } else {
            let max_d = (row_w / 2).min(opt.detail.width());
            truncate_width(&opt.detail, max_d)
        };
        let detail_reserve = if detail_plain.is_empty() {
            0
        } else {
            detail_plain.width() + 2
        };

        let label_budget = row_w.saturating_sub(left_overhead + detail_reserve + 1);
        let label_plain = truncate_width(&opt.label, label_budget);
        let label_style = if is_sel {
            Style::default()
                .fg(theme.fg)
                .add_modifier(Modifier::BOLD)
                .bg(bg)
        } else {
            theme.text().bg(bg)
        };

        let mut spans = vec![
            bar,
            check,
            glyph_span,
            Span::styled(label_plain.clone(), label_style),
        ];

        let used = left_overhead + label_plain.width() + detail_plain.width() + 1;
        let pad = row_w.saturating_sub(used);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), base_bg));
        }
        if !detail_plain.is_empty() {
            spans.push(Span::styled(detail_plain, theme.dim().bg(bg)));
        }
        spans.push(Span::styled(" ", base_bg));

        frame.render_widget(Paragraph::new(Line::from(spans)).style(base_bg), row_rect);
    }
}

fn wrap_styled_line(line: Line<'static>, max_width: usize) -> Vec<Line<'static>> {
    if max_width == 0 || line.width() <= max_width {
        return vec![line];
    }

    enum Token {
        Word(Vec<(char, usize, Style)>),
        Space(Vec<(char, usize, Style)>),
    }

    let mut tokens: Vec<Token> = Vec::new();
    for span in line.spans {
        let style = span.style;
        for ch in span.content.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            let is_ws = ch.is_whitespace();
            match tokens.last_mut() {
                Some(Token::Space(v)) if is_ws => v.push((ch, cw, style)),
                Some(Token::Word(v)) if !is_ws => v.push((ch, cw, style)),
                _ => {
                    if is_ws {
                        tokens.push(Token::Space(vec![(ch, cw, style)]));
                    } else {
                        tokens.push(Token::Word(vec![(ch, cw, style)]));
                    }
                }
            }
        }
    }

    let flush_chars = |buf: &mut Vec<(char, usize, Style)>| -> Line<'static> {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut run = String::new();
        let mut cur_style: Option<Style> = None;
        for (ch, _, st) in buf.drain(..) {
            if cur_style == Some(st) {
                run.push(ch);
            } else {
                if let Some(prev) = cur_style.take() {
                    if !run.is_empty() {
                        spans.push(Span::styled(std::mem::take(&mut run), prev));
                    }
                }
                run.push(ch);
                cur_style = Some(st);
            }
        }
        if let Some(prev) = cur_style {
            if !run.is_empty() {
                spans.push(Span::styled(run, prev));
            }
        }
        Line::from(spans)
    };

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut cur: Vec<(char, usize, Style)> = Vec::new();
    let mut cur_w: usize = 0;

    for tok in tokens {
        match tok {
            Token::Space(chars) => {
                // Preserve leading indentation on the first line; trim whitespace at wrap breaks.
                if cur.is_empty() && !out.is_empty() {
                    continue;
                }
                let tw: usize = chars.iter().map(|(_, w, _)| *w).sum();
                if cur_w + tw <= max_width {
                    cur.extend(chars);
                    cur_w += tw;
                } else if !cur.is_empty() {
                    out.push(flush_chars(&mut cur));
                    cur_w = 0;
                }
            }
            Token::Word(chars) => {
                let tw: usize = chars.iter().map(|(_, w, _)| *w).sum();
                if cur_w + tw <= max_width {
                    cur.extend(chars);
                    cur_w += tw;
                } else if tw <= max_width {
                    while cur.last().is_some_and(|(c, _, _)| c.is_whitespace()) {
                        cur.pop();
                    }
                    if !cur.is_empty() {
                        out.push(flush_chars(&mut cur));
                    }
                    cur = chars;
                    cur_w = tw;
                } else {
                    if !cur.is_empty() {
                        while cur.last().is_some_and(|(c, _, _)| c.is_whitespace()) {
                            cur.pop();
                        }
                        if !cur.is_empty() {
                            out.push(flush_chars(&mut cur));
                            cur_w = 0;
                        }
                    }
                    for (ch, cw, st) in chars {
                        if cur_w + cw > max_width && !cur.is_empty() {
                            out.push(flush_chars(&mut cur));
                            cur_w = 0;
                        }
                        cur.push((ch, cw, st));
                        cur_w += cw;
                    }
                }
            }
        }
    }

    if !cur.is_empty() || out.is_empty() {
        out.push(flush_chars(&mut cur));
    }
    out
}

fn build_inspector_title(
    item: Option<&Item>,
    inspector: &InspectorState,
    focus: Focus,
    theme: &Theme,
) -> Line<'static> {
    let focused = focus.is_inspector_edit();
    let base_label = match item {
        Some(it) => format!("Inspector · {}", it.id),
        None => "Inspector".to_string(),
    };
    let mut spans = vec![Span::styled(
        format!(" {base_label}"),
        if focused {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            theme.muted()
        },
    )];

    if focus.is_any_task_edit() {
        if inspector.has_unsaved_edits() {
            spans.push(Span::styled(
                "  [EDIT · unsaved · Ctrl-S save]",
                Style::default()
                    .fg(theme.warn)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if focus == Focus::TreeCellEdit {
            spans.push(Span::styled(
                "  [CELL EDIT]",
                Style::default()
                    .fg(theme.warn)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                "  [EDIT]",
                Style::default()
                    .fg(theme.warn)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    if inspector
        .saved_flash
        .is_some_and(|t| t.elapsed() < SAVED_FLASH_TTL)
    {
        spans.push(Span::styled(
            "  ✓ saved",
            Style::default().fg(theme.ok).add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

#[allow(clippy::too_many_arguments)]
fn render_task_field_row(
    snap: &Snapshot,
    item: &Item,
    field: TaskField,
    inspector: &InspectorState,
    staged_when: Option<&str>,
    is_selected: bool,
    is_editing: bool,
    is_dirty: bool,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let base_bg = if is_selected {
        Style::default().bg(theme.selection)
    } else {
        Style::default()
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    let bar = if is_selected {
        Span::styled("▎", Style::default().fg(theme.accent).patch(base_bg))
    } else if is_dirty {
        Span::styled("•", Style::default().fg(theme.warn).patch(base_bg))
    } else {
        Span::styled(" ", base_bg)
    };
    spans.push(bar);

    let label_text = format!("{:<10} ", field.label());
    let label_style = if is_selected {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
            .patch(base_bg)
    } else if is_dirty {
        Style::default()
            .fg(theme.warn)
            .add_modifier(Modifier::BOLD)
            .patch(base_bg)
    } else {
        theme.muted().patch(base_bg)
    };
    spans.push(Span::styled(label_text, label_style));

    let prefix_w = 12usize;
    let action_hint = if is_selected && !is_editing {
        if field.is_dropdown() {
            " [Enter ▾]"
        } else if field.is_toggle() {
            " [Enter toggle]"
        } else {
            " [Enter edit]"
        }
    } else {
        ""
    };
    let hint_w = action_hint.width();
    let show_hint = !action_hint.is_empty() && width > prefix_w + hint_w + 10;
    let reserve_hint = if show_hint { hint_w } else { 0 };
    let val_budget = width.saturating_sub(prefix_w + reserve_hint);

    let mut val_used = 0usize;

    if is_editing {
        let ed_spans = render_inline_editor_spans(&inspector.editor, val_budget, theme);
        for s in ed_spans {
            val_used += s.content.width();
            let st = if s.style.bg.is_none() {
                s.style.patch(base_bg)
            } else {
                s.style
            };
            spans.push(Span::styled(s.content, st));
        }
    } else {
        let val_spans = format_task_field_value(
            snap,
            item,
            field,
            staged_when,
            is_selected,
            val_budget,
            base_bg,
            theme,
        );
        for s in val_spans {
            val_used += s.content.width();
            spans.push(s);
        }
    }

    let pad = width.saturating_sub(prefix_w + val_used + reserve_hint);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), base_bg));
    }
    if show_hint {
        spans.push(Span::styled(action_hint, theme.dim().patch(base_bg)));
    }

    Line::from(spans)
}

#[allow(clippy::too_many_arguments)]
fn format_task_field_value(
    snap: &Snapshot,
    item: &Item,
    field: TaskField,
    staged_when: Option<&str>,
    is_selected: bool,
    budget: usize,
    base_bg: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if budget == 0 {
        return Vec::new();
    }
    let eff_spec = snap.config().type_or_fallback(&item.item_type);
    let eff_status = if item.status.is_empty() {
        eff_spec.default_status().to_string()
    } else {
        item.status.clone()
    };
    let eff_state = eff_spec.state(&eff_status);
    let eff_color = item.color.clone().or_else(|| {
        item.parent
            .as_deref()
            .and_then(|pid| snap.get(pid))
            .and_then(|p| snap.color(p))
    });

    match field {
        TaskField::Title => {
            let st = if eff_state.is_closed() {
                theme
                    .dim()
                    .add_modifier(Modifier::CROSSED_OUT)
                    .patch(base_bg)
            } else {
                theme.bold().patch(base_bg)
            };
            vec![Span::styled(truncate_width(&item.title, budget), st)]
        }
        TaskField::Status => {
            let glyph = eff_state.mark();
            let fg = match eff_state {
                State::Active => theme.accent,
                State::Waiting => theme.warn,
                State::Done => theme.ok,
                State::Open => theme.fg_muted,
                State::Dropped => theme.fg_dim,
            };
            let pill = if is_selected {
                format!("[{glyph} {eff_status} ▾]")
            } else {
                format!("[{glyph} {eff_status}]")
            };
            let mut spans = vec![Span::styled(
                truncate_width(&pill, budget),
                Style::default()
                    .fg(fg)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg),
            )];
            let has_live_blocker = item
                .blocked_by
                .iter()
                .filter_map(|bid| snap.get(bid))
                .any(|b| snap.is_live(b));
            if has_live_blocker && !eff_state.is_closed() {
                let b_txt = " ⊘ blocked";
                let used: usize = spans.iter().map(|s| s.content.width()).sum();
                if used + b_txt.width() <= budget {
                    spans.push(Span::styled(
                        b_txt,
                        Style::default()
                            .fg(theme.alarm)
                            .add_modifier(Modifier::BOLD)
                            .patch(base_bg),
                    ));
                }
            }
            spans
        }
        TaskField::Type => {
            let glyph = if eff_spec.mark.is_empty() {
                "—"
            } else {
                eff_spec.mark.as_str()
            };
            let suffix = if is_selected { " ▾]" } else { "]" };
            let full = format!("[{glyph} {}{suffix}", item.item_type);
            if eff_spec.mark.is_empty() || full.width() > budget {
                vec![Span::styled(
                    truncate_width(&full, budget),
                    theme.text().patch(base_bg),
                )]
            } else {
                let mark_fg = eff_color
                    .as_deref()
                    .map(|c| theme.area_color(c))
                    .unwrap_or(theme.accent);
                vec![
                    Span::styled("[", theme.text().patch(base_bg)),
                    Span::styled(
                        glyph.to_string(),
                        Style::default()
                            .fg(mark_fg)
                            .add_modifier(Modifier::BOLD)
                            .patch(base_bg),
                    ),
                    Span::styled(
                        format!(" {}{suffix}", item.item_type),
                        theme.text().patch(base_bg),
                    ),
                ]
            }
        }
        TaskField::Priority => {
            let (g, fg) = match item.priority {
                Priority::High => ("!", theme.alarm),
                Priority::Normal => ("·", theme.fg_muted),
                Priority::Low => ("↓", theme.fg_dim),
            };
            let txt = if is_selected {
                format!("[{g} {} ▾]", item.priority.as_str())
            } else {
                format!("[{g} {}]", item.priority.as_str())
            };
            vec![Span::styled(
                truncate_width(&txt, budget),
                Style::default()
                    .fg(fg)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg),
            )]
        }
        TaskField::Focus => {
            if item.focus {
                vec![Span::styled(
                    truncate_width("[★ on]", budget),
                    Style::default()
                        .fg(theme.star)
                        .add_modifier(Modifier::BOLD)
                        .patch(base_bg),
                )]
            } else {
                vec![Span::styled(
                    truncate_width("[☆ off]", budget),
                    theme.dim().patch(base_bg),
                )]
            }
        }
        TaskField::When => {
            if let Some(staged) = staged_when {
                if staged.is_empty() {
                    vec![Span::styled(
                        truncate_width("(none)", budget),
                        theme.dim().patch(base_bg),
                    )]
                } else {
                    vec![Span::styled(
                        truncate_width(staged, budget),
                        Style::default().fg(theme.warn).patch(base_bg),
                    )]
                }
            } else {
                match item_when_label(snap, item, theme) {
                    Some((text, style)) => vec![Span::styled(
                        truncate_width(&text, budget),
                        style.patch(base_bg),
                    )],
                    None => vec![Span::styled(
                        truncate_width("(none)", budget),
                        theme.dim().patch(base_bg),
                    )],
                }
            }
        }
        TaskField::Repeat => match item.repeat.as_deref() {
            Some(rep) => {
                let next_hint = snap
                    .next_occurrence(item, None)
                    .map(|(s, _)| format!(" · next {}", short_timestamp(&s, snap.today())))
                    .unwrap_or_default();
                let full = format!("↻ {rep}{next_hint}");
                vec![Span::styled(
                    truncate_width(&full, budget),
                    Style::default().fg(theme.accent).patch(base_bg),
                )]
            }
            None => vec![Span::styled(
                truncate_width("(none)", budget),
                theme.dim().patch(base_bg),
            )],
        },
        TaskField::Parent => {
            let parent_item = item.parent.as_deref().and_then(|pid| snap.get(pid));
            let raw = match parent_item {
                Some(parent) => {
                    let mut parts = snap.path_titles(&parent.id);
                    parts.push(parent.title.clone());
                    parts.join(" › ")
                }
                None => "(root)".to_string(),
            };
            let text = if is_selected {
                format!("[{raw} ▾]")
            } else {
                raw
            };
            let st = if parent_item.is_some() {
                theme.text().patch(base_bg)
            } else {
                theme.dim().patch(base_bg)
            };
            vec![Span::styled(truncate_width(&text, budget), st)]
        }
        TaskField::Tags => {
            if item.tags.is_empty() {
                vec![Span::styled(
                    truncate_width("(none)", budget),
                    theme.dim().patch(base_bg),
                )]
            } else {
                let joined: String = item
                    .tags
                    .iter()
                    .map(|t| format!("#{t}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                vec![Span::styled(
                    truncate_width(&joined, budget),
                    Style::default().fg(theme.accent).patch(base_bg),
                )]
            }
        }
        TaskField::KbRef => match item.kb_ref.as_deref() {
            Some(r) => {
                let link_text = format!("≡ ⟦{r}⟧");
                let hint = " (o open)";
                if !is_selected && link_text.width() + hint.width() <= budget {
                    vec![
                        Span::styled(
                            "≡ ",
                            Style::default()
                                .fg(theme.kb_badge)
                                .add_modifier(Modifier::BOLD)
                                .patch(base_bg),
                        ),
                        Span::styled(
                            format!("⟦{r}⟧"),
                            Style::default()
                                .fg(theme.kb_badge)
                                .add_modifier(Modifier::UNDERLINED)
                                .patch(base_bg),
                        ),
                        Span::styled(hint, theme.dim().patch(base_bg)),
                    ]
                } else {
                    vec![Span::styled(
                        truncate_width(&link_text, budget),
                        Style::default()
                            .fg(theme.kb_badge)
                            .add_modifier(Modifier::UNDERLINED)
                            .patch(base_bg),
                    )]
                }
            }
            None => vec![Span::styled(
                truncate_width("(none)", budget),
                theme.dim().patch(base_bg),
            )],
        },
        TaskField::BlockedBy => {
            if item.blocked_by.is_empty() {
                vec![Span::styled(
                    truncate_width("(none)", budget),
                    theme.dim().patch(base_bg),
                )]
            } else {
                let active_count = item
                    .blocked_by
                    .iter()
                    .filter_map(|bid| snap.get(bid))
                    .filter(|b| snap.is_live(b))
                    .count();
                let names: Vec<String> = item
                    .blocked_by
                    .iter()
                    .map(|bid| {
                        snap.get(bid)
                            .map(|b| b.title.clone())
                            .unwrap_or_else(|| bid.clone())
                    })
                    .collect();
                let prefix = if active_count > 0 { "⊘ " } else { "✓ " };
                let st = if active_count > 0 {
                    Style::default()
                        .fg(theme.alarm)
                        .add_modifier(Modifier::BOLD)
                        .patch(base_bg)
                } else {
                    theme.dim().patch(base_bg)
                };
                vec![Span::styled(
                    truncate_width(&format!("{prefix}{}", names.join(", ")), budget),
                    st,
                )]
            }
        }
        TaskField::Color => match item.color.as_deref() {
            Some(c) => {
                let lbl = if is_selected {
                    format!("[■ {c} ▾]")
                } else {
                    format!("[■ {c}]")
                };
                vec![Span::styled(
                    truncate_width(&lbl, budget),
                    Style::default()
                        .fg(theme.area_color(c))
                        .add_modifier(Modifier::BOLD)
                        .patch(base_bg),
                )]
            }
            None => {
                if let Some(ref inh) = eff_color {
                    let lbl = if is_selected {
                        format!("[■ {inh} (inherited) ▾]")
                    } else {
                        format!("[■ {inh} (inherited)]")
                    };
                    vec![Span::styled(
                        truncate_width(&lbl, budget),
                        Style::default().fg(theme.area_color(inh)).patch(base_bg),
                    )]
                } else {
                    let lbl = if is_selected { "[none ▾]" } else { "[none]" };
                    vec![Span::styled(
                        truncate_width(lbl, budget),
                        theme.dim().patch(base_bg),
                    )]
                }
            }
        },
        TaskField::Description | TaskField::AddLog => Vec::new(),
    }
}

fn render_section_action_divider(
    label: &str,
    hint: &str,
    is_selected: bool,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    if is_selected {
        let base_bg = Style::default().bg(theme.selection);
        let left = format!("── {label} ");
        let right = format!(" {hint} ");
        let used = 1 + left.width() + right.width();
        let fill = width.saturating_sub(used);
        Line::from(vec![
            Span::styled("▎", Style::default().fg(theme.accent).patch(base_bg)),
            Span::styled(
                left,
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg),
            ),
            Span::styled(
                "─".repeat(fill),
                Style::default().fg(theme.border).patch(base_bg),
            ),
            Span::styled(
                right,
                Style::default()
                    .fg(theme.warn)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg),
            ),
        ])
    } else {
        section_divider(&format!("{label} {hint}"), width, theme)
    }
}

fn render_add_log_row(is_selected: bool, width: usize, theme: &Theme) -> Line<'static> {
    if is_selected {
        let base_bg = Style::default().bg(theme.selection);
        let left = " + Add log entry";
        let hint = " [Enter] ";
        let used = 1 + left.width() + hint.width();
        let pad = width.saturating_sub(used);
        Line::from(vec![
            Span::styled("▎", Style::default().fg(theme.accent).patch(base_bg)),
            Span::styled(
                left,
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg),
            ),
            Span::styled(" ".repeat(pad), base_bg),
            Span::styled(
                hint,
                Style::default()
                    .fg(theme.warn)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg),
            ),
        ])
    } else {
        Line::from(Span::styled(
            truncate_width("  + Add log entry", width),
            Style::default().fg(theme.accent),
        ))
    }
}

fn section_divider(label: &str, width: usize, theme: &Theme) -> Line<'static> {
    let prefix = format!(" ── {label} ");
    let used = prefix.width();
    let fill = width.saturating_sub(used.saturating_add(1));
    Line::from(vec![
        Span::styled(" ── ", Style::default().fg(theme.border)),
        Span::styled(label.to_string(), theme.muted()),
        Span::styled(
            format!(" {}", "─".repeat(fill)),
            Style::default().fg(theme.border),
        ),
    ])
}

/// Exact vertical height required by [`render_kb_meta_card`].
///
/// Compact (3–4 rows) during normal reading so Markdown gets maximum vertical space;
/// expands to the editable field list while `focus.is_inspector_edit()`.
pub fn kb_meta_card_height(entry: &KbEntry, focus: Focus, inspector: &InspectorState) -> u16 {
    if focus.is_inspector_edit() {
        let fields = match entry {
            KbEntry::Doc(_) => KbMetaField::DOC_FIELDS.len(),
            KbEntry::Source(_) => KbMetaField::SOURCE_FIELDS.len(),
        };
        let extra = if focus == Focus::InspectorFieldEdit {
            usize::from(inspector.live_hint.is_some())
                + usize::from(inspector.field_error.is_some())
        } else {
            0
        };
        // fields + optional hint/error + 1 bottom hairline divider
        (fields + extra + 1) as u16
    } else {
        match entry {
            KbEntry::Doc(doc) => {
                if !doc.tags.is_empty() || doc.repo.is_some() {
                    4
                } else {
                    3
                }
            }
            KbEntry::Source(_) => 4,
        }
    }
}

/// Render the compact or inline-editable KB metadata header card at the top of KB Preview.
#[allow(clippy::too_many_arguments)]
pub fn render_kb_meta_card(
    frame: &mut Frame,
    area: Rect,
    entry: &KbEntry,
    has_extracted: bool,
    inspector: &mut InspectorState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let width = area.width as usize;

    if focus.is_inspector_edit() {
        let kb_draft = inspector.kb_draft_for(entry.path());
        let preview_owned = inspector.live_preview_kb(entry, focus);
        let display_entry = preview_owned.as_ref().unwrap_or(entry);
        let fields: &[KbMetaField] = match display_entry {
            KbEntry::Doc(_) => &KbMetaField::DOC_FIELDS,
            KbEntry::Source(_) => &KbMetaField::SOURCE_FIELDS,
        };

        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut field_lines: Vec<(usize, usize)> = Vec::new();

        for (idx, field) in fields.iter().copied().enumerate() {
            let is_selected = inspector.field_idx == idx;
            let is_editing = focus == Focus::InspectorFieldEdit && is_selected;
            let is_dirty = kb_draft.is_some_and(|d| d.is_field_dirty(field));
            field_lines.push((lines.len(), idx));

            lines.push(render_kb_field_row(
                display_entry,
                field,
                inspector,
                is_selected,
                is_editing,
                is_dirty,
                width,
                theme,
            ));

            if is_editing {
                if let Some(ref hint) = inspector.live_hint {
                    let text = truncate_width(&format!("           → {hint}"), width);
                    lines.push(Line::from(Span::styled(
                        text,
                        Style::default().fg(theme.ok),
                    )));
                }
                if let Some(ref err) = inspector.field_error {
                    let text = truncate_width(&format!("           ✗ {err}"), width);
                    lines.push(Line::from(Span::styled(
                        text,
                        Style::default()
                            .fg(theme.alarm)
                            .add_modifier(Modifier::BOLD),
                    )));
                }
            }
        }

        // Bottom hairline
        lines.push(Line::from(Span::styled(
            format!(" {}", "─".repeat(width.saturating_sub(2))),
            Style::default().fg(theme.border),
        )));

        for (line_idx, field_idx) in field_lines {
            if line_idx < area.height as usize {
                let field_rect = Rect {
                    x: area.x,
                    y: area.y.saturating_add(line_idx as u16),
                    width: area.width,
                    height: 1,
                };
                if focus == Focus::InspectorFieldEdit && field_idx == inspector.field_idx {
                    inspector.active_field_rect = Some(field_rect);
                }
                regions.push(field_rect, HitTarget::InspectorField { idx: field_idx });
            }
        }

        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    // Compact read-mode header card (clicking rows 0/1 enters inline editing on Title/Status)
    let mut lines: Vec<Line<'static>> = Vec::new();
    match entry {
        KbEntry::Doc(doc) => {
            lines.push(render_compact_doc_row1(doc, inspector, width, theme));
            lines.push(render_compact_doc_row2(doc, width, theme));
            if !doc.tags.is_empty() || doc.repo.is_some() {
                lines.push(render_compact_doc_row3(doc, width, theme));
            }
        }
        KbEntry::Source(src) => {
            lines.push(render_compact_source_row1(src, inspector, width, theme));
            lines.push(render_compact_source_row2(src, width, theme));
            lines.push(render_compact_source_row3(src, has_extracted, width, theme));
        }
    }

    // Bottom hairline
    lines.push(Line::from(Span::styled(
        format!(" {}", "─".repeat(width.saturating_sub(2))),
        Style::default().fg(theme.border),
    )));

    // Register clickable header rows for instant click-to-edit
    if area.height >= 1 {
        regions.push(
            Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: 1,
            },
            HitTarget::InspectorField { idx: 0 },
        );
    }
    if area.height >= 2 {
        regions.push(
            Rect {
                x: area.x,
                y: area.y.saturating_add(1),
                width: area.width,
                height: 1,
            },
            HitTarget::InspectorField { idx: 1 },
        );
    }

    frame.render_widget(Paragraph::new(lines), area);
}

fn render_compact_doc_row1(
    doc: &Doc,
    inspector: &InspectorState,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut right_spans: Vec<Span<'static>> = Vec::new();
    let mut right_w = 0usize;
    if inspector
        .saved_flash
        .is_some_and(|t| t.elapsed() < SAVED_FLASH_TTL)
    {
        let s = " ✓ saved";
        right_w += s.width();
        right_spans.push(Span::styled(
            s,
            Style::default().fg(theme.ok).add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(ref kind) = doc.kind {
        let s = format!(" [{kind}]");
        right_w += s.width();
        right_spans.push(Span::styled(s, Style::default().fg(theme.kb_badge)));
    }
    if right_w > 0 {
        right_spans.push(Span::raw(" "));
        right_w += 1;
    }

    let title_budget = width.saturating_sub(1 + right_w);
    let title = truncate_width(&doc.title, title_budget);
    let pad = width.saturating_sub(1 + title.width() + right_w);

    let mut spans = vec![
        Span::raw(" "),
        Span::styled(title, theme.bold()),
        Span::raw(" ".repeat(pad)),
    ];
    spans.extend(right_spans);
    Line::from(spans)
}

fn render_compact_doc_row2(doc: &Doc, width: usize, theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1usize;

    let (glyph, label, color) = doc_status_visual(doc.status, theme);
    let pill = format!("[{glyph} {label}]");
    used += pill.width();
    spans.push(Span::styled(pill, Style::default().fg(color)));

    if !doc.topics.is_empty() {
        let sep = "  ";
        let remain = width.saturating_sub(used + sep.width() + 1);
        if remain >= 4 {
            spans.push(Span::raw(sep));
            spans.push(Span::styled(
                truncate_width(&doc.topics.join(" · "), remain),
                theme.muted(),
            ));
        }
    }
    Line::from(spans)
}

fn render_compact_doc_row3(doc: &Doc, width: usize, theme: &Theme) -> Line<'static> {
    let mut parts: Vec<String> = Vec::new();
    if !doc.tags.is_empty() {
        parts.push(
            doc.tags
                .iter()
                .map(|t| format!("#{t}"))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    if let Some(ref repo) = doc.repo {
        parts.push(format!("repo: {repo}"));
    }
    let text = truncate_width(&parts.join("  ·  "), width.saturating_sub(2));
    Line::from(vec![Span::raw(" "), Span::styled(text, theme.dim())])
}

fn source_kind_badge(src: &Source) -> &'static str {
    if src.arxiv.is_some() {
        "[arXiv]"
    } else if src
        .file
        .as_deref()
        .is_some_and(|f| f.to_ascii_lowercase().ends_with(".pdf"))
    {
        "[PDF]"
    } else {
        match src.kind {
            SourceKind::Paper => "[Paper]",
            SourceKind::Web => "[Web]",
            SourceKind::Tweet => "[X]",
            SourceKind::File => "[File]",
        }
    }
}

fn render_compact_source_row1(
    src: &Source,
    inspector: &InspectorState,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let badge = format!("{} ", source_kind_badge(src));
    let badge_w = badge.width();
    let flash = if inspector
        .saved_flash
        .is_some_and(|t| t.elapsed() < SAVED_FLASH_TTL)
    {
        " ✓ saved "
    } else {
        ""
    };
    let flash_w = flash.width();

    let title_budget = width.saturating_sub(1 + badge_w + flash_w);
    let title = truncate_width(&src.title, title_budget);
    let pad = width.saturating_sub(1 + badge_w + title.width() + flash_w);

    let mut spans = vec![
        Span::raw(" "),
        Span::styled(
            badge,
            Style::default()
                .fg(theme.kb_badge)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(title, theme.bold()),
    ];
    if flash_w > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(
            flash,
            Style::default().fg(theme.ok).add_modifier(Modifier::BOLD),
        ));
    }
    Line::from(spans)
}

fn render_compact_source_row2(src: &Source, width: usize, theme: &Theme) -> Line<'static> {
    let (glyph, color) = reading_status_visual(src.status, theme);
    let pill = format!("[{glyph} {}]", src.status.as_str());
    let mut meta_parts: Vec<String> = Vec::new();
    let byline = src.byline();
    if !byline.is_empty() {
        meta_parts.push(byline);
    }
    if let Some(ref venue) = src.venue {
        if !venue.is_empty() {
            meta_parts.push(venue.clone());
        }
    }
    let meta = meta_parts.join(" · ");
    let used = 1 + pill.width();
    let remain = width.saturating_sub(used + 2);
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(pill, Style::default().fg(color)),
    ];
    if !meta.is_empty() && remain >= 4 {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(truncate_width(&meta, remain), theme.muted()));
    }
    Line::from(spans)
}

fn render_compact_source_row3(
    src: &Source,
    has_extracted: bool,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut left_parts: Vec<String> = Vec::new();
    if !src.topics.is_empty() {
        left_parts.push(src.topics.join(" · "));
    }
    if !src.tags.is_empty() {
        left_parts.push(
            src.tags
                .iter()
                .map(|t| format!("#{t}"))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    let mut artifacts: Vec<&str> = Vec::new();
    if src.file.is_some() {
        artifacts.push("PDF ✓");
    }
    if src.url.is_some() {
        artifacts.push("URL");
    }
    if has_extracted {
        artifacts.push("txt ✓");
    }
    let art_str = if artifacts.is_empty() {
        String::new()
    } else {
        format!(" {} ", artifacts.join(" · "))
    };
    let art_w = art_str.width();

    let left_budget = width.saturating_sub(1 + art_w);
    let left_text = truncate_width(&left_parts.join("  "), left_budget);
    let pad = width.saturating_sub(1 + left_text.width() + art_w);

    let mut spans = vec![
        Span::raw(" "),
        Span::styled(left_text, theme.dim()),
        Span::raw(" ".repeat(pad)),
    ];
    if art_w > 0 {
        spans.push(Span::styled(art_str, Style::default().fg(theme.kb_badge)));
    }
    Line::from(spans)
}

#[allow(clippy::too_many_arguments)]
fn render_kb_field_row(
    entry: &KbEntry,
    field: KbMetaField,
    inspector: &InspectorState,
    is_selected: bool,
    is_editing: bool,
    is_dirty: bool,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let base_bg = if is_selected {
        Style::default().bg(theme.selection)
    } else {
        Style::default()
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    spans.push(if is_selected {
        Span::styled("▎", Style::default().fg(theme.accent).patch(base_bg))
    } else if is_dirty {
        Span::styled("•", Style::default().fg(theme.warn).patch(base_bg))
    } else {
        Span::styled(" ", base_bg)
    });

    let label = format!("{:<8} ", field.label());
    let label_style = if is_selected {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
            .patch(base_bg)
    } else if is_dirty {
        Style::default()
            .fg(theme.warn)
            .add_modifier(Modifier::BOLD)
            .patch(base_bg)
    } else {
        theme.muted().patch(base_bg)
    };
    spans.push(Span::styled(label, label_style));

    let prefix_w = 10usize;
    let action_hint = if is_selected && !is_editing {
        if field.is_dropdown() {
            " [Enter ▾]"
        } else {
            " [Enter edit]"
        }
    } else {
        ""
    };
    let hint_w = action_hint.width();
    let show_hint = !action_hint.is_empty() && width > prefix_w + hint_w + 10;
    let reserve_hint = if show_hint { hint_w } else { 0 };
    let val_budget = width.saturating_sub(prefix_w + reserve_hint);

    let mut val_used = 0usize;
    if is_editing {
        for s in render_inline_editor_spans(&inspector.editor, val_budget, theme) {
            val_used += s.content.width();
            let st = if s.style.bg.is_none() {
                s.style.patch(base_bg)
            } else {
                s.style
            };
            spans.push(Span::styled(s.content, st));
        }
    } else {
        let (val_text, val_style) = format_kb_field_value(entry, field, is_selected, theme);
        let fitted = truncate_width(&val_text, val_budget);
        val_used = fitted.width();
        spans.push(Span::styled(fitted, val_style.patch(base_bg)));
    }

    let pad = width.saturating_sub(prefix_w + val_used + reserve_hint);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), base_bg));
    }
    if show_hint {
        spans.push(Span::styled(action_hint, theme.dim().patch(base_bg)));
    }
    Line::from(spans)
}

fn format_kb_field_value(
    entry: &KbEntry,
    field: KbMetaField,
    is_selected: bool,
    theme: &Theme,
) -> (String, Style) {
    match entry {
        KbEntry::Doc(doc) => match field {
            KbMetaField::Title => (doc.title.clone(), theme.bold()),
            KbMetaField::Status => {
                let (glyph, label, color) = doc_status_visual(doc.status, theme);
                let txt = if is_selected {
                    format!("[{glyph} {label} ▾]")
                } else {
                    format!("[{glyph} {label}]")
                };
                (txt, Style::default().fg(color).add_modifier(Modifier::BOLD))
            }
            KbMetaField::Kind => match doc.kind.as_deref() {
                Some(k) if !k.is_empty() => (k.to_string(), Style::default().fg(theme.kb_badge)),
                _ => ("(none)".to_string(), theme.dim()),
            },
            KbMetaField::Topics => {
                if doc.topics.is_empty() {
                    ("(none)".to_string(), theme.dim())
                } else {
                    (doc.topics.join(", "), theme.text())
                }
            }
            KbMetaField::Tags => {
                if doc.tags.is_empty() {
                    ("(none)".to_string(), theme.dim())
                } else {
                    (
                        doc.tags
                            .iter()
                            .map(|t| format!("#{t}"))
                            .collect::<Vec<_>>()
                            .join(" "),
                        Style::default().fg(theme.accent),
                    )
                }
            }
            KbMetaField::Repo => match doc.repo.as_deref() {
                Some(r) if !r.is_empty() => (r.to_string(), theme.text()),
                _ => ("(none)".to_string(), theme.dim()),
            },
            _ => ("(n/a)".to_string(), theme.dim()),
        },
        KbEntry::Source(src) => match field {
            KbMetaField::Title => (src.title.clone(), theme.bold()),
            KbMetaField::Status => {
                let (glyph, color) = reading_status_visual(src.status, theme);
                let txt = if is_selected {
                    format!("[{glyph} {} ▾]", src.status.as_str())
                } else {
                    format!("[{glyph} {}]", src.status.as_str())
                };
                (txt, Style::default().fg(color).add_modifier(Modifier::BOLD))
            }
            KbMetaField::Topics => {
                if src.topics.is_empty() {
                    ("(none)".to_string(), theme.dim())
                } else {
                    (src.topics.join(", "), theme.text())
                }
            }
            KbMetaField::Tags => {
                if src.tags.is_empty() {
                    ("(none)".to_string(), theme.dim())
                } else {
                    (
                        src.tags
                            .iter()
                            .map(|t| format!("#{t}"))
                            .collect::<Vec<_>>()
                            .join(" "),
                        Style::default().fg(theme.accent),
                    )
                }
            }
            KbMetaField::Authors => {
                if src.authors.is_empty() {
                    ("(none)".to_string(), theme.dim())
                } else {
                    (src.authors.join(", "), theme.text())
                }
            }
            KbMetaField::Year => match src.year {
                Some(y) => (y.to_string(), theme.text()),
                None => ("(none)".to_string(), theme.dim()),
            },
            KbMetaField::Venue => match src.venue.as_deref() {
                Some(v) if !v.is_empty() => (v.to_string(), theme.text()),
                _ => ("(none)".to_string(), theme.dim()),
            },
            KbMetaField::Url => match src.url.as_deref() {
                Some(u) if !u.is_empty() => (
                    u.to_string(),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::UNDERLINED),
                ),
                _ => ("(none)".to_string(), theme.dim()),
            },
            _ => ("(n/a)".to_string(), theme.dim()),
        },
    }
}

fn doc_status_visual(
    status: Option<DocStatus>,
    theme: &Theme,
) -> (&'static str, &'static str, ratatui::style::Color) {
    match status {
        Some(st @ DocStatus::Active) => (st.mark(), st.as_str(), theme.accent),
        Some(st @ DocStatus::Todo) => (st.mark(), st.as_str(), theme.fg_muted),
        Some(st @ DocStatus::Waiting) => (st.mark(), st.as_str(), theme.warn),
        Some(st @ DocStatus::Done) => (st.mark(), st.as_str(), theme.ok),
        Some(st @ DocStatus::Archived) => (st.mark(), st.as_str(), theme.fg_dim),
        None => (crate::kb::model::PLAIN_NOTE_MARK, "note", theme.fg_dim),
    }
}

fn reading_status_visual(
    status: ReadingStatus,
    theme: &Theme,
) -> (&'static str, ratatui::style::Color) {
    let color = match status {
        ReadingStatus::Unread => theme.fg_muted,
        ReadingStatus::Reading => theme.accent,
        ReadingStatus::Read => theme.ok,
        ReadingStatus::Archived => theme.fg_dim,
    };
    (status.mark(), color)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{Local, TimeZone};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tasks::config::{DEFAULT_CONFIG, parse_config};

    fn sample_item() -> Item {
        Item {
            id: "f2tc9x".into(),
            item_type: "project".into(),
            title: "Legibility".into(),
            status: "active".into(),
            parent: None,
            priority: Priority::High,
            focus: true,
            due: Some("2027-01-15".into()),
            start: None,
            end: None,
            repeat: Some("every fri".into()),
            tags: vec!["ml".into(), "sensors".into()],
            color: Some("blue".into()),
            kb_ref: Some("scify/legibility".into()),
            blocked_by: Vec::new(),
            order: 0.0,
            created: String::new(),
            created_by: String::new(),
            updated: String::new(),
            updated_by: String::new(),
            closed: None,
            extra: BTreeMap::new(),
            body: "## Plan\n\nEvaluate submodular placement.".into(),
            notes: Vec::new(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn kb_meta_card_height_expands_during_edit() {
        let doc = KbEntry::Doc(Doc {
            path: "scify/exp.md".into(),
            slug: "exp".into(),
            title: "Experiment".into(),
            scope: "scify".into(),
            topics: vec!["scify".into()],
            kind: Some("experiment".into()),
            status: Some(DocStatus::Active),
            repo: None,
            tags: Vec::new(),
            updated: String::new(),
            extra: BTreeMap::new(),
            body: String::new(),
        });
        let mut insp = InspectorState::default();
        assert_eq!(kb_meta_card_height(&doc, Focus::KbPreview, &insp), 3);
        assert_eq!(
            kb_meta_card_height(&doc, Focus::InspectorFieldSelect, &insp),
            7
        );
        insp.live_hint = Some("valid".into());
        assert_eq!(
            kb_meta_card_height(&doc, Focus::InspectorFieldEdit, &insp),
            8
        );
    }

    #[test]
    fn inspector_renders_all_modes_without_panicking() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
        let item = sample_item();
        let snap = Snapshot::new(vec![item.clone()], cfg, now);
        let mut insp = InspectorState::default();
        insp.field_idx = 5;
        insp.editor.set_text("jan 12-14");
        insp.live_hint = Some("Jan 12 – Jan 14".into());
        let theme = Theme::dark();

        for (w, h, focus) in [
            (0, 0, Focus::InspectorView),
            (10, 6, Focus::InspectorFieldSelect),
            (60, 30, Focus::InspectorFieldEdit),
        ] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut regions = LayoutRegions::default();
            terminal
                .draw(|frame| {
                    render_task_inspector(
                        frame,
                        frame.area(),
                        &snap,
                        Some(&item),
                        &mut insp,
                        focus,
                        &theme,
                        &mut regions,
                    );
                })
                .unwrap();
        }
    }

    #[test]
    fn wrap_styled_line_breaks_on_word_boundaries() {
        let line = Line::from(vec![
            Span::raw("alpha beta "),
            Span::styled("gamma", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(" delta"),
        ]);
        let wrapped = wrap_styled_line(line, 12);
        let texts: Vec<String> = wrapped
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(texts, vec!["alpha beta", "gamma delta"]);
    }
}
