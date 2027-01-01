//! Pure-Rust in-TUI Markdown editor with live scope-ranked `[[` source & note autocomplete.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthChar;

use crate::tasks::model::fold;
use crate::tui::theme::Theme;

const MAX_UNDO: usize = 200;
const MAX_SUGGESTIONS: usize = 25;
const MAX_POPUP_ROWS: usize = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkCandidate {
    /// Canonical wikilink target to insert, e.g. `"ortiz-2025-legible-sensor-placement"` or `"scify/legibility/eval-harness"`.
    pub insert_target: String,
    /// Display title of the source or document.
    pub title: String,
    /// Whether this candidate is an external Source (paper/web/tweet/file) vs a Doc/Note.
    pub is_source: bool,
    /// Short badge, e.g. `"[arXiv]"`, `"[PDF]"`, `"[Web]"`, `"[X]"`, `"[exp]"`, `"◇"`.
    pub badge: String,
    /// Secondary detail, e.g. `"Ortiz 2025 · scify/legibility"` or `"scify/legibility · active"`.
    pub detail: String,
    /// True when this source/doc belongs to the currently edited document's scope (ranked first!).
    pub in_current_scope: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorAction {
    None,
    Save,
    RequestClose,
    /// Triggered when `Ctrl-]` or similar requests citing from a pinned reference pane (optional hook).
    CiteFromRefPane,
}

#[derive(Debug, Clone)]
pub struct MarkdownEditor {
    pub target_path: String,
    pub target_title: String,
    /// Snapshot of the body when opened or last saved (for optimistic conflict checks).
    pub base_body: String,
    pub lines: Vec<String>,
    pub row: usize,
    pub col: usize,
    pub scroll: usize,
    pub hscroll: usize,
    /// When true, `render` scrolls the viewport to keep the cursor visible.
    pub follow_cursor: bool,
    pub dirty: bool,
    pub autocomplete_active: bool,
    pub autocomplete_query: String,
    pub autocomplete_start_col: usize,
    pub suggestions: Vec<LinkCandidate>,
    pub suggestion_idx: usize,
    undo_stack: Vec<(Vec<String>, usize, usize)>,
    redo_stack: Vec<(Vec<String>, usize, usize)>,
    /// Tracks `(row, end_col)` of the previous word-char insert for word-level undo coalescing.
    last_insert_word: Option<(usize, usize)>,
}

impl MarkdownEditor {
    /// Open a document or task body in the editor.
    ///
    /// Preserves an empty trailing line if `content.ends_with('\n')` and always maintains the
    /// invariant `!lines.is_empty()`.
    pub fn open(
        target_path: impl Into<String>,
        target_title: impl Into<String>,
        content: &str,
    ) -> Self {
        let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
        let lines: Vec<String> = if normalized.is_empty() {
            vec![String::new()]
        } else {
            normalized.split('\n').map(str::to_string).collect()
        };

        Self {
            target_path: target_path.into(),
            target_title: target_title.into(),
            base_body: content.to_string(),
            lines,
            row: 0,
            col: 0,
            scroll: 0,
            hscroll: 0,
            follow_cursor: true,
            dirty: false,
            autocomplete_active: false,
            autocomplete_query: String::new(),
            autocomplete_start_col: 0,
            suggestions: Vec::new(),
            suggestion_idx: 0,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_insert_word: None,
        }
    }

    /// Join lines with `"\n"`, ending with `'\n'` when non-empty to match POSIX Markdown files.
    pub fn text(&self) -> String {
        let mut out = self.lines.join("\n");
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }

    pub fn mark_saved(&mut self) {
        self.dirty = false;
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub fn word_count(&self) -> usize {
        self.lines
            .iter()
            .map(|l| l.split_whitespace().count())
            .sum()
    }

    fn clamp_cursor(&mut self) {
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        if self.row >= self.lines.len() {
            self.row = self.lines.len() - 1;
        }
        let max_col = char_len(&self.lines[self.row]);
        if self.col > max_col {
            self.col = max_col;
        }
        if self.scroll >= self.lines.len() {
            self.scroll = self.lines.len() - 1;
        }
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.undo_stack
            .push((self.lines.clone(), self.row, self.col));
        self.redo_stack.clear();
    }

    // -----------------------------------------------------------------------
    // Editing primitives
    // -----------------------------------------------------------------------

    pub fn insert_char(&mut self, ch: char) {
        if ch == '\n' {
            self.newline();
            return;
        }
        if ch == '\r' {
            return;
        }
        self.clamp_cursor();
        let word_ch = is_word_char(ch);
        let coalesce = word_ch
            && !self.undo_stack.is_empty()
            && self.last_insert_word == Some((self.row, self.col));
        if !coalesce {
            self.push_undo();
        }
        let byte_idx = char_to_byte_idx(&self.lines[self.row], self.col);
        self.lines[self.row].insert(byte_idx, ch);
        self.col += 1;
        self.last_insert_word = if word_ch {
            Some((self.row, self.col))
        } else {
            None
        };
        self.follow_cursor = true;
        self.dirty = true;
    }

    pub fn insert_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.clamp_cursor();
        self.push_undo();
        self.last_insert_word = None;

        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let byte_idx = char_to_byte_idx(&self.lines[self.row], self.col);
        let before = self.lines[self.row][..byte_idx].to_string();
        let after = self.lines[self.row][byte_idx..].to_string();
        let parts: Vec<&str> = normalized.split('\n').collect();

        if parts.len() == 1 {
            let added = char_len(parts[0]);
            self.lines[self.row] = format!("{before}{}{after}", parts[0]);
            self.col += added;
        } else {
            self.lines[self.row] = format!("{before}{}", parts[0]);
            let mut insert_at = self.row + 1;
            for middle in &parts[1..parts.len() - 1] {
                self.lines.insert(insert_at, (*middle).to_string());
                insert_at += 1;
            }
            let last_part = parts[parts.len() - 1];
            self.lines.insert(insert_at, format!("{last_part}{after}"));
            self.row = insert_at;
            self.col = char_len(last_part);
        }

        self.follow_cursor = true;
        self.dirty = true;
    }

    /// Insert `[[target]]` or `[[target|alias]]` cleanly at the current cursor position.
    pub fn insert_citation(&mut self, target: &str, alias: Option<&str>) {
        let link = match alias.map(str::trim).filter(|a| !a.is_empty()) {
            Some(a) => format!("[[{target}|{a}]]"),
            None => format!("[[{target}]]"),
        };
        self.insert_str(&link);
    }

    /// Insert a newline with smart Markdown list continuation and indentation preservation.
    pub fn newline(&mut self) {
        self.clamp_cursor();
        self.push_undo();
        self.last_insert_word = None;

        let line = self.lines[self.row].clone();
        let byte_col = char_to_byte_idx(&line, self.col);
        let before = &line[..byte_col];
        let after = &line[byte_col..];

        if let Some((matched_prefix, next_prefix)) = detect_list_prefix(before) {
            if before == matched_prefix && after.trim().is_empty() {
                // Empty bullet line: clear the bullet rather than inserting another empty one.
                self.lines[self.row].clear();
                self.col = 0;
            } else {
                self.lines[self.row] = before.to_string();
                let new_line = format!("{next_prefix}{after}");
                let new_col = char_len(&next_prefix);
                self.lines.insert(self.row + 1, new_line);
                self.row += 1;
                self.col = new_col;
            }
        } else {
            let indent_bytes = before
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
            let indent = &before[..indent_bytes];
            self.lines[self.row] = before.to_string();
            let new_line = format!("{indent}{after}");
            let new_col = char_len(indent);
            self.lines.insert(self.row + 1, new_line);
            self.row += 1;
            self.col = new_col;
        }

        self.follow_cursor = true;
        self.dirty = true;
    }

    pub fn backspace(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        if self.col > 0 {
            self.push_undo();
            let start_byte = char_to_byte_idx(&self.lines[self.row], self.col - 1);
            let end_byte = char_to_byte_idx(&self.lines[self.row], self.col);
            self.lines[self.row].drain(start_byte..end_byte);
            self.col -= 1;
            self.follow_cursor = true;
            self.dirty = true;
        } else if self.row > 0 {
            self.push_undo();
            let current = self.lines.remove(self.row);
            self.row -= 1;
            let prev_chars = char_len(&self.lines[self.row]);
            self.lines[self.row].push_str(&current);
            self.col = prev_chars;
            self.follow_cursor = true;
            self.dirty = true;
        }
    }

    pub fn delete_forward(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        let line_chars = char_len(&self.lines[self.row]);
        if self.col < line_chars {
            self.push_undo();
            let start_byte = char_to_byte_idx(&self.lines[self.row], self.col);
            let end_byte = char_to_byte_idx(&self.lines[self.row], self.col + 1);
            self.lines[self.row].drain(start_byte..end_byte);
            self.follow_cursor = true;
            self.dirty = true;
        } else if self.row + 1 < self.lines.len() {
            self.push_undo();
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
            self.follow_cursor = true;
            self.dirty = true;
        }
    }

    pub fn delete_word_back(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        if self.col == 0 {
            if self.row > 0 {
                self.backspace();
            }
            return;
        }
        let chars: Vec<char> = self.lines[self.row].chars().collect();
        let new_col = prev_word_col(&chars, self.col);
        if new_col == self.col {
            return;
        }
        self.push_undo();
        let start_byte = char_to_byte_idx(&self.lines[self.row], new_col);
        let end_byte = char_to_byte_idx(&self.lines[self.row], self.col);
        self.lines[self.row].drain(start_byte..end_byte);
        self.col = new_col;
        self.follow_cursor = true;
        self.dirty = true;
    }

    pub fn kill_to_end(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        let line_chars = char_len(&self.lines[self.row]);
        if self.col < line_chars {
            self.push_undo();
            let byte_idx = char_to_byte_idx(&self.lines[self.row], self.col);
            self.lines[self.row].truncate(byte_idx);
            self.follow_cursor = true;
            self.dirty = true;
        } else if self.row + 1 < self.lines.len() {
            self.push_undo();
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
            self.follow_cursor = true;
            self.dirty = true;
        }
    }

    pub fn kill_to_start(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        if self.col == 0 {
            return;
        }
        self.push_undo();
        let byte_idx = char_to_byte_idx(&self.lines[self.row], self.col);
        self.lines[self.row].drain(..byte_idx);
        self.col = 0;
        self.follow_cursor = true;
        self.dirty = true;
    }

    pub fn undo(&mut self) -> bool {
        let Some((lines, row, col)) = self.undo_stack.pop() else {
            return false;
        };
        self.last_insert_word = None;
        if self.redo_stack.len() >= MAX_UNDO {
            self.redo_stack.remove(0);
        }
        self.redo_stack.push((
            std::mem::replace(&mut self.lines, lines),
            self.row,
            self.col,
        ));
        self.row = row;
        self.col = col;
        self.clamp_cursor();
        self.follow_cursor = true;
        self.dirty = true;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some((lines, row, col)) = self.redo_stack.pop() else {
            return false;
        };
        self.last_insert_word = None;
        if self.undo_stack.len() >= MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push((
            std::mem::replace(&mut self.lines, lines),
            self.row,
            self.col,
        ));
        self.row = row;
        self.col = col;
        self.clamp_cursor();
        self.follow_cursor = true;
        self.dirty = true;
        true
    }

    // -----------------------------------------------------------------------
    // Navigation primitives
    // -----------------------------------------------------------------------

    pub fn move_left(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = char_len(&self.lines[self.row]);
        }
    }

    pub fn move_right(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        let line_chars = char_len(&self.lines[self.row]);
        if self.col < line_chars {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    pub fn move_up(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        if self.row > 0 {
            self.row -= 1;
            self.col = self.col.min(char_len(&self.lines[self.row]));
        }
    }

    pub fn move_down(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = self.col.min(char_len(&self.lines[self.row]));
        }
    }

    pub fn move_word_left(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        if self.col == 0 {
            if self.row > 0 {
                self.row -= 1;
                self.col = char_len(&self.lines[self.row]);
            }
            return;
        }
        let chars: Vec<char> = self.lines[self.row].chars().collect();
        self.col = prev_word_col(&chars, self.col);
    }

    pub fn move_word_right(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        let chars: Vec<char> = self.lines[self.row].chars().collect();
        if self.col >= chars.len() {
            if self.row + 1 < self.lines.len() {
                self.row += 1;
                self.col = 0;
            }
            return;
        }
        self.col = next_word_col(&chars, self.col);
    }

    pub fn move_home(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        self.col = 0;
    }

    pub fn move_end(&mut self) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        self.col = char_len(&self.lines[self.row]);
    }

    pub fn page_up(&mut self, rows: usize) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        let step = rows.max(1);
        self.row = self.row.saturating_sub(step);
        self.scroll = self.scroll.saturating_sub(step);
        self.col = self.col.min(char_len(&self.lines[self.row]));
    }

    pub fn page_down(&mut self, rows: usize) {
        self.clamp_cursor();
        self.last_insert_word = None;
        self.follow_cursor = true;
        let step = rows.max(1);
        let max_row = self.lines.len().saturating_sub(1);
        self.row = (self.row + step).min(max_row);
        self.scroll = (self.scroll + step).min(max_row);
        self.col = self.col.min(char_len(&self.lines[self.row]));
    }

    /// Keep the cursor inside the visible vertical and horizontal viewport window.
    pub fn ensure_cursor_visible(&mut self, viewport_height: usize, viewport_width: usize) {
        self.clamp_cursor();
        let vh = viewport_height.max(1);
        if self.row < self.scroll {
            self.scroll = self.row;
        } else if self.row >= self.scroll + vh {
            self.scroll = self.row + 1 - vh;
        }

        let vw = viewport_width.max(1);
        if self.col < self.hscroll {
            self.hscroll = self.col;
        } else {
            let chars: Vec<char> = self.lines[self.row].chars().collect();
            let cursor_cell_w = chars
                .get(self.col)
                .map(|&ch| rendered_char_width(ch))
                .unwrap_or(1);
            loop {
                let prefix_w: usize = chars
                    .get(self.hscroll..self.col)
                    .unwrap_or(&[])
                    .iter()
                    .map(|&ch| rendered_char_width(ch))
                    .sum();
                if prefix_w + cursor_cell_w <= vw || self.hscroll >= self.col {
                    break;
                }
                self.hscroll += 1;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Live `[[` wikilink autocomplete
    // -----------------------------------------------------------------------

    pub fn refresh_autocomplete(&mut self, candidates: &[LinkCandidate]) {
        self.clamp_cursor();
        let line = &self.lines[self.row];
        let byte_col = char_to_byte_idx(line, self.col);
        let before = &line[..byte_col];

        let Some(open_byte) = before.rfind("[[") else {
            self.dismiss_autocomplete();
            return;
        };

        let after_open = &before[open_byte + 2..];
        if after_open.contains("]]") || after_open.contains('|') {
            self.dismiss_autocomplete();
            return;
        }

        self.autocomplete_active = true;
        self.autocomplete_start_col = byte_to_char_idx(line, open_byte);
        self.autocomplete_query = after_open.to_string();

        let query_folded = fold(after_open.trim());
        let tokens: Vec<String> = query_folded
            .split_whitespace()
            .map(str::to_string)
            .collect();

        let mut ranked: Vec<((bool, bool, bool, String, String), LinkCandidate)> = candidates
            .iter()
            .filter_map(|cand| {
                let f_target = fold(&cand.insert_target);
                let f_title = fold(&cand.title);
                let f_detail = fold(&cand.detail);
                let f_badge = fold(&cand.badge);

                if !tokens.is_empty()
                    && !tokens.iter().all(|tok| {
                        f_target.contains(tok)
                            || f_title.contains(tok)
                            || f_detail.contains(tok)
                            || f_badge.contains(tok)
                    })
                {
                    return None;
                }

                let prefix_match = !query_folded.is_empty()
                    && (f_target.starts_with(&query_folded) || f_title.starts_with(&query_folded));

                let key = (
                    !cand.in_current_scope,
                    !prefix_match,
                    !cand.is_source,
                    f_title,
                    f_target,
                );
                Some((key, cand.clone()))
            })
            .collect();

        ranked.sort_by(|(a, _), (b, _)| a.cmp(b));
        ranked.truncate(MAX_SUGGESTIONS);

        self.suggestions = ranked.into_iter().map(|(_, cand)| cand).collect();
        if self.suggestions.is_empty() {
            self.suggestion_idx = 0;
        } else if self.suggestion_idx >= self.suggestions.len() {
            self.suggestion_idx = self.suggestions.len() - 1;
        }
    }

    pub fn accept_suggestion(&mut self, with_alias: bool) -> bool {
        if !self.autocomplete_active || self.suggestions.is_empty() {
            return false;
        }
        self.clamp_cursor();
        let idx = self.suggestion_idx.min(self.suggestions.len() - 1);
        let cand = self.suggestions[idx].clone();

        self.push_undo();
        self.last_insert_word = None;
        self.follow_cursor = true;

        let start_col = self.autocomplete_start_col.min(self.col);
        let start_byte = char_to_byte_idx(&self.lines[self.row], start_col);
        let mut end_byte = char_to_byte_idx(&self.lines[self.row], self.col);
        if self.lines[self.row][end_byte..].starts_with("]]") {
            end_byte += 2;
        }

        let alias_clean = cand.title.trim();
        let replacement = if with_alias && !alias_clean.is_empty() {
            format!("[[{}|{}]]", cand.insert_target, alias_clean)
        } else {
            format!("[[{}]]", cand.insert_target)
        };
        let replacement_chars = char_len(&replacement);

        self.lines[self.row].replace_range(start_byte..end_byte, &replacement);
        self.col = start_col + replacement_chars;
        self.dirty = true;
        self.dismiss_autocomplete();
        true
    }

    pub fn dismiss_autocomplete(&mut self) {
        self.autocomplete_active = false;
        self.autocomplete_query.clear();
        self.suggestions.clear();
        self.suggestion_idx = 0;
    }

    // -----------------------------------------------------------------------
    // Unified key handler
    // -----------------------------------------------------------------------

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        candidates: &[LinkCandidate],
        viewport_height: usize,
    ) -> EditorAction {
        if key.kind == KeyEventKind::Release {
            return EditorAction::None;
        }

        let mods = key.modifiers;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        let shift = mods.contains(KeyModifiers::SHIFT);

        if ctrl && matches!(key.code, KeyCode::Char('s' | 'S')) {
            return EditorAction::Save;
        }
        if ctrl && key.code == KeyCode::Char(']') {
            return EditorAction::CiteFromRefPane;
        }

        if key.code == KeyCode::Esc {
            if self.autocomplete_active {
                self.dismiss_autocomplete();
                return EditorAction::None;
            }
            return EditorAction::RequestClose;
        }

        if self.autocomplete_active && !self.suggestions.is_empty() {
            match key.code {
                KeyCode::Down if !ctrl && !alt => {
                    self.suggestion_idx = (self.suggestion_idx + 1) % self.suggestions.len();
                    return EditorAction::None;
                }
                KeyCode::Char('n' | 'N') if ctrl => {
                    self.suggestion_idx = (self.suggestion_idx + 1) % self.suggestions.len();
                    return EditorAction::None;
                }
                KeyCode::Up if !ctrl && !alt => {
                    self.suggestion_idx = if self.suggestion_idx == 0 {
                        self.suggestions.len() - 1
                    } else {
                        self.suggestion_idx - 1
                    };
                    return EditorAction::None;
                }
                KeyCode::Char('p' | 'P') if ctrl => {
                    self.suggestion_idx = if self.suggestion_idx == 0 {
                        self.suggestions.len() - 1
                    } else {
                        self.suggestion_idx - 1
                    };
                    return EditorAction::None;
                }
                KeyCode::Enter if alt || shift => {
                    self.accept_suggestion(true);
                    self.ensure_cursor_visible(viewport_height, 80);
                    return EditorAction::None;
                }
                KeyCode::Tab | KeyCode::Enter if !ctrl && !alt => {
                    self.accept_suggestion(false);
                    self.ensure_cursor_visible(viewport_height, 80);
                    return EditorAction::None;
                }
                _ => {}
            }
        }

        let page_step = viewport_height.saturating_sub(2).max(1);

        match key.code {
            KeyCode::Char('z') if ctrl && !shift => {
                self.undo();
            }
            KeyCode::Char('Z') if ctrl && shift => {
                self.redo();
            }
            KeyCode::Char('y' | 'Y') if ctrl => {
                self.redo();
            }
            KeyCode::Char('w' | 'W') if ctrl => {
                self.delete_word_back();
            }
            KeyCode::Char('k' | 'K') if ctrl => {
                self.kill_to_end();
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                self.kill_to_start();
            }
            KeyCode::Char('a' | 'A') if ctrl => {
                self.move_home();
            }
            KeyCode::Home => {
                self.move_home();
            }
            KeyCode::Char('e' | 'E') if ctrl => {
                self.move_end();
            }
            KeyCode::End => {
                self.move_end();
            }
            KeyCode::Char('b' | 'B') if alt => {
                self.move_word_left();
            }
            KeyCode::Left if ctrl => {
                self.move_word_left();
            }
            KeyCode::Char('f' | 'F') if alt => {
                self.move_word_right();
            }
            KeyCode::Right if ctrl => {
                self.move_word_right();
            }
            KeyCode::PageUp => {
                self.page_up(page_step);
            }
            KeyCode::Char('b' | 'B') if ctrl => {
                self.page_up(page_step);
            }
            KeyCode::PageDown => {
                self.page_down(page_step);
            }
            KeyCode::Char('f' | 'F') if ctrl => {
                self.page_down(page_step);
            }
            KeyCode::Up => {
                self.move_up();
            }
            KeyCode::Down => {
                self.move_down();
            }
            KeyCode::Left => {
                self.move_left();
            }
            KeyCode::Right => {
                self.move_right();
            }
            KeyCode::Enter => {
                self.newline();
            }
            KeyCode::Tab => {
                self.insert_str("  ");
            }
            KeyCode::Backspace => {
                self.backspace();
            }
            KeyCode::Delete => {
                self.delete_forward();
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert_char(c);
            }
            _ => {}
        }

        self.refresh_autocomplete(candidates);
        self.ensure_cursor_visible(viewport_height, 80);
        EditorAction::None
    }

    // -----------------------------------------------------------------------
    // Renderer
    // -----------------------------------------------------------------------

    pub fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool, theme: &Theme) {
        if area.width < 4 || area.height < 2 {
            return;
        }
        self.clamp_cursor();

        let header_area = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: 1,
        };
        let body_area = Rect {
            x: area.x,
            y: area.y + 1,
            width: area.width,
            height: area.height - 1,
        };

        self.render_header(frame, header_area, theme);

        let body_h = body_area.height as usize;
        let line_num_digits = self.lines.len().max(1).to_string().len().max(2);
        let show_scrollbar = self.lines.len() > body_h && body_area.width >= 6;
        let scrollbar_w: usize = if show_scrollbar { 1 } else { 0 };
        let desired_gutter = line_num_digits + 3; // "<digits> │ "
        let show_gutter = (body_area.width as usize) > desired_gutter + scrollbar_w + 2;
        let gutter_w: usize = if show_gutter { desired_gutter } else { 0 };
        let text_w: usize = (body_area.width as usize)
            .saturating_sub(gutter_w + scrollbar_w)
            .max(1);

        if self.follow_cursor {
            self.ensure_cursor_visible(body_h, text_w);
            self.follow_cursor = false;
        } else {
            let max_scroll = self.lines.len().saturating_sub(body_h.max(1));
            if self.scroll > max_scroll {
                self.scroll = max_scroll;
            }
        }

        // Precompute fenced code block states from line 0 through the visible window.
        let visible_end = (self.scroll + body_h).min(self.lines.len());
        let mut in_fence = false;
        let mut fence_states = Vec::with_capacity(visible_end.saturating_sub(self.scroll));
        for idx in 0..visible_end {
            let trimmed = self.lines[idx].trim_start();
            let is_fence_delim = trimmed.starts_with("```") || trimmed.starts_with("~~~");
            if idx >= self.scroll {
                fence_states.push((in_fence, is_fence_delim));
            }
            if is_fence_delim {
                in_fence = !in_fence;
            }
        }

        let content_width = body_area.width.saturating_sub(scrollbar_w as u16);
        let text_x = body_area.x + gutter_w as u16;
        let mut cursor_screen: Option<(u16, u16)> = None;

        for vis_i in 0..body_h {
            let line_idx = self.scroll + vis_i;
            let y = body_area.y + vis_i as u16;
            let row_rect = Rect {
                x: body_area.x,
                y,
                width: content_width,
                height: 1,
            };

            if line_idx >= self.lines.len() {
                let mut spans = Vec::new();
                if show_gutter {
                    let tilde = format!("{:>width$} │ ", "~", width = line_num_digits);
                    spans.push(Span::styled(
                        tilde,
                        Style::default().fg(theme.fg_dim).bg(theme.bg),
                    ));
                }
                spans.push(Span::styled(
                    " ".repeat(text_w),
                    Style::default().bg(theme.bg),
                ));
                frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
                continue;
            }

            let is_current = line_idx == self.row;
            let line_bg = if is_current && focused {
                theme.surface
            } else {
                theme.bg
            };

            let mut spans: Vec<Span<'static>> = Vec::new();
            if show_gutter {
                let num_style = if is_current {
                    Style::default()
                        .fg(theme.accent)
                        .bg(line_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.fg_dim).bg(line_bg)
                };
                spans.push(Span::styled(
                    format!("{:>width$}", line_idx + 1, width = line_num_digits),
                    num_style,
                ));
                spans.push(Span::styled(
                    " │ ",
                    Style::default().fg(theme.border).bg(line_bg),
                ));
            }

            let (row_in_fence, row_is_delim) = fence_states
                .get(vis_i)
                .copied()
                .unwrap_or((false, false));
            let styled_chars =
                style_markdown_line(&self.lines[line_idx], row_in_fence, row_is_delim, theme);
            let total_chars = styled_chars.len();
            let start_col = if is_current { self.hscroll } else { 0 };

            let mut col_x: usize = 0;
            let mut run_text = String::new();
            let mut run_style: Option<Style> = None;

            for (char_idx, (ch, base_style)) in styled_chars.into_iter().enumerate().skip(start_col)
            {
                let display_ch = sanitize_display_char(ch);
                let cw = rendered_char_width(display_ch);
                if col_x + cw > text_w {
                    break;
                }

                let cell_style = if is_current && char_idx == self.col {
                    cursor_screen = Some((text_x + col_x as u16, y));
                    if focused {
                        theme.tab_active()
                    } else if base_style.bg.is_none() {
                        base_style.bg(line_bg)
                    } else {
                        base_style
                    }
                } else if base_style.bg.is_none() {
                    base_style.bg(line_bg)
                } else {
                    base_style
                };

                push_styled_char(&mut spans, &mut run_text, &mut run_style, display_ch, cell_style);
                col_x += cw;
            }

            flush_styled_run(&mut spans, &mut run_text, &mut run_style);

            if is_current && self.col >= total_chars && col_x < text_w {
                cursor_screen = Some((text_x + col_x as u16, y));
                if focused {
                    spans.push(Span::styled(" ", theme.tab_active()));
                    col_x += 1;
                }
            }

            if col_x < text_w {
                spans.push(Span::styled(
                    " ".repeat(text_w - col_x),
                    Style::default().bg(line_bg),
                ));
            }

            frame.render_widget(Paragraph::new(Line::from(spans)), row_rect);
        }

        if show_scrollbar {
            self.render_scrollbar(frame, body_area, theme);
        }

        if self.autocomplete_active {
            let anchor = cursor_screen.unwrap_or((text_x, body_area.y));
            self.render_autocomplete_popup(frame, area, anchor, theme);
        }
    }

    fn render_header(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let total_w = area.width as usize;
        let bg_style = Style::default().bg(theme.panel).fg(theme.fg);

        let full_right = format!(
            " Ln {}, Col {} · {} words · [[ link · Ctrl-S save · Esc done ",
            self.row + 1,
            self.col + 1,
            self.word_count()
        );
        let medium_right = format!(
            " Ln {}, Col {} · {}w ",
            self.row + 1,
            self.col + 1,
            self.word_count()
        );
        let short_right = format!(" {}:{} ", self.row + 1, self.col + 1);

        let status_text = if self.dirty {
            " ● unsaved"
        } else {
            " ✓ saved"
        };
        let status_style = if self.dirty {
            Style::default()
                .fg(theme.warn)
                .bg(theme.panel)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.ok).bg(theme.panel)
        };

        let prefix_text = " EDITING · ";
        let prefix_w = display_width_str(prefix_text);
        let status_w = display_width_str(status_text);
        let min_left_w = prefix_w + status_w + 4;

        let right_text = if display_width_str(&full_right) + min_left_w <= total_w {
            full_right
        } else if display_width_str(&medium_right) + min_left_w <= total_w {
            medium_right
        } else if display_width_str(&short_right) + prefix_w + 2 <= total_w {
            short_right
        } else {
            String::new()
        };
        let right_w = display_width_str(&right_text);
        let left_budget = total_w.saturating_sub(right_w);

        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used_left = 0usize;

        if left_budget >= prefix_w {
            spans.push(Span::styled(
                prefix_text,
                Style::default()
                    .fg(theme.accent)
                    .bg(theme.panel)
                    .add_modifier(Modifier::BOLD),
            ));
            used_left += prefix_w;

            let show_status = left_budget.saturating_sub(used_left) > status_w + 1;
            let title_budget = if show_status {
                left_budget.saturating_sub(used_left + status_w)
            } else {
                left_budget.saturating_sub(used_left)
            };

            if title_budget > 0 {
                let title = truncate_with_ellipsis(&self.target_title, title_budget);
                used_left += display_width_str(&title);
                spans.push(Span::styled(
                    title,
                    Style::default()
                        .fg(theme.fg)
                        .bg(theme.panel)
                        .add_modifier(Modifier::BOLD),
                ));
            }

            if show_status {
                spans.push(Span::styled(status_text, status_style));
                used_left += status_w;
            }
        } else {
            let compact = truncate_with_ellipsis(&self.target_title, left_budget);
            used_left += display_width_str(&compact);
            spans.push(Span::styled(compact, bg_style));
        }

        let pad = total_w.saturating_sub(used_left + right_w);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), bg_style));
        }
        if !right_text.is_empty() {
            spans.push(Span::styled(
                right_text,
                Style::default().fg(theme.fg_muted).bg(theme.panel),
            ));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn render_scrollbar(&self, frame: &mut Frame, body_area: Rect, theme: &Theme) {
        let body_h = body_area.height as usize;
        let total = self.lines.len();
        if body_h == 0 || total <= body_h || body_area.width == 0 {
            return;
        }

        let sb_x = body_area.x + body_area.width - 1;
        let thumb_h = ((body_h * body_h) / total).max(1).min(body_h);
        let max_scroll = total.saturating_sub(body_h).max(1);
        let max_top = body_h.saturating_sub(thumb_h);
        let thumb_top = ((self.scroll.min(max_scroll) * max_top) / max_scroll).min(max_top);

        let buf = frame.buffer_mut();
        for i in 0..body_h {
            let y = body_area.y + i as u16;
            if let Some(cell) = buf.cell_mut((sb_x, y)) {
                let in_thumb = i >= thumb_top && i < thumb_top + thumb_h;
                let (sym, fg) = if in_thumb {
                    ("┃", theme.fg_muted)
                } else {
                    ("│", theme.border)
                };
                cell.set_symbol(sym)
                    .set_style(Style::default().fg(fg).bg(theme.bg));
            }
        }
    }

    fn render_autocomplete_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        anchor: (u16, u16),
        theme: &Theme,
    ) {
        let (cx, cy) = anchor;
        let content_rows = if self.suggestions.is_empty() {
            1u16
        } else {
            (self.suggestions.len().min(MAX_POPUP_ROWS)) as u16
        };
        let desired_h = content_rows + 2;

        let bottom_edge = area.y.saturating_add(area.height);
        let below = bottom_edge.saturating_sub(cy.saturating_add(1));
        let above = cy.saturating_sub(area.y);

        let (popup_y, popup_h) = if below >= 4 {
            (cy.saturating_add(1), desired_h.min(below))
        } else if above >= 3 {
            let h = desired_h.min(above);
            (cy.saturating_sub(h), h)
        } else if area.height >= 3 {
            let h = desired_h.min(area.height);
            (area.y, h)
        } else {
            return;
        };

        let popup_w = area.width.min(64);
        if popup_w < 6 || popup_h < 3 {
            return;
        }
        let max_x = area.x.saturating_add(area.width.saturating_sub(popup_w));
        let popup_x = cx.clamp(area.x, max_x);

        let popup_rect = Rect {
            x: popup_x,
            y: popup_y,
            width: popup_w,
            height: popup_h,
        };

        frame.render_widget(Clear, popup_rect);

        let title_budget = (popup_w as usize).saturating_sub(2);
        let title_str = truncate_with_ellipsis(
            " Link source or note (↑/↓ · Tab/Enter · Alt-Enter +title) ",
            title_budget,
        );
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.border_focus))
            .style(Style::default().bg(theme.surface).fg(theme.fg))
            .title(Line::from(Span::styled(
                title_str,
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            )));
        let inner = block.inner(popup_rect);
        frame.render_widget(block, popup_rect);

        if inner.width == 0 || inner.height == 0 {
            return;
        }

        if self.suggestions.is_empty() {
            let msg = truncate_with_ellipsis(" No matching sources or notes ", inner.width as usize);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    msg,
                    Style::default().fg(theme.fg_muted).bg(theme.surface),
                ))),
                Rect {
                    x: inner.x,
                    y: inner.y,
                    width: inner.width,
                    height: 1,
                },
            );
            return;
        }

        let vis_rows = (inner.height as usize).min(MAX_POPUP_ROWS);
        let start = if self.suggestion_idx >= vis_rows {
            self.suggestion_idx + 1 - vis_rows
        } else {
            0
        };
        let row_w = inner.width as usize;

        for (offset, cand) in self.suggestions[start..]
            .iter()
            .take(vis_rows)
            .enumerate()
        {
            let abs_idx = start + offset;
            let selected = abs_idx == self.suggestion_idx;
            let row_bg = if selected {
                theme.selection
            } else {
                theme.surface
            };

            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut used = 0usize;

            // Selection bar
            if used < row_w {
                let bar = if selected { "▎" } else { " " };
                let bar_style = if selected {
                    Style::default()
                        .fg(theme.accent)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().bg(row_bg)
                };
                spans.push(Span::styled(bar, bar_style));
                used += 1;
            }

            // Scope star
            if used + 2 <= row_w {
                if cand.in_current_scope {
                    spans.push(Span::styled(
                        "★ ",
                        Style::default().fg(theme.star).bg(row_bg),
                    ));
                } else {
                    spans.push(Span::styled("  ", Style::default().bg(row_bg)));
                }
                used += 2;
            }

            // Badge
            if !cand.badge.is_empty() && used < row_w {
                let rem = row_w - used;
                let badge_with_space = format!("{} ", cand.badge);
                let bw = display_width_str(&badge_with_space);
                if bw <= rem {
                    spans.push(Span::styled(
                        badge_with_space,
                        Style::default().fg(theme.kb_badge).bg(row_bg),
                    ));
                    used += bw;
                } else {
                    let clipped = truncate_with_ellipsis(&cand.badge, rem);
                    used += display_width_str(&clipped);
                    spans.push(Span::styled(
                        clipped,
                        Style::default().fg(theme.kb_badge).bg(row_bg),
                    ));
                }
            }

            // Title
            let primary = if cand.title.trim().is_empty() {
                cand.insert_target.as_str()
            } else {
                cand.title.as_str()
            };
            if used < row_w {
                let rem = row_w - used;
                let title_budget = if !cand.detail.is_empty() && rem > 16 {
                    // Leave room for detail while giving title priority
                    let title_w = display_width_str(primary);
                    title_w.min(rem.saturating_sub(8).max(rem / 2))
                } else {
                    rem
                };
                let title_str = truncate_with_ellipsis(primary, title_budget);
                used += display_width_str(&title_str);
                spans.push(Span::styled(
                    title_str,
                    Style::default()
                        .fg(theme.fg)
                        .bg(row_bg)
                        .add_modifier(Modifier::BOLD),
                ));
            }

            // Secondary detail
            if !cand.detail.is_empty() && used + 4 < row_w {
                let sep = " · ";
                let sep_w = display_width_str(sep);
                let rem = row_w - used - sep_w;
                let detail_str = truncate_with_ellipsis(&cand.detail, rem);
                if !detail_str.is_empty() {
                    spans.push(Span::styled(
                        sep,
                        Style::default().fg(theme.fg_dim).bg(row_bg),
                    ));
                    used += sep_w + display_width_str(&detail_str);
                    spans.push(Span::styled(
                        detail_str,
                        Style::default().fg(theme.fg_muted).bg(row_bg),
                    ));
                }
            }

            // Right padding so selection bar fills full popup width
            if used < row_w {
                spans.push(Span::styled(
                    " ".repeat(row_w - used),
                    Style::default().bg(row_bg),
                ));
            }

            frame.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect {
                    x: inner.x,
                    y: inner.y + offset as u16,
                    width: inner.width,
                    height: 1,
                },
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Markdown syntax highlighting helper
// ---------------------------------------------------------------------------

fn style_markdown_line(
    line: &str,
    in_fence: bool,
    is_fence_delim: bool,
    theme: &Theme,
) -> Vec<(char, Style)> {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }

    let code_fg = theme.area_color("orange");
    if is_fence_delim {
        let s = Style::default().fg(theme.fg_dim);
        return chars.into_iter().map(|c| (c, s)).collect();
    }
    if in_fence {
        let s = Style::default().fg(code_fg);
        return chars.into_iter().map(|c| (c, s)).collect();
    }

    let indent = chars
        .iter()
        .take_while(|&&c| c == ' ' || c == '\t')
        .count();

    let is_heading = {
        let hashes = chars[indent..].iter().take_while(|&&c| c == '#').count();
        hashes >= 1
            && hashes <= 6
            && chars
                .get(indent + hashes)
                .is_none_or(|&c| c == ' ' || c == '\t')
    };
    let is_blockquote = chars.get(indent) == Some(&'>')
        && chars
            .get(indent + 1)
            .is_none_or(|&c| c == ' ' || c == '\t' || c == '>');

    let base_style = if is_heading {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else if is_blockquote {
        Style::default()
            .fg(theme.fg_muted)
            .add_modifier(Modifier::ITALIC)
    } else {
        Style::default().fg(theme.fg)
    };

    let mut styles = vec![base_style; chars.len()];

    // List markers & checkboxes (when not a heading or blockquote)
    if !is_heading && !is_blockquote {
        let bullet_style = Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD);
        if let Some(&first) = chars.get(indent) {
            if matches!(first, '-' | '*' | '+')
                && chars.get(indent + 1) == Some(&' ')
            {
                styles[indent] = bullet_style;
                if chars.get(indent + 2) == Some(&'[')
                    && chars.get(indent + 4) == Some(&']')
                    && chars.get(indent + 5).is_none_or(|&c| c == ' ')
                {
                    match chars.get(indent + 3) {
                        Some(&' ') => {
                            let cb_style = Style::default().fg(theme.warn);
                            styles[indent + 2] = cb_style;
                            styles[indent + 3] = cb_style;
                            styles[indent + 4] = cb_style;
                        }
                        Some(&'x') | Some(&'X') => {
                            let cb_style = Style::default()
                                .fg(theme.ok)
                                .add_modifier(Modifier::BOLD);
                            styles[indent + 2] = cb_style;
                            styles[indent + 3] = cb_style;
                            styles[indent + 4] = cb_style;
                        }
                        _ => {}
                    }
                }
            } else if first.is_ascii_digit() {
                let digits = chars[indent..]
                    .iter()
                    .take_while(|c| c.is_ascii_digit())
                    .count();
                if chars.get(indent + digits) == Some(&'.')
                    && chars.get(indent + digits + 1) == Some(&' ')
                {
                    for slot in &mut styles[indent..=indent + digits] {
                        *slot = bullet_style;
                    }
                }
            }
        }
    }

    // Inline code, wikilinks, and bold spans
    let inline_code_style = Style::default().fg(code_fg).bg(theme.panel);
    let wikilink_style = Style::default()
        .fg(theme.kb_badge)
        .add_modifier(Modifier::BOLD);

    let mut i = 0;
    while i < chars.len() {
        // Inline code: `...`
        if chars[i] == '`' {
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '`') {
                let end = i + 1 + rel_end;
                for slot in &mut styles[i..=end] {
                    *slot = inline_code_style;
                }
                i = end + 1;
                continue;
            }
        }

        // Wikilink: [[...]] (or active unclosed [[query)
        if i + 1 < chars.len() && chars[i] == '[' && chars[i + 1] == '[' {
            let mut close = None;
            let mut j = i + 2;
            while j + 1 < chars.len() {
                if chars[j] == ']' && chars[j + 1] == ']' {
                    close = Some(j + 1);
                    break;
                }
                j += 1;
            }
            if let Some(end) = close {
                for slot in &mut styles[i..=end] {
                    *slot = wikilink_style;
                }
                i = end + 1;
                continue;
            } else {
                // Highlight unclosed [[query while typing
                let unclosed_style = Style::default().fg(theme.kb_badge);
                for slot in &mut styles[i..] {
                    *slot = unclosed_style;
                }
                break;
            }
        }

        // Bold: **...**
        if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '*' {
            let mut close = None;
            let mut j = i + 2;
            while j + 1 < chars.len() {
                if chars[j] == '*' && chars[j + 1] == '*' {
                    close = Some(j + 1);
                    break;
                }
                j += 1;
            }
            if let Some(end) = close {
                if end > i + 3 {
                    for slot in &mut styles[i..=end] {
                        *slot = slot.add_modifier(Modifier::BOLD);
                    }
                    i = end + 1;
                    continue;
                }
            }
        }

        i += 1;
    }

    chars.into_iter().zip(styles).collect()
}

// ---------------------------------------------------------------------------
// List continuation, word navigation, and UTF-8 / width helpers
// ---------------------------------------------------------------------------

/// If `before` starts with a Markdown list bullet/checkbox/number prefix, returns
/// `(matched_prefix, next_line_prefix)`.
fn detect_list_prefix(before: &str) -> Option<(String, String)> {
    let indent_bytes = before
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let indent = &before[..indent_bytes];
    let rest = &before[indent_bytes..];

    // Checkbox: `- [ ] `, `- [x] `, `- [X] `, `* [ ] `, etc.
    for marker in ['-', '*', '+'] {
        for state in [' ', 'x', 'X'] {
            let pat = format!("{marker} [{state}] ");
            if rest.starts_with(&pat) {
                let matched = format!("{indent}{pat}");
                let next = format!("{indent}{marker} [ ] ");
                return Some((matched, next));
            }
        }
    }

    // Unordered bullet: `- `, `* `, `+ `
    for pat in ["- ", "* ", "+ "] {
        if rest.starts_with(pat) {
            let matched = format!("{indent}{pat}");
            return Some((matched.clone(), matched));
        }
    }

    // Ordered list: `<N>. `
    let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len > 0 && rest[digit_len..].starts_with(". ") {
        let num = rest[..digit_len].parse::<u64>().ok()?;
        let matched = format!("{indent}{}", &rest[..digit_len + 2]);
        let next = format!("{indent}{}. ", num.saturating_add(1));
        return Some((matched, next));
    }

    None
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn prev_word_col(chars: &[char], col: usize) -> usize {
    let mut i = col.min(chars.len());
    while i > 0 && chars[i - 1].is_whitespace() {
        i -= 1;
    }
    if i == 0 {
        return 0;
    }
    if is_word_char(chars[i - 1]) {
        while i > 0 && is_word_char(chars[i - 1]) {
            i -= 1;
        }
    } else {
        while i > 0 && !chars[i - 1].is_whitespace() && !is_word_char(chars[i - 1]) {
            i -= 1;
        }
    }
    i
}

fn next_word_col(chars: &[char], col: usize) -> usize {
    let len = chars.len();
    let mut i = col.min(len);
    while i < len && chars[i].is_whitespace() {
        i += 1;
    }
    if i >= len {
        return len;
    }
    if is_word_char(chars[i]) {
        while i < len && is_word_char(chars[i]) {
            i += 1;
        }
    } else {
        while i < len && !chars[i].is_whitespace() && !is_word_char(chars[i]) {
            i += 1;
        }
    }
    i
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(byte_idx, _)| byte_idx)
        .unwrap_or(s.len())
}

fn byte_to_char_idx(s: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(s.len());
    s.char_indices()
        .take_while(|(b, _)| *b < clamped)
        .count()
}

fn sanitize_display_char(ch: char) -> char {
    if ch == '\t' || ch.is_control() {
        ' '
    } else {
        ch
    }
}

fn rendered_char_width(ch: char) -> usize {
    UnicodeWidthChar::width(sanitize_display_char(ch)).unwrap_or(1).max(1)
}

fn display_width_str(s: &str) -> usize {
    s.chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

fn truncate_with_ellipsis(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width_str(s) <= max_width {
        return s.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut width = 0usize;
    let limit = max_width - 1;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + cw > limit {
            break;
        }
        out.push(ch);
        width += cw;
    }
    out.push('…');
    out
}

fn push_styled_char(
    spans: &mut Vec<Span<'static>>,
    run_text: &mut String,
    run_style: &mut Option<Style>,
    ch: char,
    style: Style,
) {
    if *run_style == Some(style) {
        run_text.push(ch);
    } else {
        flush_styled_run(spans, run_text, run_style);
        run_text.push(ch);
        *run_style = Some(style);
    }
}

fn flush_styled_run(
    spans: &mut Vec<Span<'static>>,
    run_text: &mut String,
    run_style: &mut Option<Style>,
) {
    if let Some(style) = run_style.take() {
        if !run_text.is_empty() {
            spans.push(Span::styled(std::mem::take(run_text), style));
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn sample_candidates() -> Vec<LinkCandidate> {
        vec![
            LinkCandidate {
                insert_target: "smith-2024-global-paper".into(),
                title: "Ortiz-Inspired Global Study".into(),
                is_source: true,
                badge: "[PDF]".into(),
                detail: "Smith 2024 · other/scope".into(),
                in_current_scope: false,
            },
            LinkCandidate {
                insert_target: "scify/legibility/eval-harness".into(),
                title: "Eval Harness".into(),
                is_source: false,
                badge: "[exp]".into(),
                detail: "scify/legibility · active".into(),
                in_current_scope: true,
            },
            LinkCandidate {
                insert_target: "ortiz-2025-legible-sensor-placement".into(),
                title: "Legible Sensor Placement".into(),
                is_source: true,
                badge: "[arXiv]".into(),
                detail: "Ortiz 2025 · scify/legibility".into(),
                in_current_scope: true,
            },
            LinkCandidate {
                insert_target: "other/notes/ortiz-summary".into(),
                title: "Ortiz Summary Note".into(),
                is_source: false,
                badge: "◇".into(),
                detail: "other/notes · active".into(),
                in_current_scope: false,
            },
        ]
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn key_mod(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    fn buffer_to_string(buf: &ratatui::buffer::Buffer) -> String {
        let area = buf.area;
        let mut out = String::new();
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                if let Some(cell) = buf.cell((x, y)) {
                    out.push_str(cell.symbol());
                }
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn utf8_editing_and_word_navigation() {
        let mut ed = MarkdownEditor::open("notes/utf8.md", "UTF-8 Note", "Café 🦀 日本語 test");
        assert_eq!(ed.line_count(), 1);
        assert_eq!(ed.word_count(), 4);
        assert!(!ed.dirty);

        // Move word right across accented Latin, emoji, CJK, and ASCII
        ed.move_word_right();
        assert_eq!(ed.col, 4); // after "Café"
        ed.move_word_right();
        assert_eq!(ed.col, 6); // after "🦀"
        ed.move_word_right();
        assert_eq!(ed.col, 10); // after "日本語"
        ed.move_word_right();
        assert_eq!(ed.col, 15); // end of "test"

        // Insert UTF-8 characters mid-line safely
        ed.move_word_left();
        assert_eq!(ed.col, 11); // start of "test"
        ed.insert_str("✨ naïve ");
        assert_eq!(ed.lines[0], "Café 🦀 日本語 ✨ naïve test");
        assert!(ed.dirty);

        // Backspace & delete forward on multi-byte characters
        ed.move_home();
        ed.move_right();
        ed.move_right();
        ed.move_right();
        ed.move_right(); // after 'é'
        ed.backspace(); // removes 'é'
        assert_eq!(ed.lines[0], "Caf 🦀 日本語 ✨ naïve test");

        ed.move_right(); // on '🦀'
        ed.delete_forward(); // removes '🦀'
        assert_eq!(ed.lines[0], "Caf  日本語 ✨ naïve test");

        // Delete word back from end of line
        ed.move_end();
        ed.delete_word_back();
        assert_eq!(ed.lines[0], "Caf  日本語 ✨ naïve ");
        ed.delete_word_back();
        assert_eq!(ed.lines[0], "Caf  日本語 ✨ ");

        // Kill to start and kill to end
        ed.move_home();
        ed.move_word_right(); // col 3 ("Caf")
        ed.kill_to_start();
        assert_eq!(ed.lines[0], "  日本語 ✨ ");
        ed.move_right();
        ed.move_right(); // before "日本語"
        ed.kill_to_end();
        assert_eq!(ed.lines[0], "  ");

        // Multi-line UTF-8 insertion
        ed.insert_str("東京\n🚀 launch");
        assert_eq!(ed.lines, vec!["  東京", "🚀 launch"]);
        assert_eq!(ed.row, 1);
        assert_eq!(ed.col, 8);
    }

    #[test]
    fn smart_markdown_list_continuation_and_undo_redo() {
        let mut ed = MarkdownEditor::open("notes/list.md", "Lists", "- first");
        ed.move_end();
        ed.newline();
        assert_eq!(ed.lines, vec!["- first", "- "]);
        assert_eq!(ed.row, 1);
        assert_eq!(ed.col, 2);

        // Pressing Enter on an empty bullet clears it instead of adding another bullet
        ed.newline();
        assert_eq!(ed.lines, vec!["- first", ""]);
        assert_eq!(ed.row, 1);
        assert_eq!(ed.col, 0);

        // Checkbox continuation resets `[x]` to `[ ]` and preserves indentation
        ed.insert_str("  - [x] done");
        ed.newline();
        assert_eq!(ed.lines, vec!["- first", "  - [x] done", "  - [ ] "]);
        assert_eq!(ed.row, 2);
        assert_eq!(ed.col, 8);

        // Empty checkbox line clears on Enter
        ed.newline();
        assert_eq!(ed.lines, vec!["- first", "  - [x] done", ""]);
        assert_eq!(ed.col, 0);

        // Numbered list increments 1. -> 2.
        ed.insert_str("1. alpha");
        ed.newline();
        assert_eq!(ed.lines[2], "1. alpha");
        assert_eq!(ed.lines[3], "2. ");
        assert_eq!(ed.col, 3);

        // Indented plain text preserves indentation
        ed.newline(); // clears "2. "
        ed.insert_str("    indented");
        ed.newline();
        assert_eq!(ed.lines[3], "    indented");
        assert_eq!(ed.lines[4], "    ");
        assert_eq!(ed.col, 4);

        // Undo & redo round-trip cleanly
        let snapshot = ed.lines.clone();
        assert!(ed.undo());
        assert_eq!(ed.lines.len(), 4);
        assert!(ed.redo());
        assert_eq!(ed.lines, snapshot);

        // Undo all the way back to initial state
        while ed.undo() {}
        assert_eq!(ed.lines, vec!["- first"]);
        assert!(!ed.undo());
    }

    #[test]
    fn wikilink_autocomplete_ranks_current_scope_first_and_inserts_cleanly() {
        let cands = sample_candidates();
        let mut ed = MarkdownEditor::open("scify/legibility/note.md", "Legibility", "See ");
        ed.move_end();

        // Typing `[[` triggers autocomplete with current-scope items ranked first
        ed.handle_key(key(KeyCode::Char('[')), &cands, 20);
        assert!(!ed.autocomplete_active);
        ed.handle_key(key(KeyCode::Char('[')), &cands, 20);
        assert!(ed.autocomplete_active);
        assert_eq!(ed.suggestions.len(), 4);
        // First two must be in_current_scope, with source boosted before note
        assert!(ed.suggestions[0].in_current_scope);
        assert!(ed.suggestions[0].is_source);
        assert_eq!(
            ed.suggestions[0].insert_target,
            "ortiz-2025-legible-sensor-placement"
        );
        assert!(ed.suggestions[1].in_current_scope);
        assert_eq!(
            ed.suggestions[1].insert_target,
            "scify/legibility/eval-harness"
        );
        assert!(!ed.suggestions[2].in_current_scope);

        // Filtering with "ortiz" keeps current-scope Ortiz paper #1 ahead of global Ortiz matches
        for ch in "ortiz".chars() {
            ed.handle_key(key(KeyCode::Char(ch)), &cands, 20);
        }
        assert_eq!(ed.autocomplete_query, "ortiz");
        assert_eq!(ed.suggestions.len(), 3);
        assert_eq!(
            ed.suggestions[0].insert_target,
            "ortiz-2025-legible-sensor-placement"
        );

        // Navigate down/up wraps cleanly
        ed.handle_key(key(KeyCode::Down), &cands, 20);
        assert_eq!(ed.suggestion_idx, 1);
        ed.handle_key(key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL), &cands, 20);
        assert_eq!(ed.suggestion_idx, 0);

        // Accept with Tab -> inserts `[[slug]]`
        ed.handle_key(key(KeyCode::Tab), &cands, 20);
        assert!(!ed.autocomplete_active);
        assert_eq!(ed.lines[0], "See [[ortiz-2025-legible-sensor-placement]]");

        // Accept with Alt-Enter -> inserts `[[slug|Title]]` and consumes existing trailing `]]`
        ed.insert_str(" and [[ortiz]] end");
        // Move cursor right after "ortiz" (before "]] end")
        ed.col = char_len("See [[ortiz-2025-legible-sensor-placement]] and [[ortiz");
        ed.refresh_autocomplete(&cands);
        assert!(ed.autocomplete_active);
        ed.handle_key(key_mod(KeyCode::Enter, KeyModifiers::ALT), &cands, 20);
        assert!(!ed.autocomplete_active);
        assert_eq!(
            ed.lines[0],
            "See [[ortiz-2025-legible-sensor-placement]] and [[ortiz-2025-legible-sensor-placement|Legible Sensor Placement]] end"
        );

        // Typing `|` closes autocomplete so freeform alias text works cleanly
        ed.move_end();
        for ch in " [[ortiz".chars() {
            ed.handle_key(key(KeyCode::Char(ch)), &cands, 20);
        }
        assert!(ed.autocomplete_active);
        ed.handle_key(key(KeyCode::Char('|')), &cands, 20);
        assert!(!ed.autocomplete_active);

        // Esc dismisses active autocomplete first, then requests close when inactive
        ed.handle_key(key(KeyCode::Backspace), &cands, 20);
        assert!(ed.autocomplete_active);
        assert_eq!(ed.handle_key(key(KeyCode::Esc), &cands, 20), EditorAction::None);
        assert!(!ed.autocomplete_active);
        assert_eq!(
            ed.handle_key(key(KeyCode::Esc), &cands, 20),
            EditorAction::RequestClose
        );

        // Ctrl-S saves, Ctrl-] triggers CiteFromRefPane
        assert_eq!(
            ed.handle_key(key_mod(KeyCode::Char('s'), KeyModifiers::CONTROL), &cands, 20),
            EditorAction::Save
        );
        assert_eq!(
            ed.handle_key(key_mod(KeyCode::Char(']'), KeyModifiers::CONTROL), &cands, 20),
            EditorAction::CiteFromRefPane
        );
    }

    #[test]
    fn insert_citation_from_reference_pane() {
        let mut ed = MarkdownEditor::open("kb/note.md", "Note", "Findings:  confirm.");
        ed.col = 10; // right after "Findings: "
        ed.insert_citation("ortiz-2025-legible-sensor-placement", None);
        assert_eq!(
            ed.lines[0],
            "Findings: [[ortiz-2025-legible-sensor-placement]] confirm."
        );
        assert!(ed.dirty);

        ed.insert_str(" and ");
        ed.insert_citation("scify/legibility/eval-harness", Some("Eval Harness"));
        assert_eq!(
            ed.lines[0],
            "Findings: [[ortiz-2025-legible-sensor-placement]] and [[scify/legibility/eval-harness|Eval Harness]] confirm."
        );

        // Undo reverts citation cleanly
        assert!(ed.undo());
        assert_eq!(
            ed.lines[0],
            "Findings: [[ortiz-2025-legible-sensor-placement]] and  confirm."
        );
    }

    #[test]
    fn renders_cleanly_with_autocomplete_popup_at_normal_and_tiny_sizes() {
        let cands = sample_candidates();
        let content = "\
# Legibility Study

> Key insight from [[ortiz-2025-legible-sensor-placement]]

- [x] Collect `sensor_grid` baseline
- [ ] Draft summary with [[ort

```rust
fn score(x: f64) -> f64 { x * 2.0 }
```
Line 11
Line 12
Line 13
Line 14
Line 15
Line 16
Line 17
Line 18
Line 19
Line 20
Line 21
Line 22
Line 23
Line 24
";
        let mut ed = MarkdownEditor::open("scify/legibility/study.md", "Legibility Study", content);
        ed.row = 5; // "- [ ] Draft summary with [[ort"
        ed.move_end();
        ed.dirty = true;
        ed.refresh_autocomplete(&cands);
        assert!(ed.autocomplete_active);

        let dark = Theme::dark();
        let light = Theme::light();

        // 80x24 normal terminal with popup below cursor
        let mut term80 = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term80
            .draw(|f| ed.render(f, f.area(), true, &dark))
            .unwrap();
        let out80 = buffer_to_string(term80.backend().buffer());
        assert!(out80.contains("EDITING"));
        assert!(out80.contains("unsaved"));
        assert!(out80.contains("Link source or note"));
        assert!(out80.contains("★"));
        assert!(out80.contains("[arXiv]"));
        assert!(out80.contains("Legible Sensor Placement"));

        // 120x30 wide terminal with light theme
        let mut term120 = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term120
            .draw(|f| ed.render(f, f.area(), true, &light))
            .unwrap();
        let out120 = buffer_to_string(term120.backend().buffer());
        assert!(out120.contains("Legibility Study"));
        assert!(out120.contains("Legible Sensor Placement"));

        // Cursor near bottom triggers popup ABOVE cursor cleanly
        ed.row = ed.lines.len() - 1;
        ed.insert_str("[[ort");
        ed.refresh_autocomplete(&cands);
        term80
            .draw(|f| ed.render(f, f.area(), true, &dark))
            .unwrap();
        let out_above = buffer_to_string(term80.backend().buffer());
        assert!(out_above.contains("Legible Sensor Placement"));

        // Tiny 10x3 terminal — zero panics!
        let mut term_tiny = Terminal::new(TestBackend::new(10, 3)).unwrap();
        term_tiny
            .draw(|f| ed.render(f, f.area(), true, &dark))
            .unwrap();

        // Ultra-tiny 3x1 and 0x0 areas — guard returns safely with zero panics!
        let mut term_micro = Terminal::new(TestBackend::new(3, 1)).unwrap();
        term_micro
            .draw(|f| ed.render(f, f.area(), true, &dark))
            .unwrap();
        term_micro
            .draw(|f| ed.render(f, Rect::new(0, 0, 0, 0), false, &dark))
            .unwrap();
    }

    #[test]
    fn word_level_undo_coalescing_and_single_undo_paste_and_wheel_scroll() {
        let mut ed = MarkdownEditor::open("notes/coalesce.md", "Coalesce", "");
        for ch in "hello".chars() {
            ed.insert_char(ch);
        }
        ed.insert_char(' ');
        for ch in "world".chars() {
            ed.insert_char(ch);
        }
        assert_eq!(ed.lines[0], "hello world");

        // 1 undo reverts the entire word "world"
        assert!(ed.undo());
        assert_eq!(ed.lines[0], "hello ");
        // Next undo reverts the space
        assert!(ed.undo());
        assert_eq!(ed.lines[0], "hello");
        // Next undo reverts the entire word "hello"
        assert!(ed.undo());
        assert_eq!(ed.lines[0], "");

        // Literal multi-line paste with bullets pushes ONE undo step and never doubles bullets
        ed.insert_str("line 1\n- line 2\n- line 3");
        assert_eq!(ed.lines, vec!["line 1", "- line 2", "- line 3"]);
        assert!(ed.undo());
        assert_eq!(ed.lines, vec![""]);

        // Wheel scrolling sets follow_cursor = false and render() must NOT snap scroll back
        let big = (0..40).map(|i| format!("Row {i}")).collect::<Vec<_>>().join("\n");
        let mut long_ed = MarkdownEditor::open("notes/long.md", "Long", &big);
        long_ed.scroll = 15;
        long_ed.follow_cursor = false;
        let mut term = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let dark = Theme::dark();
        term.draw(|f| long_ed.render(f, f.area(), true, &dark)).unwrap();
        assert_eq!(long_ed.scroll, 15, "render must preserve manual wheel scroll");
    }
}
