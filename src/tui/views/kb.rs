//! Plane 2 Knowledge Base 3-pane workspace view (`Scopes`, `Entries`, `Preview + Connections`).
//!
//! Implements `docs/tui-ux.md` §7 with virtual lenses, hierarchical `/`-nested scope tree,
//! 2-line (or compact 1-line) entry cards, live FTS5 search hit snippets with `[full-text]`
//! badges, inline metadata header card, Markdown / extracted-text preview, and interactive
//! cross-plane Connections footer.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::Local;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap,
};
use unicode_width::UnicodeWidthStr;

use crate::kb::model::{
    Doc, DocStatus, KbEntry, ReadingStatus, ScopeSummary, SearchHit, Source, SourceKind,
    topic_matches_scope,
};
use crate::tasks::dates;
use crate::tasks::snapshot::ItemView;
use crate::tui::markdown::render_markdown;
use crate::tui::state::{
    ConnectionTarget, Focus, HitTarget, InspectorState, KbLens, KbScopeFilter, KbState,
    LayoutRegions, PinnedPane, ScopeRow,
};
use crate::tui::theme::Theme;

use super::inspector::{kb_meta_card_height, render_inspector_dropdown, render_kb_meta_card};
use super::{pane_block, truncate_width, wrapped_line_count};

/// Build the flattened list of rows for the Left KB Scopes pane:
/// 4 virtual lenses (`All`, `Active Work`, `Sources`, `Unread`), a `Divider`,
/// and the hierarchical `/`-delimited scope tree honoring `folded`.
pub fn build_scope_rows(
    scopes: &[ScopeSummary],
    folded: &HashSet<String>,
    counts: (usize, usize, usize, usize),
) -> Vec<ScopeRow> {
    let mut rows = Vec::with_capacity(5 + scopes.len());
    rows.push(ScopeRow::Lens {
        lens: KbLens::All,
        count: counts.0,
    });
    rows.push(ScopeRow::Lens {
        lens: KbLens::Active,
        count: counts.1,
    });
    rows.push(ScopeRow::Lens {
        lens: KbLens::Sources,
        count: counts.2,
    });
    rows.push(ScopeRow::Lens {
        lens: KbLens::Unread,
        count: counts.3,
    });
    rows.push(ScopeRow::Divider);

    if scopes.is_empty() {
        return rows;
    }

    // Map known scope -> (total, active_count). `Vault::scopes()` already emits rolled-up
    // ancestor summaries; if a caller passes only leaf scopes in a test, synthesize missing
    // ancestor nodes cleanly without double-counting already-present ancestors.
    let mut stats: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut explicit: HashSet<String> = HashSet::new();
    for s in scopes {
        let clean = s.scope.trim_matches('/').to_string();
        if clean.is_empty() {
            continue;
        }
        let total = s.doc_count.saturating_add(s.source_count);
        explicit.insert(clean.clone());
        stats.insert(clean, (total, s.active_count));
    }

    // Synthesize any missing intermediate prefixes from the highest explicit descendants.
    let explicit_keys: Vec<String> = stats.keys().cloned().collect();
    for key in &explicit_keys {
        let mut cur = key.as_str();
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if !parent.is_empty() && !explicit.contains(parent) {
                stats.entry(parent.to_string()).or_insert((0, 0));
            }
            cur = parent;
        }
    }

    // Populate synthesized ancestor counts from top-most explicit descendants underneath them.
    let all_keys: Vec<String> = stats.keys().cloned().collect();
    for key in &all_keys {
        if explicit.contains(key) {
            continue;
        }
        let prefix = format!("{key}/");
        let mut synth_total = 0usize;
        let mut synth_active = 0usize;
        for cand in &explicit_keys {
            if let Some(rest) = cand.strip_prefix(&prefix) {
                // Only add if no intermediate ancestor between `key` and `cand` is also in `explicit`.
                let mut has_explicit_mid = false;
                let mut sub = rest;
                while let Some((mid_rel, _)) = sub.rsplit_once('/') {
                    let mid_full = format!("{prefix}{mid_rel}");
                    if explicit.contains(&mid_full) {
                        has_explicit_mid = true;
                        break;
                    }
                    sub = mid_rel;
                }
                if !has_explicit_mid {
                    if let Some(&(t, a)) = stats.get(cand) {
                        synth_total = synth_total.saturating_add(t);
                        synth_active = synth_active.saturating_add(a);
                    }
                }
            }
        }
        stats.insert(key.clone(), (synth_total, synth_active));
    }

    // Build parent -> sorted direct children adjacency map.
    let mut children_map: BTreeMap<Option<String>, BTreeSet<String>> = BTreeMap::new();
    for scope in stats.keys() {
        let parent = scope.rsplit_once('/').map(|(p, _)| p.to_string());
        children_map
            .entry(parent)
            .or_default()
            .insert(scope.clone());
    }

    fn emit_tree(
        parent: Option<&str>,
        depth: usize,
        children_map: &BTreeMap<Option<String>, BTreeSet<String>>,
        stats: &BTreeMap<String, (usize, usize)>,
        folded: &HashSet<String>,
        out: &mut Vec<ScopeRow>,
    ) {
        let key = parent.map(str::to_string);
        let Some(kids) = children_map.get(&key) else {
            return;
        };
        for scope in kids {
            let label = scope
                .rsplit('/')
                .next()
                .unwrap_or(scope.as_str())
                .to_string();
            let (total, active_count) = stats.get(scope).copied().unwrap_or((0, 0));
            let has_children = children_map
                .get(&Some(scope.clone()))
                .is_some_and(|c| !c.is_empty());
            let is_folded = has_children && folded.contains(scope);
            out.push(ScopeRow::Scope {
                scope: scope.clone(),
                label,
                depth,
                total,
                active_count,
                has_children,
                folded: is_folded,
            });
            if has_children && !is_folded {
                emit_tree(
                    Some(scope.as_str()),
                    depth + 1,
                    children_map,
                    stats,
                    folded,
                    out,
                );
            }
        }
    }

    emit_tree(None, 0, &children_map, &stats, folded, &mut rows);
    rows
}

/// Render the Left KB Scopes & Virtual Lenses pane (`docs/tui-ux.md` §7.1).
pub fn render_kb_scopes(
    frame: &mut Frame,
    area: Rect,
    kb: &mut KbState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::KbScopes));

    let focused = focus == Focus::KbScopes;
    let block = pane_block(" Scopes ", focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if kb.scope_rows.is_empty() {
        kb.scope_rows = build_scope_rows(&kb.scopes, &kb.folded_scopes, (0, 0, 0, 0));
    }

    // Ensure `scope_idx` never rests on a Divider.
    if kb.scope_idx >= kb.scope_rows.len() {
        kb.scope_idx = kb.scope_rows.len().saturating_sub(1);
    }
    if matches!(kb.scope_rows.get(kb.scope_idx), Some(ScopeRow::Divider)) {
        kb.scope_idx = 0;
    }

    let total_rows = kb.scope_rows.len();
    let viewport_h = inner.height as usize;
    if !kb.scope_scroll_manual {
        if kb.scope_idx < kb.scope_scroll {
            kb.scope_scroll = kb.scope_idx;
        } else if kb.scope_idx >= kb.scope_scroll + viewport_h {
            kb.scope_scroll = kb.scope_idx + 1 - viewport_h;
        }
    }
    let max_scroll = total_rows.saturating_sub(viewport_h);
    if kb.scope_scroll > max_scroll {
        kb.scope_scroll = max_scroll;
    }

    let has_scrollbar = total_rows > viewport_h && inner.width > 2;
    let row_w = if has_scrollbar {
        inner.width.saturating_sub(1) as usize
    } else {
        inner.width as usize
    };

    for (vis_i, idx) in (kb.scope_scroll..total_rows).take(viewport_h).enumerate() {
        let y = inner.y + vis_i as u16;
        let row_rect = Rect {
            x: inner.x,
            y,
            width: row_w as u16,
            height: 1,
        };

        let row = &kb.scope_rows[idx];
        let is_active_filter = match row {
            ScopeRow::Lens { lens, .. } => kb.selected_scope.is_none() && kb.lens == *lens,
            ScopeRow::Scope { scope, .. } => kb.selected_scope.as_deref() == Some(scope.as_str()),
            ScopeRow::Divider => false,
        };
        let is_selected = if focused {
            idx == kb.scope_idx
        } else {
            is_active_filter
        };

        match row {
            ScopeRow::Divider => {
                let label = "── Scopes ";
                let lw = UnicodeWidthStr::width(label);
                let fill = "─".repeat(row_w.saturating_sub(lw));
                let line = Line::from(vec![
                    Span::styled("── ", Style::default().fg(theme.border)),
                    Span::styled("Scopes ", theme.muted()),
                    Span::styled(fill, Style::default().fg(theme.border)),
                ]);
                frame.render_widget(Paragraph::new(line), row_rect);
            }
            ScopeRow::Lens { lens, count } => {
                regions.push(
                    row_rect,
                    HitTarget::KbScopeRow {
                        idx,
                        on_chevron: false,
                    },
                );

                let base_bg = if is_selected {
                    Some(if focused {
                        theme.selection
                    } else {
                        theme.selection_inactive
                    })
                } else {
                    None
                };
                let with_bg = |mut st: Style| -> Style {
                    if let Some(bg) = base_bg {
                        st = st.bg(bg);
                    }
                    st
                };

                let bar = if is_selected {
                    if focused {
                        Span::styled("▎ ", with_bg(Style::default().fg(theme.accent)))
                    } else {
                        Span::styled("▏ ", with_bg(Style::default().fg(theme.fg_dim)))
                    }
                } else {
                    Span::styled("  ", with_bg(theme.text()))
                };

                let display_name = match lens {
                    KbLens::All => "All",
                    KbLens::Active => "Active Work",
                    KbLens::Sources => "Sources",
                    KbLens::Unread => "Unread",
                };

                let count_str = count.to_string();
                let count_style = if *lens == KbLens::Unread && *count > 0 {
                    with_bg(
                        Style::default()
                            .fg(theme.warn)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    with_bg(theme.muted())
                };

                let right_w = count_str.len() + 1;
                let avail_label = row_w.saturating_sub(2 + right_w);
                let trunc_label = truncate_width(display_name, avail_label);
                let used_label = UnicodeWidthStr::width(trunc_label.as_str());
                let pad = row_w.saturating_sub(2 + used_label + count_str.len());

                let label_style = if is_selected || is_active_filter {
                    with_bg(theme.bold())
                } else {
                    with_bg(theme.text())
                };

                let line = Line::from(vec![
                    bar,
                    Span::styled(trunc_label, label_style),
                    Span::styled(" ".repeat(pad.saturating_sub(1)), with_bg(theme.text())),
                    Span::styled(count_str, count_style),
                    Span::styled(
                        if pad > 0 { " " } else { "" },
                        with_bg(theme.text()),
                    ),
                ]);
                frame.render_widget(Paragraph::new(line), row_rect);
            }
            ScopeRow::Scope {
                label,
                depth,
                total,
                active_count,
                has_children,
                folded,
                ..
            } => {
                regions.push(
                    row_rect,
                    HitTarget::KbScopeRow {
                        idx,
                        on_chevron: false,
                    },
                );

                let indent_spaces = (*depth).min(5) * 2;
                if *has_children {
                    let chev_w = (1 + indent_spaces + 2).min(row_w) as u16;
                    if chev_w > 0 {
                        regions.push(
                            Rect {
                                x: row_rect.x,
                                y: row_rect.y,
                                width: chev_w,
                                height: 1,
                            },
                            HitTarget::KbScopeRow {
                                idx,
                                on_chevron: true,
                            },
                        );
                    }
                }

                let base_bg = if is_selected {
                    Some(if focused {
                        theme.selection
                    } else {
                        theme.selection_inactive
                    })
                } else {
                    None
                };
                let with_bg = |mut st: Style| -> Style {
                    if let Some(bg) = base_bg {
                        st = st.bg(bg);
                    }
                    st
                };

                let bar = if is_selected {
                    if focused {
                        Span::styled("▎", with_bg(Style::default().fg(theme.accent)))
                    } else {
                        Span::styled("▏", with_bg(Style::default().fg(theme.fg_dim)))
                    }
                } else {
                    Span::styled(" ", with_bg(theme.text()))
                };

                let chevron = if *has_children {
                    if *folded { "▸ " } else { "▾ " }
                } else {
                    "  "
                };

                let prefix_w = 1 + indent_spaces + 2;
                let count_str = total.to_string();
                let dot_w = if *active_count > 0 { 2 } else { 0 };
                let right_w = count_str.len() + dot_w + 1;
                let avail_label = row_w.saturating_sub(prefix_w + right_w + 1);
                let trunc_label = truncate_width(label, avail_label);
                let used_label = UnicodeWidthStr::width(trunc_label.as_str());
                let pad = row_w.saturating_sub(prefix_w + used_label + right_w);

                let label_style = if is_selected || is_active_filter {
                    with_bg(theme.bold())
                } else {
                    with_bg(theme.text())
                };

                let mut spans = vec![
                    bar,
                    Span::styled(" ".repeat(indent_spaces), with_bg(theme.text())),
                    Span::styled(chevron, with_bg(theme.dim())),
                    Span::styled(trunc_label, label_style),
                    Span::styled(" ".repeat(pad), with_bg(theme.text())),
                    Span::styled(count_str, with_bg(theme.muted())),
                ];
                if *active_count > 0 {
                    spans.push(Span::styled(" ●", with_bg(Style::default().fg(theme.ok))));
                }
                spans.push(Span::styled(" ", with_bg(theme.text())));

                frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
            }
        }
    }

    if has_scrollbar {
        let mut sb_state = ScrollbarState::new(total_rows).position(kb.scope_scroll);
        let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("┃")
            .track_symbol(Some("│"))
            .thumb_style(Style::default().fg(theme.fg_dim))
            .track_style(Style::default().fg(theme.border));
        frame.render_stateful_widget(sb, inner, &mut sb_state);
    }
}

/// Render the Middle KB Entries / FTS5 Search Hits pane (`docs/tui-ux.md` §7.2).
#[allow(clippy::too_many_arguments)]
pub fn render_kb_entries(
    frame: &mut Frame,
    area: Rect,
    kb: &mut KbState,
    inspector: &InspectorState,
    focus: Focus,
    compact_rows: bool,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::KbEntries));

    let focused = focus == Focus::KbEntries;
    let in_search = !kb.search_query.is_empty();

    let title = if in_search {
        let scope_note = if !kb.include_full_text {
            " · notes"
        } else {
            ""
        };
        format!(
            " Search “{}” ({}){scope_note} ",
            truncate_width(&kb.search_query, 18),
            kb.search_hits.len()
        )
    } else if let Some(ref sc) = kb.selected_scope {
        if kb.scope_filter != KbScopeFilter::All {
            format!(
                " {} · {} ({}) ",
                truncate_width(sc, 20),
                kb.scope_filter.label(),
                kb.entries.len()
            )
        } else {
            format!(" {} ({}) ", truncate_width(sc, 24), kb.entries.len())
        }
    } else {
        format!(" {} ({}) ", kb.lens.label(), kb.entries.len())
    };

    let block = pane_block(title, focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if in_search {
        render_search_hits_list(frame, inner, kb, focused, compact_rows, theme, regions);
    } else {
        render_entries_list(
            frame,
            inner,
            kb,
            inspector,
            focus,
            focused,
            compact_rows,
            theme,
            regions,
        );
    }
}

fn render_search_hits_list(
    frame: &mut Frame,
    inner: Rect,
    kb: &mut KbState,
    focused: bool,
    compact_rows: bool,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if kb.search_hits.is_empty() {
        let msg = if kb.include_full_text {
            "No KB entries match this search — press Esc to clear."
        } else {
            "No personal notes match — press Alt-m (or :mine) to include extracted source text."
        };
        let p = Paragraph::new(msg)
            .style(theme.muted())
            .wrap(Wrap { trim: false });
        frame.render_widget(p, inner);
        return;
    }

    let total = kb.search_hits.len();
    let selected_idx = kb
        .selected_path
        .as_deref()
        .and_then(|p| kb.search_hits.iter().position(|h| h.path == p))
        .unwrap_or(0);

    let row_h = if compact_rows || inner.height < 2 {
        1usize
    } else {
        2usize
    };
    let capacity = (inner.height as usize / row_h).max(1);

    if selected_idx < kb.entries_scroll {
        kb.entries_scroll = selected_idx;
    } else if selected_idx >= kb.entries_scroll + capacity {
        kb.entries_scroll = selected_idx + 1 - capacity;
    }
    let max_scroll = total.saturating_sub(capacity);
    if kb.entries_scroll > max_scroll {
        kb.entries_scroll = max_scroll;
    }

    let has_scrollbar = total > capacity && inner.width > 2;
    let row_w = if has_scrollbar {
        inner.width.saturating_sub(1) as usize
    } else {
        inner.width as usize
    };

    for (vis_i, idx) in (kb.entries_scroll..total).take(capacity).enumerate() {
        let hit = &kb.search_hits[idx];
        let y = inner.y + (vis_i * row_h) as u16;
        let h = (row_h as u16).min(inner.y + inner.height - y);
        if h == 0 {
            break;
        }
        let card_rect = Rect {
            x: inner.x,
            y,
            width: row_w as u16,
            height: h,
        };
        regions.push(
            card_rect,
            HitTarget::KbEntryRow {
                path: hit.path.clone(),
            },
        );

        let is_selected = idx == selected_idx;
        let lines = format_search_hit_card(hit, is_selected, focused, row_h == 1, row_w, theme);
        frame.render_widget(Paragraph::new(lines), card_rect);
    }

    if has_scrollbar {
        let mut sb_state = ScrollbarState::new(total).position(kb.entries_scroll);
        let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("┃")
            .track_symbol(Some("│"))
            .thumb_style(Style::default().fg(theme.fg_dim))
            .track_style(Style::default().fg(theme.border));
        frame.render_stateful_widget(sb, inner, &mut sb_state);
    }
}

fn format_search_hit_card(
    hit: &SearchHit,
    selected: bool,
    focused: bool,
    one_line: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let bg = if selected {
        Some(if focused {
            theme.selection
        } else {
            theme.selection_inactive
        })
    } else {
        None
    };
    let with_bg = |mut st: Style| -> Style {
        if let Some(c) = bg {
            st = st.bg(c);
        }
        st
    };

    let bar = if selected {
        if focused {
            Span::styled("▎", with_bg(Style::default().fg(theme.accent)))
        } else {
            Span::styled("▏", with_bg(Style::default().fg(theme.fg_dim)))
        }
    } else {
        Span::styled(" ", with_bg(theme.text()))
    };

    let (dot, dot_color, badge) = if hit.entry_type == "source" {
        let rs = hit
            .status
            .as_deref()
            .and_then(|s| ReadingStatus::parse(s).ok())
            .unwrap_or(ReadingStatus::Unread);
        let (d, c) = reading_dot(rs, theme);
        let b = match hit.kind.as_str() {
            "paper" => "[PDF] ",
            "web" => "[Web] ",
            "tweet" => "[X] ",
            "file" => "[File] ",
            _ => "[Src] ",
        };
        (d, c, b.to_string())
    } else {
        let ds = hit.status.as_deref().and_then(|s| DocStatus::parse(s).ok());
        let (d, c) = doc_dot(ds, theme);
        let b = if !hit.kind.is_empty() && hit.kind != "note" {
            format!("[{}] ", truncate_width(&hit.kind, 8))
        } else {
            String::new()
        };
        (d, c, b)
    };

    let ft_badge = if hit.matched_full_text {
        " [full-text]"
    } else {
        ""
    };
    let prefix_w = 1 + UnicodeWidthStr::width(dot) + 1 + UnicodeWidthStr::width(badge.as_str());
    let ft_w = UnicodeWidthStr::width(ft_badge);
    let avail_title = width.saturating_sub(prefix_w + ft_w + 1);
    let trunc_title = truncate_width(&hit.title, avail_title);
    let used_title = UnicodeWidthStr::width(trunc_title.as_str());
    let pad1 = width.saturating_sub(prefix_w + used_title + ft_w);

    let title_style = if selected {
        with_bg(theme.bold())
    } else {
        with_bg(theme.text())
    };

    let mut line1_spans = vec![
        bar,
        Span::styled(format!("{dot} "), with_bg(Style::default().fg(dot_color))),
    ];
    if !badge.is_empty() {
        line1_spans.push(Span::styled(
            badge,
            with_bg(Style::default().fg(theme.kb_badge)),
        ));
    }
    line1_spans.push(Span::styled(trunc_title, title_style));
    if !ft_badge.is_empty() {
        line1_spans.push(Span::styled(
            ft_badge.to_string(),
            with_bg(
                Style::default()
                    .fg(theme.kb_badge)
                    .add_modifier(Modifier::BOLD),
            ),
        ));
    }
    if pad1 > 0 {
        line1_spans.push(Span::styled(" ".repeat(pad1), with_bg(theme.text())));
    }

    if one_line {
        return vec![Line::from(line1_spans)];
    }

    // Line 2: FTS5 snippet with `[match]` highlights (or topic path fallback).
    let lead2 = if selected {
        if focused {
            Span::styled("▎  ", with_bg(Style::default().fg(theme.accent)))
        } else {
            Span::styled("▏  ", with_bg(Style::default().fg(theme.fg_dim)))
        }
    } else {
        Span::styled("   ", with_bg(theme.text()))
    };

    let snippet_raw = if !hit.snippet.trim().is_empty() {
        hit.snippet
            .replace(['\r', '\n'], " ")
            .trim()
            .to_string()
    } else if !hit.topics.is_empty() {
        hit.topics.join(", ")
    } else {
        hit.path.clone()
    };

    let avail2 = width.saturating_sub(3);
    let mut line2_spans = vec![lead2];
    let used2 = push_highlighted_snippet(&snippet_raw, avail2, bg, theme, &mut line2_spans);
    let pad2 = avail2.saturating_sub(used2);
    if pad2 > 0 {
        line2_spans.push(Span::styled(" ".repeat(pad2), with_bg(theme.text())));
    }

    vec![Line::from(line1_spans), Line::from(line2_spans)]
}

fn push_highlighted_snippet(
    snippet: &str,
    max_width: usize,
    bg: Option<Color>,
    theme: &Theme,
    spans: &mut Vec<Span<'static>>,
) -> usize {
    let with_bg = |mut st: Style| -> Style {
        if let Some(c) = bg {
            st = st.bg(c);
        }
        st
    };

    let mut used = 0usize;
    let mut rest = snippet;
    while !rest.is_empty() && used < max_width {
        if let Some(open) = rest.find('[') {
            if open > 0 {
                let plain = &rest[..open];
                let rem = max_width - used;
                let chunk = truncate_width(plain, rem);
                used += UnicodeWidthStr::width(chunk.as_str());
                spans.push(Span::styled(chunk, with_bg(theme.muted())));
                if used >= max_width {
                    break;
                }
            }
            let after_open = &rest[open + 1..];
            if let Some(close) = after_open.find(']') {
                let matched = &after_open[..close];
                let rem = max_width - used;
                let chunk = truncate_width(matched, rem);
                used += UnicodeWidthStr::width(chunk.as_str());
                spans.push(Span::styled(
                    chunk,
                    with_bg(
                        Style::default()
                            .fg(theme.warn)
                            .add_modifier(Modifier::BOLD),
                    ),
                ));
                rest = &after_open[close + 1..];
            } else {
                let rem = max_width - used;
                let chunk = truncate_width(&rest[open..], rem);
                used += UnicodeWidthStr::width(chunk.as_str());
                spans.push(Span::styled(chunk, with_bg(theme.muted())));
                break;
            }
        } else {
            let rem = max_width - used;
            let chunk = truncate_width(rest, rem);
            used += UnicodeWidthStr::width(chunk.as_str());
            spans.push(Span::styled(chunk, with_bg(theme.muted())));
            break;
        }
    }
    used
}

#[allow(clippy::too_many_arguments)]
fn render_entries_list(
    frame: &mut Frame,
    inner: Rect,
    kb: &mut KbState,
    inspector: &InspectorState,
    focus: Focus,
    focused: bool,
    compact_rows: bool,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if kb.entries.is_empty() {
        let msg = if kb.scopes.is_empty()
            && kb.selected_scope.is_none()
            && kb.lens == KbLens::All
        {
            "No KB entries yet — press n for a note or A to add a paper/URL"
        } else {
            "No KB entries in this view — press n for a note or A to add a paper/URL"
        };
        let p = Paragraph::new(msg)
            .style(theme.muted())
            .wrap(Wrap { trim: false });
        frame.render_widget(p, inner);
        return;
    }

    let total = kb.entries.len();
    let selected_idx = kb
        .selected_path
        .as_deref()
        .and_then(|p| kb.entries.iter().position(|e| e.path() == p))
        .unwrap_or(0);

    let row_h = if compact_rows || inner.height < 2 {
        1usize
    } else {
        2usize
    };
    let capacity = (inner.height as usize / row_h).max(1);

    if selected_idx < kb.entries_scroll {
        kb.entries_scroll = selected_idx;
    } else if selected_idx >= kb.entries_scroll + capacity {
        kb.entries_scroll = selected_idx + 1 - capacity;
    }
    let max_scroll = total.saturating_sub(capacity);
    if kb.entries_scroll > max_scroll {
        kb.entries_scroll = max_scroll;
    }

    let has_scrollbar = total > capacity && inner.width > 2;
    let row_w = if has_scrollbar {
        inner.width.saturating_sub(1) as usize
    } else {
        inner.width as usize
    };

    let today = Local::now().date_naive();

    for (vis_i, idx) in (kb.entries_scroll..total).take(capacity).enumerate() {
        let entry = &kb.entries[idx];
        let y = inner.y + (vis_i * row_h) as u16;
        let h = (row_h as u16).min(inner.y + inner.height - y);
        if h == 0 {
            break;
        }
        let card_rect = Rect {
            x: inner.x,
            y,
            width: row_w as u16,
            height: h,
        };
        regions.push(
            card_rect,
            HitTarget::KbEntryRow {
                path: entry.path().to_string(),
            },
        );

        let is_selected = idx == selected_idx;
        let preview_owned = if is_selected {
            inspector.live_preview_kb(entry, focus)
        } else {
            None
        };
        let display_entry = preview_owned.as_ref().unwrap_or(entry);
        let task_count = kb
            .task_counts
            .get(entry.path())
            .copied()
            .unwrap_or(0);
        let lines = format_entry_card(
            display_entry,
            task_count,
            kb.lens == KbLens::Active,
            is_selected,
            focused,
            row_h == 1,
            row_w,
            today,
            theme,
        );
        frame.render_widget(Paragraph::new(lines), card_rect);
    }

    if has_scrollbar {
        let mut sb_state = ScrollbarState::new(total).position(kb.entries_scroll);
        let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("┃")
            .track_symbol(Some("│"))
            .thumb_style(Style::default().fg(theme.fg_dim))
            .track_style(Style::default().fg(theme.border));
        frame.render_stateful_widget(sb, inner, &mut sb_state);
    }
}

#[allow(clippy::too_many_arguments)]
fn format_entry_card(
    entry: &KbEntry,
    task_count: usize,
    in_active_lens: bool,
    selected: bool,
    focused: bool,
    one_line: bool,
    width: usize,
    today: chrono::NaiveDate,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let bg = if selected {
        Some(if focused {
            theme.selection
        } else {
            theme.selection_inactive
        })
    } else {
        None
    };
    let with_bg = |mut st: Style| -> Style {
        if let Some(c) = bg {
            st = st.bg(c);
        }
        st
    };

    let bar1 = if selected {
        if focused {
            Span::styled("▎", with_bg(Style::default().fg(theme.accent)))
        } else {
            Span::styled("▏", with_bg(Style::default().fg(theme.fg_dim)))
        }
    } else {
        Span::styled(" ", with_bg(theme.text()))
    };
    let bar2 = if selected {
        if focused {
            Span::styled("▎  ", with_bg(Style::default().fg(theme.accent)))
        } else {
            Span::styled("▏  ", with_bg(Style::default().fg(theme.fg_dim)))
        }
    } else {
        Span::styled("   ", with_bg(theme.text()))
    };

    let title_style = if selected {
        with_bg(theme.bold())
    } else {
        with_bg(theme.text())
    };

    match entry {
        KbEntry::Source(s) => format_source_card(
            s,
            bar1,
            bar2,
            title_style,
            bg,
            one_line,
            width,
            theme,
        ),
        KbEntry::Doc(d) => format_doc_card(
            d,
            task_count,
            in_active_lens,
            bar1,
            bar2,
            title_style,
            bg,
            one_line,
            width,
            today,
            theme,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn format_source_card(
    s: &Source,
    bar1: Span<'static>,
    bar2: Span<'static>,
    title_style: Style,
    bg: Option<Color>,
    one_line: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let with_bg = |mut st: Style| -> Style {
        if let Some(c) = bg {
            st = st.bg(c);
        }
        st
    };

    let (dot, dot_color) = reading_dot(s.status, theme);
    let badge = source_kind_badge(s);

    let prefix_w = 1 + UnicodeWidthStr::width(dot) + 1 + UnicodeWidthStr::width(badge) + 1;
    let avail_title = width.saturating_sub(prefix_w);
    let trunc_title = truncate_width(&s.title, avail_title);
    let used_title = UnicodeWidthStr::width(trunc_title.as_str());
    let pad1 = width.saturating_sub(prefix_w + used_title);

    let line1 = Line::from(vec![
        bar1,
        Span::styled(format!("{dot} "), with_bg(Style::default().fg(dot_color))),
        Span::styled(
            format!("{badge} "),
            with_bg(Style::default().fg(theme.kb_badge)),
        ),
        Span::styled(trunc_title, title_style),
        Span::styled(" ".repeat(pad1), with_bg(theme.text())),
    ]);

    if one_line {
        return vec![line1];
    }

    let byline = s.byline();
    let topics_str = if s.topics.is_empty() {
        "unfiled".to_string()
    } else {
        s.topics.join(", ")
    };
    let topics_style = if s.topics.is_empty() {
        with_bg(Style::default().fg(theme.warn))
    } else {
        with_bg(theme.dim())
    };

    let avail2 = width.saturating_sub(3);
    let byline_trunc = truncate_width(&byline, avail2.min(20));
    let by_w = UnicodeWidthStr::width(byline_trunc.as_str());
    let sep = if avail2 > by_w + 3 { " · " } else { "" };
    let sep_w = UnicodeWidthStr::width(sep);
    let topics_avail = avail2.saturating_sub(by_w + sep_w);
    let topics_trunc = truncate_width(&topics_str, topics_avail);
    let top_w = UnicodeWidthStr::width(topics_trunc.as_str());
    let pad2 = avail2.saturating_sub(by_w + sep_w + top_w);

    let line2 = Line::from(vec![
        bar2,
        Span::styled(byline_trunc, with_bg(theme.muted())),
        Span::styled(sep.to_string(), with_bg(theme.dim())),
        Span::styled(topics_trunc, topics_style),
        Span::styled(" ".repeat(pad2), with_bg(theme.text())),
    ]);

    vec![line1, line2]
}

#[allow(clippy::too_many_arguments)]
fn format_doc_card(
    d: &Doc,
    task_count: usize,
    in_active_lens: bool,
    bar1: Span<'static>,
    bar2: Span<'static>,
    title_style: Style,
    bg: Option<Color>,
    one_line: bool,
    width: usize,
    today: chrono::NaiveDate,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let with_bg = |mut st: Style| -> Style {
        if let Some(c) = bg {
            st = st.bg(c);
        }
        st
    };

    let is_active_work = d.status.is_some() || (in_active_lens && task_count > 0);
    let (dot, dot_color) = doc_dot(d.status, theme);

    let kind_badge = d
        .kind
        .as_deref()
        .filter(|k| !k.is_empty())
        .map(|k| format!(" [{}]", truncate_width(k, 10)))
        .unwrap_or_default();
    let kind_w = UnicodeWidthStr::width(kind_badge.as_str());

    let prefix_w = 1 + UnicodeWidthStr::width(dot) + 1;
    let avail_title = width.saturating_sub(prefix_w + kind_w);
    let trunc_title = truncate_width(&d.title, avail_title);
    let used_title = UnicodeWidthStr::width(trunc_title.as_str());
    let pad1 = width.saturating_sub(prefix_w + used_title + kind_w);

    let mut line1_spans = vec![
        bar1,
        Span::styled(format!("{dot} "), with_bg(Style::default().fg(dot_color))),
        Span::styled(trunc_title, title_style),
        Span::styled(" ".repeat(pad1), with_bg(theme.text())),
    ];
    if !kind_badge.is_empty() {
        line1_spans.push(Span::styled(
            kind_badge,
            with_bg(Style::default().fg(theme.kb_badge)),
        ));
    }
    let line1 = Line::from(line1_spans);

    if one_line {
        return vec![line1];
    }

    let scope_label = if d.scope.is_empty() {
        "kb"
    } else {
        d.scope.as_str()
    };

    let avail2 = width.saturating_sub(3);
    if is_active_work {
        let (task_label, task_style) = if task_count > 0 {
            (
                format!(
                    "↗ {task_count} task{}",
                    if task_count == 1 { "" } else { "s" }
                ),
                with_bg(Style::default().fg(theme.accent)),
            )
        } else if in_active_lens || d.status.is_some_and(DocStatus::is_live) {
            ("nothing next".to_string(), with_bg(theme.dim()))
        } else {
            (short_kb_date(&d.updated, today), with_bg(theme.dim()))
        };

        let tl_w = UnicodeWidthStr::width(task_label.as_str());
        let sep = if avail2 > tl_w + 4 { " · " } else { "" };
        let sep_w = UnicodeWidthStr::width(sep);
        let sc_avail = avail2.saturating_sub(tl_w + sep_w);
        let sc_trunc = truncate_width(scope_label, sc_avail);
        let sc_w = UnicodeWidthStr::width(sc_trunc.as_str());
        let pad2 = avail2.saturating_sub(sc_w + sep_w + tl_w);

        let line2 = Line::from(vec![
            bar2,
            Span::styled(sc_trunc, with_bg(theme.muted())),
            Span::styled(sep.to_string(), with_bg(theme.dim())),
            Span::styled(task_label, task_style),
            Span::styled(" ".repeat(pad2), with_bg(theme.text())),
        ]);
        vec![line1, line2]
    } else {
        // Plain Note: scope (+ linked tasks if any) + short date.
        let date_str = short_kb_date(&d.updated, today);
        let extra_tasks = if task_count > 0 {
            format!(
                " · ↗ {task_count} task{}",
                if task_count == 1 { "" } else { "s" }
            )
        } else {
            String::new()
        };
        let suffix = if date_str.is_empty() {
            String::new()
        } else {
            format!(" · {date_str}")
        };
        let tail_w =
            UnicodeWidthStr::width(extra_tasks.as_str()) + UnicodeWidthStr::width(suffix.as_str());
        let sc_avail = avail2.saturating_sub(tail_w);
        let sc_trunc = truncate_width(scope_label, sc_avail);
        let sc_w = UnicodeWidthStr::width(sc_trunc.as_str());
        let pad2 = avail2.saturating_sub(sc_w + tail_w);

        let mut spans2 = vec![bar2, Span::styled(sc_trunc, with_bg(theme.muted()))];
        if !extra_tasks.is_empty() {
            spans2.push(Span::styled(
                extra_tasks,
                with_bg(Style::default().fg(theme.accent)),
            ));
        }
        if !suffix.is_empty() {
            spans2.push(Span::styled(suffix, with_bg(theme.dim())));
        }
        if pad2 > 0 {
            spans2.push(Span::styled(" ".repeat(pad2), with_bg(theme.text())));
        }
        vec![line1, Line::from(spans2)]
    }
}

/// Render the Right KB Preview pane: top inline metadata card, middle Markdown / extracted-text
/// body, and bottom Connections footer (`docs/tui-ux.md` §7.3).
pub fn render_kb_preview(
    frame: &mut Frame,
    area: Rect,
    kb: &mut KbState,
    inspector: &mut InspectorState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::KbPreview));

    let pane_focused =
        matches!(focus, Focus::KbPreview | Focus::KbConnections) || focus.is_inspector();

    let title_line = match &kb.current_entry {
        Some(entry) => {
            let filename = entry.path().rsplit('/').next().unwrap_or(entry.path());
            let mut spans = vec![Span::styled(
                format!(" Preview · {} ", truncate_width(filename, 28)),
                if pane_focused {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    theme.muted()
                },
            )];
            if inspector
                .saved_flash
                .is_some_and(|t| t.elapsed().as_millis() < 1500)
            {
                spans.push(Span::styled(
                    "✓ saved ",
                    Style::default().fg(theme.ok).add_modifier(Modifier::BOLD),
                ));
            }
            Line::from(spans)
        }
        None => Line::from(Span::styled(
            " Preview ",
            if pane_focused {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                theme.muted()
            },
        )),
    };

    let block = pane_block(title_line, pane_focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let Some(entry) = kb.current_entry.clone() else {
        let empty = Paragraph::new(
            "No entry selected — press n to create a note or A to add a source.",
        )
        .style(theme.muted())
        .wrap(Wrap { trim: false });
        frame.render_widget(empty, inner);
        return;
    };

    let has_extracted = kb
        .current_extracted_text
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());

    // 1. Top region: Inline Metadata Card.
    let meta_h = kb_meta_card_height(&entry, focus, inspector).min(inner.height);
    if meta_h > 0 {
        let meta_area = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: meta_h,
        };
        render_kb_meta_card(
            frame,
            meta_area,
            &entry,
            has_extracted,
            inspector,
            focus,
            theme,
            regions,
        );
    }

    let rem_y = inner.y + meta_h;
    let rem_h = inner.height.saturating_sub(meta_h);
    if rem_h == 0 {
        return;
    }

    // 2. Determine bottom Connections region height (if visible and space permits).
    let show_conn = kb.show_connections
        && (!kb.connections.is_empty() || focus == Focus::KbConnections)
        && rem_h >= 4;
    let conn_h = if show_conn {
        let max_list = (rem_h / 3).clamp(1, 6) as usize;
        let list_rows = kb.connections.len().max(1).min(max_list) as u16;
        (1 + list_rows).min(rem_h.saturating_sub(1))
    } else {
        0
    };

    let body_h = rem_h.saturating_sub(conn_h);
    if body_h > 0 {
        let body_area = Rect {
            x: inner.x,
            y: rem_y,
            width: inner.width,
            height: body_h,
        };
        render_preview_body(frame, body_area, &entry, kb, theme);
    }

    if conn_h > 0 {
        let conn_area = Rect {
            x: inner.x,
            y: inner.y + inner.height - conn_h,
            width: inner.width,
            height: conn_h,
        };
        render_connections_footer(frame, conn_area, kb, focus, theme, regions);
    }

    if focus == Focus::InspectorDropdown {
        if let Some(ref dd) = inspector.dropdown {
            render_inspector_dropdown(
                frame,
                inner,
                inner.x.saturating_add(9),
                inner.y.saturating_add(inspector.field_idx as u16),
                dd,
                theme,
                regions,
            );
        }
    }
}

fn render_preview_body(
    frame: &mut Frame,
    area: Rect,
    entry: &KbEntry,
    kb: &mut KbState,
    theme: &Theme,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    if kb.viewing_extracted && entry.is_source() {
        let banner_h = if area.height >= 2 { 1 } else { 0 };
        if banner_h == 1 {
            let banner_rect = Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: 1,
            };
            let banner_txt = truncate_width(
                " Viewing extracted full text · press v for your notes ",
                area.width as usize,
            );
            let pad = (area.width as usize)
                .saturating_sub(UnicodeWidthStr::width(banner_txt.as_str()));
            let banner_line = Line::from(vec![
                Span::styled(
                    banner_txt,
                    Style::default()
                        .fg(theme.kb_badge)
                        .bg(theme.panel)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ".repeat(pad), Style::default().bg(theme.panel)),
            ]);
            frame.render_widget(Paragraph::new(banner_line), banner_rect);
        }

        let text_area = Rect {
            x: area.x,
            y: area.y + banner_h,
            width: area.width,
            height: area.height.saturating_sub(banner_h),
        };
        if text_area.height == 0 {
            return;
        }
        let content = kb
            .current_extracted_text
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("(No extracted full text cached for this source.)");
        let rendered = render_markdown(content, theme, text_area.width as usize);
        let visual_lines = wrapped_line_count(&rendered.lines, text_area.width);
        let max_scroll = visual_lines.saturating_sub(text_area.height as usize);
        kb.preview_scroll = (kb.preview_scroll as usize).min(max_scroll) as u16;
        let para = Paragraph::new(rendered)
            .wrap(Wrap { trim: false })
            .scroll((kb.preview_scroll, 0));
        frame.render_widget(para, text_area);
        render_body_scrollbar(frame, text_area, visual_lines, kb.preview_scroll, theme);
        return;
    }

    let raw_body = entry.body().trim();
    if raw_body.is_empty() {
        kb.preview_scroll = 0;
        let prompt = if entry.is_source() {
            "No personal notes yet — press i to edit in-app, E for $EDITOR, o to open PDF/URL, or v to read extracted text"
        } else {
            "Empty document — press i to edit in-app or E for $EDITOR"
        };
        let p = Paragraph::new(prompt)
            .style(theme.muted())
            .wrap(Wrap { trim: false });
        frame.render_widget(p, area);
        return;
    }

    let rendered = render_markdown(entry.body(), theme, area.width as usize);
    let visual_lines = wrapped_line_count(&rendered.lines, area.width);
    let max_scroll = visual_lines.saturating_sub(area.height as usize);
    kb.preview_scroll = (kb.preview_scroll as usize).min(max_scroll) as u16;
    let para = Paragraph::new(rendered)
        .wrap(Wrap { trim: false })
        .scroll((kb.preview_scroll, 0));
    frame.render_widget(para, area);
    render_body_scrollbar(frame, area, visual_lines, kb.preview_scroll, theme);
}

fn render_body_scrollbar(
    frame: &mut Frame,
    area: Rect,
    total_lines: usize,
    scroll: u16,
    theme: &Theme,
) {
    if total_lines > area.height as usize && area.width > 2 {
        let mut sb_state = ScrollbarState::new(total_lines).position(scroll as usize);
        let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("┃")
            .track_symbol(Some("│"))
            .thumb_style(Style::default().fg(theme.fg_dim))
            .track_style(Style::default().fg(theme.border));
        frame.render_stateful_widget(sb, area, &mut sb_state);
    }
}

fn render_connections_footer(
    frame: &mut Frame,
    area: Rect,
    kb: &KbState,
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::KbConnections));

    let focused = focus == Focus::KbConnections;
    let mut n_tasks = 0usize;
    let mut n_backlinks = 0usize;
    let mut n_links = 0usize;
    for c in &kb.connections {
        match c {
            ConnectionTarget::Task { .. } => n_tasks += 1,
            ConnectionTarget::Backlink { .. } => n_backlinks += 1,
            ConnectionTarget::Outgoing { .. } => n_links += 1,
        }
    }

    let summary = format!(
        " Connections ({n_tasks} task{} · {n_backlinks} backlink{} · {n_links} link{}) ",
        if n_tasks == 1 { "" } else { "s" },
        if n_backlinks == 1 { "" } else { "s" },
        if n_links == 1 { "" } else { "s" },
    );
    let trunc_sum = truncate_width(&summary, (area.width as usize).saturating_sub(3));
    let sum_w = UnicodeWidthStr::width(trunc_sum.as_str());
    let fill = "─".repeat((area.width as usize).saturating_sub(2 + sum_w));
    let hdr_style = if focused {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        theme.muted()
    };
    let hdr_line = Line::from(vec![
        Span::styled("──", Style::default().fg(theme.border)),
        Span::styled(trunc_sum, hdr_style),
        Span::styled(fill, Style::default().fg(theme.border)),
    ]);
    frame.render_widget(
        Paragraph::new(hdr_line),
        Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: 1,
        },
    );

    let list_h = area.height.saturating_sub(1) as usize;
    if list_h == 0 {
        return;
    }

    if kb.connections.is_empty() {
        let empty_rect = Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new("  No linked tasks or wikilinks yet (press T to spawn a task)")
                .style(theme.dim()),
            empty_rect,
        );
        return;
    }

    let total = kb.connections.len();
    let sel = kb.connection_idx.min(total.saturating_sub(1));
    let scroll = if sel >= list_h {
        (sel + 1 - list_h).min(total.saturating_sub(list_h))
    } else {
        0
    };

    let row_w = area.width as usize;
    for (vis_i, idx) in (scroll..total).take(list_h).enumerate() {
        let row_rect = Rect {
            x: area.x,
            y: area.y + 1 + vis_i as u16,
            width: area.width,
            height: 1,
        };
        regions.push(row_rect, HitTarget::KbConnectionRow { idx });

        let is_sel = idx == sel;
        let bg = if is_sel && focused {
            Some(theme.selection)
        } else if is_sel {
            Some(theme.selection_inactive)
        } else {
            None
        };
        let with_bg = |mut st: Style| -> Style {
            if let Some(c) = bg {
                st = st.bg(c);
            }
            st
        };

        let bar = if is_sel && focused {
            Span::styled("▎ ", with_bg(Style::default().fg(theme.accent)))
        } else {
            Span::styled("  ", with_bg(theme.text()))
        };

        let line = match &kb.connections[idx] {
            ConnectionTarget::Task {
                title,
                when,
                focus: is_focus,
                mark,
                ..
            } => {
                let star_str = if *is_focus { " ★" } else { "" };
                let right_str = when.as_deref().unwrap_or("");
                let prefix = format!("{mark} ");
                let pref_w = 2 + UnicodeWidthStr::width(prefix.as_str());
                let star_w = UnicodeWidthStr::width(star_str);
                let right_w = if right_str.is_empty() {
                    0
                } else {
                    UnicodeWidthStr::width(right_str) + 2
                };
                let avail = row_w.saturating_sub(pref_w + star_w + right_w);
                let t_trunc = truncate_width(title, avail);
                let t_w = UnicodeWidthStr::width(t_trunc.as_str());
                let pad = row_w.saturating_sub(pref_w + t_w + star_w + right_w);

                let mut spans = vec![
                    bar,
                    Span::styled(prefix, with_bg(Style::default().fg(theme.accent))),
                    Span::styled(
                        t_trunc,
                        if is_sel && focused {
                            with_bg(theme.bold())
                        } else {
                            with_bg(theme.text())
                        },
                    ),
                ];
                if !star_str.is_empty() {
                    spans.push(Span::styled(
                        star_str,
                        with_bg(Style::default().fg(theme.star).add_modifier(Modifier::BOLD)),
                    ));
                }
                if pad > 0 {
                    spans.push(Span::styled(" ".repeat(pad), with_bg(theme.text())));
                }
                if !right_str.is_empty() {
                    spans.push(Span::styled(format!(" {right_str} "), with_bg(theme.muted())));
                }
                Line::from(spans)
            }
            ConnectionTarget::Backlink { path, title } => {
                let prefix = "← ";
                let path_no_md = path.strip_suffix(".md").unwrap_or(path);
                let right = format!(" ({})", truncate_width(path_no_md, 22));
                let pref_w = 2 + UnicodeWidthStr::width(prefix);
                let right_w = UnicodeWidthStr::width(right.as_str());
                let avail = row_w.saturating_sub(pref_w + right_w + 1);
                let t_trunc = truncate_width(title, avail);
                let t_w = UnicodeWidthStr::width(t_trunc.as_str());
                let pad = row_w.saturating_sub(pref_w + t_w + right_w);

                Line::from(vec![
                    bar,
                    Span::styled(prefix, with_bg(Style::default().fg(theme.kb_badge))),
                    Span::styled(t_trunc, with_bg(theme.text())),
                    Span::styled(right, with_bg(theme.dim())),
                    Span::styled(" ".repeat(pad), with_bg(theme.text())),
                ])
            }
            ConnectionTarget::Outgoing {
                raw_target,
                resolved_path,
                title,
            } => {
                let prefix = "→ ";
                let (label, right, right_style) = match resolved_path {
                    Some(p) => {
                        let no_md = p.strip_suffix(".md").unwrap_or(p);
                        (
                            title.as_str(),
                            format!(" ({})", truncate_width(no_md, 22)),
                            with_bg(theme.dim()),
                        )
                    }
                    None => (
                        raw_target.as_str(),
                        " (unresolved)".to_string(),
                        with_bg(Style::default().fg(theme.alarm)),
                    ),
                };
                let pref_w = 2 + UnicodeWidthStr::width(prefix);
                let right_w = UnicodeWidthStr::width(right.as_str());
                let avail = row_w.saturating_sub(pref_w + right_w + 1);
                let t_trunc = truncate_width(label, avail);
                let t_w = UnicodeWidthStr::width(t_trunc.as_str());
                let pad = row_w.saturating_sub(pref_w + t_w + right_w);

                Line::from(vec![
                    bar,
                    Span::styled(prefix, with_bg(Style::default().fg(theme.kb_badge))),
                    Span::styled(t_trunc, with_bg(theme.text())),
                    Span::styled(right, right_style),
                    Span::styled(" ".repeat(pad), with_bg(theme.text())),
                ])
            }
        };

        frame.render_widget(Paragraph::new(line), row_rect);
    }
}

/// Render the left-hand Pinned Reference Split pane (`Sources`, `Entry`, or `Tasks`).
#[allow(clippy::too_many_arguments)]
pub fn render_pinned_pane(
    frame: &mut Frame,
    area: Rect,
    pinned: &mut PinnedPane,
    pinned_sources: &[Source],
    pinned_entry: Option<&(KbEntry, Option<String>)>,
    pinned_tasks: &[ItemView],
    focus: Focus,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    regions.push(area, HitTarget::Pane(Focus::PinnedPane));

    let focused = focus == Focus::PinnedPane;
    let title_style = if focused {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        theme.muted()
    };

    let raw_title = match pinned {
        PinnedPane::Sources { .. } => {
            format!(
                " Pin · Sources ({}) [y cite · Ctrl-w w] ",
                pinned_sources.len()
            )
        }
        PinnedPane::Entry { .. } => match pinned_entry {
            Some((entry, _)) => format!(
                " Pin · {} [v txt · y cite · Ctrl-w w] ",
                truncate_width(entry.title(), 22)
            ),
            None => " Pin · Entry [Ctrl-w q close] ".to_string(),
        },
        PinnedPane::Tasks { scope_label, .. } => {
            format!(
                " Pin · Tasks ({}) [Enter jump · Ctrl-w w] ",
                truncate_width(scope_label, 18)
            )
        }
    };

    let max_title_w = area.width.saturating_sub(2) as usize;
    let fitted_title = truncate_width(&raw_title, max_title_w);
    let block = pane_block(Line::from(Span::styled(fitted_title, title_style)), focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    match pinned {
        PinnedPane::Sources {
            scope,
            selected_idx,
            scroll,
        } => render_pinned_sources(
            frame,
            inner,
            scope.as_deref(),
            selected_idx,
            scroll,
            pinned_sources,
            focused,
            theme,
            regions,
        ),
        PinnedPane::Entry {
            viewing_extracted,
            scroll,
            ..
        } => render_pinned_entry(
            frame,
            inner,
            *viewing_extracted,
            scroll,
            pinned_entry,
            theme,
        ),
        PinnedPane::Tasks {
            selected_idx,
            scroll,
            ..
        } => render_pinned_tasks(
            frame,
            inner,
            selected_idx,
            scroll,
            pinned_tasks,
            focused,
            theme,
            regions,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_pinned_sources(
    frame: &mut Frame,
    inner: Rect,
    scope: Option<&str>,
    selected_idx: &mut usize,
    scroll: &mut usize,
    sources: &[Source],
    focused: bool,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if sources.is_empty() {
        let p = Paragraph::new("No sources in KB yet — press A to add a paper or URL.")
            .style(theme.muted())
            .wrap(Wrap { trim: false });
        frame.render_widget(p, inner);
        return;
    }

    let total = sources.len();
    if *selected_idx >= total {
        *selected_idx = total - 1;
    }

    let row_h = if inner.height < 6 { 1usize } else { 2usize };
    let capacity = (inner.height as usize / row_h).max(1);

    if *selected_idx < *scroll {
        *scroll = *selected_idx;
    } else if *selected_idx >= *scroll + capacity {
        *scroll = *selected_idx + 1 - capacity;
    }
    let max_scroll = total.saturating_sub(capacity);
    if *scroll > max_scroll {
        *scroll = max_scroll;
    }

    let has_scrollbar = total > capacity && inner.width > 2;
    let row_w = if has_scrollbar {
        inner.width.saturating_sub(1) as usize
    } else {
        inner.width as usize
    };

    for (vis_i, idx) in (*scroll..total).take(capacity).enumerate() {
        let s = &sources[idx];
        let y = inner.y + (vis_i * row_h) as u16;
        let h = (row_h as u16).min(inner.y + inner.height - y);
        if h == 0 {
            break;
        }
        let card_rect = Rect {
            x: inner.x,
            y,
            width: row_w as u16,
            height: h,
        };
        regions.push(card_rect, HitTarget::PinnedSourceRow { idx });

        let is_selected = idx == *selected_idx;
        let in_scope = scope.is_some_and(|sc| {
            !sc.is_empty() && s.topics.iter().any(|t| topic_matches_scope(t, sc))
        });

        let bg = if is_selected {
            Some(if focused {
                theme.selection
            } else {
                theme.selection_inactive
            })
        } else {
            None
        };
        let with_bg = |mut st: Style| -> Style {
            if let Some(c) = bg {
                st = st.bg(c);
            }
            st
        };

        let bar1 = if is_selected {
            if focused {
                Span::styled("▎", with_bg(Style::default().fg(theme.accent)))
            } else {
                Span::styled("▏", with_bg(Style::default().fg(theme.fg_dim)))
            }
        } else {
            Span::styled(" ", with_bg(theme.text()))
        };

        let (dot, dot_color) = reading_dot(s.status, theme);
        let star = if in_scope { "★ " } else { "" };
        let badge = source_kind_badge(s);
        let prefix_w = 1
            + UnicodeWidthStr::width(dot)
            + 1
            + UnicodeWidthStr::width(star)
            + UnicodeWidthStr::width(badge)
            + 1;
        let avail_title = row_w.saturating_sub(prefix_w);
        let trunc_title = truncate_width(&s.title, avail_title);
        let used_title = UnicodeWidthStr::width(trunc_title.as_str());
        let pad1 = row_w.saturating_sub(prefix_w + used_title);

        let title_style = if is_selected {
            with_bg(theme.bold())
        } else {
            with_bg(theme.text())
        };

        let mut spans1 = vec![
            bar1,
            Span::styled(format!("{dot} "), with_bg(Style::default().fg(dot_color))),
        ];
        if !star.is_empty() {
            spans1.push(Span::styled(
                star,
                with_bg(Style::default().fg(theme.star).add_modifier(Modifier::BOLD)),
            ));
        }
        spans1.push(Span::styled(
            format!("{badge} "),
            with_bg(Style::default().fg(theme.kb_badge)),
        ));
        spans1.push(Span::styled(trunc_title, title_style));
        if pad1 > 0 {
            spans1.push(Span::styled(" ".repeat(pad1), with_bg(theme.text())));
        }

        if h == 1 {
            frame.render_widget(Paragraph::new(Line::from(spans1)), card_rect);
        } else {
            let bar2 = if is_selected {
                if focused {
                    Span::styled("▎  ", with_bg(Style::default().fg(theme.accent)))
                } else {
                    Span::styled("▏  ", with_bg(Style::default().fg(theme.fg_dim)))
                }
            } else {
                Span::styled("   ", with_bg(theme.text()))
            };
            let byline = s.byline();
            let topics_str = if s.topics.is_empty() {
                "unfiled".to_string()
            } else {
                s.topics.join(", ")
            };
            let avail2 = row_w.saturating_sub(3);
            let by_trunc = truncate_width(&byline, avail2.min(22));
            let by_w = UnicodeWidthStr::width(by_trunc.as_str());
            let sep = if avail2 > by_w + 3 { " · " } else { "" };
            let sep_w = UnicodeWidthStr::width(sep);
            let top_trunc = truncate_width(&topics_str, avail2.saturating_sub(by_w + sep_w));
            let top_w = UnicodeWidthStr::width(top_trunc.as_str());
            let pad2 = avail2.saturating_sub(by_w + sep_w + top_w);

            let line2 = Line::from(vec![
                bar2,
                Span::styled(by_trunc, with_bg(theme.muted())),
                Span::styled(sep.to_string(), with_bg(theme.dim())),
                Span::styled(top_trunc, with_bg(theme.dim())),
                Span::styled(" ".repeat(pad2), with_bg(theme.text())),
            ]);
            frame.render_widget(Paragraph::new(vec![Line::from(spans1), line2]), card_rect);
        }
    }

    if has_scrollbar {
        let mut sb_state = ScrollbarState::new(total).position(*scroll);
        let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("┃")
            .track_symbol(Some("│"))
            .thumb_style(Style::default().fg(theme.fg_dim))
            .track_style(Style::default().fg(theme.border));
        frame.render_stateful_widget(sb, inner, &mut sb_state);
    }
}

fn render_pinned_entry(
    frame: &mut Frame,
    inner: Rect,
    viewing_extracted: bool,
    scroll: &mut u16,
    pinned_entry: Option<&(KbEntry, Option<String>)>,
    theme: &Theme,
) {
    let Some((entry, extracted_opt)) = pinned_entry else {
        let p = Paragraph::new("Pinned entry is unavailable — press Ctrl-w q to close.")
            .style(theme.muted())
            .wrap(Wrap { trim: false });
        frame.render_widget(p, inner);
        return;
    };

    if viewing_extracted && entry.is_source() {
        let banner_h = if inner.height >= 2 { 1 } else { 0 };
        if banner_h == 1 {
            let banner_rect = Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: 1,
            };
            let banner_txt = truncate_width(
                " Extracted PDF/text · v for notes · y cite ",
                inner.width as usize,
            );
            let pad = (inner.width as usize)
                .saturating_sub(UnicodeWidthStr::width(banner_txt.as_str()));
            let banner_line = Line::from(vec![
                Span::styled(
                    banner_txt,
                    Style::default()
                        .fg(theme.kb_badge)
                        .bg(theme.panel)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ".repeat(pad), Style::default().bg(theme.panel)),
            ]);
            frame.render_widget(Paragraph::new(banner_line), banner_rect);
        }

        let text_area = Rect {
            x: inner.x,
            y: inner.y + banner_h,
            width: inner.width,
            height: inner.height.saturating_sub(banner_h),
        };
        if text_area.height == 0 {
            return;
        }
        let content = extracted_opt
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or("(No extracted full text cached for this source.)");
        let rendered = render_markdown(content, theme, text_area.width as usize);
        let line_count = wrapped_line_count(&rendered.lines, text_area.width);
        let max_scroll = line_count.saturating_sub(text_area.height as usize);
        *scroll = (*scroll as usize).min(max_scroll) as u16;
        let para = Paragraph::new(rendered)
            .wrap(Wrap { trim: false })
            .scroll((*scroll, 0));
        frame.render_widget(para, text_area);
        render_body_scrollbar(frame, text_area, line_count, *scroll, theme);
        return;
    }

    let hdr_h = if inner.height >= 4 { 1 } else { 0 };
    if hdr_h == 1 {
        let meta_txt = match entry {
            KbEntry::Source(s) => {
                let badge = source_kind_badge(s);
                let has_txt = extracted_opt
                    .as_deref()
                    .is_some_and(|t| !t.trim().is_empty());
                if has_txt {
                    format!(" {badge} {} · [[{}]] · v txt ", s.byline(), s.slug)
                } else {
                    format!(" {badge} {} · [[{}]] ", s.byline(), s.slug)
                }
            }
            KbEntry::Doc(d) => {
                let target = d.path.strip_suffix(".md").unwrap_or(&d.path);
                format!(" [[{target}]] ")
            }
        };
        let fitted = truncate_width(&meta_txt, inner.width as usize);
        let pad = (inner.width as usize).saturating_sub(UnicodeWidthStr::width(fitted.as_str()));
        let hdr_line = Line::from(vec![
            Span::styled(fitted, theme.muted().bg(theme.panel)),
            Span::styled(" ".repeat(pad), Style::default().bg(theme.panel)),
        ]);
        frame.render_widget(
            Paragraph::new(hdr_line),
            Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: 1,
            },
        );
    }

    let body_area = Rect {
        x: inner.x,
        y: inner.y + hdr_h,
        width: inner.width,
        height: inner.height.saturating_sub(hdr_h),
    };
    if body_area.height == 0 {
        return;
    }

    let raw_body = entry.body().trim();
    if raw_body.is_empty() {
        let msg = if entry.is_source() {
            "No personal notes yet — press v for extracted text or y to cite."
        } else {
            "Empty document — press y to cite into editor."
        };
        let p = Paragraph::new(msg)
            .style(theme.muted())
            .wrap(Wrap { trim: false });
        frame.render_widget(p, body_area);
        return;
    }

    let rendered = render_markdown(entry.body(), theme, body_area.width as usize);
    let line_count = wrapped_line_count(&rendered.lines, body_area.width);
    let max_scroll = line_count.saturating_sub(body_area.height as usize);
    *scroll = (*scroll as usize).min(max_scroll) as u16;
    let para = Paragraph::new(rendered)
        .wrap(Wrap { trim: false })
        .scroll((*scroll, 0));
    frame.render_widget(para, body_area);
    render_body_scrollbar(frame, body_area, line_count, *scroll, theme);
}

#[allow(clippy::too_many_arguments)]
fn render_pinned_tasks(
    frame: &mut Frame,
    inner: Rect,
    selected_idx: &mut usize,
    scroll: &mut usize,
    tasks: &[ItemView],
    focused: bool,
    theme: &Theme,
    regions: &mut LayoutRegions,
) {
    if tasks.is_empty() {
        let p = Paragraph::new("No live tasks in this scope — press T to spawn a linked task.")
            .style(theme.muted())
            .wrap(Wrap { trim: false });
        frame.render_widget(p, inner);
        return;
    }

    let total = tasks.len();
    if *selected_idx >= total {
        *selected_idx = total - 1;
    }

    let viewport_h = inner.height as usize;
    if *selected_idx < *scroll {
        *scroll = *selected_idx;
    } else if *selected_idx >= *scroll + viewport_h {
        *scroll = *selected_idx + 1 - viewport_h;
    }
    let max_scroll = total.saturating_sub(viewport_h);
    if *scroll > max_scroll {
        *scroll = max_scroll;
    }

    let has_scrollbar = total > viewport_h && inner.width > 2;
    let row_w = if has_scrollbar {
        inner.width.saturating_sub(1) as usize
    } else {
        inner.width as usize
    };

    for (vis_i, idx) in (*scroll..total).take(viewport_h).enumerate() {
        let tv = &tasks[idx];
        let row_rect = Rect {
            x: inner.x,
            y: inner.y + vis_i as u16,
            width: row_w as u16,
            height: 1,
        };
        regions.push(row_rect, HitTarget::PinnedTaskRow { idx });

        let is_selected = idx == *selected_idx;
        let bg = if is_selected {
            Some(if focused {
                theme.selection
            } else {
                theme.selection_inactive
            })
        } else {
            None
        };
        let with_bg = |mut st: Style| -> Style {
            if let Some(c) = bg {
                st = st.bg(c);
            }
            st
        };

        let bar = if is_selected {
            if focused {
                Span::styled("▎ ", with_bg(Style::default().fg(theme.accent)))
            } else {
                Span::styled("▏ ", with_bg(Style::default().fg(theme.fg_dim)))
            }
        } else {
            Span::styled("  ", with_bg(theme.text()))
        };

        let mark_str = format!("{} ", tv.mark);
        let star_str = if tv.focus { "★ " } else { "" };
        let right_str = if tv.is_blocked {
            " ⊘".to_string()
        } else if let Some(ref w) = tv.when {
            format!(" {}", truncate_width(w, 12))
        } else {
            String::new()
        };

        let pref_w = 2
            + UnicodeWidthStr::width(mark_str.as_str())
            + UnicodeWidthStr::width(star_str);
        let right_w = UnicodeWidthStr::width(right_str.as_str());
        let avail_title = row_w.saturating_sub(pref_w + right_w + 1);
        let trunc_title = truncate_width(&tv.title, avail_title);
        let used_title = UnicodeWidthStr::width(trunc_title.as_str());
        let pad = row_w.saturating_sub(pref_w + used_title + right_w);

        let title_style = if is_selected {
            with_bg(theme.bold())
        } else {
            with_bg(theme.text())
        };

        let mut spans = vec![
            bar,
            Span::styled(mark_str, with_bg(Style::default().fg(theme.accent))),
        ];
        if !star_str.is_empty() {
            spans.push(Span::styled(
                star_str,
                with_bg(Style::default().fg(theme.star).add_modifier(Modifier::BOLD)),
            ));
        }
        spans.push(Span::styled(trunc_title, title_style));
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), with_bg(theme.text())));
        }
        if !right_str.is_empty() {
            let rst = if tv.is_blocked {
                with_bg(Style::default().fg(theme.alarm))
            } else {
                with_bg(theme.muted())
            };
            spans.push(Span::styled(right_str, rst));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
    }

    if has_scrollbar {
        let mut sb_state = ScrollbarState::new(total).position(*scroll);
        let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("┃")
            .track_symbol(Some("│"))
            .thumb_style(Style::default().fg(theme.fg_dim))
            .track_style(Style::default().fg(theme.border));
        frame.render_stateful_widget(sb, inner, &mut sb_state);
    }
}

fn doc_dot(status: Option<DocStatus>, theme: &Theme) -> (&'static str, Color) {
    match status {
        Some(st @ DocStatus::Active) => (st.mark(), theme.accent),
        Some(st @ DocStatus::Todo) => (st.mark(), theme.fg_muted),
        Some(st @ DocStatus::Waiting) => (st.mark(), theme.warn),
        Some(st @ DocStatus::Done) => (st.mark(), theme.ok),
        Some(st @ DocStatus::Archived) => (st.mark(), theme.fg_dim),
        None => (crate::kb::model::PLAIN_NOTE_MARK, theme.fg_dim),
    }
}

fn reading_dot(status: ReadingStatus, theme: &Theme) -> (&'static str, Color) {
    let color = match status {
        ReadingStatus::Unread => theme.fg_muted,
        ReadingStatus::Reading => theme.accent,
        ReadingStatus::Read => theme.ok,
        ReadingStatus::Archived => theme.fg_dim,
    };
    (status.mark(), color)
}

fn source_kind_badge(s: &Source) -> &'static str {
    if s.arxiv.is_some() {
        "[arXiv]"
    } else if s.kind == SourceKind::Paper
        || s.file
            .as_deref()
            .is_some_and(|f| f.to_ascii_lowercase().ends_with(".pdf"))
    {
        "[PDF]"
    } else {
        match s.kind {
            SourceKind::Paper => "[PDF]",
            SourceKind::Web => "[Web]",
            SourceKind::Tweet => "[X]",
            SourceKind::File => "[File]",
        }
    }
}

fn short_kb_date(updated: &str, today: chrono::NaiveDate) -> String {
    if updated.is_empty() {
        return String::new();
    }
    let Ok(d) = dates::day(updated) else {
        return String::new();
    };
    let diff = (today - d).num_days();
    match diff {
        0 => "today".to_string(),
        1 => "1d ago".to_string(),
        2..=6 => format!("{diff}d ago"),
        _ => dates::humanize(&d.format("%Y-%m-%d").to_string(), today),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    #[test]
    fn build_scope_rows_nests_hierarchy_and_honors_fold_without_double_counting() {
        let scopes = vec![
            ScopeSummary {
                scope: "bizdev".into(),
                doc_count: 5,
                active_count: 0,
                source_count: 3,
            },
            ScopeSummary {
                scope: "bizdev/harbor".into(),
                doc_count: 5,
                active_count: 0,
                source_count: 3,
            },
            ScopeSummary {
                scope: "scify".into(),
                doc_count: 7,
                active_count: 2,
                source_count: 5,
            },
            ScopeSummary {
                scope: "scify/legibility".into(),
                doc_count: 2,
                active_count: 1,
                source_count: 2,
            },
        ];

        let mut folded = HashSet::new();
        let rows = build_scope_rows(&scopes, &folded, (20, 2, 8, 3));
        assert_eq!(rows.len(), 5 + 4);
        assert_eq!(
            rows[0],
            ScopeRow::Lens {
                lens: KbLens::All,
                count: 20
            }
        );
        assert_eq!(rows[4], ScopeRow::Divider);
        assert_eq!(
            rows[7],
            ScopeRow::Scope {
                scope: "scify".into(),
                label: "scify".into(),
                depth: 0,
                total: 12,
                active_count: 2,
                has_children: true,
                folded: false,
            }
        );
        assert_eq!(
            rows[8],
            ScopeRow::Scope {
                scope: "scify/legibility".into(),
                label: "legibility".into(),
                depth: 1,
                total: 4,
                active_count: 1,
                has_children: false,
                folded: false,
            }
        );

        // Fold `bizdev` -> `bizdev/harbor` disappears while `bizdev` keeps `has_children: true`.
        folded.insert("bizdev".into());
        let folded_rows = build_scope_rows(&scopes, &folded, (20, 2, 8, 3));
        assert_eq!(folded_rows.len(), 5 + 3);
        assert!(matches!(
            &folded_rows[5],
            ScopeRow::Scope {
                scope,
                has_children: true,
                folded: true,
                ..
            } if scope == "bizdev"
        ));
    }

    #[test]
    fn build_scope_rows_synthesizes_missing_ancestors_when_only_leaf_passed() {
        let scopes = vec![ScopeSummary {
            scope: "ml/submodular".into(),
            doc_count: 1,
            active_count: 1,
            source_count: 2,
        }];
        let rows = build_scope_rows(&scopes, &HashSet::new(), (3, 1, 2, 1));
        assert_eq!(rows.len(), 5 + 2);
        assert!(matches!(
            &rows[5],
            ScopeRow::Scope {
                scope,
                depth: 0,
                total: 3,
                active_count: 1,
                has_children: true,
                ..
            } if scope == "ml"
        ));
    }

    #[test]
    fn renders_all_three_kb_panes_and_survives_tiny_terminals() {
        let mut kb = KbState::new();
        kb.scopes = vec![ScopeSummary {
            scope: "scify/legibility".into(),
            doc_count: 1,
            active_count: 1,
            source_count: 1,
        }];
        kb.scope_rows = build_scope_rows(&kb.scopes, &kb.folded_scopes, (2, 1, 1, 1));

        let doc = Doc {
            path: "scify/legibility/greedy-exp.md".into(),
            slug: "greedy-exp".into(),
            title: "Greedy winter eval".into(),
            scope: "scify/legibility".into(),
            topics: vec!["scify/legibility".into()],
            kind: Some("exp".into()),
            status: Some(DocStatus::Active),
            repo: Some("~/projects/scify".into()),
            tags: vec!["ml".into()],
            updated: "2026-12-30T10:00:00+00:00".into(),
            extra: BTreeMap::new(),
            body: "## Plan\n\nCompare against [[ortiz-2025]].\n".into(),
        };
        let src = Source {
            path: "sources/ortiz-2025.md".into(),
            slug: "ortiz-2025".into(),
            title: "Sensor placement".into(),
            kind: SourceKind::Paper,
            status: ReadingStatus::Unread,
            authors: vec!["Ortiz, Maya".into()],
            year: Some(2025),
            venue: Some("ICML".into()),
            url: Some("https://arxiv.org/abs/2501.01234".into()),
            doi: None,
            arxiv: Some("2501.01234".into()),
            file: None,
            hash: None,
            topics: vec!["scify/legibility".into()],
            tags: vec![],
            updated: "2026-12-30T10:00:00+00:00".into(),
            extra: BTreeMap::new(),
            body: String::new(),
        };

        kb.entries = vec![KbEntry::Doc(doc.clone()), KbEntry::Source(src.clone())];
        kb.task_counts
            .insert("scify/legibility/greedy-exp.md".into(), 2);
        kb.selected_path = Some("sources/ortiz-2025.md".into());
        kb.current_entry = Some(KbEntry::Source(src));
        kb.current_extracted_text = Some("Extracted theorem text.".into());
        kb.connections = vec![ConnectionTarget::Task {
            id: "a1b2c3d4".into(),
            title: "Run sweep".into(),
            when: Some("today".into()),
            focus: true,
            mark: "=".into(),
        }];

        let theme = Theme::dark();
        let mut inspector = InspectorState::default();

        // Normal render
        let backend = TestBackend::new(120, 28);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut regions = LayoutRegions::default();
        terminal
            .draw(|f| {
                render_kb_scopes(
                    f,
                    Rect::new(0, 0, 26, 28),
                    &mut kb,
                    Focus::KbScopes,
                    &theme,
                    &mut regions,
                );
                render_kb_entries(
                    f,
                    Rect::new(26, 0, 40, 28),
                    &mut kb,
                    &inspector,
                    Focus::KbEntries,
                    false,
                    &theme,
                    &mut regions,
                );
                render_kb_preview(
                    f,
                    Rect::new(66, 0, 54, 28),
                    &mut kb,
                    &mut inspector,
                    Focus::KbPreview,
                    &theme,
                    &mut regions,
                );
            })
            .unwrap();

        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("Unread"));
        assert!(rendered.contains("[arXiv]"));
        assert!(rendered.contains("No personal notes yet"));
        assert!(rendered.contains("Connections"));

        // Toggle viewing_extracted banner + tiny 3x2 rects (must never panic!)
        kb.viewing_extracted = true;
        terminal
            .draw(|f| {
                render_kb_preview(
                    f,
                    Rect::new(66, 0, 54, 28),
                    &mut kb,
                    &mut inspector,
                    Focus::KbPreview,
                    &theme,
                    &mut regions,
                );
                render_kb_scopes(
                    f,
                    Rect::new(0, 0, 2, 1),
                    &mut kb,
                    Focus::KbScopes,
                    &theme,
                    &mut regions,
                );
                render_kb_entries(
                    f,
                    Rect::new(0, 0, 1, 1),
                    &mut kb,
                    &inspector,
                    Focus::KbEntries,
                    true,
                    &theme,
                    &mut regions,
                );
                render_kb_preview(
                    f,
                    Rect::new(0, 0, 1, 1),
                    &mut kb,
                    &mut inspector,
                    Focus::KbPreview,
                    &theme,
                    &mut regions,
                );
            })
            .unwrap();
    }

    #[test]
    fn render_pinned_pane_renders_sources_entry_tasks_and_tiny_rects() {
        use chrono::TimeZone;
        use crate::tasks::config::{DEFAULT_CONFIG, parse_config};
        use crate::tasks::model::Item;
        use crate::tasks::snapshot::Snapshot;

        let src = Source {
            path: "sources/ortiz-2025.md".into(),
            slug: "ortiz-2025".into(),
            title: "Legible Sensor Placement".into(),
            kind: SourceKind::Paper,
            status: ReadingStatus::Read,
            authors: vec!["Ortiz, Maya".into()],
            year: Some(2025),
            venue: Some("ICML".into()),
            url: None,
            doi: None,
            arxiv: Some("2503.14159".into()),
            file: None,
            hash: None,
            topics: vec!["scify/legibility".into()],
            tags: vec![],
            updated: "2026-12-30T10:00:00+00:00".into(),
            extra: BTreeMap::new(),
            body: "My synthesis notes.\n".into(),
        };

        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let now = Local.with_ymd_and_hms(2026, 12, 31, 10, 0, 0).unwrap();
        let item = Item {
            id: "a1b2c3d4".into(),
            item_type: "task".into(),
            title: "Run ablation sweep".into(),
            status: "todo".into(),
            parent: None,
            priority: crate::tasks::model::Priority::Normal,
            focus: true,
            due: None,
            start: None,
            end: None,
            repeat: None,
            tags: Vec::new(),
            color: None,
            kb_ref: None,
            blocked_by: Vec::new(),
            order: 0.0,
            created: "2026-12-30T10:00:00+00:00".into(),
            created_by: "tester".into(),
            updated: "2026-12-30T10:00:00+00:00".into(),
            updated_by: "tester".into(),
            closed: None,
            extra: BTreeMap::new(),
            body: String::new(),
            notes: Vec::new(),
            attachments: Vec::new(),
        };
        let snap = Snapshot::new(vec![item], cfg, now);
        let task_views: Vec<ItemView> = snap.items().iter().map(|i| snap.describe(i)).collect();

        let sources = vec![src.clone()];
        let pinned_entry = (KbEntry::Source(src), Some("Extracted theorem body.".into()));
        let theme = Theme::dark();

        let mut pin_sources = PinnedPane::Sources {
            scope: Some("scify/legibility".into()),
            selected_idx: 0,
            scroll: 0,
        };
        let mut pin_entry = PinnedPane::Entry {
            path: "sources/ortiz-2025.md".into(),
            viewing_extracted: false,
            scroll: 0,
        };
        let mut pin_tasks = PinnedPane::Tasks {
            scope_label: "scify/legibility".into(),
            selected_idx: 0,
            scroll: 0,
        };

        let backend = TestBackend::new(60, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut regions = LayoutRegions::default();

        terminal
            .draw(|f| {
                render_pinned_pane(
                    f,
                    Rect::new(0, 0, 50, 18),
                    &mut pin_sources,
                    &sources,
                    Some(&pinned_entry),
                    &task_views,
                    Focus::PinnedPane,
                    &theme,
                    &mut regions,
                );
            })
            .unwrap();
        let out: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(out.contains("Pin · Sources"));
        assert!(out.contains("★"));
        assert!(out.contains("[arXiv]"));

        // Entry notes + extracted text + Tasks + tiny rects
        terminal
            .draw(|f| {
                render_pinned_pane(
                    f,
                    Rect::new(0, 0, 50, 18),
                    &mut pin_entry,
                    &sources,
                    Some(&pinned_entry),
                    &task_views,
                    Focus::PinnedPane,
                    &theme,
                    &mut regions,
                );
            })
            .unwrap();
        if let PinnedPane::Entry {
            ref mut viewing_extracted,
            ..
        } = pin_entry
        {
            *viewing_extracted = true;
        }
        terminal
            .draw(|f| {
                render_pinned_pane(
                    f,
                    Rect::new(0, 0, 50, 18),
                    &mut pin_entry,
                    &sources,
                    Some(&pinned_entry),
                    &task_views,
                    Focus::PinnedPane,
                    &theme,
                    &mut regions,
                );
                render_pinned_pane(
                    f,
                    Rect::new(0, 0, 50, 18),
                    &mut pin_tasks,
                    &sources,
                    Some(&pinned_entry),
                    &task_views,
                    Focus::PinnedPane,
                    &theme,
                    &mut regions,
                );
                render_pinned_pane(
                    f,
                    Rect::new(0, 0, 2, 1),
                    &mut pin_tasks,
                    &sources,
                    None,
                    &task_views,
                    Focus::PinnedPane,
                    &theme,
                    &mut regions,
                );
            })
            .unwrap();
    }
}
