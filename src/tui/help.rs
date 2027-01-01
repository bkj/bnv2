//! Centered scrollable help overlay showing conflict-free Tasks & KB keybindings
//! (`docs/tui-ux.md` §9) and live `config.yaml` marks.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

use crate::tasks::config::Config;
use crate::tui::theme::Theme;
use crate::tui::views::{render_scrollbar, wrapped_line_count};

/// Compute the initial scroll offset that lands at the KB section when opening `?`
/// from `Workspace::Kb`.
pub fn kb_section_scroll_offset(area: Rect, config: &Config, theme: &Theme) -> u16 {
    if area.width < 12 || area.height < 6 {
        return 0;
    }
    let popup = centered_rect(88, 88, area);
    let inner = Rect {
        x: popup.x.saturating_add(1),
        y: popup.y.saturating_add(1),
        width: popup.width.saturating_sub(2),
        height: popup.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height == 0 {
        return 0;
    }

    let (left_lines, right_lines, kb_right_idx) = build_help_columns(config, theme);
    if inner.width >= 70 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(inner);
        let total = wrapped_line_count(&left_lines, cols[0].width)
            .max(wrapped_line_count(&right_lines, cols[1].width));
        let max_scroll = total.saturating_sub(inner.height as usize);
        let kb_offset = wrapped_line_count(&right_lines[..kb_right_idx], cols[1].width);
        kb_offset.min(max_scroll) as u16
    } else {
        let mut before_kb = left_lines.clone();
        before_kb.push(Line::default());
        before_kb.extend_from_slice(&right_lines[..kb_right_idx]);
        let mut combined = left_lines;
        combined.push(Line::default());
        combined.extend(right_lines);
        let total = wrapped_line_count(&combined, inner.width);
        let max_scroll = total.saturating_sub(inner.height as usize);
        let kb_offset = wrapped_line_count(&before_kb, inner.width);
        kb_offset.min(max_scroll) as u16
    }
}

/// Render the centered, scrollable Help overlay (`?`), clamping `*scroll` to exact wrapped bounds.
pub fn render_help(
    frame: &mut Frame,
    area: Rect,
    config: &Config,
    scroll: &mut u16,
    theme: &Theme,
) {
    if area.width < 12 || area.height < 6 {
        return;
    }

    let popup = centered_rect(88, 88, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(
            " bn v2 — Keys & Marks (↑/↓ scroll · ? or Esc close) ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_style(true))
        .style(Style::default().bg(theme.surface));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let (left_lines, right_lines, _) = build_help_columns(config, theme);
    let viewport = inner.height as usize;

    if inner.width >= 70 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(inner);
        let total = wrapped_line_count(&left_lines, cols[0].width)
            .max(wrapped_line_count(&right_lines, cols[1].width));
        let max_scroll = total.saturating_sub(viewport);
        let clamped = (*scroll as usize).min(max_scroll);
        *scroll = clamped as u16;

        frame.render_widget(
            Paragraph::new(left_lines)
                .wrap(Wrap { trim: false })
                .scroll((*scroll, 0)),
            cols[0],
        );
        frame.render_widget(
            Paragraph::new(right_lines)
                .wrap(Wrap { trim: false })
                .scroll((*scroll, 0)),
            cols[1],
        );
        render_scrollbar(frame, popup, total, viewport, clamped, theme);
    } else {
        let mut combined = left_lines;
        combined.push(Line::default());
        combined.extend(right_lines);
        let total = wrapped_line_count(&combined, inner.width);
        let max_scroll = total.saturating_sub(viewport);
        let clamped = (*scroll as usize).min(max_scroll);
        *scroll = clamped as u16;

        frame.render_widget(
            Paragraph::new(combined)
                .wrap(Wrap { trim: false })
                .scroll((*scroll, 0)),
            inner,
        );
        render_scrollbar(frame, popup, total, viewport, clamped, theme);
    }
}

fn build_help_columns(
    config: &Config,
    theme: &Theme,
) -> (Vec<Line<'static>>, Vec<Line<'static>>, usize) {
    let left_lines = vec![
        section_header("Global", theme),
        key_line("Tab", "Switch between Tasks and KB workspaces", theme),
        key_line("1–5 / 1–4", "Tasks views (Tree·Now·Cal·Board·Hist) / KB lenses", theme),
        key_line("/", "Live filter (Tasks) or FTS5 search (KB)", theme),
        key_line(":", "Command bar (:theme :sound :doctor :index :mine :q :q!)", theme),
        key_line("u / U", "Plane-aware Undo / Redo (Ctrl-r alias)", theme),
        key_line("~ / M", "Toggle dark/light theme / Toggle tactile click sound (♪)", theme),
        key_line("Ctrl-←/→", "Force pane focus left / right", theme),
        key_line("Ctrl-d/u", "Scroll Inspector / Diff / Preview ½ page", theme),
        key_line("Esc", "Unwind (popup → edit → Zen → pane → filters → zoom)", theme),
        key_line("? / l / q", "Toggle help / Toggle Legend (l/L) / Quit (Ctrl-c)", theme),
        Line::default(),
        section_header("Tasks Mode (1 Tree · 2 Now · 3 Cal · 4 Board · 5 Hist)", theme),
        key_line("↑ / ↓", "Navigate rows (Tree·Now·Cal·Hist) / cards (Board)", theme),
        key_line("← / →", "Fold / unfold (Tree·Now) · cols (Board) · days (Cal) · diff (Hist)", theme),
        key_line("Enter", "Edit selected item in RHS card (`EDIT` mode)", theme),
        key_line("c", "Direct LHS Tree table/cell edit (`CELL EDIT` mode; Tab → card)", theme),
        key_line("←→ ↑↓ (cell)", "In Cell-Edit: ←→ move column · ↑↓ move row · Enter edit cell", theme),
        key_line("z / Z Bksp 0", "Zoom into branch / Zoom out 1 level / Reset to Everything", theme),
        key_line("n / N", "New task (or Cal day / Board col) / New child task", theme),
        key_line("i / E", "Toggle Inspector visibility / Edit description in $EDITOR", theme),
        key_line("x / *", "Toggle done / Toggle focus ★", theme),
        key_line("s / p / S", "Cycle live status / Cycle priority / Skip repeating item", theme),
        key_line("g / m", "Add log entry / Move (reparent) item", theme),
        key_line("Shift+↑/↓", "Reorder sibling up / down (Tree)", theme),
        key_line("< / >", "Move card to previous / next column (Board)", theme),
        key_line("[ ] { } t", "Calendar prev/next month, year, jump to Today", theme),
        key_line("a / f", "Toggle show closed (`.` alias) / Toggle only focus (Hist: plane)", theme),
        key_line("o / w", "Open link or KB ref / Open or create KB doc", theme),
        key_line("D / r", "Delete (confirms on all items) / Restore rev (Hist)", theme),
    ];

    let mut right_lines = vec![
        section_header("Item Details (Enter on any item)", theme),
        key_line("↑ ↓ / Tab", "Move across fields, Description, and + Add log (`c` → cells)", theme),
        key_line("Enter", "Open picker / edit field / edit Description / add log", theme),
        key_line("↑↓←→", "Live-preview options on LHS before saving", theme),
        key_line("Enter / Esc", "Save change immediately (`Enter`) or revert (`Esc`)", theme),
        key_line("Desc Editor", "Built-in Markdown editor (`[[` links · Ctrl-S save · Esc close)", theme),
        Line::default(),
    ];

    let kb_right_idx = right_lines.len();
    right_lines.extend([
        section_header("KB Mode (Scopes · Entries · Preview & Connections)", theme),
        key_line("← / →", "Focus Scopes / Entries / Preview (`[` drawer <100w)", theme),
        key_line("n / N / I", "New note / New active doc / Quick idea in scope", theme),
        key_line("A", "Add source async (arXiv, DOI, URL, tweet, file)", theme),
        key_line("T", "Spawn linked Plane 1 task from selected KB entry", theme),
        key_line("e / E / s", "Inline edit metadata / $EDITOR / Cycle status", theme),
        key_line("o / v", "Open PDF/URL/repo natively / Toggle extracted text", theme),
        key_line("c / g", "Toggle Connections footer / Jump to Connections", theme),
        key_line("m / f", "Move or rename entry / Cycle scope type filter", theme),
        key_line("Ctrl-o / Bksp", "Navigate back in KB wikilink history", theme),
        key_line("D", "Delete KB entry (confirms with impact count)", theme),
        Line::default(),
        section_header("Markdown Editor & Split Panes (KB Mode)", theme),
        key_line("i / [[", "Open in-TUI Markdown editor / Scope-ranked wikilinks", theme),
        key_line("Ctrl-S", "Save edited body (preserves YAML frontmatter)", theme),
        key_line("Ctrl-]", "Cite highlighted source/entry from pinned pane", theme),
        key_line("| / P / F", "Cycle split (Sources·Tasks) / Pin entry / Zen (Esc exits)", theme),
        key_line("Ctrl-w …", "s sources · t tasks · p pin · w switch · z zen · q close", theme),
        key_line("y", "Cite selected pinned source/note into active editor", theme),
        Line::default(),
        section_header("Marks & Signs", theme),
    ]);

    for (mark, desc) in config.legend() {
        let style = legend_mark_style(&mark, theme);
        right_lines.push(Line::from(vec![
            Span::styled(format!("  {mark:<3} "), style),
            Span::styled(desc, theme.text()),
        ]));
    }
    right_lines.push(Line::from(vec![
        Span::styled(
            "  ★   ",
            Style::default()
                .fg(theme.star)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("focus   ", theme.text()),
        Span::styled(
            "! ",
            Style::default()
                .fg(theme.alarm)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("high   ", theme.text()),
        Span::styled("↓ ", theme.dim()),
        Span::styled("low   ", theme.text()),
        Span::styled(
            "⊘ ",
            Style::default()
                .fg(theme.alarm)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("blocked   ", theme.text()),
        Span::styled("↻ ", theme.muted()),
        Span::styled("repeats", theme.text()),
    ]));
    right_lines.push(Line::from(vec![
        Span::styled(
            "  ≡   ",
            Style::default()
                .fg(theme.kb_badge)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("KB link  │  ", theme.text()),
        Span::styled("KB: ", theme.muted()),
        Span::styled("○", theme.dim()),
        Span::styled(" todo/unread · ", theme.muted()),
        Span::styled(
            "◐",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" active/reading · ", theme.muted()),
        Span::styled("◌", Style::default().fg(theme.warn)),
        Span::styled(" waiting · ", theme.muted()),
        Span::styled("✓", Style::default().fg(theme.ok)),
        Span::styled(" done/read · ", theme.muted()),
        Span::styled("×", theme.dim()),
        Span::styled(" archived · ", theme.muted()),
        Span::styled("◇", theme.dim()),
        Span::styled(" note", theme.muted()),
    ]));

    (left_lines, right_lines, kb_right_idx)
}

fn legend_mark_style(mark: &str, theme: &Theme) -> Style {
    match mark.trim() {
        "○" | "×" | "◇" => theme.dim(),
        "◐" => Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
        "◌" => Style::default().fg(theme.warn),
        "✓" => Style::default().fg(theme.ok),
        _ => Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    }
}

fn section_header(title: &str, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        format!(" {title}"),
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    ))
}

fn key_line(key: &str, desc: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("  {key:<10} "),
            Style::default()
                .fg(theme.fg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(desc.to_string(), theme.muted()),
    ])
}

/// Compute a centered rectangle sized by percentage of `area`.
pub fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100u16.saturating_sub(percent_y)) / 2),
            Constraint::Percentage(percent_y.min(100)),
            Constraint::Percentage((100u16.saturating_sub(percent_y)) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100u16.saturating_sub(percent_x)) / 2),
            Constraint::Percentage(percent_x.min(100)),
            Constraint::Percentage((100u16.saturating_sub(percent_x)) / 2),
        ])
        .split(vertical[1])[1]
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::tasks::config::{DEFAULT_CONFIG, parse_config};

    #[test]
    fn help_renders_cleanly_and_scrolls_across_sizes() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let theme = Theme::dark();

        for (w, h) in [(0, 0), (10, 5), (60, 22), (80, 24), (100, 32)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            let mut scroll = 999u16;
            terminal
                .draw(|frame| {
                    render_help(frame, frame.area(), &cfg, &mut scroll, &theme);
                })
                .unwrap();
            if w >= 60 && h >= 22 {
                assert!(scroll < 999, "scroll must be clamped to wrapped max_scroll");
            }
        }

        let kb_off = kb_section_scroll_offset(Rect::new(0, 0, 80, 24), &cfg, &theme);
        assert!(kb_off > 10, "KB section offset at 80x24 should jump past Tasks section");
    }
}
