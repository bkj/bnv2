//! Zero-modal Inline Inspector for Plane 1 Tasks and Plane 2 KB metadata cards.

use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use crate::kb::model::{Doc, DocStatus, KbEntry, ReadingStatus, Source, SourceKind};
use crate::tasks::model::{AttachmentKind, COLORS, Item, Priority, State};
use crate::tasks::snapshot::Snapshot;
use crate::tui::markdown::render_markdown;
use crate::tui::state::{Focus, HitTarget, InspectorState, KbMetaField, LayoutRegions, TaskField};
use crate::tui::theme::Theme;
use crate::tui::views::{
    item_when_label, pane_block, render_inline_editor_spans, render_scrollbar, short_timestamp,
    truncate_width,
};

const SAVED_FLASH_TTL: Duration = Duration::from_millis(1500);

/// Render the Plane 1 zero-modal Inline Inspector pane.
#[allow(clippy::too_many_arguments)]
pub fn render_task_inspector(
    frame: &mut Frame,
    area: Rect,
    snap: &Snapshot,
    item: Option<&Item>,
    inspector: &InspectorState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::InspectorView));

    let focused = focus.is_inspector();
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

    // Ancestor path header (when item has ancestors)
    let ancestors = snap.path_titles(&item.id);
    if !ancestors.is_empty() {
        let crumb = truncate_width(&ancestors.join(" › "), width.saturating_sub(2));
        lines.push(Line::from(Span::styled(format!(" {crumb}"), theme.muted())));
    }

    // All 12 editable TaskField rows
    for (idx, field) in TaskField::ALL.iter().copied().enumerate() {
        let is_selected = focus.is_inspector_edit() && inspector.field_idx == idx;
        let is_editing = focus == Focus::InspectorFieldEdit && inspector.field_idx == idx;
        field_lines.push((lines.len(), idx));

        lines.push(render_task_field_row(
            snap,
            item,
            field,
            inspector,
            is_selected,
            is_editing,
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

    // Description section
    lines.push(section_divider("Description (E vim)", width, theme));
    if item.body.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_width(" (no description — press E to edit in $EDITOR)", width),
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

    // Log section (newest first, up to 6 entries)
    lines.push(section_divider("Log (L add)", width, theme));
    if item.notes.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_width(" (no log entries — press L to add)", width),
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
    let scroll = (inspector.scroll as usize).min(max_scroll);

    // Register clickable HitTarget::InspectorField for every visible field row.
    for (line_idx, field_idx) in field_lines {
        if line_idx >= scroll && line_idx < scroll.saturating_add(viewport) {
            let y = inner.y.saturating_add((line_idx - scroll) as u16);
            regions.push(
                Rect {
                    x: inner.x,
                    y,
                    width: inner.width,
                    height: 1,
                },
                HitTarget::InspectorField { idx: field_idx },
            );
        }
    }

    let visible: Vec<Line<'static>> = lines.into_iter().skip(scroll).take(viewport).collect();
    frame.render_widget(Paragraph::new(visible), inner);
    render_scrollbar(frame, area, total, viewport, scroll, theme);
}

fn wrap_styled_line(line: Line<'static>, max_width: usize) -> Vec<Line<'static>> {
    if max_width == 0 || line.width() <= max_width {
        return vec![line];
    }
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut cur_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_w: usize = 0;

    for span in line.spans {
        let style = span.style;
        let text = span.content.into_owned();
        let mut buf = String::new();
        for ch in text.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if cur_w + cw > max_width && (cur_w > 0 || !buf.is_empty()) {
                if !buf.is_empty() {
                    cur_spans.push(Span::styled(std::mem::take(&mut buf), style));
                }
                if !cur_spans.is_empty() {
                    out.push(Line::from(std::mem::take(&mut cur_spans)));
                }
                cur_w = 0;
            }
            buf.push(ch);
            cur_w += cw;
        }
        if !buf.is_empty() {
            cur_spans.push(Span::styled(buf, style));
        }
    }
    if !cur_spans.is_empty() || out.is_empty() {
        out.push(Line::from(cur_spans));
    }
    out
}

fn build_inspector_title(
    item: Option<&Item>,
    inspector: &InspectorState,
    focus: Focus,
    theme: &Theme,
) -> Line<'static> {
    let focused = focus.is_inspector();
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

    if inspector
        .saved_flash
        .is_some_and(|t| t.elapsed() < SAVED_FLASH_TTL)
    {
        spans.push(Span::styled(
            "  ✓ saved",
            Style::default().fg(theme.ok).add_modifier(Modifier::BOLD),
        ));
    }
    if focus.is_inspector_edit() {
        spans.push(Span::styled(
            "  [EDIT]",
            Style::default()
                .fg(theme.warn)
                .add_modifier(Modifier::BOLD),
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
    is_selected: bool,
    is_editing: bool,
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
        Span::styled(
            "▎",
            Style::default().fg(theme.accent).patch(base_bg),
        )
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
    } else {
        theme.muted().patch(base_bg)
    };
    spans.push(Span::styled(label_text, label_style));

    let prefix_w = 12usize;
    let action_hint = if is_selected && !is_editing {
        if field.is_enum_or_toggle() {
            " [←/→ cycle]"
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
        let val_spans = format_task_field_value(snap, item, field, is_selected, val_budget, base_bg, theme);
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

fn format_task_field_value(
    snap: &Snapshot,
    item: &Item,
    field: TaskField,
    is_selected: bool,
    budget: usize,
    base_bg: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if budget == 0 {
        return Vec::new();
    }
    match field {
        TaskField::Title => {
            let st = if snap.state(item).is_closed() {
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
            let status = snap.status(item);
            let state = snap.state(item);
            let fg = match state {
                State::Active => theme.accent,
                State::Waiting => theme.warn,
                State::Done => theme.ok,
                State::Dropped => theme.fg_dim,
                State::Open => theme.fg,
            };
            let text = if is_selected {
                format!("[{status} ▾]")
            } else {
                format!("[{status}]")
            };
            vec![Span::styled(
                truncate_width(&text, budget),
                Style::default()
                    .fg(fg)
                    .add_modifier(Modifier::BOLD)
                    .patch(base_bg),
            )]
        }
        TaskField::Type => {
            let text = if is_selected {
                format!("[{} ▾]", item.item_type)
            } else {
                format!("[{}]", item.item_type)
            };
            vec![Span::styled(
                truncate_width(&text, budget),
                theme.text().patch(base_bg),
            )]
        }
        TaskField::Priority => {
            if budget >= 24 {
                let mut out = Vec::new();
                for (i, p) in [Priority::Low, Priority::Normal, Priority::High]
                    .iter()
                    .enumerate()
                {
                    if i > 0 {
                        out.push(Span::styled(" ", base_bg));
                    }
                    let active = item.priority == *p;
                    let st = if active {
                        let fg = match p {
                            Priority::High => theme.alarm,
                            Priority::Normal => theme.accent,
                            Priority::Low => theme.fg,
                        };
                        Style::default()
                            .fg(fg)
                            .add_modifier(Modifier::BOLD)
                            .patch(base_bg)
                    } else {
                        theme.dim().patch(base_bg)
                    };
                    out.push(Span::styled(format!("[{}]", p.as_str()), st));
                }
                out
            } else {
                let fg = match item.priority {
                    Priority::High => theme.alarm,
                    Priority::Normal => theme.fg,
                    Priority::Low => theme.fg_dim,
                };
                vec![Span::styled(
                    truncate_width(&format!("[{}]", item.priority.as_str()), budget),
                    Style::default().fg(fg).patch(base_bg),
                )]
            }
        }
        TaskField::Focus => {
            if item.focus {
                vec![Span::styled(
                    truncate_width("[★ On]", budget),
                    Style::default()
                        .fg(theme.star)
                        .add_modifier(Modifier::BOLD)
                        .patch(base_bg),
                )]
            } else {
                vec![Span::styled(
                    truncate_width("[☆ Off]", budget),
                    theme.dim().patch(base_bg),
                )]
            }
        }
        TaskField::When => match item_when_label(snap, item, theme) {
            Some((text, style)) => vec![Span::styled(
                truncate_width(&text, budget),
                style.patch(base_bg),
            )],
            None => vec![Span::styled(
                truncate_width("(none)", budget),
                theme.dim().patch(base_bg),
            )],
        },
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
        TaskField::Parent => match snap.parent(item) {
            Some(parent) => {
                let mut parts = snap.path_titles(&parent.id);
                parts.push(parent.title.clone());
                vec![Span::styled(
                    truncate_width(&parts.join(" › "), budget),
                    theme.text().patch(base_bg),
                )]
            }
            None => vec![Span::styled(
                truncate_width("(root)", budget),
                theme.dim().patch(base_bg),
            )],
        },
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
                let link_text = format!("⟦{r}⟧");
                let hint = " (o open)";
                if !is_selected && link_text.width() + hint.width() <= budget {
                    vec![
                        Span::styled(
                            link_text,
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
                let active_count = snap.active_blockers(item).len();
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
                    Style::default().fg(theme.alarm).patch(base_bg)
                } else {
                    theme.dim().patch(base_bg)
                };
                vec![Span::styled(
                    truncate_width(&format!("{prefix}{}", names.join(", ")), budget),
                    st,
                )]
            }
        }
        TaskField::Color => {
            let mut out = Vec::new();
            match item.color.as_deref() {
                Some(c) => {
                    let lbl = truncate_width(&format!("■ {c}"), budget);
                    out.push(Span::styled(
                        lbl,
                        Style::default()
                            .fg(theme.area_color(c))
                            .add_modifier(Modifier::BOLD)
                            .patch(base_bg),
                    ));
                }
                None => {
                    if let Some(inh) = snap.color(item) {
                        let lbl = truncate_width(&format!("■ {inh} (inherited)"), budget);
                        out.push(Span::styled(
                            lbl,
                            Style::default().fg(theme.area_color(&inh)).patch(base_bg),
                        ));
                    } else {
                        out.push(Span::styled(
                            truncate_width("[none]", budget),
                            theme.dim().patch(base_bg),
                        ));
                    }
                }
            }
            if is_selected {
                let used: usize = out.iter().map(|s| s.content.width()).sum();
                if used + 1 + COLORS.len() <= budget {
                    out.push(Span::styled(" ", base_bg));
                    for c in COLORS {
                        out.push(Span::styled(
                            "■",
                            Style::default().fg(theme.area_color(c)).patch(base_bg),
                        ));
                    }
                }
            }
            out
        }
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
    inspector: &InspectorState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let width = area.width as usize;

    if focus.is_inspector_edit() {
        let fields: &[KbMetaField] = match entry {
            KbEntry::Doc(_) => &KbMetaField::DOC_FIELDS,
            KbEntry::Source(_) => &KbMetaField::SOURCE_FIELDS,
        };

        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut field_lines: Vec<(usize, usize)> = Vec::new();

        for (idx, field) in fields.iter().copied().enumerate() {
            let is_selected = inspector.field_idx == idx;
            let is_editing = focus == Focus::InspectorFieldEdit && is_selected;
            field_lines.push((lines.len(), idx));

            lines.push(render_kb_field_row(
                entry,
                field,
                inspector,
                is_selected,
                is_editing,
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
                regions.push(
                    Rect {
                        x: area.x,
                        y: area.y.saturating_add(line_idx as u16),
                        width: area.width,
                        height: 1,
                    },
                    HitTarget::InspectorField { idx: field_idx },
                );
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
    } else {
        Span::styled(" ", base_bg)
    });

    let label = format!("{:<8} ", field.label());
    let label_style = if is_selected {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
            .patch(base_bg)
    } else {
        theme.muted().patch(base_bg)
    };
    spans.push(Span::styled(label, label_style));

    let prefix_w = 10usize;
    let action_hint = if is_selected && !is_editing {
        if field.is_enum() {
            " [←/→ cycle]"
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
        Some(st @ DocStatus::Planned) => (st.mark(), st.as_str(), theme.fg_muted),
        Some(st @ DocStatus::Pending) => (st.mark(), st.as_str(), theme.warn),
        Some(st @ DocStatus::Done) => (st.mark(), st.as_str(), theme.ok),
        Some(st @ DocStatus::Parked) => (st.mark(), st.as_str(), theme.fg_dim),
        None => (crate::kb::model::PLAIN_NOTE_MARK, "note", theme.fg_dim),
    }
}

fn reading_status_visual(
    status: ReadingStatus,
    theme: &Theme,
) -> (&'static str, ratatui::style::Color) {
    let color = match status {
        ReadingStatus::Unread | ReadingStatus::Inbox => theme.fg_muted,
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
            status: "doing".into(),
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
                        &insp,
                        focus,
                        &theme,
                        &mut regions,
                    );
                })
                .unwrap();
        }
    }
}
