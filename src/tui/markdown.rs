//! CommonMark/GFM -> Ratatui rich styled text renderer (with [[wikilink]] highlighting).

use std::sync::LazyLock;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use regex::Regex;

use crate::tui::theme::Theme;

static WIKILINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[\[([^\[\]|#\n]+)(?:#[^\[\]|\n]*)?(?:\|([^\[\]\n]*))?\]\]").unwrap());

/// Render Markdown into styled Ratatui lines cleanly wrapped to `width`.
pub fn render_markdown(input: &str, theme: &Theme, width: usize) -> Text<'static> {
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(input, opts);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut text_buf = String::new();
    let mut style_stack: Vec<Style> = vec![theme.text()];
    let mut in_code_block = false;
    let mut code_buf = String::new();
    let mut code_lang = String::new();
    let mut blockquote_depth: usize = 0;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut in_table = false;
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut current_cell = String::new();
    let mut heading_level: Option<HeadingLevel> = None;

    let flush_text = |text_buf: &mut String,
                      current: &mut Vec<Span<'static>>,
                      style_stack: &[Style],
                      heading_level: Option<HeadingLevel>,
                      theme: &Theme| {
        if text_buf.is_empty() {
            return;
        }
        let chunk = std::mem::take(text_buf);
        let st = *style_stack.last().unwrap_or(&theme.text());
        if heading_level.is_some() {
            current.push(Span::styled(chunk, st));
        } else {
            push_text_with_wikilinks(&chunk, st, theme, current);
        }
    };

    let flush = |lines: &mut Vec<Line<'static>>,
                 current: &mut Vec<Span<'static>>,
                 bq: usize,
                 theme: &Theme| {
        if current.is_empty() {
            return;
        }
        let mut prefix = Vec::new();
        for _ in 0..bq {
            prefix.push(Span::styled("│ ", Style::default().fg(theme.border_focus)));
        }
        let mut spans = prefix;
        spans.append(current);
        lines.push(Line::from(spans));
    };

    for event in parser {
        if !matches!(event, Event::Text(_)) {
            flush_text(
                &mut text_buf,
                &mut current,
                &style_stack,
                heading_level,
                theme,
            );
        }
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    if !lines.is_empty() {
                        lines.push(Line::default());
                    }
                    heading_level = Some(level);
                    let st = match level {
                        HeadingLevel::H1 => Style::default()
                            .fg(theme.accent)
                            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                        HeadingLevel::H2 => Style::default()
                            .fg(theme.fg)
                            .add_modifier(Modifier::BOLD),
                        _ => Style::default()
                            .fg(theme.fg_muted)
                            .add_modifier(Modifier::BOLD),
                    };
                    style_stack.push(st);
                }
                Tag::Paragraph => {}
                Tag::BlockQuote(_) => {
                    blockquote_depth += 1;
                    style_stack.push(theme.muted().add_modifier(Modifier::ITALIC));
                }
                Tag::CodeBlock(kind) => {
                    flush_text(
        &mut text_buf,
        &mut current,
        &style_stack,
        heading_level,
        theme,
    );
    flush(&mut lines, &mut current, blockquote_depth, theme);
                    in_code_block = true;
                    code_buf.clear();
                    code_lang = match kind {
                        CodeBlockKind::Fenced(lang) => lang.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                }
                Tag::List(start) => {
                    list_stack.push(start);
                }
                Tag::Item => {
                    let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                    let bullet = match list_stack.last_mut() {
                        Some(Some(n)) => {
                            let s = format!("{indent}{n}. ");
                            *n += 1;
                            s
                        }
                        _ => format!("{indent}• "),
                    };
                    current.push(Span::styled(bullet, theme.dim()));
                }
                Tag::Emphasis => {
                    let top = *style_stack.last().unwrap_or(&theme.text());
                    style_stack.push(top.add_modifier(Modifier::ITALIC));
                }
                Tag::Strong => {
                    let top = *style_stack.last().unwrap_or(&theme.text());
                    style_stack.push(top.add_modifier(Modifier::BOLD));
                }
                Tag::Strikethrough => {
                    let top = *style_stack.last().unwrap_or(&theme.text());
                    style_stack.push(top.fg(theme.fg_dim).add_modifier(Modifier::CROSSED_OUT));
                }
                Tag::Link { .. } => {
                    let top = *style_stack.last().unwrap_or(&theme.text());
                    style_stack.push(top.fg(theme.accent).add_modifier(Modifier::UNDERLINED));
                }
                Tag::Table(_) => {
                    flush_text(
        &mut text_buf,
        &mut current,
        &style_stack,
        heading_level,
        theme,
    );
    flush(&mut lines, &mut current, blockquote_depth, theme);
                    in_table = true;
                    table_rows.clear();
                }
                Tag::TableHead | Tag::TableRow => {
                    current_row.clear();
                }
                Tag::TableCell => {
                    current_cell.clear();
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Heading(_) => {
                    flush_text(
        &mut text_buf,
        &mut current,
        &style_stack,
        heading_level,
        theme,
    );
    flush(&mut lines, &mut current, blockquote_depth, theme);
                    style_stack.pop();
                    heading_level = None;
                }
                TagEnd::Paragraph => {
                    flush_text(
        &mut text_buf,
        &mut current,
        &style_stack,
        heading_level,
        theme,
    );
    flush(&mut lines, &mut current, blockquote_depth, theme);
                    if list_stack.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::BlockQuote(_) => {
                    flush_text(
        &mut text_buf,
        &mut current,
        &style_stack,
        heading_level,
        theme,
    );
    flush(&mut lines, &mut current, blockquote_depth, theme);
                    blockquote_depth = blockquote_depth.saturating_sub(1);
                    style_stack.pop();
                    if blockquote_depth == 0 {
                        lines.push(Line::default());
                    }
                }
                TagEnd::CodeBlock => {
                    in_code_block = false;
                    let bar = if code_lang.is_empty() {
                        "┌─ code".to_string()
                    } else {
                        format!("┌─ {code_lang}")
                    };
                    lines.push(Line::from(Span::styled(bar, theme.dim())));
                    let code_style = Style::default().fg(theme.fg).bg(theme.panel);
                    for cl in code_buf.lines() {
                        lines.push(Line::from(vec![
                            Span::styled("│ ", theme.dim()),
                            Span::styled(format!(" {cl} "), code_style),
                        ]));
                    }
                    lines.push(Line::default());
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                    if list_stack.is_empty() {
                        lines.push(Line::default());
                    }
                }
                TagEnd::Item => {
                    flush_text(
        &mut text_buf,
        &mut current,
        &style_stack,
        heading_level,
        theme,
    );
    flush(&mut lines, &mut current, blockquote_depth, theme);
                }
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => {
                    style_stack.pop();
                }
                TagEnd::TableCell => {
                    current_row.push(current_cell.trim().to_string());
                }
                TagEnd::TableHead | TagEnd::TableRow => {
                    if !current_row.is_empty() {
                        table_rows.push(std::mem::take(&mut current_row));
                    }
                }
                TagEnd::Table => {
                    in_table = false;
                    render_table(&table_rows, theme, &mut lines);
                    lines.push(Line::default());
                }
                _ => {}
            },
            Event::Text(text) => {
                if in_code_block {
                    code_buf.push_str(&text);
                } else if in_table {
                    current_cell.push_str(&text);
                } else {
                    text_buf.push_str(&text);
                }
            }
            Event::Code(code) => {
                if in_table {
                    current_cell.push_str(&code);
                } else {
                    current.push(Span::styled(
                        format!(" {code} "),
                        Style::default().fg(theme.accent).bg(theme.panel),
                    ));
                }
            }
            Event::SoftBreak => {
                if in_code_block {
                    code_buf.push('\n');
                } else {
                    current.push(Span::raw(" "));
                }
            }
            Event::HardBreak => {
                flush_text(
        &mut text_buf,
        &mut current,
        &style_stack,
        heading_level,
        theme,
    );
    flush(&mut lines, &mut current, blockquote_depth, theme);
            }
            Event::Rule => {
                flush_text(
        &mut text_buf,
        &mut current,
        &style_stack,
        heading_level,
        theme,
    );
    flush(&mut lines, &mut current, blockquote_depth, theme);
                let rule_w = width.clamp(8, 60);
                lines.push(Line::from(Span::styled("─".repeat(rule_w), theme.dim())));
                lines.push(Line::default());
            }
            Event::TaskListMarker(checked) => {
                // Replace the last bullet span with a checkbox
                if let Some(last) = current.last_mut() {
                    let indent = last
                        .content
                        .chars()
                        .take_while(|c| *c == ' ')
                        .collect::<String>();
                    if checked {
                        *last = Span::styled(
                            format!("{indent}☑ "),
                            Style::default().fg(theme.ok),
                        );
                    } else {
                        *last = Span::styled(
                            format!("{indent}☐ "),
                            Style::default().fg(theme.fg_muted),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    flush_text(
        &mut text_buf,
        &mut current,
        &style_stack,
        heading_level,
        theme,
    );
    flush(&mut lines, &mut current, blockquote_depth, theme);
    while lines.last().is_some_and(|l| l.spans.is_empty()) {
        lines.pop();
    }
    Text::from(lines)
}

fn push_text_with_wikilinks(
    text: &str,
    base: Style,
    theme: &Theme,
    out: &mut Vec<Span<'static>>,
) {
    let mut last = 0;
    for caps in WIKILINK_RE.captures_iter(text) {
        let m = caps.get(0).unwrap();
        if m.start() > last {
            out.push(Span::styled(text[last..m.start()].to_string(), base));
        }
        let target = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let label = caps
            .get(2)
            .map(|m| m.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(target);
        out.push(Span::styled(
            format!("⟦{label}⟧"),
            Style::default()
                .fg(theme.kb_badge)
                .add_modifier(Modifier::UNDERLINED),
        ));
        last = m.end();
    }
    if last < text.len() {
        out.push(Span::styled(text[last..].to_string(), base));
    }
}

fn render_table(rows: &[Vec<String>], theme: &Theme, lines: &mut Vec<Line<'static>>) {
    if rows.is_empty() {
        return;
    }
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    for (r_idx, row) in rows.iter().enumerate() {
        let mut spans = Vec::new();
        for (i, w) in widths.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" │ ", theme.dim()));
            }
            let cell = row.get(i).map(|s| s.as_str()).unwrap_or("");
            let padded = format!("{cell:<w$}");
            let st = if r_idx == 0 {
                theme.bold()
            } else {
                theme.text()
            };
            spans.push(Span::styled(padded, st));
        }
        lines.push(Line::from(spans));
        if r_idx == 0 {
            let sep = widths
                .iter()
                .map(|w| "─".repeat(*w))
                .collect::<Vec<_>>()
                .join("─┼─");
            lines.push(Line::from(Span::styled(sep, theme.dim())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_wikilinks_and_code_without_corrupting_code() {
        let md = "# Title\n\nSee [[scify/legibility|Legibility]] and ``[[not-a-link]]``.\n\n```rust\nlet x = \"[[also-code]]\";\n```\n\n- [x] Done\n- [ ] Todo\n";
        let txt = render_markdown(md, &Theme::dark(), 80);
        let plain: String = txt
            .lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("⟦Legibility⟧"));
        assert!(plain.contains("[[not-a-link]]"));
        assert!(plain.contains("[[also-code]]"));
        assert!(plain.contains("☑ Done"));
        assert!(plain.contains("☐ Todo"));
    }
}
