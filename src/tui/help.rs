//! Centered help overlay showing conflict-free Tasks & KB keybindings (`docs/tui-ux.md` §9)
//! and live `config.yaml` marks.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

use crate::tasks::config::Config;
use crate::tui::theme::Theme;

/// Render the centered Help overlay (`?`).
pub fn render_help(frame: &mut Frame, area: Rect, config: &Config, theme: &Theme) {
    if area.width < 12 || area.height < 6 {
        return;
    }

    let popup = centered_rect(88, 88, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .title(Span::styled(
            " bn v2 — Keys & Marks (press ? or Esc to close) ",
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

    let left_lines = vec![
        section_header("Global", theme),
        key_line("Tab", "Switch between Tasks and KB workspaces", theme),
        key_line("1–5 / 1–4", "Tasks views (Tree·Now·Cal·Board·Hist) / KB lenses", theme),
        key_line("/", "Live filter (Tasks) or FTS5 search (KB)", theme),
        key_line(":", "Command bar (:theme :sound :doctor :index :mine :q)", theme),
        key_line("u / U", "Plane-aware Undo / Redo (Ctrl-r alias)", theme),
        key_line("~ / M", "Toggle dark/light theme / Toggle tactile click sound (♪)", theme),
        key_line("Ctrl-←/→", "Force pane focus left / right", theme),
        key_line("Ctrl-d/u", "Scroll Inspector / Diff / Preview ½ page", theme),
        key_line("Esc", "Unwind layer (popup → edit → pane → filters → zoom)", theme),
        key_line("? / l / q", "Toggle help / Toggle lower-right Legend (l/L) / Quit (Ctrl-c)", theme),
        Line::default(),
        section_header("Tasks Mode (1 Tree · 2 Now · 3 Cal · 4 Board · 5 Hist)", theme),
        key_line("↑ / ↓", "Navigate rows (Tree·Now·Cal·Hist) / cards (Board)", theme),
        key_line("← / →", "Fold / unfold branches (Tree·Now·Scopes) · cols (Board) · days (Cal)", theme),
        key_line("Enter", "Edit selected item in RHS card (`EDIT` mode)", theme),
        key_line("c", "Direct LHS Tree table/cell edit (`CELL EDIT` mode; Tab → card)", theme),
        key_line("←→ ↑↓ (cell)", "In Cell-Edit: ←→ move column · ↑↓ move row · Enter edit cell", theme),
        key_line("z / Z Bksp 0", "Zoom into branch / Zoom out 1 level / Reset to Everything", theme),
        key_line("n / N", "New task (or Cal day / Board col) / New child task", theme),
        key_line("i / E", "Toggle Inspector visibility / Edit description in $EDITOR", theme),
        key_line("x / *", "Toggle done / Toggle focus ★", theme),
        key_line("s / p / S", "Cycle status / Cycle priority / Skip repeating item", theme),
        key_line("g / m", "Add log entry / Move (reparent) item", theme),
        key_line("Shift+↑/↓", "Reorder sibling up / down (Tree)", theme),
        key_line("< / >", "Move card to previous / next column (Board)", theme),
        key_line("[ ] { } t", "Calendar prev/next month, year, jump to Today", theme),
        key_line("a / f", "Toggle show closed (`.` alias) / Toggle only focus (Hist: plane)", theme),
        key_line("o / w", "Open link or KB ref / Open or create KB doc", theme),
        key_line("D / r", "Delete (confirms on branches) / Restore rev (Hist)", theme),
    ];

    let mut right_lines = vec![
        section_header("Item Details (Enter on any item)", theme),
        key_line("↑ ↓ / Tab", "Move across fields, Description, and + Add log (`c` → cells)", theme),
        key_line("Enter", "Open picker / edit field / edit Description / add log", theme),
        key_line("↑↓←→", "Live-preview options on LHS before saving", theme),
        key_line("Enter / Esc", "Save change immediately (`Enter`) or revert (`Esc`)", theme),
        key_line("Desc Editor", "Built-in Markdown editor (`[[` links · Ctrl-S save · Esc close)", theme),
        Line::default(),
        section_header("KB Mode (Scopes · Entries · Preview & Connections)", theme),
        key_line("← / →", "Focus Scopes / Entries / Preview (`[` drawer <100w)", theme),
        key_line("n / N / I", "New note / New active doc / Quick idea in scope", theme),
        key_line("A", "Add source async (arXiv, DOI, URL, tweet, file)", theme),
        key_line("T", "Spawn linked Plane 1 task from selected KB entry", theme),
        key_line("e / E / s", "Inline edit metadata / $EDITOR / Cycle status", theme),
        key_line("o / v", "Open PDF/URL/repo natively / Toggle extracted text", theme),
        key_line("c / g", "Toggle Connections footer / Jump to Connections", theme),
        key_line("m / f", "Move or rename entry / Cycle scope type filter", theme),
        key_line("Ctrl-o", "Navigate back in KB wikilink history", theme),
        key_line("D", "Delete KB entry (confirms with impact count)", theme),
        Line::default(),
        section_header("Markdown Editor & Split Panes (KB Mode)", theme),
        key_line("i / [[", "Open in-TUI Markdown editor / Scope-ranked wikilinks", theme),
        key_line("Ctrl-S", "Save edited body (preserves YAML frontmatter)", theme),
        key_line("Ctrl-]", "Cite highlighted source/entry from pinned pane", theme),
        key_line("| / P / F", "Cycle split (Sources·Tasks) / Pin entry / Zen mode", theme),
        key_line("Ctrl-w …", "s sources · t tasks · p pin · w switch · z zen · q close", theme),
        key_line("y", "Cite selected pinned source/note into active editor", theme),
        Line::default(),
        section_header("Marks & Signs", theme),
    ];

    for (mark, desc) in config.legend() {
        right_lines.push(Line::from(vec![
            Span::styled(
                format!("  {mark:<3} "),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ),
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
        Span::styled("○ todo/unread · ◐ active/reading · ◌ waiting · ✓ done/read · × archived · ◇ note", theme.dim()),
    ]));

    if inner.width >= 70 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(inner);
        frame.render_widget(
            Paragraph::new(left_lines).wrap(Wrap { trim: false }),
            cols[0],
        );
        frame.render_widget(
            Paragraph::new(right_lines).wrap(Wrap { trim: false }),
            cols[1],
        );
    } else {
        let mut combined = left_lines;
        combined.push(Line::default());
        combined.extend(right_lines);
        frame.render_widget(
            Paragraph::new(combined).wrap(Wrap { trim: false }),
            inner,
        );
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
    fn help_renders_cleanly_across_sizes() {
        let cfg = parse_config(DEFAULT_CONFIG).unwrap();
        let theme = Theme::dark();

        for (w, h) in [(0, 0), (10, 5), (60, 22), (100, 32)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    render_help(frame, frame.area(), &cfg, &theme);
                })
                .unwrap();
        }
    }
}
