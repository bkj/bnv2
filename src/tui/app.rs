//! Headless-testable TUI controller (`App`), responsive layout engine, conflict-free
//! keybinding & mouse dispatcher, inline zero-modal Inspector editor, and background worker loop.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{NaiveDate, TimeDelta};
use crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use similar::TextDiff;

use crate::bridge::{Bridge, KbTarget};
use crate::error::{BnError, Result};
use crate::kb::fetch::UreqClient;
use crate::kb::index::KbIndex;
use crate::kb::model::{
    DocStatus, KbEntry, PLAIN_NOTE_MARK, ReadingStatus, Source, SourceKind, normalize_topic,
    topic_matches_scope,
};
use crate::kb::vault::{DocMetaPatch, KbFilter, OpenTarget, SourceMetaPatch, Vault, VaultLookup};
use crate::tasks::capture;
use crate::tasks::dates;
use crate::tasks::history::Commit;
use crate::tasks::model::{
    AttachmentKind, COLORS, Item, Priority, State, check_url, clean_kb_ref, clean_line,
    clean_tags_str, dedup_strings, fold, slugify,
};
use crate::tasks::notebook::{AddParams, PatchField, UpdatePatch};
use crate::tasks::repeat;
use crate::tasks::snapshot::{Bucket, ItemView, Snapshot};
use crate::tui::editor::{EditorAction, LinkCandidate, MarkdownEditor};
use crate::tui::help;
use crate::tui::sound::{SoundEngine, SoundKind};
use crate::tui::state::{
    BgEvent, BgJob, CaptureKind, CaptureState, CompletionItem, ConfirmAction,
    ConnectionTarget, DropdownOption, DropdownTone, Focus, HistoryPlaneFilter, HitTarget,
    InputMode, InspectorDraft, InspectorDropdown, InspectorState, KbInspectorDraft, KbLens,
    KbMetaField, KbScopeFilter, KbState, LayoutRegions, LayoutTier, NowRow, PinnedPane,
    ScopeRow, SplitState, TaskField, TaskInspectorDraft, TasksState, TasksView, Toast,
    ToastLevel, TreeCell, Workspace,
};
use crate::tui::theme::Theme;
use crate::tui::views;

/// Request for the outer terminal runner (`mod.rs`) to suspend raw mode and invoke `$EDITOR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalEditorRequest {
    /// Edit a Plane 1 item's description (`body`) via a temporary Markdown buffer.
    TaskDescription {
        item_id: String,
        item_title: String,
        initial_content: String,
    },
    /// Edit a Plane 2 KB Markdown document or source notes safely via a temporary copy.
    KbMarkdown {
        kb_rel_path: String,
        abs_path: PathBuf,
        original_raw: String,
    },
}

/// Result produced by the outer terminal runner (`mod.rs`) after `$EDITOR` exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalEditorResult {
    /// Editor exited with non-zero status (user aborted).
    Cancelled,
    /// Editor exited 0 and produced updated text (with optional preserved temp path for recovery).
    Edited {
        content: String,
        temp_path: Option<PathBuf>,
    },
    /// Failed to create temp file or spawn the editor process.
    Failed(String),
}

/// Complete Two-Plane TUI state machine.
pub struct App {
    bridge: Bridge,
    snap: Snapshot,
    template_names: Vec<String>,
    last_cache_version: u64,
    last_kb_generation: u64,
    kb_all_entries: Vec<KbEntry>,
    kb_entry_by_path: HashMap<String, usize>,
    kb_lookup_cache: Option<VaultLookup>,
    kb_search_index: Option<KbIndex>,

    workspace: Workspace,
    tasks: TasksState,
    kb: KbState,

    focus: Focus,
    tasks_saved_focus: Focus,
    kb_saved_focus: Focus,

    input_mode: InputMode,
    capture: CaptureState,
    completion_tab_engaged: bool,

    search_prev_query: String,
    search_prev_task_id: Option<String>,
    search_prev_kb_path: Option<String>,

    inspector: InspectorState,
    board_inspector_open: bool,

    editor: Option<MarkdownEditor>,
    task_editor: Option<MarkdownEditor>,
    link_candidates: Vec<LinkCandidate>,
    split: SplitState,
    pinned_entry_cache: Option<(KbEntry, Option<String>)>,
    pinned_sources_cache: Vec<Source>,
    pinned_tasks_cache: Vec<ItemView>,

    theme: Theme,
    toast: Option<Toast>,
    regions: LayoutRegions,
    last_area: Rect,
    show_legend: bool,
    sound: SoundEngine,
    pending_sound: Option<SoundKind>,

    should_quit: bool,
    pending_quit_after_discard: bool,
    pending_editor: Option<ExternalEditorRequest>,
    pending_open: Option<OpenTarget>,

    bg_tx: Sender<BgEvent>,
    bg_rx: Receiver<BgEvent>,
    bg_job: Option<BgJob>,
    spinner_tick: usize,
    last_sync_poll: Instant,

    last_click: Option<(Instant, u16, u16, HitTarget)>,
}

impl App {
    /// Construct a new `App` around an already-opened [`Bridge`].
    pub fn new(bridge: Bridge) -> Result<Self> {
        let snap = bridge.notebook().snapshot()?;
        let template_names = bridge.notebook().template_names().unwrap_or_default();
        let last_cache_version = bridge.notebook().cache_version().unwrap_or(0);
        let kb_search_index = KbIndex::open(&bridge.vault().db_path()).ok();
        let (bg_tx, bg_rx) = mpsc::channel();

        let mut inspector = InspectorState {
            visible: true,
            ..InspectorState::default()
        };
        inspector.scroll = 0;

        let mut tasks = TasksState::default();
        tasks.cal_date = snap.today();

        let mut app = Self {
            bridge,
            snap,
            template_names,
            last_cache_version,
            last_kb_generation: 0,
            kb_all_entries: Vec::new(),
            kb_entry_by_path: HashMap::new(),
            kb_lookup_cache: None,
            kb_search_index,
            workspace: Workspace::Tasks,
            tasks,
            kb: KbState::new(),
            focus: Focus::Main,
            tasks_saved_focus: Focus::Main,
            kb_saved_focus: Focus::KbEntries,
            input_mode: InputMode::Normal,
            capture: CaptureState::default(),
            completion_tab_engaged: false,
            search_prev_query: String::new(),
            search_prev_task_id: None,
            search_prev_kb_path: None,
            inspector,
            board_inspector_open: false,
            editor: None,
            task_editor: None,
            link_candidates: Vec::new(),
            split: SplitState::default(),
            pinned_entry_cache: None,
            pinned_sources_cache: Vec::new(),
            pinned_tasks_cache: Vec::new(),
            theme: Theme::from_env(),
            toast: None,
            regions: LayoutRegions::default(),
            last_area: Rect::new(0, 0, 120, 30),
            show_legend: false,
            sound: SoundEngine::silent(),
            pending_sound: None,
            should_quit: false,
            pending_quit_after_discard: false,
            pending_editor: None,
            pending_open: None,
            bg_tx,
            bg_rx,
            bg_job: None,
            spinner_tick: 0,
            last_sync_poll: Instant::now(),
            last_click: None,
        };

        app.refresh_all()?;
        Ok(app)
    }

    /// Open an existing notebook and KB vault at `home` and initialize the TUI state machine.
    pub fn open(home: PathBuf, actor: Option<String>) -> Result<Self> {
        let bridge = Bridge::open(home, actor)?;
        Self::new(bridge)
    }

    // =========================================================================
    // Public Getters & Lifecycle Hooks
    // =========================================================================

    pub fn is_legend_open(&self) -> bool {
        self.show_legend
    }

    pub fn enable_live_sound(&mut self) {
        self.sound = SoundEngine::live();
    }

    pub fn is_sound_enabled(&self) -> bool {
        self.sound.is_enabled()
    }

    pub fn toggle_sound(&mut self) {
        let on = self.sound.toggle();
        if on {
            self.pending_sound = Some(SoundKind::Tap);
            self.set_toast("Sound ON (M to mute)", ToastLevel::Info);
        } else {
            self.pending_sound = None;
            self.set_toast("Sound muted (M to unmute)", ToastLevel::Info);
        }
    }

    pub fn is_editing_task_description(&self) -> bool {
        self.focus == Focus::TaskDescEditor && self.task_editor.is_some()
    }

    pub fn task_editor(&self) -> Option<&MarkdownEditor> {
        self.task_editor.as_ref()
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    pub fn workspace(&self) -> Workspace {
        self.workspace
    }

    pub fn tasks_view(&self) -> TasksView {
        self.tasks.view
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    pub fn input_mode(&self) -> &InputMode {
        &self.input_mode
    }

    pub fn selected_task_id(&self) -> Option<&str> {
        self.tasks.selected_id.as_deref()
    }

    pub fn selected_kb_path(&self) -> Option<&str> {
        self.kb.selected_path.as_deref()
    }

    pub fn toast(&self) -> Option<&Toast> {
        self.toast.as_ref()
    }

    pub fn tasks_state(&self) -> &TasksState {
        &self.tasks
    }

    pub fn kb_state(&self) -> &KbState {
        &self.kb
    }

    pub fn inspector_state(&self) -> &InspectorState {
        &self.inspector
    }

    pub fn capture_state(&self) -> &CaptureState {
        &self.capture
    }

    pub fn is_editing_markdown(&self) -> bool {
        self.editor.is_some()
    }

    pub fn editor(&self) -> Option<&MarkdownEditor> {
        self.editor.as_ref()
    }

    pub fn split_state(&self) -> &SplitState {
        &self.split
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snap
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn bridge(&self) -> &Bridge {
        &self.bridge
    }

    pub fn bridge_mut(&mut self) -> &mut Bridge {
        &mut self.bridge
    }

    pub fn take_pending_editor(&mut self) -> Option<ExternalEditorRequest> {
        self.pending_editor.take()
    }

    pub fn take_pending_open(&mut self) -> Option<OpenTarget> {
        self.pending_open.take()
    }

    pub fn has_pending_side_effect(&self) -> bool {
        self.pending_editor.is_some() || self.pending_open.is_some()
    }

    /// Complete an `$EDITOR` session suspended via [`App::take_pending_editor`].
    pub fn finish_external_editor(
        &mut self,
        req: ExternalEditorRequest,
        outcome: ExternalEditorResult,
    ) {
        match req {
            ExternalEditorRequest::TaskDescription {
                item_id,
                item_title,
                initial_content,
            } => match outcome {
                ExternalEditorResult::Cancelled => {
                    self.set_toast("Editor cancelled", ToastLevel::Info);
                }
                ExternalEditorResult::Failed(msg) => {
                    self.set_toast(msg, ToastLevel::Error);
                }
                ExternalEditorResult::Edited { content, temp_path } => {
                    if content == initial_content {
                        if let Some(p) = temp_path {
                            let _ = fs::remove_file(p);
                        }
                        self.set_toast("Description unchanged", ToastLevel::Info);
                        return;
                    }
                    match self.bridge.notebook().replace_text(
                        &item_id,
                        &initial_content,
                        &content,
                        false,
                    ) {
                        Ok(_) => {
                            if let Some(p) = temp_path {
                                let _ = fs::remove_file(p);
                            }
                            if let Err(e) = self.refresh_all() {
                                self.set_toast(
                                    format!("Saved description, but refresh failed: {e}"),
                                    ToastLevel::Error,
                                );
                                return;
                            }
                            self.set_toast(
                                format!("Updated description on “{item_title}”"),
                                ToastLevel::Ok,
                            );
                        }
                        Err(e) => {
                            let msg = match temp_path {
                                Some(p) => {
                                    format!("Save failed: {e} — draft kept at {}", p.display())
                                }
                                None => format!("Save failed: {e}"),
                            };
                            self.set_toast(msg, ToastLevel::Error);
                        }
                    }
                }
            },
            ExternalEditorRequest::KbMarkdown {
                kb_rel_path,
                original_raw,
                ..
            } => match outcome {
                ExternalEditorResult::Cancelled => {
                    self.set_toast("Editor cancelled", ToastLevel::Info);
                }
                ExternalEditorResult::Failed(msg) => {
                    self.set_toast(msg, ToastLevel::Error);
                }
                ExternalEditorResult::Edited { content, temp_path } => {
                    if content == original_raw {
                        if let Some(p) = temp_path {
                            let _ = fs::remove_file(p);
                        }
                        self.set_toast("Unchanged", ToastLevel::Info);
                        return;
                    }
                    match self.bridge.vault_mut().replace_entry_file_checked(
                        &kb_rel_path,
                        Some(&original_raw),
                        &content,
                    ) {
                        Ok(_) => {
                            if let Some(p) = temp_path {
                                let _ = fs::remove_file(p);
                            }
                            if let Err(e) = self.bridge.vault_mut().sync_index() {
                                self.set_toast(
                                    format!("Saved {kb_rel_path}, but index sync failed: {e}"),
                                    ToastLevel::Error,
                                );
                                return;
                            }
                            if let Err(e) = self.refresh_all() {
                                self.set_toast(
                                    format!("Saved {kb_rel_path}, but refresh failed: {e}"),
                                    ToastLevel::Error,
                                );
                                return;
                            }
                            self.set_toast(format!("Saved {kb_rel_path}"), ToastLevel::Ok);
                        }
                        Err(e) => {
                            // Preserve temp file on parse / conflict / commit error so the user
                            // never loses edits!
                            let msg = match temp_path {
                                Some(p) => {
                                    format!("Save failed: {e} — draft kept at {}", p.display())
                                }
                                None => format!("Save failed: {e}"),
                            };
                            self.set_toast(msg, ToastLevel::Error);
                        }
                    }
                }
            },
        }
    }

    /// Process a single completed background worker event safely without clobbering active edits.
    pub fn handle_bg_event(&mut self, ev: BgEvent) {
        match ev {
            BgEvent::SourceFetchFinished { input, result } => {
                self.bg_job = None;
                match result {
                    Ok(outcome) => {
                        let user_idle = !self.focus.is_any_task_edit()
                            && !self.focus.is_inspector()
                            && self.editor.is_none()
                            && self.task_editor.is_none()
                            && self.input_mode == InputMode::Normal;
                        if user_idle {
                            self.kb.selected_path = Some(outcome.source.path.clone());
                        }
                        let _ = self.refresh_all();
                        if let Some(warn) = outcome.warning {
                            self.set_toast(
                                format!("Added “{}” ({warn})", outcome.source.title),
                                ToastLevel::Warn,
                            );
                        } else if outcome.deduplicated {
                            self.set_toast(
                                format!("Merged into existing “{}”", outcome.source.title),
                                ToastLevel::Info,
                            );
                        } else {
                            self.set_toast(
                                format!("Added “{}”", outcome.source.title),
                                ToastLevel::Ok,
                            );
                        }
                    }
                    Err(e) => {
                        self.set_toast(
                            format!("Source fetch failed ({input}): {e}"),
                            ToastLevel::Error,
                        );
                    }
                }
            }
            BgEvent::IndexRebuilt {
                count,
                re_extracted,
            } => {
                self.bg_job = None;
                self.kb_search_index = KbIndex::open(&self.bridge.vault().db_path()).ok();
                let _ = self.refresh_all();
                let msg = if re_extracted {
                    format!("Re-extracted & indexed {count} KB entries")
                } else {
                    format!("Indexed {count} KB entries")
                };
                self.set_toast(msg, ToastLevel::Ok);
            }
        }
    }

    /// Poll external disk/SQLite changes and midnight date rollovers when no edit is active.
    pub fn poll_external_changes(&mut self) {
        let safe_to_poll = self.input_mode == InputMode::Normal
            && !self.focus.is_any_task_edit()
            && !self.focus.is_inspector()
            && self.editor.is_none()
            && self.task_editor.is_none()
            && self.bg_job.is_none();
        if !safe_to_poll {
            return;
        }

        self.last_sync_poll = Instant::now();
        let mut reloaded_tasks = false;
        let date_rolled_over = self.bridge.notebook().now().date_naive() != self.snap.today();
        let cache_changed = self
            .bridge
            .notebook()
            .cache_version()
            .is_ok_and(|ver| ver != self.last_cache_version);
        if date_rolled_over || cache_changed {
            let _ = self.refresh_tasks();
            reloaded_tasks = true;
        }

        if let Ok(kb_gen) = self.bridge.vault_mut().index_generation() {
            if kb_gen != self.last_kb_generation {
                self.last_kb_generation = kb_gen;
                let _ = self.refresh_kb();
            } else if reloaded_tasks {
                self.refilter_kb_from_cache();
            }
        }
    }

    /// Periodic 80ms tick: animates background spinner, drains completed `BgEvent`s,
    /// expires stale toasts, and polls external disk edits & date rollovers every ~500ms.
    pub fn tick(&mut self) {
        if self.bg_job.is_some() {
            self.spinner_tick = self.spinner_tick.wrapping_add(1);
        }

        while let Ok(ev) = self.bg_rx.try_recv() {
            self.handle_bg_event(ev);
        }

        if let Some(ref t) = self.toast {
            if t.created.elapsed() >= Duration::from_secs(4) {
                self.toast = None;
            }
        }

        if self.last_sync_poll.elapsed() >= Duration::from_millis(500) {
            self.poll_external_changes();
        }
    }

    /// Reload both Plane 1 (`Snapshot` + History if active) and Plane 2 (`Vault` scopes, entries, preview).
    pub fn refresh_all(&mut self) -> Result<()> {
        self.refresh_tasks()?;
        self.refresh_kb()?;
        Ok(())
    }

    fn refresh_tasks(&mut self) -> Result<()> {
        self.snap = self.bridge.notebook().snapshot()?;
        self.template_names = self.bridge.notebook().template_names().unwrap_or_default();
        self.last_cache_version = self.bridge.notebook().cache_version().unwrap_or(0);

        // Clear zoom_root if the hoisted item was deleted.
        if let Some(ref zr) = self.tasks.zoom_root {
            if self.snap.get(zr).is_none() {
                self.tasks.zoom_root = None;
            }
        }

        self.ensure_valid_task_selection();

        if self.tasks.view == TasksView::History {
            self.reload_history();
        }
        if matches!(self.split.pinned, Some(PinnedPane::Tasks { .. })) {
            self.refresh_pinned_caches();
        }
        Ok(())
    }

    fn ensure_valid_task_selection(&mut self) {
        match self.tasks.view {
            TasksView::Tree => {
                let rows = views::tree::build_tree_rows(&self.snap, &self.tasks);
                let valid = self
                    .tasks
                    .selected_id
                    .as_deref()
                    .is_some_and(|id| rows.iter().any(|r| r.id == id));
                if !valid {
                    self.tasks.selected_id = rows.first().map(|r| r.id.clone());
                }
            }
            TasksView::Now => {
                let rows = views::now::build_now_rows(&self.snap, &self.tasks);
                let item_ids: Vec<&str> = rows
                    .iter()
                    .filter_map(|r| match r {
                        NowRow::Item { id, .. } => Some(id.as_str()),
                        NowRow::Header { .. } => None,
                    })
                    .collect();
                let valid = self
                    .tasks
                    .selected_id
                    .as_deref()
                    .is_some_and(|id| item_ids.contains(&id));
                if !valid {
                    self.tasks.selected_id = item_ids.first().map(|s| (*s).to_string());
                }
            }
            TasksView::Calendar => {
                self.sync_calendar_selected_id_preserving();
            }
            TasksView::Board => {
                self.sync_board_selected_id_preserving();
            }
            TasksView::History => {}
        }
    }

    fn sync_calendar_selected_id(&mut self) {
        let entries =
            views::calendar::day_entries_for(&self.snap, &self.tasks, self.tasks.cal_date);
        if entries.is_empty() {
            self.tasks.cal_agenda_idx = 0;
            self.tasks.selected_id = None;
        } else {
            if self.tasks.cal_agenda_idx >= entries.len() {
                self.tasks.cal_agenda_idx = entries.len() - 1;
            }
            self.tasks.selected_id = entries.get(self.tasks.cal_agenda_idx).map(|e| e.id.clone());
        }
    }

    fn sync_calendar_selected_id_preserving(&mut self) {
        let entries =
            views::calendar::day_entries_for(&self.snap, &self.tasks, self.tasks.cal_date);
        if let Some(ref target_id) = self.tasks.selected_id {
            if let Some(pos) = entries.iter().position(|e| &e.id == target_id) {
                self.tasks.cal_agenda_idx = pos;
                return;
            }
        }
        self.sync_calendar_selected_id();
    }

    fn sync_board_selected_id(&mut self) {
        let cols = views::board::board_columns(&self.snap, &self.tasks);
        if cols.is_empty() {
            self.tasks.board_col = 0;
            self.tasks.board_row = 0;
            self.tasks.selected_id = None;
            return;
        }
        if self.tasks.board_col >= cols.len() {
            self.tasks.board_col = cols.len() - 1;
        }
        let col_len = cols[self.tasks.board_col].1.len();
        if col_len == 0 {
            self.tasks.board_row = 0;
            self.tasks.selected_id = None;
        } else {
            if self.tasks.board_row >= col_len {
                self.tasks.board_row = col_len - 1;
            }
            self.tasks.selected_id = cols[self.tasks.board_col]
                .1
                .get(self.tasks.board_row)
                .map(|item| item.id.clone());
        }
    }

    fn sync_board_selected_id_preserving(&mut self) {
        let cols = views::board::board_columns(&self.snap, &self.tasks);
        if cols.is_empty() {
            self.tasks.board_col = 0;
            self.tasks.board_row = 0;
            self.tasks.selected_id = None;
            return;
        }
        if let Some(ref target_id) = self.tasks.selected_id {
            for (ci, (_, items)) in cols.iter().enumerate() {
                if let Some(ri) = items.iter().position(|i| &i.id == target_id) {
                    self.tasks.board_col = ci;
                    self.tasks.board_row = ri;
                    if self.tasks.board_col < self.tasks.board_col_offset {
                        self.tasks.board_col_offset = self.tasks.board_col;
                    } else if self.tasks.board_col >= self.tasks.board_col_offset + 2 {
                        self.tasks.board_col_offset = self.tasks.board_col.saturating_sub(1);
                    }
                    return;
                }
            }
        }
        self.sync_board_selected_id();
    }

    fn refresh_kb(&mut self) -> Result<()> {
        let kb_gen = self.bridge.vault_mut().index_generation()?;
        self.last_kb_generation = kb_gen;
        let lookup = self.bridge.vault_mut().build_lookup()?;
        let scopes = lookup.scopes().to_vec();
        let all_entries = self.bridge.vault_mut().list_entries(&KbFilter::default())?;

        self.kb_entry_by_path.clear();
        for (idx, e) in all_entries.iter().enumerate() {
            self.kb_entry_by_path.insert(e.path().to_string(), idx);
        }
        self.kb_all_entries = all_entries;
        self.kb_lookup_cache = Some(lookup);
        self.kb.scopes = scopes;
        if self.kb_search_index.is_none() {
            self.kb_search_index = KbIndex::open(&self.bridge.vault().db_path()).ok();
        }

        self.refilter_kb_from_cache();
        if self.editor.is_some() {
            self.rebuild_link_candidates(None);
        }
        if self.split.pinned.is_some() {
            self.refresh_pinned_caches();
        }
        Ok(())
    }

    /// Recompute KB lens/scope filtering, task counts, and search hits strictly in memory + SQLite
    /// without re-walking `kb/` or re-parsing YAML files on disk.
    fn refilter_kb_from_cache(&mut self) {
        let task_counts = compute_kb_task_counts(&self.snap, &self.kb_all_entries);

        let all_count = self.kb_all_entries.len();
        let mut active_count = 0usize;
        let mut sources_count = 0usize;
        let mut unread_count = 0usize;
        for entry in &self.kb_all_entries {
            if is_active_work_entry(entry, &task_counts) {
                active_count += 1;
            }
            if let KbEntry::Source(s) = entry {
                sources_count += 1;
                if is_unread_or_inbox_source(s) {
                    unread_count += 1;
                }
            }
        }

        self.kb.task_counts = task_counts;
        self.kb.scope_rows = views::kb::build_scope_rows(
            &self.kb.scopes,
            &self.kb.folded_scopes,
            (all_count, active_count, sources_count, unread_count),
        );

        // Keep `scope_idx` aligned with the active scope or lens if possible.
        if let Some(ref sc) = self.kb.selected_scope {
            if let Some(pos) = self.kb.scope_rows.iter().position(
                |r| matches!(r, ScopeRow::Scope { scope, .. } if scope == sc),
            ) {
                self.kb.scope_idx = pos;
            }
        } else if let Some(pos) = self.kb.scope_rows.iter().position(
            |r| matches!(r, ScopeRow::Lens { lens, .. } if *lens == self.kb.lens),
        ) {
            self.kb.scope_idx = pos;
        }
        if self.kb.scope_idx >= self.kb.scope_rows.len() {
            self.kb.scope_idx = 0;
        }

        // Filter entries for the active scope or virtual lens.
        let filtered_entries: Vec<KbEntry> = if let Some(ref sc) = self.kb.selected_scope {
            let norm_sc = normalize_topic(sc);
            self.kb_all_entries
                .iter()
                .filter(|e| {
                    let in_scope = e.topics().iter().any(|t| topic_matches_scope(t, &norm_sc))
                        || matches!(e, KbEntry::Doc(d) if !d.scope.is_empty() && topic_matches_scope(&d.scope, &norm_sc));
                    if !in_scope {
                        return false;
                    }
                    match self.kb.scope_filter {
                        KbScopeFilter::All => true,
                        KbScopeFilter::Active => is_active_work_entry(e, &self.kb.task_counts),
                        KbScopeFilter::Sources => e.is_source(),
                        KbScopeFilter::Notes => !e.is_source(),
                    }
                })
                .cloned()
                .collect()
        } else {
            match self.kb.lens {
                KbLens::All => self.kb_all_entries.clone(),
                KbLens::Active => self
                    .kb_all_entries
                    .iter()
                    .filter(|e| is_active_work_entry(e, &self.kb.task_counts))
                    .cloned()
                    .collect(),
                KbLens::Sources => self
                    .kb_all_entries
                    .iter()
                    .filter(|e| e.is_source())
                    .cloned()
                    .collect(),
                KbLens::Unread => self
                    .kb_all_entries
                    .iter()
                    .filter(|e| matches!(e, KbEntry::Source(s) if is_unread_or_inbox_source(s)))
                    .cloned()
                    .collect(),
            }
        };
        self.kb.entries = filtered_entries;

        self.refresh_kb_search_only();
    }

    /// Execute FTS5 search strictly against the already-synced SQLite index, applying active
    /// lens/scope eligibility BEFORE truncating results — zero disk walks per keystroke!
    fn refresh_kb_search_only(&mut self) {
        if !self.kb.search_query.trim().is_empty() {
            let entry_type_opt = if self.kb.selected_scope.is_some() {
                match self.kb.scope_filter {
                    KbScopeFilter::Sources => Some("source"),
                    KbScopeFilter::Notes | KbScopeFilter::Active => Some("doc"),
                    KbScopeFilter::All => None,
                }
            } else {
                match self.kb.lens {
                    KbLens::Sources | KbLens::Unread => Some("source"),
                    KbLens::Active => Some("doc"),
                    KbLens::All => None,
                }
            };

            let raw_hits = if let Some(ref idx) = self.kb_search_index {
                match idx.search(
                    &self.kb.search_query,
                    self.kb.selected_scope.as_deref(),
                    entry_type_opt,
                    self.kb.include_full_text,
                    usize::MAX,
                ) {
                    Ok(h) => h,
                    Err(_) => {
                        self.kb_search_index =
                            KbIndex::open(&self.bridge.vault().db_path()).ok();
                        self.kb_search_index
                            .as_ref()
                            .and_then(|i| {
                                i.search(
                                    &self.kb.search_query,
                                    self.kb.selected_scope.as_deref(),
                                    entry_type_opt,
                                    self.kb.include_full_text,
                                    usize::MAX,
                                )
                                .ok()
                            })
                            .unwrap_or_default()
                    }
                }
            } else {
                self.bridge
                    .vault_mut()
                    .search(
                        &self.kb.search_query,
                        self.kb.selected_scope.as_deref(),
                        entry_type_opt,
                        self.kb.include_full_text,
                        usize::MAX,
                    )
                    .unwrap_or_default()
            };

            // Filter hits to entries eligible under the active lens / scope sub-filter BEFORE truncating!
            let eligible_paths: HashSet<&str> =
                self.kb.entries.iter().map(KbEntry::path).collect();
            let mut filtered: Vec<_> = raw_hits
                .into_iter()
                .filter(|h| eligible_paths.contains(h.path.as_str()))
                .collect();
            filtered.truncate(100);
            self.kb.search_hits = filtered;
        } else {
            self.kb.search_hits.clear();
        }

        // Preserve `selected_path` across refreshes or pick first visible item.
        let prev_path = self.kb.selected_path.clone();
        if !self.kb.search_query.trim().is_empty() {
            let valid = prev_path
                .as_deref()
                .is_some_and(|p| self.kb.search_hits.iter().any(|h| h.path == p));
            if !valid {
                self.kb.selected_path = self.kb.search_hits.first().map(|h| h.path.clone());
            }
        } else {
            let valid = prev_path
                .as_deref()
                .is_some_and(|p| self.kb.entries.iter().any(|e| e.path() == p));
            if !valid {
                self.kb.selected_path =
                    self.kb.entries.first().map(|e| e.path().to_string());
            }
        }

        if self.kb.selected_path != prev_path {
            self.kb.preview_scroll = 0;
            self.kb.viewing_extracted = false;
            self.kb.connection_idx = 0;
        }

        self.load_selected_kb_detail();
    }

    fn load_selected_kb_detail(&mut self) {
        let Some(path) = self.kb.selected_path.clone() else {
            self.kb.current_entry = None;
            self.kb.current_extracted_text = None;
            self.kb.connections.clear();
            self.kb.connection_idx = 0;
            return;
        };

        let entry = self
            .kb_entry_by_path
            .get(&path)
            .and_then(|&idx| self.kb_all_entries.get(idx))
            .cloned()
            .or_else(|| self.bridge.vault_mut().get_entry(&path).ok());

        self.kb.current_extracted_text = match &entry {
            Some(KbEntry::Source(s)) => self.bridge.vault().extracted_text(&s.slug),
            _ => None,
        };

        let mut connections = Vec::new();
        if let Some(ref e) = entry {
            let task_query = match e {
                KbEntry::Doc(d) if d.slug == "index" && !d.scope.is_empty() => d.scope.clone(),
                _ => e.path().to_string(),
            };
            let linked_tasks = tasks_for_kb_entry_fast(
                &self.snap,
                self.kb_lookup_cache.as_ref(),
                &task_query,
                false,
            );
            for tv in linked_tasks {
                connections.push(ConnectionTarget::Task {
                    id: tv.id,
                    title: tv.title,
                    when: tv.when,
                    focus: tv.focus,
                    mark: tv.mark,
                });
            }

            if let Some(ref idx) = self.kb_search_index {
                if let Ok(backlink_rows) = idx.backlinks(e.path()) {
                    for (from_path, _) in backlink_rows {
                        let title = self
                            .kb_entry_by_path
                            .get(&from_path)
                            .and_then(|&i| self.kb_all_entries.get(i))
                            .map(|en| en.title().to_string())
                            .unwrap_or_else(|| from_path.clone());
                        connections.push(ConnectionTarget::Backlink {
                            path: from_path,
                            title,
                        });
                    }
                }
                if let Ok(outgoing_rows) = idx.outgoing_links(e.path()) {
                    for (raw_target, resolved_path) in outgoing_rows {
                        let title = resolved_path
                            .as_deref()
                            .and_then(|p| self.kb_entry_by_path.get(p))
                            .and_then(|&i| self.kb_all_entries.get(i))
                            .map(|en| en.title().to_string())
                            .unwrap_or_else(|| raw_target.clone());
                        connections.push(ConnectionTarget::Outgoing {
                            raw_target,
                            resolved_path,
                            title,
                        });
                    }
                }
            }
        }

        self.kb.current_entry = entry;
        self.kb.connections = connections;
        if self.kb.connection_idx >= self.kb.connections.len() {
            self.kb.connection_idx = self.kb.connections.len().saturating_sub(1);
        }
    }

    fn reload_history(&mut self) {
        let commits = self
            .bridge
            .notebook()
            .log_history(None, Some(200), None)
            .unwrap_or_default();
        self.tasks.commits = commits;
        let filtered_len = views::history::filtered_commits(&self.tasks).len();
        if self.tasks.history_idx >= filtered_len {
            self.tasks.history_idx = filtered_len.saturating_sub(1);
        }
        self.refresh_selected_history_diff();
    }

    fn refresh_selected_history_diff(&mut self) {
        let selected_commit: Option<Commit> = {
            let filtered = views::history::filtered_commits(&self.tasks);
            if filtered.is_empty() {
                None
            } else {
                let idx = self.tasks.history_idx.min(filtered.len() - 1);
                Some(filtered[idx].clone())
            }
        };

        let Some(commit) = selected_commit else {
            self.tasks.selected_diff.clear();
            self.tasks.selected_diff_rev = None;
            return;
        };

        if self.tasks.selected_diff_rev.as_deref() == Some(commit.rev.as_str()) {
            return;
        }

        self.tasks.selected_diff = build_commit_unified_diff(self.bridge.notebook().history(), &commit);
        self.tasks.selected_diff_rev = Some(commit.rev);
    }

    // =========================================================================
    // Rendering & Responsive Breakpoints (`docs/tui-ux.md` §4)
    // =========================================================================

    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.last_area = area;
        self.regions.clear();
        self.inspector.active_field_rect = None;

        if area.width == 0 || area.height == 0 {
            return;
        }

        frame.render_widget(
            Block::default().style(Style::default().bg(self.theme.bg)),
            area,
        );

        if area.width < 40 || area.height < 12 {
            views::chrome::render_too_small(frame, area, &self.theme);
            return;
        }

        let has_bc = views::chrome::has_breadcrumb_bar(
            self.workspace,
            &self.tasks,
            &self.kb,
            &self.split,
        );
        let is_bottom_input = matches!(
            self.input_mode,
            InputMode::Capture(_)
                | InputMode::Search
                | InputMode::Command
                | InputMode::Confirm(_)
        );
        let bottom_h = if is_bottom_input {
            views::capture_bar::bottom_bar_height(&self.input_mode).max(1)
        } else {
            1
        };

        let bc_h = if has_bc { 1u16 } else { 0u16 };
        let top_h = 1u16;
        let body_h = area.height.saturating_sub(top_h + bc_h + bottom_h);

        let top_area = Rect::new(area.x, area.y, area.width, top_h);
        let bc_area = Rect::new(area.x, area.y + top_h, area.width, bc_h);
        let body_area = Rect::new(area.x, area.y + top_h + bc_h, area.width, body_h);
        let bottom_area = Rect::new(
            area.x,
            area.y + top_h + bc_h + body_h,
            area.width,
            area.height.saturating_sub(top_h + bc_h + body_h),
        );

        views::chrome::render_top_bar(
            frame,
            top_area,
            self.workspace,
            &self.tasks,
            &self.kb,
            &self.snap,
            self.bg_job.as_ref(),
            self.spinner_tick,
            self.sound.is_enabled(),
            self.show_legend,
            &self.theme,
            &mut self.regions,
        );

        if has_bc && bc_area.height > 0 {
            let pinned_title = self
                .pinned_entry_cache
                .as_ref()
                .map(|(e, _)| e.title());
            views::chrome::render_breadcrumb_bar(
                frame,
                bc_area,
                self.workspace,
                &self.tasks,
                &self.kb,
                &self.split,
                pinned_title,
                &self.snap,
                &self.theme,
                &mut self.regions,
            );
        }

        let tier = LayoutTier::from_width(area.width);
        match self.workspace {
            Workspace::Tasks => self.render_tasks_body(frame, body_area, tier),
            Workspace::Kb => self.render_kb_body(frame, body_area, tier),
        }

        if bottom_area.height > 0 {
            if is_bottom_input {
                views::capture_bar::render_bottom_bar(
                    frame,
                    bottom_area,
                    &self.input_mode,
                    &self.capture,
                    &self.theme,
                );
            } else {
                views::chrome::render_status_bar(
                    frame,
                    bottom_area,
                    self.workspace,
                    &self.tasks,
                    &self.kb,
                    &self.split,
                    self.focus,
                    self.inspector.has_unsaved_edits(),
                    &self.snap,
                    self.toast.as_ref(),
                    &self.theme,
                );
            }
        }

        if is_bottom_input
            && self.capture.show_completions
            && !self.capture.completions.is_empty()
        {
            views::capture_bar::render_completions_popup(
                frame,
                bottom_area,
                &self.capture,
                &self.theme,
            );
        }

        if self.input_mode == InputMode::Normal
            && self.focus == Focus::InspectorFieldEdit
            && self.inspector.editor.show_completions
            && !self.inspector.editor.completions.is_empty()
        {
            let anchor = self.inspector.active_field_rect.unwrap_or(bottom_area);
            views::capture_bar::render_completions_popup(
                frame,
                anchor,
                &self.inspector.editor,
                &self.theme,
            );
        }

        if self.show_legend && self.input_mode == InputMode::Normal {
            views::chrome::render_legend_popup(
                frame,
                area,
                self.snap.config(),
                &self.theme,
                &mut self.regions,
            );
        }

        match &mut self.input_mode {
            InputMode::Help { scroll } => {
                help::render_help(frame, area, self.snap.config(), scroll, &self.theme);
            }
            InputMode::Doctor { lines, scroll } => {
                views::chrome::render_doctor_overlay(
                    frame,
                    area,
                    lines,
                    scroll,
                    &self.theme,
                );
            }
            _ => {}
        }
    }

    fn render_tasks_body(&mut self, frame: &mut Frame, area: Rect, tier: LayoutTier) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        match self.tasks.view {
            TasksView::Tree | TasksView::Now => {
                let show_insp = self.inspector.visible
                    || self.focus.is_any_task_edit()
                    || self.task_editor.is_some();
                match tier {
                    LayoutTier::Compact => {
                        if self.focus.is_inspector() || self.task_editor.is_some() {
                            self.render_compact_inspector_with_back(frame, area);
                        } else if self.tasks.view == TasksView::Tree {
                            views::tree::render_tree(
                                frame,
                                area,
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                        } else {
                            views::now::render_now(
                                frame,
                                area,
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                        }
                    }
                    LayoutTier::Wide | LayoutTier::Medium => {
                        if show_insp {
                            let left_pct = if tier == LayoutTier::Wide { 58 } else { 55 };
                            let cols = Layout::default()
                                .direction(Direction::Horizontal)
                                .constraints([
                                    Constraint::Percentage(left_pct),
                                    Constraint::Percentage(100 - left_pct),
                                ])
                                .split(area);
                            if self.tasks.view == TasksView::Tree {
                                views::tree::render_tree(
                                    frame,
                                    cols[0],
                                    &self.snap,
                                    &mut self.tasks,
                                    &self.inspector,
                                    self.focus,
                                    &self.theme,
                                    &mut self.regions,
                                );
                            } else {
                                views::now::render_now(
                                    frame,
                                    cols[0],
                                    &self.snap,
                                    &mut self.tasks,
                                    &self.inspector,
                                    self.focus,
                                    &self.theme,
                                    &mut self.regions,
                                );
                            }
                            let item_id = self.inspector_target_task_id().map(str::to_string);
                            self.render_task_right_pane(frame, cols[1], item_id.as_deref());
                        } else if self.tasks.view == TasksView::Tree {
                            views::tree::render_tree(
                                frame,
                                area,
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                        } else {
                            views::now::render_now(
                                frame,
                                area,
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                        }
                    }
                }
            }
            TasksView::Calendar => {
                if !self.focus.is_any_task_edit() {
                    self.sync_calendar_selected_id();
                }
                let cal_item_id = if self.focus.is_any_task_edit() {
                    self.inspector_target_task_id().map(str::to_string)
                } else {
                    self.tasks.selected_id.clone()
                };
                let show_cal_insp = self.inspector.visible
                    || self.focus.is_inspector()
                    || self.task_editor.is_some();

                match tier {
                    LayoutTier::Compact => {
                        if self.focus.is_inspector() || self.task_editor.is_some() {
                            self.render_task_right_pane(frame, area, cal_item_id.as_deref());
                        } else if self.focus == Focus::CalendarAgenda {
                            views::calendar::render_calendar_agenda(
                                frame,
                                area,
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                        } else {
                            views::calendar::render_calendar_grid(
                                frame,
                                area,
                                &self.snap,
                                &mut self.tasks,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                        }
                    }
                    LayoutTier::Wide | LayoutTier::Medium => {
                        let left_pct = if tier == LayoutTier::Wide { 56 } else { 54 };
                        let cols = Layout::default()
                            .direction(Direction::Horizontal)
                            .constraints([
                                Constraint::Percentage(left_pct),
                                Constraint::Percentage(100 - left_pct),
                            ])
                            .split(area);

                        views::calendar::render_calendar_grid(
                            frame,
                            cols[0],
                            &self.snap,
                            &mut self.tasks,
                            self.focus,
                            &self.theme,
                            &mut self.regions,
                        );

                        if !show_cal_insp
                            || (tier == LayoutTier::Medium
                                && area.height < 16
                                && !self.focus.is_inspector()
                                && self.task_editor.is_none())
                        {
                            views::calendar::render_calendar_agenda(
                                frame,
                                cols[1],
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                        } else {
                            let agenda_pct = if self.focus.is_inspector_edit()
                                || self.focus == Focus::TaskDescEditor
                                || self.task_editor.is_some()
                            {
                                25
                            } else {
                                45
                            };
                            let right_rows = Layout::default()
                                .direction(Direction::Vertical)
                                .constraints([
                                    Constraint::Percentage(agenda_pct),
                                    Constraint::Percentage(100 - agenda_pct),
                                ])
                                .split(cols[1]);

                            views::calendar::render_calendar_agenda(
                                frame,
                                right_rows[0],
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                            self.render_task_right_pane(
                                frame,
                                right_rows[1],
                                cal_item_id.as_deref(),
                            );
                        }
                    }
                }
            }
            TasksView::Board => {
                if !self.focus.is_any_task_edit() {
                    self.sync_board_selected_id();
                }
                let show_insp = self.board_inspector_open
                    || self.focus.is_inspector()
                    || self.task_editor.is_some();
                match tier {
                    LayoutTier::Compact => {
                        if self.focus.is_inspector() || self.task_editor.is_some() {
                            self.render_compact_inspector_with_back(frame, area);
                        } else {
                            views::board::render_board(
                                frame,
                                area,
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                tier,
                                &self.theme,
                                &mut self.regions,
                            );
                        }
                    }
                    LayoutTier::Wide | LayoutTier::Medium => {
                        if show_insp {
                            let board_pct = if tier == LayoutTier::Wide { 66 } else { 52 };
                            let cols = Layout::default()
                                .direction(Direction::Horizontal)
                                .constraints([
                                    Constraint::Percentage(board_pct),
                                    Constraint::Percentage(100 - board_pct),
                                ])
                                .split(area);
                            views::board::render_board(
                                frame,
                                cols[0],
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                tier,
                                &self.theme,
                                &mut self.regions,
                            );
                            let item_id = self.inspector_target_task_id().map(str::to_string);
                            self.render_task_right_pane(frame, cols[1], item_id.as_deref());
                        } else {
                            views::board::render_board(
                                frame,
                                area,
                                &self.snap,
                                &mut self.tasks,
                                &self.inspector,
                                self.focus,
                                tier,
                                &self.theme,
                                &mut self.regions,
                            );
                        }
                    }
                }
            }
            TasksView::History => {
                if self.tasks.commits.is_empty() {
                    self.reload_history();
                } else {
                    self.refresh_selected_history_diff();
                }
                match tier {
                    LayoutTier::Compact => {
                        if self.focus == Focus::HistoryDiff {
                            views::history::render_history_diff(
                                frame,
                                area,
                                &mut self.tasks,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                        } else {
                            views::history::render_history_list(
                                frame,
                                area,
                                &mut self.tasks,
                                self.focus,
                                &self.theme,
                                &mut self.regions,
                            );
                        }
                    }
                    LayoutTier::Wide | LayoutTier::Medium => {
                        let left_pct = if tier == LayoutTier::Wide { 42 } else { 44 };
                        let cols = Layout::default()
                            .direction(Direction::Horizontal)
                            .constraints([
                                Constraint::Percentage(left_pct),
                                Constraint::Percentage(100 - left_pct),
                            ])
                            .split(area);
                        views::history::render_history_list(
                            frame,
                            cols[0],
                            &mut self.tasks,
                            self.focus,
                            &self.theme,
                            &mut self.regions,
                        );
                        views::history::render_history_diff(
                            frame,
                            cols[1],
                            &mut self.tasks,
                            self.focus,
                            &self.theme,
                            &mut self.regions,
                        );
                    }
                }
            }
        }
    }

    fn render_task_right_pane(&mut self, frame: &mut Frame, area: Rect, item_id: Option<&str>) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        if self.task_editor.is_some() {
            self.regions
                .push(area, HitTarget::Pane(Focus::TaskDescEditor));
            let focused = self.focus == Focus::TaskDescEditor;
            // Reserve room for ` Description · ` (15) + `  [DESC EDIT] ` (14) + borders (2)
            let title_budget = (area.width as usize).saturating_sub(32).clamp(6, 28);
            let title_str = self
                .task_editor
                .as_ref()
                .map(|ed| views::truncate_width(&ed.target_title, title_budget))
                .unwrap_or_else(|| "Description".into());
            let title_line = Line::from(vec![
                Span::styled(
                    format!(" Description · {title_str}"),
                    if focused {
                        Style::default()
                            .fg(self.theme.accent)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        self.theme.muted()
                    },
                ),
                Span::styled(
                    "  [DESC EDIT] ",
                    Style::default()
                        .fg(self.theme.warn)
                        .add_modifier(Modifier::BOLD),
                ),
            ]);
            let block = views::pane_block(title_line, focused, &self.theme);
            let inner = block.inner(area);
            frame.render_widget(block, area);
            if let Some(ref mut ed) = self.task_editor {
                ed.render(frame, inner, focused, &self.theme);
            }
            return;
        }
        let item = item_id.and_then(|id| self.snap.get(id));
        views::inspector::render_task_inspector(
            frame,
            area,
            &self.snap,
            item,
            &mut self.inspector,
            self.focus,
            &self.theme,
            &mut self.regions,
        );
    }

    fn render_compact_inspector_with_back(&mut self, frame: &mut Frame, area: Rect) {
        let item_id = self.inspector_target_task_id().map(str::to_string);
        if area.height >= 4 {
            let hdr = Rect::new(area.x, area.y, area.width, 1);
            let rest = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
            let line = Line::from(vec![
                Span::styled(
                    " ← Esc back to list ",
                    Style::default()
                        .fg(self.theme.accent)
                        .bg(self.theme.panel)
                        .add_modifier(Modifier::BOLD),
                ),
            ]);
            frame.render_widget(
                Paragraph::new(line).style(Style::default().bg(self.theme.panel)),
                hdr,
            );
            self.render_task_right_pane(frame, rest, item_id.as_deref());
        } else {
            self.render_task_right_pane(frame, area, item_id.as_deref());
        }
    }

    fn render_kb_right_pane(&mut self, frame: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        if self.editor.is_some() {
            self.regions.push(area, HitTarget::Pane(Focus::KbEditor));
            let focused = self.focus == Focus::KbEditor;
            let filename = self
                .editor
                .as_ref()
                .map(|ed| {
                    ed.target_path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&ed.target_path)
                        .to_string()
                })
                .unwrap_or_default();
            let title_label = format!(
                "Editor · {}",
                views::truncate_width(&filename, 28)
            );
            let block = views::pane_block(
                views::pane_title(title_label, focused, &self.theme),
                focused,
                &self.theme,
            );
            let inner = block.inner(area);
            frame.render_widget(block, area);
            if let Some(ref mut ed) = self.editor {
                ed.render(frame, inner, focused, &self.theme);
            }
        } else {
            views::kb::render_kb_preview(
                frame,
                area,
                &mut self.kb,
                &mut self.inspector,
                self.focus,
                &self.theme,
                &mut self.regions,
            );
        }
    }

    fn render_kb_body(&mut self, frame: &mut Frame, area: Rect, tier: LayoutTier) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        // 1. Zen mode: 100% width for the Editor or Preview pane.
        if self.split.zen_maximized {
            self.render_kb_right_pane(frame, area);
            return;
        }

        // 2. Pinned Split Pane mode: [Pinned Reference (42%)] | [Editor or Preview (58%)].
        if self.split.pinned.is_some() {
            if area.width >= 80 {
                let cols = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
                    .split(area);
                if let Some(ref mut pinned) = self.split.pinned {
                    views::kb::render_pinned_pane(
                        frame,
                        cols[0],
                        pinned,
                        &self.pinned_sources_cache,
                        self.pinned_entry_cache.as_ref(),
                        &self.pinned_tasks_cache,
                        self.focus,
                        &self.theme,
                        &mut self.regions,
                    );
                }
                self.render_kb_right_pane(frame, cols[1]);
            } else if self.focus == Focus::PinnedPane {
                if let Some(ref mut pinned) = self.split.pinned {
                    views::kb::render_pinned_pane(
                        frame,
                        area,
                        pinned,
                        &self.pinned_sources_cache,
                        self.pinned_entry_cache.as_ref(),
                        &self.pinned_tasks_cache,
                        self.focus,
                        &self.theme,
                        &mut self.regions,
                    );
                }
            } else {
                self.render_kb_right_pane(frame, area);
            }
            return;
        }

        // 3. Normal 3-pane KB layout (Scopes + Entries stay open while editing!).
        let compact_rows = self.last_area.height < 28 || tier == LayoutTier::Compact;
        let editing = self.editor.is_some();

        match tier {
            LayoutTier::Wide => {
                let (s_pct, e_pct, p_pct) = if editing { (18, 28, 54) } else { (22, 33, 45) };
                let cols = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([
                        Constraint::Percentage(s_pct),
                        Constraint::Percentage(e_pct),
                        Constraint::Percentage(p_pct),
                    ])
                    .split(area);
                views::kb::render_kb_scopes(
                    frame,
                    cols[0],
                    &mut self.kb,
                    self.focus,
                    &self.theme,
                    &mut self.regions,
                );
                views::kb::render_kb_entries(
                    frame,
                    cols[1],
                    &mut self.kb,
                    &self.inspector,
                    self.focus,
                    compact_rows,
                    &self.theme,
                    &mut self.regions,
                );
                self.render_kb_right_pane(frame, cols[2]);
            }
            LayoutTier::Medium => {
                if editing && !self.kb.scopes_drawer_open && self.focus != Focus::KbScopes {
                    let cols = Layout::default()
                        .direction(Direction::Horizontal)
                        .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
                        .split(area);
                    views::kb::render_kb_entries(
                        frame,
                        cols[0],
                        &mut self.kb,
                        &self.inspector,
                        self.focus,
                        compact_rows,
                        &self.theme,
                        &mut self.regions,
                    );
                    self.render_kb_right_pane(frame, cols[1]);
                } else if area.width >= 100
                    || self.kb.scopes_drawer_open
                    || self.focus == Focus::KbScopes
                {
                    let (s_pct, e_pct, p_pct) = if area.width >= 100 {
                        (20, 34, 46)
                    } else {
                        (26, 34, 40)
                    };
                    let cols = Layout::default()
                        .direction(Direction::Horizontal)
                        .constraints([
                            Constraint::Percentage(s_pct),
                            Constraint::Percentage(e_pct),
                            Constraint::Percentage(p_pct),
                        ])
                        .split(area);
                    views::kb::render_kb_scopes(
                        frame,
                        cols[0],
                        &mut self.kb,
                        self.focus,
                        &self.theme,
                        &mut self.regions,
                    );
                    views::kb::render_kb_entries(
                        frame,
                        cols[1],
                        &mut self.kb,
                        &self.inspector,
                        self.focus,
                        compact_rows,
                        &self.theme,
                        &mut self.regions,
                    );
                    self.render_kb_right_pane(frame, cols[2]);
                } else {
                    // 90..=99 cols: 1-row Scope chip bar + 2-pane Entries (44%) | Preview (56%).
                    let chip_h = if area.height >= 4 { 1 } else { 0 };
                    if chip_h == 1 {
                        let scope_lbl = self
                            .kb
                            .selected_scope
                            .as_deref()
                            .unwrap_or_else(|| self.kb.lens.label());
                        let chip_line = Line::from(vec![
                            Span::styled(" Scope: ", self.theme.muted()),
                            Span::styled(
                                scope_lbl.to_string(),
                                Style::default()
                                    .fg(self.theme.accent)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled("   ([ or ← to open Scopes)", self.theme.dim()),
                        ]);
                        frame.render_widget(
                            Paragraph::new(chip_line)
                                .style(Style::default().bg(self.theme.panel)),
                            Rect::new(area.x, area.y, area.width, 1),
                        );
                    }
                    let rest = Rect::new(
                        area.x,
                        area.y + chip_h,
                        area.width,
                        area.height.saturating_sub(chip_h),
                    );
                    let cols = Layout::default()
                        .direction(Direction::Horizontal)
                        .constraints([Constraint::Percentage(44), Constraint::Percentage(56)])
                        .split(rest);
                    views::kb::render_kb_entries(
                        frame,
                        cols[0],
                        &mut self.kb,
                        &self.inspector,
                        self.focus,
                        compact_rows,
                        &self.theme,
                        &mut self.regions,
                    );
                    self.render_kb_right_pane(frame, cols[1]);
                }
            }
            LayoutTier::Compact => {
                if self.focus == Focus::KbEditor && self.editor.is_some() {
                    self.render_kb_right_pane(frame, area);
                    return;
                }
                // Single pane (`Scopes` <-> `Entries` <-> `Preview`) with 1-line path bar.
                let path_h = if area.height >= 4 { 1 } else { 0 };
                if path_h == 1 {
                    let scope_lbl = self
                        .kb
                        .selected_scope
                        .as_deref()
                        .unwrap_or_else(|| self.kb.lens.label());
                    let entry_lbl = self
                        .kb
                        .current_entry
                        .as_ref()
                        .map(|e| e.slug())
                        .unwrap_or("—");
                    let s_style = if self.focus == Focus::KbScopes {
                        self.theme.bold()
                    } else {
                        self.theme.muted()
                    };
                    let e_style = if self.focus == Focus::KbEntries {
                        self.theme.bold()
                    } else {
                        self.theme.muted()
                    };
                    let p_style = if matches!(self.focus, Focus::KbPreview | Focus::KbConnections)
                        || self.focus.is_inspector()
                    {
                        self.theme.bold()
                    } else {
                        self.theme.muted()
                    };
                    let nav_line = Line::from(vec![
                        Span::styled(" Scopes ", s_style),
                        Span::styled("› ", self.theme.dim()),
                        Span::styled(views::truncate_width(scope_lbl, 24), e_style),
                        Span::styled(" › ", self.theme.dim()),
                        Span::styled(views::truncate_width(entry_lbl, 24), p_style),
                        Span::styled("  (←/→ panes)", self.theme.dim()),
                    ]);
                    frame.render_widget(
                        Paragraph::new(nav_line).style(Style::default().bg(self.theme.panel)),
                        Rect::new(area.x, area.y, area.width, 1),
                    );
                }
                let pane_area = Rect::new(
                    area.x,
                    area.y + path_h,
                    area.width,
                    area.height.saturating_sub(path_h),
                );
                if self.focus == Focus::KbScopes {
                    views::kb::render_kb_scopes(
                        frame,
                        pane_area,
                        &mut self.kb,
                        self.focus,
                        &self.theme,
                        &mut self.regions,
                    );
                } else if matches!(self.focus, Focus::KbPreview | Focus::KbConnections)
                    || self.focus.is_inspector()
                {
                    self.render_kb_right_pane(frame, pane_area);
                } else {
                    views::kb::render_kb_entries(
                        frame,
                        pane_area,
                        &mut self.kb,
                        &self.inspector,
                        self.focus,
                        true,
                        &self.theme,
                        &mut self.regions,
                    );
                }
            }
        }
    }

    // =========================================================================
    // Keybinding Dispatch (`docs/tui-ux.md` §9)
    // =========================================================================

    pub fn handle_key(&mut self, key: KeyEvent) {
        let before = self.sound_snapshot();
        self.pending_sound = None;
        self.handle_key_inner(key);
        self.emit_ui_sound(before, Some(key.code));
    }

    /// Handle bracketed paste (`Event::Paste`) safely:
    /// - Inside Markdown editors (`KbEditor` / `TaskDescEditor`), inserts literal text in 1 undo step.
    /// - Inside single-line text inputs (`Capture`, `Search`, `Command`, `InspectorFieldEdit`),
    ///   flattens newlines to single spaces without submitting.
    /// - Outside text inputs (`Normal` mode), ignores pastes completely so stray pastes never trigger hotkeys.
    pub fn handle_paste(&mut self, text: &str) {
        if text.is_empty() || self.split.awaiting_ctrl_w {
            return;
        }
        match self.input_mode {
            InputMode::Capture(_) => {
                let clean = sanitize_single_line_paste(text);
                if clean.is_empty() {
                    return;
                }
                self.capture.insert_str(&clean);
                self.completion_tab_engaged = false;
                self.refresh_capture_live_state(true);
            }
            InputMode::Search => {
                let clean = sanitize_single_line_paste(text);
                if clean.is_empty() {
                    return;
                }
                self.capture.insert_str(&clean);
                let q = self.capture.input.clone();
                match self.workspace {
                    Workspace::Tasks => {
                        self.tasks.search_query = q;
                        if self.tasks.view == TasksView::History {
                            self.tasks.history_idx = 0;
                            self.refresh_selected_history_diff();
                        } else {
                            self.ensure_valid_task_selection();
                        }
                    }
                    Workspace::Kb => {
                        self.kb.search_query = q;
                        self.refresh_kb_search_only();
                    }
                }
            }
            InputMode::Command => {
                let clean = sanitize_single_line_paste(text);
                if clean.is_empty() {
                    return;
                }
                self.capture.insert_str(&clean);
                self.completion_tab_engaged = false;
                self.refresh_capture_live_state(true);
            }
            InputMode::Confirm(_) | InputMode::Help { .. } | InputMode::Doctor { .. } => {}
            InputMode::Normal => match self.focus {
                Focus::KbEditor => {
                    if let Some(ref mut ed) = self.editor {
                        ed.dismiss_autocomplete();
                        ed.insert_str(text);
                    }
                }
                Focus::TaskDescEditor => {
                    if let Some(ref mut ed) = self.task_editor {
                        ed.dismiss_autocomplete();
                        ed.insert_str(text);
                    }
                }
                Focus::InspectorFieldEdit => {
                    let clean = sanitize_single_line_paste(text);
                    if clean.is_empty() {
                        return;
                    }
                    self.inspector.editor.insert_str(&clean);
                    self.inspector.field_error = None;
                    self.completion_tab_engaged = false;
                    self.update_inspector_live_hint();
                }
                _ => {}
            },
        }
    }

    fn handle_key_inner(&mut self, key: KeyEvent) {
        // Ctrl-c always quits immediately regardless of active mode.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.should_quit = true;
            return;
        }

        // Complete pending `Ctrl-w` window-manager chord before any other handler.
        if self.split.awaiting_ctrl_w {
            self.split.awaiting_ctrl_w = false;
            self.handle_ctrl_w_chord(key);
            return;
        }

        // Modal / Bottom-bar input modes take precedence over pane navigation and the Markdown editor.
        if self.input_mode != InputMode::Normal {
            if key.code == KeyCode::Esc {
                self.handle_esc();
                return;
            }
            match &mut self.input_mode {
                InputMode::Help { scroll } => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter => {
                            self.input_mode = InputMode::Normal;
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            *scroll = scroll.saturating_add(1);
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            *scroll = scroll.saturating_sub(1);
                        }
                        KeyCode::PageDown | KeyCode::Char(' ') => {
                            *scroll = scroll.saturating_add(10);
                        }
                        KeyCode::Char('d' | 'D' | 'f' | 'F') if ctrl => {
                            *scroll = scroll.saturating_add(10);
                        }
                        KeyCode::PageUp => {
                            *scroll = scroll.saturating_sub(10);
                        }
                        KeyCode::Char('u' | 'U' | 'b' | 'B') if ctrl => {
                            *scroll = scroll.saturating_sub(10);
                        }
                        KeyCode::Home => {
                            *scroll = 0;
                        }
                        KeyCode::End => {
                            *scroll = u16::MAX;
                        }
                        _ => {}
                    }
                }
                InputMode::Doctor { .. } => {
                    self.handle_doctor_key(key);
                }
                InputMode::Confirm(_) => {
                    self.handle_confirm_key(key);
                }
                InputMode::Capture(_) => {
                    self.handle_capture_bar_key(key);
                }
                InputMode::Search => {
                    self.handle_search_bar_key(key);
                }
                InputMode::Command => {
                    self.handle_command_bar_key(key);
                }
                InputMode::Normal => {}
            }
            return;
        }

        // In-TUI Markdown Editor owns all keys (including Esc, Tab, q, /, :, Ctrl-w, Ctrl-]) when focused.
        if self.workspace == Workspace::Kb && self.focus == Focus::KbEditor {
            if self.editor.is_some() {
                self.handle_kb_editor_key(key);
                return;
            }
            self.focus = Focus::KbPreview;
        }
        if self.workspace == Workspace::Tasks && self.focus == Focus::TaskDescEditor {
            if self.task_editor.is_some() {
                self.handle_task_desc_editor_key(key);
                return;
            }
            self.focus = Focus::InspectorFieldSelect;
        }

        // Layered Esc unwinding stack (`docs/tui-ux.md` §9.2).
        if key.code == KeyCode::Esc {
            self.handle_esc();
            return;
        }

        // Inline Inspector Dropdown, Field Edit, Field Select, and LHS Tree Direct Cell-Edit modes.
        if self.focus == Focus::InspectorDropdown {
            self.handle_inspector_dropdown_key(key);
            return;
        }
        if self.focus == Focus::InspectorFieldEdit {
            self.handle_inspector_field_edit_key(key);
            return;
        }
        if self.focus == Focus::InspectorFieldSelect {
            self.handle_inspector_field_select_key(key);
            return;
        }
        if self.focus == Focus::TreeCellEdit {
            self.handle_tree_cell_edit_key(key);
            return;
        }

        // `Ctrl-w` window-manager chord from ANY KB pane (including PinnedPane!).
        if self.workspace == Workspace::Kb
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('w') | KeyCode::Char('W'))
        {
            self.split.awaiting_ctrl_w = true;
            return;
        }

        // Global navigation shortcuts active across all non-edit views.
        if self.handle_global_nav_key(key) {
            return;
        }

        match self.workspace {
            Workspace::Tasks => self.handle_tasks_key(key),
            Workspace::Kb => self.handle_kb_key(key),
        }
    }

    fn handle_esc(&mut self) {
        // 1. Close Help / Doctor overlays.
        if matches!(
            self.input_mode,
            InputMode::Help { .. } | InputMode::Doctor { .. }
        ) {
            self.input_mode = InputMode::Normal;
            return;
        }

        // 1b. Close floating lower-right Legend popup when not actively editing a dropdown/field.
        if self.show_legend
            && !matches!(
                self.focus,
                Focus::InspectorDropdown | Focus::InspectorFieldEdit
            )
            && self.input_mode == InputMode::Normal
        {
            self.show_legend = false;
            return;
        }

        // 2. Close active Completion popup while keeping Capture/Command/FieldEdit open.
        if matches!(self.input_mode, InputMode::Capture(_) | InputMode::Command)
            && self.capture.show_completions
        {
            self.capture.show_completions = false;
            self.completion_tab_engaged = false;
            return;
        }
        if self.focus == Focus::InspectorFieldEdit && self.inspector.editor.show_completions {
            self.inspector.editor.show_completions = false;
            self.completion_tab_engaged = false;
            return;
        }

        // 3. Cancel active Capture / Search / Command / Confirm bar.
        if self.input_mode != InputMode::Normal {
            let was_search = self.input_mode == InputMode::Search;
            self.pending_quit_after_discard = false;
            self.input_mode = InputMode::Normal;
            self.capture.clear();
            self.completion_tab_engaged = false;
            if was_search {
                match self.workspace {
                    Workspace::Tasks => {
                        self.tasks.search_query = self.search_prev_query.clone();
                        if let Some(prev_id) = self.search_prev_task_id.take() {
                            self.tasks.selected_id = Some(prev_id);
                        }
                        self.ensure_valid_task_selection();
                    }
                    Workspace::Kb => {
                        self.kb.search_query = self.search_prev_query.clone();
                        if let Some(prev_path) = self.search_prev_kb_path.take() {
                            self.kb.selected_path = Some(prev_path);
                        }
                        self.refresh_kb_search_only();
                    }
                }
            }
            return;
        }

        // 4. In Inspector Dropdown: close dropdown without saving -> return to Field Select or TreeCellEdit.
        if self.focus == Focus::InspectorDropdown {
            self.inspector.dropdown = None;
            self.focus = self.inspector_return_focus();
            return;
        }

        // 5. In Inspector Field Edit: revert current field draft -> return to Field Select or TreeCellEdit.
        if self.focus == Focus::InspectorFieldEdit {
            self.inspector.editor.clear();
            self.inspector.field_error = None;
            self.inspector.live_hint = None;
            self.focus = self.inspector_return_focus();
            return;
        }

        // 6. In Inspector Field Select or LHS Tree Cell Edit: exit Edit Mode (prompting if unsaved edits exist).
        if matches!(self.focus, Focus::InspectorFieldSelect | Focus::TreeCellEdit) {
            self.request_exit_inspector_edit();
            return;
        }

        // 6b. In KB Zen mode: exit Zen back to normal/split layout cleanly.
        if self.workspace == Workspace::Kb && self.split.zen_maximized {
            self.split.zen_maximized = false;
            self.set_toast("Exited Zen mode", ToastLevel::Info);
            return;
        }

        // 7. In secondary pane: return focus to primary pane.
        match self.focus {
            Focus::InspectorView => {
                if self.workspace == Workspace::Tasks && self.tasks.view == TasksView::Board {
                    self.board_inspector_open = false;
                }
                self.focus = self.primary_focus_for_current_view();
                return;
            }
            Focus::CalendarAgenda => {
                self.focus = Focus::CalendarGrid;
                return;
            }
            Focus::HistoryDiff => {
                self.focus = Focus::Main;
                return;
            }
            Focus::KbConnections => {
                self.focus = Focus::KbPreview;
                return;
            }
            Focus::PinnedPane => {
                self.focus = self.kb_right_focus();
                return;
            }
            Focus::KbPreview
                if self.workspace == Workspace::Kb
                    && LayoutTier::from_width(self.last_area.width) == LayoutTier::Compact =>
            {
                self.focus = if self.split.pinned.is_some() {
                    Focus::PinnedPane
                } else {
                    Focus::KbEntries
                };
                return;
            }
            Focus::KbScopes
                if self.workspace == Workspace::Kb
                    && self.kb.scopes_drawer_open
                    && self.last_area.width < 100 =>
            {
                self.kb.scopes_drawer_open = false;
                self.focus = Focus::KbEntries;
                return;
            }
            _ => {}
        }

        // 8. Clear active Filter / Search pills.
        if self.clear_active_filters() {
            self.set_toast("Filters cleared", ToastLevel::Info);
            return;
        }

        // 9. Zoom out one level in the Breadcrumb stack (Tasks mode).
        if self.workspace == Workspace::Tasks && self.tasks.zoom_root.is_some() {
            self.zoom_out_one_level();
        }
    }

    fn primary_focus_for_current_view(&self) -> Focus {
        match self.workspace {
            Workspace::Tasks => match self.tasks.view {
                TasksView::Calendar => Focus::CalendarAgenda,
                _ => Focus::Main,
            },
            Workspace::Kb => Focus::KbEntries,
        }
    }

    fn clear_active_filters(&mut self) -> bool {
        match self.workspace {
            Workspace::Tasks => {
                if self.tasks.view == TasksView::History {
                    if self.tasks.history_plane != HistoryPlaneFilter::All
                        || !self.tasks.search_query.is_empty()
                    {
                        self.tasks.history_plane = HistoryPlaneFilter::All;
                        self.tasks.search_query.clear();
                        self.tasks.history_idx = 0;
                        self.refresh_selected_history_diff();
                        return true;
                    }
                    false
                } else if !self.tasks.search_query.is_empty()
                    || self.tasks.focus_only
                    || self.tasks.show_closed
                {
                    self.tasks.search_query.clear();
                    self.tasks.focus_only = false;
                    self.tasks.show_closed = false;
                    self.ensure_valid_task_selection();
                    true
                } else {
                    false
                }
            }
            Workspace::Kb => {
                let has_search = !self.kb.search_query.is_empty();
                let has_subfilter = self.kb.selected_scope.is_some()
                    && self.kb.scope_filter != KbScopeFilter::All;
                let has_notes_only = !self.kb.include_full_text;
                if has_search || has_subfilter || has_notes_only {
                    self.kb.search_query.clear();
                    self.kb.scope_filter = KbScopeFilter::All;
                    self.kb.include_full_text = true;
                    self.refilter_kb_from_cache();
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Gate `q` / `:q` whenever ANY editor buffer or inspector draft has unsaved changes.
    fn request_quit(&mut self) {
        if let Some(ed) = self.editor.as_ref().filter(|e| e.dirty) {
            self.pending_quit_after_discard = true;
            self.input_mode = InputMode::Confirm(ConfirmAction::DiscardEditorChanges {
                title: ed.target_title.clone(),
            });
            return;
        }
        if let Some(ed) = self.task_editor.as_ref().filter(|e| e.dirty) {
            self.pending_quit_after_discard = true;
            self.input_mode = InputMode::Confirm(ConfirmAction::DiscardTaskDescChanges {
                title: ed.target_title.clone(),
            });
            return;
        }
        if self.inspector.has_unsaved_edits() {
            let title = match self.workspace {
                Workspace::Tasks => self
                    .effective_task_for_inspector()
                    .map(|i| i.title)
                    .unwrap_or_else(|| "item".into()),
                Workspace::Kb => self
                    .effective_kb_for_inspector()
                    .map(|e| e.title().to_string())
                    .unwrap_or_else(|| "entry".into()),
            };
            self.pending_quit_after_discard = true;
            self.input_mode = InputMode::Confirm(ConfirmAction::DiscardInspectorChanges { title });
            return;
        }
        self.pending_quit_after_discard = false;
        self.should_quit = true;
    }

    fn open_help_overlay(&mut self) {
        let scroll = if self.workspace == Workspace::Kb {
            help::kb_section_scroll_offset(self.last_area, self.snap.config(), &self.theme)
        } else {
            0
        };
        self.input_mode = InputMode::Help { scroll };
    }

    fn handle_global_nav_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if ctrl {
            match key.code {
                KeyCode::Char('d') | KeyCode::Char('D') => {
                    self.inspector.follow_field = false;
                    self.scroll_right_pane(8);
                    return true;
                }
                KeyCode::Char('u') | KeyCode::Char('U') => {
                    self.inspector.follow_field = false;
                    self.scroll_right_pane(-8);
                    return true;
                }
                KeyCode::Left => {
                    self.shift_pane_focus(-1);
                    return true;
                }
                KeyCode::Right => {
                    self.shift_pane_focus(1);
                    return true;
                }
                KeyCode::Char('r') | KeyCode::Char('R') => {
                    self.redo_active_plane();
                    return true;
                }
                KeyCode::Char('o') | KeyCode::Char('O') if self.workspace == Workspace::Kb => {
                    self.kb_nav_back();
                    return true;
                }
                _ => return false,
            }
        }

        if alt && matches!(key.code, KeyCode::Char('m') | KeyCode::Char('M')) {
            self.toggle_kb_mine();
            return true;
        }

        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.toggle_workspace();
                true
            }
            KeyCode::Char('q') => {
                self.request_quit();
                true
            }
            KeyCode::Char('?') => {
                self.open_help_overlay();
                true
            }
            KeyCode::Char('l') | KeyCode::Char('L') => {
                self.show_legend = !self.show_legend;
                true
            }
            KeyCode::Char('M') => {
                self.toggle_sound();
                true
            }
            KeyCode::Char('~') => {
                self.theme = self.theme.toggled();
                let name = match self.theme.mode {
                    crate::tui::theme::ThemeMode::Dark => "dark",
                    crate::tui::theme::ThemeMode::Light => "light",
                };
                self.set_toast(format!("Switched to {name} theme"), ToastLevel::Info);
                true
            }
            KeyCode::Char(':') => {
                self.open_command_bar();
                true
            }
            KeyCode::Char('/') => {
                self.open_search_bar();
                true
            }
            KeyCode::Char('1') => {
                if self.workspace == Workspace::Tasks {
                    self.switch_tasks_view(TasksView::Tree);
                } else {
                    self.switch_kb_lens(KbLens::All);
                }
                true
            }
            KeyCode::Char('2') => {
                if self.workspace == Workspace::Tasks {
                    self.switch_tasks_view(TasksView::Now);
                } else {
                    self.switch_kb_lens(KbLens::Active);
                }
                true
            }
            KeyCode::Char('3') => {
                if self.workspace == Workspace::Tasks {
                    self.switch_tasks_view(TasksView::Calendar);
                } else {
                    self.switch_kb_lens(KbLens::Sources);
                }
                true
            }
            KeyCode::Char('4') => {
                if self.workspace == Workspace::Tasks {
                    self.switch_tasks_view(TasksView::Board);
                } else {
                    self.switch_kb_lens(KbLens::Unread);
                }
                true
            }
            KeyCode::Char('5') if self.workspace == Workspace::Tasks => {
                self.switch_tasks_view(TasksView::History);
                true
            }
            _ => false,
        }
    }

    pub fn toggle_workspace(&mut self) {
        match self.workspace {
            Workspace::Tasks => {
                self.tasks_saved_focus = if self.focus.is_inspector_edit() {
                    Focus::Main
                } else {
                    self.focus
                };
                self.workspace = Workspace::Kb;
                self.focus = self.kb_saved_focus;
                if self
                    .bridge
                    .vault_mut()
                    .index_generation()
                    .is_ok_and(|g| g != self.last_kb_generation)
                {
                    let _ = self.refresh_kb();
                } else {
                    self.refilter_kb_from_cache();
                }
            }
            Workspace::Kb => {
                self.kb_saved_focus = if self.focus.is_inspector_edit() {
                    Focus::KbEntries
                } else {
                    self.focus
                };
                self.workspace = Workspace::Tasks;
                self.focus = self.tasks_saved_focus;
                self.ensure_valid_task_selection();
            }
        }
    }

    fn switch_tasks_view(&mut self, view: TasksView) {
        self.workspace = Workspace::Tasks;
        self.tasks.view = view;
        self.focus = match view {
            TasksView::Calendar => Focus::CalendarGrid,
            _ => Focus::Main,
        };
        if view == TasksView::History {
            self.reload_history();
        } else {
            self.ensure_valid_task_selection();
        }
    }

    fn switch_kb_lens(&mut self, lens: KbLens) {
        self.workspace = Workspace::Kb;
        self.kb.lens = lens;
        self.kb.selected_scope = None;
        self.kb.scope_filter = KbScopeFilter::All;
        self.kb.scope_scroll_manual = false;
        if self.focus == Focus::Main {
            self.focus = Focus::KbEntries;
        }
        self.refilter_kb_from_cache();
    }

    fn scroll_right_pane(&mut self, delta: i32) {
        match self.workspace {
            Workspace::Tasks => {
                if self.tasks.view == TasksView::History {
                    self.tasks.history_diff_scroll =
                        add_u16_signed(self.tasks.history_diff_scroll, delta);
                } else {
                    self.inspector.scroll = add_u16_signed(self.inspector.scroll, delta);
                }
            }
            Workspace::Kb => {
                if self.focus == Focus::PinnedPane {
                    self.scroll_pinned_pane(delta);
                } else {
                    self.kb.preview_scroll = add_u16_signed(self.kb.preview_scroll, delta);
                }
            }
        }
    }

    fn shift_pane_focus(&mut self, dir: i32) {
        match self.workspace {
            Workspace::Tasks => match self.tasks.view {
                TasksView::Calendar => {
                    if dir > 0 {
                        self.focus = match self.focus {
                            Focus::CalendarGrid => Focus::CalendarAgenda,
                            Focus::CalendarAgenda => Focus::InspectorView,
                            _ => Focus::InspectorView,
                        };
                    } else {
                        self.focus = match self.focus {
                            Focus::InspectorView => Focus::CalendarAgenda,
                            _ => Focus::CalendarGrid,
                        };
                    }
                }
                TasksView::History => {
                    self.focus = if dir > 0 {
                        Focus::HistoryDiff
                    } else {
                        Focus::Main
                    };
                }
                TasksView::Board => {
                    if dir > 0 {
                        self.board_inspector_open = true;
                        self.focus = Focus::InspectorView;
                    } else {
                        self.focus = Focus::Main;
                    }
                }
                TasksView::Tree | TasksView::Now => {
                    if dir > 0 {
                        self.inspector.visible = true;
                        self.focus = Focus::InspectorView;
                    } else {
                        self.focus = Focus::Main;
                    }
                }
            },
            Workspace::Kb => {
                if self.split.zen_maximized {
                    self.focus = self.kb_right_focus();
                    return;
                }
                if self.split.pinned.is_some() {
                    self.focus = if dir > 0 {
                        self.kb_right_focus()
                    } else {
                        Focus::PinnedPane
                    };
                    return;
                }
                if dir > 0 {
                    self.focus = match self.focus {
                        Focus::KbScopes => Focus::KbEntries,
                        Focus::KbEntries => self.kb_right_focus(),
                        Focus::KbPreview if !self.kb.connections.is_empty() => {
                            Focus::KbConnections
                        }
                        other => other,
                    };
                } else {
                    self.focus = match self.focus {
                        Focus::KbConnections => Focus::KbPreview,
                        Focus::KbPreview | Focus::KbEditor | Focus::InspectorView => {
                            Focus::KbEntries
                        }
                        _ => {
                            if self.last_area.width < 100 {
                                self.kb.scopes_drawer_open = true;
                            }
                            Focus::KbScopes
                        }
                    };
                }
            }
        }
    }

    // =========================================================================
    // Plane 1 (`Tasks`) Key Handling
    // =========================================================================

    fn handle_tasks_key(&mut self, key: KeyEvent) {
        // Inspector View Mode navigation when focused on Inspector.
        if self.focus == Focus::InspectorView {
            match key.code {
                KeyCode::Down => {
                    self.inspector.scroll = self.inspector.scroll.saturating_add(1);
                    return;
                }
                KeyCode::Up => {
                    self.inspector.scroll = self.inspector.scroll.saturating_sub(1);
                    return;
                }
                KeyCode::Left => {
                    self.focus = self.primary_focus_for_current_view();
                    return;
                }
                KeyCode::Char('i') => {
                    if self.tasks.view == TasksView::Board {
                        self.board_inspector_open = false;
                    } else if LayoutTier::from_width(self.last_area.width) != LayoutTier::Compact {
                        self.inspector.visible = false;
                    }
                    self.focus = self.primary_focus_for_current_view();
                    return;
                }
                KeyCode::Enter => {
                    if self.current_task().is_some() {
                        self.enter_inspector_edit(0);
                    }
                    return;
                }
                _ => {
                    // Fall through so item actions (`x`, `*`, `s`, `p`, `S`, `E`, `L`, `o`, `w`, `D`, `u`, `U`) work in Inspector View!
                }
            }
        }

        match self.tasks.view {
            TasksView::Tree => self.handle_tree_key(key),
            TasksView::Now => self.handle_now_key(key),
            TasksView::Calendar => self.handle_calendar_key(key),
            TasksView::Board => self.handle_board_key(key),
            TasksView::History => self.handle_history_key(key),
        }
    }

    fn handle_tree_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::SHIFT) {
            match key.code {
                KeyCode::Down => {
                    self.reorder_selected_task(1);
                    return;
                }
                KeyCode::Up => {
                    self.reorder_selected_task(-1);
                    return;
                }
                _ => {}
            }
        }

        let rows = views::tree::build_tree_rows(&self.snap, &self.tasks);
        let cur_idx = self
            .tasks
            .selected_id
            .as_deref()
            .and_then(|id| rows.iter().position(|r| r.id == id));

        match key.code {
            KeyCode::Down => {
                if let Some(idx) = cur_idx {
                    if idx + 1 < rows.len() {
                        self.tasks.selected_id = Some(rows[idx + 1].id.clone());
                        self.inspector.scroll = 0;
                    }
                } else if let Some(first) = rows.first() {
                    self.tasks.selected_id = Some(first.id.clone());
                }
            }
            KeyCode::Up => {
                if let Some(idx) = cur_idx {
                    if idx > 0 {
                        self.tasks.selected_id = Some(rows[idx - 1].id.clone());
                        self.inspector.scroll = 0;
                    }
                } else if let Some(first) = rows.first() {
                    self.tasks.selected_id = Some(first.id.clone());
                }
            }
            KeyCode::Left => {
                // Left/Right strictly control folding on the LHS tree (up/down navigate rows).
                if let Some(idx) = cur_idx {
                    let row = &rows[idx];
                    if row.has_children && !row.is_folded {
                        self.tasks.folded.insert(row.id.clone());
                    }
                }
            }
            KeyCode::Right => {
                if let Some(idx) = cur_idx {
                    let row = &rows[idx];
                    if row.has_children && row.is_folded {
                        self.tasks.folded.remove(&row.id);
                    }
                }
            }
            KeyCode::Char('z') => {
                if let Some(id) = self.tasks.selected_id.clone() {
                    self.zoom_into(&id);
                }
            }
            KeyCode::Enter => {
                // Consistent across all Tasks views (Tree, Now, Board, Cal Agenda):
                // Enter opens the selected row in the RHS Inspector card (`EDIT` mode).
                // Zoom is strictly `z`, and table/cell edit is strictly `c`.
                if self.current_task().is_some() {
                    self.enter_inspector_edit(0);
                }
            }
            KeyCode::Char('c') => {
                self.enter_tree_cell_edit(self.tasks.tree_cell);
            }
            KeyCode::Backspace | KeyCode::Char('Z') => {
                self.zoom_out_one_level();
            }
            KeyCode::Char('0') => {
                self.zoom_to_root();
            }
            KeyCode::Char('i') => {
                if LayoutTier::from_width(self.last_area.width) == LayoutTier::Compact {
                    self.focus = Focus::InspectorView;
                } else {
                    self.inspector.visible = !self.inspector.visible;
                    if !self.inspector.visible && self.focus.is_inspector() {
                        self.focus = Focus::Main;
                    }
                }
            }
            KeyCode::Char('n') => {
                let parent_id = self
                    .current_task()
                    .and_then(|i| self.snap.parent_id(&i.id).map(str::to_string))
                    .or_else(|| self.tasks.zoom_root.clone());
                self.open_capture(CaptureKind::TaskSibling { parent_id }, String::new(), None);
            }
            KeyCode::Char('N') => {
                if let Some(item) = self.current_task() {
                    self.open_capture(
                        CaptureKind::TaskChild {
                            parent_id: item.id.clone(),
                            parent_title: item.title.clone(),
                        },
                        String::new(),
                        None,
                    );
                } else if let Some(ref zr) = self.tasks.zoom_root {
                    if let Some(root_item) = self.snap.get(zr) {
                        self.open_capture(
                            CaptureKind::TaskChild {
                                parent_id: root_item.id.clone(),
                                parent_title: root_item.title.clone(),
                            },
                            String::new(),
                            None,
                        );
                    }
                } else {
                    self.open_capture(
                        CaptureKind::TaskSibling { parent_id: None },
                        String::new(),
                        None,
                    );
                }
            }
            _ => self.handle_common_task_action_key(key),
        }
    }

    fn handle_now_key(&mut self, key: KeyEvent) {
        let rows = views::now::build_now_rows(&self.snap, &self.tasks);
        let item_ids: Vec<String> = rows
            .iter()
            .filter_map(|r| match r {
                NowRow::Item { id, .. } => Some(id.clone()),
                NowRow::Header { .. } => None,
            })
            .collect();
        let cur_idx = self
            .tasks
            .selected_id
            .as_deref()
            .and_then(|id| item_ids.iter().position(|x| x == id));

        match key.code {
            KeyCode::Down => {
                if let Some(idx) = cur_idx {
                    if idx + 1 < item_ids.len() {
                        self.tasks.selected_id = Some(item_ids[idx + 1].clone());
                        self.inspector.scroll = 0;
                    }
                } else if let Some(first) = item_ids.first() {
                    self.tasks.selected_id = Some(first.clone());
                }
            }
            KeyCode::Up => {
                if let Some(idx) = cur_idx {
                    if idx > 0 {
                        self.tasks.selected_id = Some(item_ids[idx - 1].clone());
                        self.inspector.scroll = 0;
                    }
                } else if let Some(first) = item_ids.first() {
                    self.tasks.selected_id = Some(first.clone());
                }
            }
            KeyCode::Left => {
                if !self.tasks.undated_folded {
                    self.tasks.undated_folded = true;
                    self.ensure_valid_task_selection();
                }
            }
            KeyCode::Right => {
                if self.tasks.undated_folded {
                    self.tasks.undated_folded = false;
                    self.ensure_valid_task_selection();
                }
            }
            KeyCode::Enter => {
                if item_ids.is_empty() && self.tasks.undated_folded {
                    self.tasks.undated_folded = false;
                    self.ensure_valid_task_selection();
                } else if self.current_task().is_some() {
                    self.enter_inspector_edit(0);
                }
            }
            KeyCode::Char('z') => {
                if let Some(id) = self.tasks.selected_id.clone() {
                    self.zoom_into(&id);
                }
            }
            KeyCode::Backspace | KeyCode::Char('Z') => self.zoom_out_one_level(),
            KeyCode::Char('0') => self.zoom_to_root(),
            KeyCode::Char('i') => {
                if LayoutTier::from_width(self.last_area.width) == LayoutTier::Compact {
                    self.focus = Focus::InspectorView;
                } else {
                    self.inspector.visible = !self.inspector.visible;
                    if !self.inspector.visible && self.focus.is_inspector() {
                        self.focus = Focus::Main;
                    }
                }
            }
            KeyCode::Char('n') => {
                self.open_capture(
                    CaptureKind::TaskSibling {
                        parent_id: self.tasks.zoom_root.clone(),
                    },
                    String::new(),
                    None,
                );
            }
            KeyCode::Char('N') => {
                if let Some(item) = self.current_task() {
                    self.open_capture(
                        CaptureKind::TaskChild {
                            parent_id: item.id.clone(),
                            parent_title: item.title.clone(),
                        },
                        String::new(),
                        None,
                    );
                }
            }
            _ => self.handle_common_task_action_key(key),
        }
    }

    fn handle_calendar_key(&mut self, key: KeyEvent) {
        let on_agenda = self.focus == Focus::CalendarAgenda;

        // Month/year jumps and `t` today work from both Grid and Agenda.
        match key.code {
            KeyCode::Char('[') => {
                self.set_calendar_date(dates::add_months(self.tasks.cal_date, -1));
                return;
            }
            KeyCode::Char(']') => {
                self.set_calendar_date(dates::add_months(self.tasks.cal_date, 1));
                return;
            }
            KeyCode::Char('{') => {
                self.set_calendar_date(dates::add_months(self.tasks.cal_date, -12));
                return;
            }
            KeyCode::Char('}') => {
                self.set_calendar_date(dates::add_months(self.tasks.cal_date, 12));
                return;
            }
            KeyCode::Char('t') => {
                let live_today = self.bridge.notebook().now().date_naive();
                if live_today != self.snap.today() {
                    let _ = self.refresh_tasks();
                }
                let today = self.snap.today();
                self.tasks.cal_top_week =
                    crate::tui::state::sunday_of_week(today) - TimeDelta::days(7);
                self.set_calendar_date(today);
                return;
            }
            KeyCode::Char('i') => {
                if LayoutTier::from_width(self.last_area.width) == LayoutTier::Compact {
                    self.focus = Focus::InspectorView;
                } else {
                    self.inspector.visible = !self.inspector.visible;
                    if !self.inspector.visible && self.focus.is_inspector() {
                        self.focus = self.primary_focus_for_current_view();
                    }
                }
                return;
            }
            KeyCode::Char('n') => {
                let d = self.tasks.cal_date;
                let seed = format!(" {}", d.format("%Y-%m-%d"));
                self.open_capture(CaptureKind::TaskOnDate { date: d }, seed, Some(0));
                return;
            }
            KeyCode::Backspace | KeyCode::Char('Z') => {
                self.zoom_out_one_level();
                return;
            }
            KeyCode::Char('0') => {
                self.zoom_to_root();
                return;
            }
            _ => {}
        }

        if on_agenda {
            let entries = views::calendar::day_entries_for(
                &self.snap,
                &self.tasks,
                self.tasks.cal_date,
            );
            match key.code {
                KeyCode::Down => {
                    if self.tasks.cal_agenda_idx + 1 < entries.len() {
                        self.tasks.cal_agenda_idx += 1;
                        self.sync_calendar_selected_id();
                        self.inspector.scroll = 0;
                    }
                }
                KeyCode::Up => {
                    if self.tasks.cal_agenda_idx > 0 {
                        self.tasks.cal_agenda_idx -= 1;
                        self.sync_calendar_selected_id();
                        self.inspector.scroll = 0;
                    }
                }
                KeyCode::Left => {
                    self.focus = Focus::CalendarGrid;
                }
                KeyCode::Enter => {
                    if !entries.is_empty() {
                        self.enter_inspector_edit(0);
                    }
                }
                KeyCode::Char('N') => {
                    if let Some(item) = self.current_task() {
                        self.open_capture(
                            CaptureKind::TaskChild {
                                parent_id: item.id.clone(),
                                parent_title: item.title.clone(),
                            },
                            String::new(),
                            None,
                        );
                    }
                }
                _ => self.handle_common_task_action_key(key),
            }
        } else {
            // Calendar Month Grid focused.
            match key.code {
                KeyCode::Left => {
                    if let Some(d) = self.tasks.cal_date.checked_sub_signed(TimeDelta::days(1)) {
                        self.set_calendar_date(d);
                    }
                }
                KeyCode::Right => {
                    if let Some(d) = self.tasks.cal_date.checked_add_signed(TimeDelta::days(1)) {
                        self.set_calendar_date(d);
                    }
                }
                KeyCode::Up => {
                    if let Some(d) = self.tasks.cal_date.checked_sub_signed(TimeDelta::days(7)) {
                        self.set_calendar_date(d);
                    }
                }
                KeyCode::Down => {
                    if let Some(d) = self.tasks.cal_date.checked_add_signed(TimeDelta::days(7)) {
                        self.set_calendar_date(d);
                    }
                }
                KeyCode::Enter => {
                    self.focus = Focus::CalendarAgenda;
                    self.sync_calendar_selected_id();
                }
                KeyCode::Char('a') | KeyCode::Char('.') => {
                    self.tasks.show_closed = !self.tasks.show_closed;
                    self.sync_calendar_selected_id();
                }
                KeyCode::Char('f') => {
                    self.tasks.focus_only = !self.tasks.focus_only;
                    self.sync_calendar_selected_id();
                }
                KeyCode::Char('u') => self.undo_active_plane(),
                KeyCode::Char('U') => self.redo_active_plane(),
                _ => {}
            }
        }
    }

    fn set_calendar_date(&mut self, date: NaiveDate) {
        use chrono::Datelike;
        if (1900..=2999).contains(&date.year()) {
            self.tasks.cal_date = date;
            self.tasks.ensure_cal_date_visible();
            self.tasks.cal_agenda_idx = 0;
            self.sync_calendar_selected_id();
        }
    }

    fn handle_board_key(&mut self, key: KeyEvent) {
        let cols_len = views::board::board_columns(&self.snap, &self.tasks).len();
        if cols_len == 0 {
            return;
        }
        self.sync_board_selected_id();

        match key.code {
            KeyCode::Left => {
                if self.tasks.board_col > 0 {
                    self.tasks.board_col -= 1;
                    if self.tasks.board_col < self.tasks.board_col_offset {
                        self.tasks.board_col_offset = self.tasks.board_col;
                    }
                    self.sync_board_selected_id();
                    self.inspector.scroll = 0;
                }
            }
            KeyCode::Right => {
                if self.tasks.board_col + 1 < cols_len {
                    self.tasks.board_col += 1;
                    if self.tasks.board_col >= self.tasks.board_col_offset + 2 {
                        self.tasks.board_col_offset = self.tasks.board_col - 1;
                    }
                    self.sync_board_selected_id();
                    self.inspector.scroll = 0;
                }
            }
            KeyCode::Down => {
                let col_items_len = views::board::board_columns(&self.snap, &self.tasks)
                    .get(self.tasks.board_col)
                    .map(|(_, list)| list.len())
                    .unwrap_or(0);
                if self.tasks.board_row + 1 < col_items_len {
                    self.tasks.board_row += 1;
                    self.sync_board_selected_id();
                    self.inspector.scroll = 0;
                }
            }
            KeyCode::Up => {
                if self.tasks.board_row > 0 {
                    self.tasks.board_row -= 1;
                    self.sync_board_selected_id();
                    self.inspector.scroll = 0;
                }
            }
            KeyCode::Char('<') => {
                if self.focus == Focus::Main && self.tasks.view == TasksView::Board {
                    self.shift_board_card(-1);
                }
            }
            KeyCode::Char('>') => {
                if self.focus == Focus::Main && self.tasks.view == TasksView::Board {
                    self.shift_board_card(1);
                }
            }
            KeyCode::Char('i') => {
                if LayoutTier::from_width(self.last_area.width) == LayoutTier::Compact {
                    self.board_inspector_open = true;
                    self.focus = Focus::InspectorView;
                } else {
                    self.board_inspector_open = !self.board_inspector_open;
                    if !self.board_inspector_open && self.focus.is_inspector() {
                        self.focus = Focus::Main;
                    }
                }
            }
            KeyCode::Enter => {
                if self.current_task().is_some() {
                    self.board_inspector_open = true;
                    self.enter_inspector_edit(0);
                }
            }
            KeyCode::Char('n') => {
                let col_status = views::board::board_columns(&self.snap, &self.tasks)
                    .get(self.tasks.board_col)
                    .map(|(name, _)| name.clone())
                    .unwrap_or_else(|| "todo".to_string());
                self.open_capture(
                    CaptureKind::TaskInColumn {
                        status: col_status,
                        parent_id: self.tasks.zoom_root.clone(),
                    },
                    String::new(),
                    None,
                );
            }
            KeyCode::Char('N') => {
                if let Some(item) = self.current_task() {
                    self.open_capture(
                        CaptureKind::TaskChild {
                            parent_id: item.id.clone(),
                            parent_title: item.title.clone(),
                        },
                        String::new(),
                        None,
                    );
                }
            }
            KeyCode::Backspace | KeyCode::Char('Z') => self.zoom_out_one_level(),
            KeyCode::Char('0') => self.zoom_to_root(),
            _ => self.handle_common_task_action_key(key),
        }
    }

    fn shift_board_card(&mut self, dir: i32) {
        let (card_id, card_type, card_is_live_repeating, target_col, target_col_name) = {
            let cols = views::board::board_columns(&self.snap, &self.tasks);
            let Some((_, cur_list)) = cols.get(self.tasks.board_col) else {
                return;
            };
            let Some(&card) = cur_list.get(self.tasks.board_row) else {
                return;
            };
            let next_col = if dir < 0 {
                let Some(c) = self.tasks.board_col.checked_sub(1) else {
                    return;
                };
                c
            } else {
                let c = self.tasks.board_col + 1;
                if c >= cols.len() {
                    return;
                }
                c
            };
            (
                card.id.clone(),
                card.item_type.clone(),
                card.repeat.is_some() && self.snap.is_live(card),
                next_col,
                cols[next_col].0.clone(),
            )
        };

        // Map column name onto the card's own TypeSpec status cleanly.
        let card_spec = self.snap.config().type_or_fallback(&card_type);
        let default_spec = self
            .snap
            .config()
            .type_or_fallback(&self.snap.config().default_type);
        let mapped_status = if card_spec.has_status(&target_col_name) {
            target_col_name.clone()
        } else {
            let target_state = default_spec.state(&target_col_name);
            card_spec
                .status_for(target_state)
                .unwrap_or(&target_col_name)
                .to_string()
        };

        // Recurring completion consistency: moving a live repeating item into `State::Done`
        // advances it to its next occurrence via `Notebook::finish` (matching `x`), while
        // `State::Dropped` (`archived`/`dropped`) still closes the series permanently.
        if card_is_live_repeating && card_spec.state(&mapped_status) == State::Done {
            match self.bridge.notebook().finish(&card_id, None, None, false) {
                Ok(updated) => {
                    let _ = self.refresh_tasks();
                    let still_live = self
                        .snap
                        .get(&card_id)
                        .is_some_and(|i| self.snap.is_live(i));
                    self.tasks.selected_id = Some(card_id);
                    self.sync_board_selected_id_preserving();
                    if still_live {
                        self.set_toast(
                            format!("Completed “{}” (advanced)", updated.title),
                            ToastLevel::Ok,
                        );
                    } else {
                        self.set_toast(
                            format!("Completed “{}” → {}", updated.title, updated.status),
                            ToastLevel::Ok,
                        );
                    }
                }
                Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
            }
            return;
        }

        match self.bridge.notebook().update(
            &card_id,
            UpdatePatch {
                status: PatchField::Set(mapped_status.clone()),
                ..Default::default()
            },
        ) {
            Ok(updated) => {
                let _ = self.refresh_tasks();
                let new_cols = views::board::board_columns(&self.snap, &self.tasks);
                if target_col < new_cols.len() {
                    self.tasks.board_col = target_col;
                    if self.tasks.board_col < self.tasks.board_col_offset {
                        self.tasks.board_col_offset = self.tasks.board_col;
                    } else if self.tasks.board_col >= self.tasks.board_col_offset + 2 {
                        self.tasks.board_col_offset = self.tasks.board_col.saturating_sub(1);
                    }
                    if let Some(pos) = new_cols[target_col].1.iter().position(|i| i.id == card_id)
                    {
                        self.tasks.board_row = pos;
                    } else {
                        self.tasks.board_row = 0;
                    }
                }
                self.tasks.selected_id = Some(card_id);
                self.set_toast(
                    format!("Moved “{}” → {mapped_status}", updated.title),
                    ToastLevel::Ok,
                );
            }
            Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
        }
    }

    fn handle_history_key(&mut self, key: KeyEvent) {
        if self.focus == Focus::HistoryDiff {
            match key.code {
                KeyCode::Down => {
                    self.tasks.history_diff_scroll =
                        self.tasks.history_diff_scroll.saturating_add(1);
                    return;
                }
                KeyCode::Up => {
                    self.tasks.history_diff_scroll =
                        self.tasks.history_diff_scroll.saturating_sub(1);
                    return;
                }
                KeyCode::Left => {
                    self.focus = Focus::Main;
                    return;
                }
                _ => {}
            }
        }

        let filtered_len = views::history::filtered_commits(&self.tasks).len();
        match key.code {
            KeyCode::Down => {
                if self.tasks.history_idx + 1 < filtered_len {
                    self.tasks.history_idx += 1;
                    self.tasks.history_diff_scroll = 0;
                    self.refresh_selected_history_diff();
                }
            }
            KeyCode::Up => {
                if self.tasks.history_idx > 0 {
                    self.tasks.history_idx -= 1;
                    self.tasks.history_diff_scroll = 0;
                    self.refresh_selected_history_diff();
                }
            }
            KeyCode::Right | KeyCode::Enter => {
                if filtered_len > 0 {
                    self.focus = Focus::HistoryDiff;
                }
            }
            KeyCode::Char('f') => {
                self.tasks.history_plane = self.tasks.history_plane.next();
                self.tasks.history_idx = 0;
                self.tasks.history_diff_scroll = 0;
                self.refresh_selected_history_diff();
            }
            KeyCode::Char('u') => {
                self.handle_history_undo();
            }
            KeyCode::Char('r') => {
                self.handle_history_restore_prompt();
            }
            _ => {}
        }
    }

    fn handle_common_task_action_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('a') | KeyCode::Char('.') => {
                self.tasks.show_closed = !self.tasks.show_closed;
                self.ensure_valid_task_selection();
                return;
            }
            KeyCode::Char('f') => {
                self.tasks.focus_only = !self.tasks.focus_only;
                self.ensure_valid_task_selection();
                return;
            }
            KeyCode::Char('u') => {
                self.undo_active_plane();
                return;
            }
            KeyCode::Char('U') => {
                self.redo_active_plane();
                return;
            }
            _ => {}
        }

        let Some(item) = self.current_task().cloned() else {
            return;
        };

        match key.code {
            KeyCode::Char('E') => {
                if let Some(ed) = self.task_editor.as_ref().filter(|e| e.dirty) {
                    self.input_mode = InputMode::Confirm(ConfirmAction::DiscardTaskDescChanges {
                        title: ed.target_title.clone(),
                    });
                    return;
                }
                self.pending_editor = Some(ExternalEditorRequest::TaskDescription {
                    item_id: item.id.clone(),
                    item_title: item.title.clone(),
                    initial_content: item.body.clone(),
                });
            }
            KeyCode::Char('x') => {
                // Guard containers that still have live subtasks so a single stray `x`
                // cannot silently hide an entire project or area.
                let is_live_container = self.snap.is_live(&item) && self.snap.is_place(&item);
                let live_children = if is_live_container {
                    self.snap
                        .descendants(&item.id)
                        .into_iter()
                        .filter(|d| self.snap.is_live(d))
                        .count()
                } else {
                    0
                };
                if live_children > 0 {
                    self.input_mode = InputMode::Confirm(ConfirmAction::CloseContainer {
                        id: item.id,
                        title: item.title,
                        live_children,
                    });
                } else {
                    match self.bridge.notebook().toggle(&item.id) {
                        Ok(updated) => {
                            let st = updated.status.clone();
                            let closed_now = self
                                .snap
                                .config()
                                .state(&updated.item_type, &st)
                                .is_closed();
                            let _ = self.refresh_all();
                            let hint = if closed_now && !self.tasks.show_closed {
                                " (hidden — press a to view closed, u to undo)"
                            } else {
                                ""
                            };
                            self.set_toast(
                                format!("“{}” → {st}{hint}", updated.title),
                                ToastLevel::Ok,
                            );
                        }
                        Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
                    }
                }
            }
            KeyCode::Char('*') => match self.bridge.notebook().focus(&item.id, None) {
                Ok(updated) => {
                    let on = updated.focus;
                    let _ = self.refresh_tasks();
                    self.set_toast(
                        if on {
                            format!("★ Focused “{}”", updated.title)
                        } else {
                            format!("Unfocused “{}”", updated.title)
                        },
                        ToastLevel::Ok,
                    );
                }
                Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
            },
            KeyCode::Char('s') => {
                // Quick-cycle only through LIVE statuses so tapping `s` never unexpectedly
                // vanishes a task or hides a whole project. Use `x` or the Inspector dropdown
                // to mark an item done/archived.
                let spec = self.snap.effective_type(&item);
                let live_statuses: Vec<&str> = spec
                    .statuses
                    .iter()
                    .filter(|(_, st)| !st.is_closed())
                    .map(|(n, _)| n.as_str())
                    .collect();
                if live_statuses.len() <= 1 {
                    self.set_toast(
                        "Use Inspector (Enter) or x to change this item's status",
                        ToastLevel::Info,
                    );
                    return;
                }
                let cur = self.snap.status(&item);
                let pos = live_statuses
                    .iter()
                    .position(|n| *n == cur)
                    .unwrap_or(live_statuses.len() - 1);
                let next = live_statuses[(pos + 1) % live_statuses.len()].to_string();
                match self.bridge.notebook().update(
                    &item.id,
                    UpdatePatch {
                        status: PatchField::Set(next.clone()),
                        ..Default::default()
                    },
                ) {
                    Ok(updated) => {
                        let _ = self.refresh_all();
                        self.set_toast(
                            format!("“{}” status → {next}", updated.title),
                            ToastLevel::Ok,
                        );
                    }
                    Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
                }
            }
            KeyCode::Char('p') => {
                let next_p = match item.priority {
                    Priority::Normal => Priority::High,
                    Priority::High => Priority::Low,
                    Priority::Low => Priority::Normal,
                };
                match self.bridge.notebook().update(
                    &item.id,
                    UpdatePatch {
                        priority: Some(next_p),
                        ..Default::default()
                    },
                ) {
                    Ok(updated) => {
                        let _ = self.refresh_tasks();
                        self.set_toast(
                            format!("“{}” priority → {next_p}", updated.title),
                            ToastLevel::Ok,
                        );
                    }
                    Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
                }
            }
            KeyCode::Char('S') => match self.bridge.notebook().skip(&item.id) {
                Ok(updated) => {
                    let _ = self.refresh_tasks();
                    let when = self
                        .snap
                        .get(&updated.id)
                        .and_then(|i| self.snap.when(i))
                        .unwrap_or_default();
                    self.set_toast(
                        format!("Skipped “{}” → {when}", updated.title),
                        ToastLevel::Ok,
                    );
                }
                Err(e) => self.set_toast(e.to_string(), ToastLevel::Warn),
            },
            KeyCode::Char('g') => {
                self.open_capture(
                    CaptureKind::TaskLog {
                        item_id: item.id,
                        item_title: item.title,
                    },
                    String::new(),
                    None,
                );
            }
            KeyCode::Char('m') => {
                let seed = self
                    .snap
                    .parent(&item)
                    .map(|p| self.snap.mention(p))
                    .unwrap_or_default();
                self.open_capture(
                    CaptureKind::MoveTask {
                        item_id: item.id,
                        item_title: item.title,
                    },
                    seed,
                    None,
                );
            }
            KeyCode::Char('o') => {
                self.open_task_target(&item);
            }
            KeyCode::Char('w') => {
                self.open_or_create_task_kb_doc(&item);
            }
            KeyCode::Char('D') => {
                let child_count = self.snap.descendants(&item.id).len();
                self.input_mode = InputMode::Confirm(ConfirmAction::DeleteTask {
                    id: item.id,
                    title: item.title,
                    child_count,
                });
            }
            _ => {}
        }
    }

    fn current_task(&self) -> Option<&Item> {
        self.tasks
            .selected_id
            .as_deref()
            .and_then(|id| self.snap.get(id))
    }

    fn zoom_into(&mut self, id: &str) {
        if self.snap.get(id).is_none() {
            return;
        }
        self.tasks.zoom_root = Some(id.to_string());
        self.tasks.tree_scroll = 0;
        self.tasks.folded.remove(id);
        self.ensure_valid_task_selection();
    }

    fn zoom_out_one_level(&mut self) {
        if let Some(exited_id) = self.tasks.zoom_root.take() {
            self.tasks.zoom_root = self.snap.parent_id(&exited_id).map(str::to_string);
            self.tasks.selected_id = Some(exited_id);
            self.tasks.tree_scroll = 0;
            self.ensure_valid_task_selection();
        }
    }

    fn zoom_to_root(&mut self) {
        if self.tasks.zoom_root.is_some() {
            self.tasks.zoom_root = None;
            self.tasks.tree_scroll = 0;
            self.ensure_valid_task_selection();
        }
    }

    fn reorder_selected_task(&mut self, dir: i32) {
        let Some(id) = self.tasks.selected_id.clone() else {
            return;
        };
        match self.bridge.notebook().reorder(&id, dir) {
            Ok(_) => {
                let _ = self.refresh_tasks();
                self.tasks.selected_id = Some(id);
            }
            Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
        }
    }

    // =========================================================================
    // Plane 2 (`KB`) Key Handling
    // =========================================================================

    fn handle_kb_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('u') => {
                self.undo_active_plane();
                return;
            }
            KeyCode::Char('U') => {
                self.redo_active_plane();
                return;
            }
            KeyCode::Char('n') => {
                let scope = self.active_kb_creation_scope();
                self.open_capture(CaptureKind::KbNote { scope }, String::new(), None);
                return;
            }
            KeyCode::Char('N') => {
                let scope = self.active_kb_creation_scope();
                self.open_capture(CaptureKind::KbActiveDoc { scope }, String::new(), None);
                return;
            }
            KeyCode::Char('A') => {
                let scope = self.active_kb_creation_scope();
                self.open_capture(CaptureKind::KbSource { scope }, String::new(), None);
                return;
            }
            KeyCode::Char('I') => {
                let scope = self.active_kb_creation_scope();
                self.open_capture(CaptureKind::KbIdea { scope }, String::new(), None);
                return;
            }
            KeyCode::Char('T') => {
                self.open_spawn_task_from_kb();
                return;
            }
            KeyCode::Char('[') => {
                self.kb.scopes_drawer_open = !self.kb.scopes_drawer_open;
                if self.kb.scopes_drawer_open {
                    self.focus = Focus::KbScopes;
                } else if self.focus == Focus::KbScopes {
                    self.focus = Focus::KbEntries;
                }
                return;
            }
            KeyCode::Char('|') => {
                self.cycle_kb_split();
                return;
            }
            KeyCode::Char('P') => {
                self.pin_current_kb_entry();
                return;
            }
            KeyCode::Char('F') => {
                self.toggle_zen_mode();
                return;
            }
            _ => {}
        }

        match self.focus {
            Focus::PinnedPane => self.handle_pinned_pane_key(key),
            Focus::KbScopes => self.handle_kb_scopes_key(key),
            Focus::KbPreview | Focus::InspectorView => self.handle_kb_preview_key(key),
            Focus::KbConnections => self.handle_kb_connections_key(key),
            _ => self.handle_kb_entries_key(key),
        }
    }

    fn handle_kb_scopes_key(&mut self, key: KeyEvent) {
        let len = self.kb.scope_rows.len();
        if len == 0 {
            return;
        }

        match key.code {
            KeyCode::Down => {
                self.kb.scope_scroll_manual = false;
                let mut next = self.kb.scope_idx + 1;
                while next < len && matches!(self.kb.scope_rows[next], ScopeRow::Divider) {
                    next += 1;
                }
                if next < len {
                    self.select_kb_scope_row(next, false);
                }
            }
            KeyCode::Up => {
                self.kb.scope_scroll_manual = false;
                let mut prev = self.kb.scope_idx;
                while prev > 0 {
                    prev -= 1;
                    if !matches!(self.kb.scope_rows[prev], ScopeRow::Divider) {
                        self.select_kb_scope_row(prev, false);
                        break;
                    }
                }
            }
            KeyCode::Left => {
                self.kb.scope_scroll_manual = false;
                if let Some(ScopeRow::Scope {
                    scope,
                    has_children,
                    folded,
                    ..
                }) = self.kb.scope_rows.get(self.kb.scope_idx).cloned()
                {
                    if has_children && !folded {
                        self.kb.folded_scopes.insert(scope);
                        self.refilter_kb_from_cache();
                    } else if let Some((parent, _)) = scope.rsplit_once('/') {
                        if let Some(pos) = self.kb.scope_rows.iter().position(
                            |r| matches!(r, ScopeRow::Scope { scope: s, .. } if s == parent),
                        ) {
                            self.select_kb_scope_row(pos, false);
                        }
                    }
                }
            }
            KeyCode::Right | KeyCode::Enter => {
                self.kb.scope_scroll_manual = false;
                if key.code != KeyCode::Enter {
                    if let Some(ScopeRow::Scope {
                        scope,
                        has_children: true,
                        folded: true,
                        ..
                    }) = self.kb.scope_rows.get(self.kb.scope_idx).cloned()
                    {
                        self.kb.folded_scopes.remove(&scope);
                        self.refilter_kb_from_cache();
                        return;
                    }
                }
                if self.last_area.width < 100 {
                    self.kb.scopes_drawer_open = false;
                }
                self.focus = Focus::KbEntries;
            }
            _ => {}
        }
    }

    fn select_kb_scope_row(&mut self, idx: usize, on_chevron: bool) {
        let Some(row) = self.kb.scope_rows.get(idx).cloned() else {
            return;
        };
        if matches!(row, ScopeRow::Divider) {
            return;
        }
        self.kb.scope_idx = idx;
        self.kb.scope_scroll_manual = false;

        match row {
            ScopeRow::Lens { lens, .. } => {
                self.kb.lens = lens;
                self.kb.selected_scope = None;
                self.kb.scope_filter = KbScopeFilter::All;
                self.refilter_kb_from_cache();
            }
            ScopeRow::Scope {
                scope,
                has_children,
                ..
            } => {
                if on_chevron && has_children {
                    toggle_set(&mut self.kb.folded_scopes, &scope);
                } else {
                    self.kb.selected_scope = Some(scope);
                    self.kb.scope_filter = KbScopeFilter::All;
                }
                self.refilter_kb_from_cache();
            }
            ScopeRow::Divider => {}
        }
    }

    fn handle_kb_entries_key(&mut self, key: KeyEvent) {
        let paths: Vec<String> = if !self.kb.search_query.trim().is_empty() {
            self.kb.search_hits.iter().map(|h| h.path.clone()).collect()
        } else {
            self.kb
                .entries
                .iter()
                .map(|e| e.path().to_string())
                .collect()
        };
        let cur_idx = self
            .kb
            .selected_path
            .as_deref()
            .and_then(|p| paths.iter().position(|x| x == p));

        match key.code {
            KeyCode::Down => {
                if let Some(idx) = cur_idx {
                    if idx + 1 < paths.len() {
                        self.select_kb_entry(&paths[idx + 1]);
                    }
                } else if let Some(first) = paths.first() {
                    self.select_kb_entry(first);
                }
            }
            KeyCode::Up => {
                if let Some(idx) = cur_idx {
                    if idx > 0 {
                        self.select_kb_entry(&paths[idx - 1]);
                    }
                } else if let Some(first) = paths.first() {
                    self.select_kb_entry(first);
                }
            }
            KeyCode::Left => {
                if self.last_area.width < 100 {
                    self.kb.scopes_drawer_open = true;
                }
                self.focus = Focus::KbScopes;
            }
            KeyCode::Right | KeyCode::Enter => {
                if self.kb.current_entry.is_some() {
                    self.focus = Focus::KbPreview;
                }
            }
            KeyCode::Char('f') => {
                if self.kb.selected_scope.is_some() {
                    self.kb.scope_filter = self.kb.scope_filter.next();
                    self.refilter_kb_from_cache();
                }
            }
            _ => self.handle_common_kb_entry_action_key(key),
        }
    }

    fn handle_kb_preview_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Down => {
                self.kb.preview_scroll = self.kb.preview_scroll.saturating_add(1);
            }
            KeyCode::Up => {
                self.kb.preview_scroll = self.kb.preview_scroll.saturating_sub(1);
            }
            KeyCode::Left => {
                if self.split.zen_maximized {
                    // Stay in the maximized pane.
                } else if self.split.pinned.is_some() {
                    self.focus = Focus::PinnedPane;
                } else {
                    self.focus = Focus::KbEntries;
                }
            }
            KeyCode::Backspace => {
                self.kb_nav_back();
            }
            KeyCode::Char('c') => {
                self.kb.show_connections = !self.kb.show_connections;
            }
            _ => self.handle_common_kb_entry_action_key(key),
        }
    }

    fn handle_kb_connections_key(&mut self, key: KeyEvent) {
        let len = self.kb.connections.len();
        match key.code {
            KeyCode::Down => {
                if self.kb.connection_idx + 1 < len {
                    self.kb.connection_idx += 1;
                }
            }
            KeyCode::Up => {
                if self.kb.connection_idx > 0 {
                    self.kb.connection_idx -= 1;
                } else {
                    self.focus = Focus::KbPreview;
                }
            }
            KeyCode::Left => {
                if self.split.zen_maximized {
                    // Stay in the maximized pane.
                } else if self.split.pinned.is_some() {
                    self.focus = Focus::PinnedPane;
                } else {
                    self.focus = Focus::KbEntries;
                }
            }
            KeyCode::Enter => {
                self.activate_kb_connection();
            }
            KeyCode::Char('c') => {
                self.kb.show_connections = false;
                self.focus = Focus::KbPreview;
            }
            KeyCode::Backspace => {
                self.kb_nav_back();
            }
            _ => self.handle_common_kb_entry_action_key(key),
        }
    }

    fn handle_common_kb_entry_action_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('g') => {
                if !self.kb.connections.is_empty() {
                    self.kb.show_connections = true;
                    self.focus = Focus::KbConnections;
                } else {
                    self.set_toast("No connections on this entry", ToastLevel::Info);
                }
                return;
            }
            KeyCode::Char('v') => {
                if self
                    .kb
                    .current_entry
                    .as_ref()
                    .is_some_and(KbEntry::is_source)
                {
                    self.kb.viewing_extracted = !self.kb.viewing_extracted;
                    self.kb.preview_scroll = 0;
                }
                return;
            }
            _ => {}
        }

        let Some(entry) = self.kb.current_entry.clone() else {
            return;
        };

        match key.code {
            KeyCode::Char('i') => {
                self.open_markdown_editor();
            }
            KeyCode::Char('e') => {
                self.enter_inspector_edit(0);
            }
            KeyCode::Char('E') => {
                self.edit_current_in_external_editor();
            }
            KeyCode::Char('o') => {
                self.open_current_kb_entry();
            }
            KeyCode::Char('s') => {
                self.cycle_kb_status(&entry, 1);
            }
            KeyCode::Char('m') => {
                let path = entry.path().to_string();
                self.open_capture(CaptureKind::MoveKb { old_path: path.clone() }, path, None);
            }
            KeyCode::Char('D') => {
                let path = entry.path().to_string();
                let title = entry.title().to_string();
                let backlinks = self
                    .kb
                    .connections
                    .iter()
                    .filter(|c| matches!(c, ConnectionTarget::Backlink { .. }))
                    .count();
                let linked_tasks = self
                    .kb
                    .connections
                    .iter()
                    .filter(|c| matches!(c, ConnectionTarget::Task { .. }))
                    .count();
                self.input_mode = InputMode::Confirm(ConfirmAction::DeleteKb {
                    path,
                    title,
                    backlinks,
                    linked_tasks,
                });
            }
            _ => {}
        }
    }

    fn select_kb_entry(&mut self, path: &str) {
        if self.kb.selected_path.as_deref() != Some(path) {
            self.kb.selected_path = Some(path.to_string());
            self.kb.preview_scroll = 0;
            self.kb.viewing_extracted = false;
            self.kb.connection_idx = 0;
            self.load_selected_kb_detail();
        }
    }

    // =========================================================================
    // In-TUI Markdown Editor & Light Tiling / Pinned Split Panes
    // =========================================================================

    fn kb_right_focus(&self) -> Focus {
        if self.editor.is_some() {
            Focus::KbEditor
        } else {
            Focus::KbPreview
        }
    }

    fn open_markdown_editor(&mut self) {
        let Some(entry) = self.kb.current_entry.clone() else {
            self.set_toast("No KB entry selected to edit", ToastLevel::Info);
            return;
        };
        if let Some(ref existing) = self.editor {
            if existing.target_path == entry.path() {
                self.focus = Focus::KbEditor;
                return;
            }
            if existing.dirty {
                let title = existing.target_title.clone();
                self.input_mode = InputMode::Confirm(ConfirmAction::DiscardEditorChanges { title });
                return;
            }
        }
        let scope_hint = entry_scope(&entry).or_else(|| self.kb.selected_scope.clone());
        let ed = MarkdownEditor::open(entry.path(), entry.title(), entry.body());
        self.editor = Some(ed);
        self.rebuild_link_candidates(scope_hint.as_deref());
        self.focus = Focus::KbEditor;
        if self.split.pinned.is_some() {
            self.refresh_pinned_caches();
        }
    }

    fn save_active_editor(&mut self) -> bool {
        let Some((path, base_body, new_body)) = self
            .editor
            .as_ref()
            .map(|ed| (ed.target_path.clone(), ed.base_body.clone(), ed.text()))
        else {
            return false;
        };

        match self
            .bridge
            .vault_mut()
            .update_entry_body_checked(&path, Some(&base_body), &new_body)
        {
            Ok(updated) => {
                if let Some(ref mut ed) = self.editor {
                    ed.base_body = updated.body().to_string();
                    ed.mark_saved();
                }
                let _ = self.refresh_kb();
                let filename = path.rsplit('/').next().unwrap_or(&path);
                self.set_toast(format!("Saved {filename}"), ToastLevel::Ok);
                true
            }
            Err(BnError::Conflict(msg)) => {
                if let Some(ref mut ed) = self.editor {
                    ed.dirty = true;
                }
                self.set_toast(
                    format!("Conflict: {msg} (draft kept open)"),
                    ToastLevel::Error,
                );
                false
            }
            Err(e) => {
                self.set_toast(format!("Save failed: {e}"), ToastLevel::Error);
                false
            }
        }
    }

    fn request_close_editor(&mut self) {
        let Some((dirty, title)) = self
            .editor
            .as_ref()
            .map(|ed| (ed.dirty, ed.target_title.clone()))
        else {
            return;
        };

        if !dirty {
            self.editor = None;
            self.focus = Focus::KbPreview;
            let _ = self.refresh_kb();
        } else {
            self.input_mode = InputMode::Confirm(ConfirmAction::DiscardEditorChanges { title });
        }
    }

    fn handle_kb_editor_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // Intercept `Ctrl-w` for split-pane / window-manager chords instead of deleting a word.
        if ctrl && matches!(key.code, KeyCode::Char('w') | KeyCode::Char('W')) {
            self.split.awaiting_ctrl_w = true;
            return;
        }

        // Intercept `Ctrl-]` to insert `[[slug]]` from the pinned reference pane (or sibling entry).
        if ctrl && key.code == KeyCode::Char(']') {
            self.cite_from_ref_pane();
            return;
        }

        let viewport_h = self.last_area.height.saturating_sub(6).max(6) as usize;
        let action = if let Some(ref mut ed) = self.editor {
            ed.handle_key(key, &self.link_candidates, viewport_h)
        } else {
            EditorAction::None
        };

        match action {
            EditorAction::None => {}
            EditorAction::Save => {
                self.save_active_editor();
            }
            EditorAction::RequestClose => {
                self.request_close_editor();
            }
            EditorAction::CiteFromRefPane => {
                self.cite_from_ref_pane();
            }
        }
    }

    fn handle_ctrl_w_chord(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('s') | KeyCode::Char('S') => {
                if matches!(self.split.pinned, Some(PinnedPane::Sources { .. })) {
                    self.split.pinned = None;
                    self.refresh_pinned_caches();
                    if self.focus == Focus::PinnedPane {
                        self.focus = self.kb_right_focus();
                    }
                    self.set_toast("Closed Sources split", ToastLevel::Info);
                } else {
                    let scope = self.active_kb_creation_scope();
                    self.split.pinned = Some(PinnedPane::Sources {
                        scope,
                        selected_idx: 0,
                        scroll: 0,
                    });
                    self.split.zen_maximized = false;
                    self.refresh_pinned_caches();
                    if matches!(self.focus, Focus::KbScopes | Focus::KbEntries) {
                        self.focus = self.kb_right_focus();
                    }
                    self.set_toast("Pinned Sources split (Ctrl-w w to switch)", ToastLevel::Info);
                }
            }
            KeyCode::Char('t') | KeyCode::Char('T') => {
                if matches!(self.split.pinned, Some(PinnedPane::Tasks { .. })) {
                    self.split.pinned = None;
                    self.refresh_pinned_caches();
                    if self.focus == Focus::PinnedPane {
                        self.focus = self.kb_right_focus();
                    }
                    self.set_toast("Closed Tasks split", ToastLevel::Info);
                } else {
                    let scope_label = self
                        .active_kb_creation_scope()
                        .unwrap_or_else(|| "Focus & Agenda".to_string());
                    self.split.pinned = Some(PinnedPane::Tasks {
                        scope_label,
                        selected_idx: 0,
                        scroll: 0,
                    });
                    self.split.zen_maximized = false;
                    self.refresh_pinned_caches();
                    if matches!(self.focus, Focus::KbScopes | Focus::KbEntries) {
                        self.focus = self.kb_right_focus();
                    }
                    self.set_toast("Pinned Tasks split (Ctrl-w w to switch)", ToastLevel::Info);
                }
            }
            KeyCode::Char('p') | KeyCode::Char('P') => {
                self.pin_current_kb_entry();
            }
            KeyCode::Char('w') | KeyCode::Char('W') => {
                if self.split.zen_maximized {
                    self.split.zen_maximized = false;
                }
                if matches!(
                    self.focus,
                    Focus::KbEditor | Focus::KbPreview | Focus::KbConnections
                ) {
                    self.focus = if self.split.pinned.is_some() {
                        Focus::PinnedPane
                    } else {
                        Focus::KbEntries
                    };
                } else {
                    self.focus = self.kb_right_focus();
                }
            }
            KeyCode::Left => {
                if self.split.zen_maximized {
                    self.split.zen_maximized = false;
                }
                self.focus = if self.split.pinned.is_some() {
                    Focus::PinnedPane
                } else {
                    Focus::KbEntries
                };
            }
            KeyCode::Right => {
                self.focus = self.kb_right_focus();
            }
            KeyCode::Char('z') | KeyCode::Char('Z') => {
                self.toggle_zen_mode();
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => {
                if self.split.zen_maximized {
                    self.split.zen_maximized = false;
                    self.set_toast("Exited Zen mode", ToastLevel::Info);
                } else if self.split.pinned.is_some() {
                    self.split.pinned = None;
                    self.refresh_pinned_caches();
                    if self.focus == Focus::PinnedPane {
                        self.focus = self.kb_right_focus();
                    }
                    self.set_toast("Closed split pane", ToastLevel::Info);
                }
            }
            _ => {}
        }
    }

    fn cycle_kb_split(&mut self) {
        self.split.zen_maximized = false;
        match self.split.pinned {
            None => {
                let scope = self.active_kb_creation_scope();
                self.split.pinned = Some(PinnedPane::Sources {
                    scope,
                    selected_idx: 0,
                    scroll: 0,
                });
                self.refresh_pinned_caches();
                if matches!(self.focus, Focus::KbScopes | Focus::KbEntries) {
                    self.focus = self.kb_right_focus();
                }
                self.set_toast("Split: Sources", ToastLevel::Info);
            }
            Some(PinnedPane::Sources { .. }) => {
                let scope_label = self
                    .active_kb_creation_scope()
                    .unwrap_or_else(|| "Focus & Agenda".to_string());
                self.split.pinned = Some(PinnedPane::Tasks {
                    scope_label,
                    selected_idx: 0,
                    scroll: 0,
                });
                self.refresh_pinned_caches();
                if matches!(self.focus, Focus::KbScopes | Focus::KbEntries) {
                    self.focus = self.kb_right_focus();
                }
                self.set_toast("Split: Tasks", ToastLevel::Info);
            }
            Some(PinnedPane::Tasks { .. }) | Some(PinnedPane::Entry { .. }) => {
                self.split.pinned = None;
                self.refresh_pinned_caches();
                if self.focus == Focus::PinnedPane {
                    self.focus = self.kb_right_focus();
                }
                self.set_toast("Closed split pane", ToastLevel::Info);
            }
        }
    }

    fn pin_current_kb_entry(&mut self) {
        let Some(ref entry) = self.kb.current_entry else {
            self.set_toast("No KB entry selected to pin", ToastLevel::Info);
            return;
        };
        let path = entry.path().to_string();
        let title = entry.title().to_string();
        let viewing_extracted = self.kb.viewing_extracted && entry.is_source();
        self.split.pinned = Some(PinnedPane::Entry {
            path,
            viewing_extracted,
            scroll: 0,
        });
        self.split.zen_maximized = false;
        self.refresh_pinned_caches();
        if matches!(self.focus, Focus::KbScopes | Focus::KbEntries) {
            self.focus = self.kb_right_focus();
        }
        self.set_toast(format!("Pinned “{title}”"), ToastLevel::Ok);
    }

    fn toggle_zen_mode(&mut self) {
        self.split.zen_maximized = !self.split.zen_maximized;
        if self.split.zen_maximized {
            self.focus = self.kb_right_focus();
            self.set_toast("Zen mode ON (Ctrl-w z or F to restore)", ToastLevel::Info);
        } else {
            self.set_toast("Zen mode OFF", ToastLevel::Info);
        }
    }

    fn handle_pinned_pane_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Down => {
                self.scroll_pinned_pane(1);
            }
            KeyCode::Up => {
                self.scroll_pinned_pane(-1);
            }
            KeyCode::Char('v') => {
                let is_source = self
                    .pinned_entry_cache
                    .as_ref()
                    .is_some_and(|(e, _)| e.is_source());
                if let Some(PinnedPane::Entry {
                    ref mut viewing_extracted,
                    ref mut scroll,
                    ..
                }) = self.split.pinned
                {
                    if is_source {
                        *viewing_extracted = !*viewing_extracted;
                        *scroll = 0;
                    }
                }
            }
            KeyCode::Char('y') => {
                self.pinned_pane_cite();
            }
            KeyCode::Enter => match self.split.pinned.clone() {
                Some(PinnedPane::Tasks { selected_idx, .. }) => {
                    if let Some(tv) = self.pinned_tasks_cache.get(selected_idx).cloned() {
                        self.jump_to_plane1_task(&tv.id, &tv.title);
                    }
                }
                Some(PinnedPane::Sources { selected_idx, .. }) => {
                    if self.editor.is_some() {
                        self.pinned_pane_cite();
                    } else if let Some(src) = self.pinned_sources_cache.get(selected_idx).cloned() {
                        self.select_kb_entry(&src.path);
                        self.focus = Focus::KbPreview;
                    }
                }
                Some(PinnedPane::Entry { .. }) => {
                    if self.editor.is_some() {
                        self.pinned_pane_cite();
                    } else if let Some((entry, _)) = self.pinned_entry_cache.clone() {
                        self.select_kb_entry(entry.path());
                        self.focus = Focus::KbPreview;
                    }
                }
                None => {}
            },
            KeyCode::Right => {
                self.focus = self.kb_right_focus();
            }
            _ => {}
        }
    }

    fn scroll_pinned_pane(&mut self, delta: i32) {
        match self.split.pinned {
            Some(PinnedPane::Sources {
                ref mut selected_idx,
                ..
            }) => {
                let len = self.pinned_sources_cache.len();
                if len > 0 {
                    let next = (*selected_idx as isize + delta as isize)
                        .clamp(0, len as isize - 1) as usize;
                    *selected_idx = next;
                }
            }
            Some(PinnedPane::Entry { ref mut scroll, .. }) => {
                *scroll = add_u16_signed(*scroll, delta);
            }
            Some(PinnedPane::Tasks {
                ref mut selected_idx,
                ..
            }) => {
                let len = self.pinned_tasks_cache.len();
                if len > 0 {
                    let next = (*selected_idx as isize + delta as isize)
                        .clamp(0, len as isize - 1) as usize;
                    *selected_idx = next;
                }
            }
            None => {}
        }
    }

    fn cite_from_ref_pane(&mut self) {
        let Some(editor_path) = self.editor.as_ref().map(|e| e.target_path.clone()) else {
            return;
        };

        let target: Option<String> = match &self.split.pinned {
            Some(PinnedPane::Sources { selected_idx, .. }) => self
                .pinned_sources_cache
                .get(*selected_idx)
                .map(|s| s.slug.clone()),
            Some(PinnedPane::Entry { .. }) => self
                .pinned_entry_cache
                .as_ref()
                .map(|(e, _)| citation_target_for_entry(e)),
            _ => {
                // Fall back to the currently selected sibling entry in `kb.entries` (preferring sources).
                let selected_other = self
                    .kb
                    .selected_path
                    .as_deref()
                    .filter(|p| *p != editor_path.as_str())
                    .and_then(|p| self.kb.entries.iter().find(|e| e.path() == p));
                selected_other
                    .or_else(|| {
                        self.kb
                            .entries
                            .iter()
                            .find(|e| e.is_source() && e.path() != editor_path)
                    })
                    .or_else(|| self.kb.entries.iter().find(|e| e.path() != editor_path))
                    .map(citation_target_for_entry)
            }
        };

        if let Some(slug) = target {
            if let Some(ref mut ed) = self.editor {
                ed.insert_citation(&slug, None);
                ed.refresh_autocomplete(&self.link_candidates);
            }
            self.set_toast(format!("Cited [[{slug}]]"), ToastLevel::Ok);
        } else {
            self.set_toast(
                "No reference entry to cite — pin Sources with Ctrl-w s",
                ToastLevel::Info,
            );
        }
    }

    fn pinned_pane_cite(&mut self) {
        let target: Option<String> = match &self.split.pinned {
            Some(PinnedPane::Sources { selected_idx, .. }) => self
                .pinned_sources_cache
                .get(*selected_idx)
                .map(|s| s.slug.clone()),
            Some(PinnedPane::Entry { .. }) => self
                .pinned_entry_cache
                .as_ref()
                .map(|(e, _)| citation_target_for_entry(e)),
            Some(PinnedPane::Tasks { .. }) | None => {
                self.set_toast(
                    "Pin Sources (Ctrl-w s) or an Entry (Ctrl-w p) to cite",
                    ToastLevel::Info,
                );
                return;
            }
        };

        let Some(slug) = target else {
            return;
        };

        if let Some(ref mut ed) = self.editor {
            ed.insert_citation(&slug, None);
            ed.refresh_autocomplete(&self.link_candidates);
            self.set_toast(format!("Inserted [[{slug}]] into editor"), ToastLevel::Ok);
        } else {
            self.set_toast("Open a note with i to insert citations", ToastLevel::Info);
        }
    }

    fn rebuild_link_candidates(&mut self, explicit_scope: Option<&str>) {
        let all_entries = &self.kb_all_entries;

        let editor_path = self.editor.as_ref().map(|e| e.target_path.clone());
        let active_scope = explicit_scope
            .map(normalize_topic)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                editor_path.as_deref().and_then(|ep| {
                    all_entries
                        .iter()
                        .find(|e| e.path() == ep)
                        .and_then(entry_scope)
                })
            })
            .or_else(|| self.active_kb_creation_scope())
            .map(|s| normalize_topic(&s))
            .filter(|s| !s.is_empty());

        let mut candidates = Vec::with_capacity(all_entries.len());
        for entry in all_entries {
            if editor_path.as_deref() == Some(entry.path()) {
                continue;
            }
            match entry {
                KbEntry::Source(s) => {
                    let badge = if s.arxiv.is_some() {
                        "[arXiv]".to_string()
                    } else if s.kind == SourceKind::Paper
                        || s.file
                            .as_deref()
                            .is_some_and(|f| f.to_ascii_lowercase().ends_with(".pdf"))
                    {
                        "[PDF]".to_string()
                    } else {
                        match s.kind {
                            SourceKind::Paper => "[PDF]".to_string(),
                            SourceKind::Web => "[Web]".to_string(),
                            SourceKind::Tweet => "[X]".to_string(),
                            SourceKind::File => "[File]".to_string(),
                        }
                    };
                    let byline = s.byline();
                    let detail = match s.topics.first() {
                        Some(t) if !byline.is_empty() => format!("{byline} · {t}"),
                        Some(t) => t.clone(),
                        None => byline,
                    };
                    let in_current_scope = active_scope.as_deref().is_some_and(|sc| {
                        s.topics.iter().any(|t| topic_matches_scope(t, sc))
                    });
                    candidates.push(LinkCandidate {
                        insert_target: s.slug.clone(),
                        title: s.title.clone(),
                        is_source: true,
                        badge,
                        detail,
                        in_current_scope,
                    });
                }
                KbEntry::Doc(d) => {
                    let insert_target = d
                        .path
                        .strip_suffix(".md")
                        .unwrap_or(&d.path)
                        .to_string();
                    let badge = d
                        .kind
                        .as_deref()
                        .filter(|k| !k.is_empty())
                        .map(|k| format!("[{k}]"))
                        .unwrap_or_else(|| "◇".to_string());
                    let detail = match (d.scope.is_empty(), d.status) {
                        (false, Some(st)) => format!("{} · {}", d.scope, st.as_str()),
                        (false, None) => d.scope.clone(),
                        (true, Some(st)) => st.as_str().to_string(),
                        (true, None) => "note".to_string(),
                    };
                    let in_current_scope = active_scope.as_deref().is_some_and(|sc| {
                        (!d.scope.is_empty() && topic_matches_scope(&d.scope, sc))
                            || d.topics.iter().any(|t| topic_matches_scope(t, sc))
                    });
                    candidates.push(LinkCandidate {
                        insert_target,
                        title: d.title.clone(),
                        is_source: false,
                        badge,
                        detail,
                        in_current_scope,
                    });
                }
            }
        }
        self.link_candidates = candidates;
    }

    fn refresh_pinned_caches(&mut self) {
        let active_scope = self.active_kb_creation_scope();
        match self.split.pinned.clone() {
            None => {
                self.pinned_entry_cache = None;
                self.pinned_sources_cache.clear();
                self.pinned_tasks_cache.clear();
            }
            Some(PinnedPane::Sources { scope, .. }) => {
                let rank_scope = scope
                    .or(active_scope)
                    .map(|s| normalize_topic(&s))
                    .filter(|s| !s.is_empty());
                let mut sources: Vec<Source> = self
                    .kb_all_entries
                    .iter()
                    .filter_map(|e| match e {
                        KbEntry::Source(s) => Some(s.clone()),
                        KbEntry::Doc(_) => None,
                    })
                    .collect();
                sources.sort_by(|a, b| {
                    let a_in = rank_scope.as_deref().is_some_and(|sc| {
                        a.topics.iter().any(|t| topic_matches_scope(t, sc))
                    });
                    let b_in = rank_scope.as_deref().is_some_and(|sc| {
                        b.topics.iter().any(|t| topic_matches_scope(t, sc))
                    });
                    b_in.cmp(&a_in)
                        .then_with(|| b.updated.cmp(&a.updated))
                        .then_with(|| fold(&a.title).cmp(&fold(&b.title)))
                });
                self.pinned_sources_cache = sources;
                if let Some(PinnedPane::Sources {
                    scope: ref mut sc,
                    ref mut selected_idx,
                    ..
                }) = self.split.pinned
                {
                    *sc = rank_scope;
                    if !self.pinned_sources_cache.is_empty()
                        && *selected_idx >= self.pinned_sources_cache.len()
                    {
                        *selected_idx = self.pinned_sources_cache.len() - 1;
                    }
                }
            }
            Some(PinnedPane::Entry { path, .. }) => {
                let entry_opt = self
                    .kb_entry_by_path
                    .get(&path)
                    .and_then(|&idx| self.kb_all_entries.get(idx))
                    .cloned()
                    .or_else(|| self.bridge.vault_mut().get_entry(&path).ok());
                self.pinned_entry_cache = entry_opt.map(|e| {
                    let extracted = match &e {
                        KbEntry::Source(s) => self.bridge.vault().extracted_text(&s.slug),
                        KbEntry::Doc(_) => None,
                    };
                    (e, extracted)
                });
            }
            Some(PinnedPane::Tasks { .. }) => {
                let mut tasks: Vec<ItemView> = Vec::new();
                let mut label = "Focus & Agenda".to_string();

                if let Some(ref sc) = active_scope {
                    let scoped = tasks_for_kb_entry_fast(
                        &self.snap,
                        self.kb_lookup_cache.as_ref(),
                        sc,
                        false,
                    );
                    if !scoped.is_empty() {
                        tasks = scoped;
                        label = sc.clone();
                    }
                }
                if tasks.is_empty() {
                    let agenda = self.snap.agenda();
                    let mut seen = HashSet::new();
                    for id in agenda
                        .focus
                        .into_iter()
                        .chain(agenda.overdue)
                        .chain(agenda.today)
                        .chain(agenda.this_week)
                    {
                        if seen.insert(id.clone()) {
                            if let Some(item) = self.snap.get(&id) {
                                tasks.push(self.snap.describe(item));
                            }
                        }
                    }
                }
                self.pinned_tasks_cache = tasks;
                if let Some(PinnedPane::Tasks {
                    ref mut scope_label,
                    ref mut selected_idx,
                    ..
                }) = self.split.pinned
                {
                    *scope_label = label;
                    if !self.pinned_tasks_cache.is_empty()
                        && *selected_idx >= self.pinned_tasks_cache.len()
                    {
                        *selected_idx = self.pinned_tasks_cache.len() - 1;
                    }
                }
            }
        }
    }

    fn active_kb_creation_scope(&self) -> Option<String> {
        if let Some(ref sc) = self.kb.selected_scope {
            return Some(sc.clone());
        }
        match &self.kb.current_entry {
            Some(KbEntry::Doc(d)) if !d.scope.is_empty() => Some(d.scope.clone()),
            Some(KbEntry::Source(s)) => s.topics.first().cloned(),
            _ => None,
        }
    }

    fn open_spawn_task_from_kb(&mut self) {
        let kb_ref = if let Some(ref entry) = self.kb.current_entry {
            if self.focus == Focus::KbScopes {
                self.kb
                    .selected_scope
                    .clone()
                    .unwrap_or_else(|| entry.path().to_string())
            } else {
                entry.path().to_string()
            }
        } else if let Some(ref sc) = self.kb.selected_scope {
            sc.clone()
        } else {
            self.set_toast(
                "Select a KB entry or scope first to spawn a linked task",
                ToastLevel::Warn,
            );
            return;
        };

        let short_ref = kb_ref.strip_suffix(".md").unwrap_or(&kb_ref);
        let default_parent_title = Bridge::nearest_parent_for_kb(&self.snap, &kb_ref)
            .and_then(|pid| self.snap.get(&pid))
            .map(|i| i.title.clone());
        let seed = format!("[[{short_ref}]] ");
        self.open_capture(
            CaptureKind::TaskFromKb {
                kb_ref,
                default_parent_title,
            },
            seed,
            None,
        );
    }

    fn edit_current_in_external_editor(&mut self) {
        if let Some(ed) = self.editor.as_ref().filter(|e| e.dirty) {
            self.input_mode = InputMode::Confirm(ConfirmAction::DiscardEditorChanges {
                title: ed.target_title.clone(),
            });
            return;
        }
        let Some(rel) = self.kb.current_entry.as_ref().map(|e| e.path().to_string()) else {
            return;
        };
        self.edit_kb_path_in_external_editor(&rel);
    }

    fn edit_kb_path_in_external_editor(&mut self, rel: &str) {
        match self.bridge.vault().abs_path(rel) {
            Ok(abs) => match fs::read_to_string(&abs) {
                Ok(original_raw) => {
                    self.pending_editor = Some(ExternalEditorRequest::KbMarkdown {
                        kb_rel_path: rel.to_string(),
                        abs_path: abs,
                        original_raw,
                    });
                }
                Err(e) => self.set_toast(format!("Could not read {rel}: {e}"), ToastLevel::Error),
            },
            Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
        }
    }

    fn open_current_kb_entry(&mut self) {
        let Some(entry) = self.kb.current_entry.clone() else {
            return;
        };
        if let KbEntry::Doc(ref d) = entry {
            if let Some(ref repo) = d.repo {
                let r = repo.trim();
                if r.starts_with("http://") || r.starts_with("https://") {
                    self.pending_open = Some(OpenTarget::Url(r.to_string()));
                    self.set_toast(format!("Opening {r}"), ToastLevel::Ok);
                    return;
                }
                let expanded = expand_tilde_local(r);
                if expanded.exists() {
                    self.pending_open = Some(OpenTarget::File(expanded));
                    self.set_toast(format!("Opening repo {r}"), ToastLevel::Ok);
                    return;
                }
            }
        }

        let was_unread = matches!(&entry, KbEntry::Source(s) if s.status == ReadingStatus::Unread);
        match self.bridge.vault_mut().open_target(entry.path(), true) {
            Ok(target) => {
                let label = match &target {
                    OpenTarget::File(p) => p
                        .file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.display().to_string()),
                    OpenTarget::Url(u) => views::truncate_width(u, 36),
                    OpenTarget::Markdown(p) => p
                        .file_name()
                        .map(|f| f.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.display().to_string()),
                };
                self.pending_open = Some(target);
                let _ = self.refresh_kb();
                let msg = if was_unread {
                    format!("Opened {label} · marked reading")
                } else {
                    format!("Opened {label}")
                };
                self.set_toast(msg, ToastLevel::Ok);
            }
            Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
        }
    }

    fn cycle_kb_status(&mut self, entry: &KbEntry, dir: i32) {
        match entry {
            KbEntry::Doc(d) => {
                let states: [Option<DocStatus>; 6] = [
                    None,
                    Some(DocStatus::Todo),
                    Some(DocStatus::Active),
                    Some(DocStatus::Waiting),
                    Some(DocStatus::Done),
                    Some(DocStatus::Archived),
                ];
                let cur = states.iter().position(|s| *s == d.status).unwrap_or(0);
                let next_idx = (cur as isize + dir as isize).rem_euclid(states.len() as isize) as usize;
                let next_st = states[next_idx];
                match self.bridge.vault_mut().update_doc_meta(
                    &d.path,
                    DocMetaPatch {
                        status: Some(next_st),
                        ..Default::default()
                    },
                ) {
                    Ok(updated) => {
                        self.inspector.saved_flash = Some(Instant::now());
                        let _ = self.refresh_kb();
                        let label = updated
                            .status
                            .map(|s| s.as_str())
                            .unwrap_or("note (no status)");
                        self.set_toast(
                            format!("“{}” → {label}", updated.title),
                            ToastLevel::Ok,
                        );
                    }
                    Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
                }
            }
            KbEntry::Source(s) => {
                let states = [
                    ReadingStatus::Unread,
                    ReadingStatus::Reading,
                    ReadingStatus::Read,
                    ReadingStatus::Archived,
                ];
                let cur = match s.status {
                    ReadingStatus::Unread => 0,
                    ReadingStatus::Reading => 1,
                    ReadingStatus::Read => 2,
                    ReadingStatus::Archived => 3,
                };
                let next_idx = (cur as isize + dir as isize).rem_euclid(states.len() as isize) as usize;
                let next_rs = states[next_idx];
                match self.bridge.vault_mut().update_source_meta(
                    &s.path,
                    SourceMetaPatch {
                        reading_status: Some(next_rs),
                        ..Default::default()
                    },
                ) {
                    Ok(updated) => {
                        self.inspector.saved_flash = Some(Instant::now());
                        let _ = self.refresh_kb();
                        self.set_toast(
                            format!("“{}” → {}", updated.title, updated.status),
                            ToastLevel::Ok,
                        );
                    }
                    Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
                }
            }
        }
    }

    fn activate_kb_connection(&mut self) {
        let Some(conn) = self.kb.connections.get(self.kb.connection_idx).cloned() else {
            return;
        };
        match conn {
            ConnectionTarget::Task { id, title, .. } => {
                self.jump_to_plane1_task(&id, &title);
            }
            ConnectionTarget::Backlink { path, .. } => {
                self.jump_to_kb_path(&path, true);
            }
            ConnectionTarget::Outgoing {
                resolved_path: Some(path),
                ..
            } => {
                self.jump_to_kb_path(&path, true);
            }
            ConnectionTarget::Outgoing {
                resolved_path: None,
                raw_target,
                ..
            } => {
                self.set_toast(
                    format!("Unresolved wikilink [[{raw_target}]] — press n to create it"),
                    ToastLevel::Warn,
                );
            }
        }
    }

    fn jump_to_plane1_task(&mut self, id: &str, title: &str) {
        let Some(item) = self.snap.get(id).cloned() else {
            self.set_toast(format!("Task {id} not found"), ToastLevel::Warn);
            return;
        };
        if !self.snap.is_live(&item) {
            self.tasks.show_closed = true;
        }
        if self.tasks.focus_only
            && self.snap.bucket(&item) != Some(Bucket::Focus)
            && !item.focus
        {
            self.tasks.focus_only = false;
        }
        if !self.tasks.search_query.trim().is_empty()
            && !views::item_matches_search(&item, &self.tasks.search_query)
        {
            self.tasks.search_query.clear();
        }
        for anc in self.snap.ancestors(&item.id) {
            self.tasks.folded.remove(&anc.id);
        }
        if let Some(ref zr) = self.tasks.zoom_root {
            let inside_zoom = zr == &item.id
                || self.snap.ancestors(&item.id).iter().any(|a| &a.id == zr);
            if !inside_zoom {
                self.tasks.zoom_root = None;
            }
        }
        if self.snap.bucket(&item) == Some(Bucket::Undated) {
            self.tasks.undated_folded = false;
        }

        self.kb_saved_focus = self.focus;
        self.workspace = Workspace::Tasks;
        if self.tasks.view == TasksView::History || self.tasks.view == TasksView::Calendar {
            self.tasks.view = TasksView::Tree;
        } else if self.tasks.view == TasksView::Board {
            let cols = views::board::board_columns(&self.snap, &self.tasks);
            let on_board = cols
                .iter()
                .any(|(_, items)| items.iter().any(|i| i.id == item.id));
            if !on_board {
                self.tasks.view = TasksView::Tree;
            }
        }
        self.tasks.selected_id = Some(item.id);
        self.focus = Focus::Main;
        self.ensure_valid_task_selection();
        self.set_toast(format!("Jumped to task “{title}”"), ToastLevel::Info);
    }

    fn jump_to_kb_path(&mut self, path: &str, push_history: bool) {
        if push_history {
            if let Some(ref cur) = self.kb.selected_path {
                if cur != path {
                    self.kb.nav_history.push(cur.clone());
                }
            }
        }
        self.workspace = Workspace::Kb;
        self.kb.search_query.clear();
        // Ensure target path is visible by widening lens if filtered out.
        let visible_in_current = self.kb.entries.iter().any(|e| e.path() == path);
        if !visible_in_current {
            self.kb.selected_scope = None;
            self.kb.lens = KbLens::All;
            self.kb.scope_filter = KbScopeFilter::All;
        }
        self.kb.selected_path = Some(path.to_string());
        self.kb.preview_scroll = 0;
        self.kb.viewing_extracted = false;
        self.kb.connection_idx = 0;
        self.focus = Focus::KbPreview;
        let _ = self.refresh_kb();
    }

    fn kb_nav_back(&mut self) {
        let Some(prev_path) = self.kb.nav_history.pop() else {
            if LayoutTier::from_width(self.last_area.width) == LayoutTier::Compact
                && self.focus == Focus::KbPreview
            {
                self.focus = Focus::KbEntries;
            } else {
                self.set_toast("No previous KB entry in history", ToastLevel::Info);
            }
            return;
        };
        self.jump_to_kb_path(&prev_path, false);
    }

    fn open_task_target(&mut self, item: &Item) {
        if item.kb_ref.is_some() {
            self.jump_to_task_kb_ref(item);
            return;
        }
        if let Some(att) = item.attachments.first() {
            match att.kind {
                AttachmentKind::Link => {
                    self.pending_open = Some(OpenTarget::Url(att.target.clone()));
                    self.set_toast(format!("Opening {}", att.title), ToastLevel::Ok);
                }
                AttachmentKind::File => {
                    let p = self
                        .bridge
                        .notebook()
                        .home()
                        .join("files")
                        .join(&item.id)
                        .join(&att.target);
                    self.pending_open = Some(OpenTarget::File(p));
                    self.set_toast(format!("Opening {}", att.title), ToastLevel::Ok);
                }
            }
            return;
        }
        self.set_toast(
            "No KB link or attachment (press w to open/create a linked KB doc)",
            ToastLevel::Info,
        );
    }

    fn jump_to_task_kb_ref(&mut self, item: &Item) {
        match self.bridge.resolve_task_ref(item) {
            Ok(Some(KbTarget::Entry(entry))) => {
                self.tasks_saved_focus = self.focus;
                self.jump_to_kb_path(entry.path(), true);
                self.set_toast(
                    format!("Jumped to KB “{}”", entry.title()),
                    ToastLevel::Info,
                );
            }
            Ok(Some(KbTarget::Scope { scope, overview })) => {
                self.tasks_saved_focus = self.focus;
                self.workspace = Workspace::Kb;
                self.kb.search_query.clear();
                self.kb.selected_scope = Some(scope.clone());
                self.kb.scope_filter = KbScopeFilter::All;
                self.kb.selected_path = overview.map(|d| d.path);
                self.focus = Focus::KbEntries;
                let _ = self.refresh_kb();
                self.set_toast(format!("Jumped to KB scope {scope}"), ToastLevel::Info);
            }
            Ok(None) => {
                self.set_toast("Task has no KB ref", ToastLevel::Info);
            }
            Err(e) => {
                self.set_toast(
                    format!("{e} (press w to create it)"),
                    ToastLevel::Warn,
                );
            }
        }
    }

    fn open_or_create_task_kb_doc(&mut self, item: &Item) {
        if let Ok(Some(target)) = self.bridge.resolve_task_ref(item) {
            match target {
                KbTarget::Entry(entry) => {
                    self.tasks_saved_focus = self.focus;
                    self.jump_to_kb_path(entry.path(), true);
                    return;
                }
                KbTarget::Scope { scope, overview } => {
                    if let Some(ov) = overview {
                        self.tasks_saved_focus = self.focus;
                        self.jump_to_kb_path(&ov.path, true);
                        return;
                    }
                    let idx_path = format!("{scope}/index.md");
                    if let Ok((doc, _)) = self.bridge.vault_mut().open_or_create_note(
                        &idx_path,
                        None,
                        Some(DocStatus::Active),
                        None,
                        None,
                        &[],
                        &item.tags,
                        Some(&format!("# {}\n", item.title)),
                    ) {
                        self.tasks_saved_focus = self.focus;
                        let _ = self.refresh_all();
                        self.jump_to_kb_path(&doc.path, true);
                        return;
                    }
                }
            }
        }

        // Determine clean target path for new KB document.
        let doc_path = if let Some(ref raw_ref) = item.kb_ref {
            let cleaned = clean_kb_ref(raw_ref);
            if cleaned.ends_with(".md") {
                cleaned
            } else {
                format!("{cleaned}.md")
            }
        } else {
            let slug = {
                let s = slugify(&item.title);
                if s.is_empty() {
                    item.id.clone()
                } else {
                    s
                }
            };
            let anc_scope = self
                .snap
                .ancestors(&item.id)
                .into_iter()
                .rev()
                .find_map(|a| {
                    a.kb_ref.as_deref().map(|r| {
                        let cr = clean_kb_ref(r);
                        let no_md = cr.strip_suffix(".md").unwrap_or(&cr);
                        let no_idx = no_md.strip_suffix("/index").unwrap_or(no_md);
                        normalize_topic(no_idx)
                    })
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    self.snap
                        .ancestors(&item.id)
                        .into_iter()
                        .map(|a| slugify(&a.title))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("/")
                });
            if anc_scope.is_empty() {
                format!("{slug}.md")
            } else {
                format!("{anc_scope}/{slug}.md")
            }
        };

        let status = if self.snap.is_place(item) {
            Some(DocStatus::Active)
        } else {
            None
        };

        match self.bridge.vault_mut().open_or_create_note(
            &doc_path,
            None,
            status,
            None,
            None,
            &[],
            &item.tags,
            Some(&format!("# {}\n", item.title)),
        ) {
            Ok((doc, created)) => {
                let ref_val = doc
                    .path
                    .strip_suffix(".md")
                    .unwrap_or(&doc.path)
                    .to_string();
                let _ = self.bridge.notebook().update(
                    &item.id,
                    UpdatePatch {
                        kb_ref: PatchField::Set(ref_val),
                        ..Default::default()
                    },
                );
                let _ = self.refresh_all();
                self.tasks_saved_focus = self.focus;
                self.jump_to_kb_path(&doc.path, true);
                self.set_toast(
                    if created {
                        format!("Created & linked KB doc {}", doc.path)
                    } else {
                        format!("Linked existing KB doc {}", doc.path)
                    },
                    ToastLevel::Ok,
                );
            }
            Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
        }
    }

    // =========================================================================
    // Zero-Modal Inline Inspector (`docs/tui-ux.md` §6)
    // =========================================================================

    fn inspector_return_focus(&self) -> Focus {
        if self.inspector.return_to_tree_cell
            && self.workspace == Workspace::Tasks
            && self.tasks.view == TasksView::Tree
        {
            Focus::TreeCellEdit
        } else {
            Focus::InspectorFieldSelect
        }
    }

    fn inspector_target_task_id(&self) -> Option<&str> {
        if self.focus.is_any_task_edit() {
            self.inspector
                .editing_target_id
                .as_deref()
                .or_else(|| match &self.inspector.draft {
                    Some(InspectorDraft::Task(d)) => Some(d.item_id.as_str()),
                    _ => None,
                })
                .or(self.tasks.selected_id.as_deref())
        } else {
            self.tasks.selected_id.as_deref()
        }
    }

    fn inspector_target_task(&self) -> Option<&Item> {
        self.inspector_target_task_id()
            .and_then(|id| self.snap.get(id))
    }

    fn inspector_target_kb_path(&self) -> Option<&str> {
        if self.focus.is_inspector_edit() {
            self.inspector
                .editing_kb_path
                .as_deref()
                .or_else(|| match &self.inspector.draft {
                    Some(InspectorDraft::Kb(d)) => Some(d.path.as_str()),
                    _ => None,
                })
                .or(self.kb.selected_path.as_deref())
        } else {
            self.kb.selected_path.as_deref()
        }
    }

    fn inspector_target_kb_entry(&self) -> Option<KbEntry> {
        let path = self.inspector_target_kb_path()?;
        if let Some(ref cur) = self.kb.current_entry {
            if cur.path() == path {
                return Some(cur.clone());
            }
        }
        self.kb_entry_by_path
            .get(path)
            .and_then(|&idx| self.kb_all_entries.get(idx))
            .cloned()
    }

    fn clear_inspector_edit_state(&mut self) {
        self.inspector.draft = None;
        self.inspector.dropdown = None;
        self.inspector.return_to_tree_cell = false;
        self.inspector.editing_target_id = None;
        self.inspector.editing_kb_path = None;
        self.inspector.editor.clear();
        self.inspector.field_error = None;
        self.inspector.live_hint = None;
    }

    fn enter_tree_cell_edit(&mut self, cell: TreeCell) {
        let Some(item_id) = self.current_task().map(|i| i.id.clone()) else {
            return;
        };
        self.inspector.visible = true;
        self.tasks.tree_cell = cell;
        self.inspector.field_idx = cell.to_task_field().index();
        self.inspector.follow_field = true;
        self.inspector.return_to_tree_cell = true;
        self.inspector.editing_target_id = Some(item_id.clone());
        self.inspector.editing_kb_path = None;
        if self.inspector.task_draft_for(&item_id).is_none() {
            self.inspector.draft = Some(InspectorDraft::Task(TaskInspectorDraft::new(item_id)));
        }
        self.inspector.dropdown = None;
        self.inspector.field_error = None;
        self.inspector.live_hint = None;
        self.inspector.editor.clear();
        self.focus = Focus::TreeCellEdit;
    }

    fn handle_tree_cell_edit_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S'))
        {
            self.save_inspector_draft();
            return;
        }

        match key.code {
            KeyCode::Left => {
                self.tasks.tree_cell = self.tasks.tree_cell.step(-1);
                self.inspector.field_idx = self.tasks.tree_cell.to_task_field().index();
                self.inspector.follow_field = true;
                self.inspector.field_error = None;
            }
            KeyCode::Right => {
                self.tasks.tree_cell = self.tasks.tree_cell.step(1);
                self.inspector.field_idx = self.tasks.tree_cell.to_task_field().index();
                self.inspector.follow_field = true;
                self.inspector.field_error = None;
            }
            KeyCode::Down => {
                self.step_tree_cell_row(1);
            }
            KeyCode::Up => {
                self.step_tree_cell_row(-1);
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                self.inspector.field_idx = self.tasks.tree_cell.to_task_field().index();
                self.inspector.follow_field = true;
                self.inspector.return_to_tree_cell = true;
                self.activate_inspector_field();
            }
            KeyCode::Tab => {
                self.inspector.field_idx = self.tasks.tree_cell.to_task_field().index();
                self.inspector.follow_field = true;
                self.inspector.return_to_tree_cell = false;
                self.focus = Focus::InspectorFieldSelect;
            }
            KeyCode::Char('l') | KeyCode::Char('L') => {
                self.show_legend = !self.show_legend;
            }
            KeyCode::Char('M') => {
                self.toggle_sound();
            }
            _ => {}
        }
    }

    fn step_tree_cell_row(&mut self, delta: isize) {
        // Spreadsheet ergonomics: if current row has staged edits, commit them cleanly
        // in 1 atomic commit before moving to the next row (keeping the same column!).
        if self.inspector.has_unsaved_edits() {
            if !self.save_inspector_draft_for_cell_step() {
                return;
            }
        }
        let rows = views::tree::build_tree_rows(&self.snap, &self.tasks);
        if rows.is_empty() {
            return;
        }
        let cur = self
            .inspector_target_task_id()
            .and_then(|id| rows.iter().position(|r| r.id == id))
            .unwrap_or(0);
        let next = (cur as isize + delta).clamp(0, rows.len() as isize - 1) as usize;
        let next_id = rows[next].id.clone();
        self.tasks.selected_id = Some(next_id.clone());
        self.inspector.scroll = 0;
        self.inspector.follow_field = true;
        self.inspector.editing_target_id = Some(next_id.clone());
        self.inspector.editing_kb_path = None;
        self.inspector.draft = Some(InspectorDraft::Task(TaskInspectorDraft::new(next_id)));
        self.inspector.field_idx = self.tasks.tree_cell.to_task_field().index();
        self.inspector.return_to_tree_cell = true;
        self.focus = Focus::TreeCellEdit;
    }

    fn save_inspector_draft_for_cell_step(&mut self) -> bool {
        let ok = self.save_inspector_draft();
        if ok {
            self.inspector.return_to_tree_cell = true;
            self.focus = Focus::TreeCellEdit;
        }
        ok
    }

    fn enter_inspector_edit(&mut self, field_idx: usize) {
        self.inspector.return_to_tree_cell = false;
        self.inspector.follow_field = true;
        if self.workspace == Workspace::Tasks {
            let Some(item_id) = self.inspector_target_task_id().map(str::to_string) else {
                return;
            };
            self.inspector.visible = true;
            if self.tasks.view == TasksView::Board {
                self.board_inspector_open = true;
            }
            let max_idx = TaskField::ALL.len() - 1;
            self.inspector.field_idx = field_idx.min(max_idx);
            self.inspector.editing_target_id = Some(item_id.clone());
            self.inspector.editing_kb_path = None;
            if self.inspector.task_draft_for(&item_id).is_none() {
                self.inspector.draft = Some(InspectorDraft::Task(TaskInspectorDraft::new(item_id)));
            }
        } else {
            let Some(entry) = self.inspector_target_kb_entry() else {
                return;
            };
            let entry_path = entry.path().to_string();
            let max_idx = kb_fields_for(&entry).len() - 1;
            self.inspector.field_idx = field_idx.min(max_idx);
            self.inspector.editing_kb_path = Some(entry_path.clone());
            self.inspector.editing_target_id = None;
            if self.inspector.kb_draft_for(&entry_path).is_none() {
                self.inspector.draft = Some(InspectorDraft::Kb(KbInspectorDraft::new(entry_path)));
            }
        }
        self.inspector.dropdown = None;
        self.inspector.field_error = None;
        self.inspector.live_hint = None;
        self.inspector.editor.clear();
        self.focus = Focus::InspectorFieldSelect;
    }

    fn effective_task_for_inspector(&self) -> Option<Item> {
        let base = self.inspector_target_task()?;
        match self.inspector.task_draft_for(&base.id) {
            Some(d) => Some(d.apply_to_item(base)),
            None => Some(base.clone()),
        }
    }

    fn effective_kb_for_inspector(&self) -> Option<KbEntry> {
        let base = self.inspector_target_kb_entry()?;
        match self.inspector.kb_draft_for(base.path()) {
            Some(d) => Some(d.apply_to_entry(&base)),
            None => Some(base),
        }
    }

    fn ensure_task_draft(&mut self, item_id: &str) -> &mut TaskInspectorDraft {
        let needs_new = self.inspector.task_draft_for(item_id).is_none();
        if needs_new {
            self.inspector.draft = Some(InspectorDraft::Task(TaskInspectorDraft::new(item_id)));
        }
        match self.inspector.draft.as_mut() {
            Some(InspectorDraft::Task(d)) => d,
            _ => unreachable!("task draft was just initialized"),
        }
    }

    fn ensure_kb_draft(&mut self, path: &str) -> &mut KbInspectorDraft {
        let needs_new = self.inspector.kb_draft_for(path).is_none();
        if needs_new {
            self.inspector.draft = Some(InspectorDraft::Kb(KbInspectorDraft::new(path)));
        }
        match self.inspector.draft.as_mut() {
            Some(InspectorDraft::Kb(d)) => d,
            _ => unreachable!("kb draft was just initialized"),
        }
    }

    fn request_exit_inspector_edit(&mut self) {
        if self.inspector.has_unsaved_edits() {
            let title = match self.workspace {
                Workspace::Tasks => self
                    .effective_task_for_inspector()
                    .map(|i| i.title)
                    .unwrap_or_else(|| "item".into()),
                Workspace::Kb => self
                    .effective_kb_for_inspector()
                    .map(|e| e.title().to_string())
                    .unwrap_or_else(|| "entry".into()),
            };
            self.input_mode = InputMode::Confirm(ConfirmAction::DiscardInspectorChanges { title });
            return;
        }
        self.clear_inspector_edit_state();
        self.focus = self.primary_focus_for_current_view();
    }

    fn save_inspector_draft(&mut self) -> bool {
        let Some(draft) = self.inspector.draft.clone() else {
            self.clear_inspector_edit_state();
            self.focus = self.primary_focus_for_current_view();
            return true;
        };
        if !draft.is_dirty() {
            self.clear_inspector_edit_state();
            self.focus = self.primary_focus_for_current_view();
            return true;
        }

        match draft {
            InspectorDraft::Task(d) => {
                // Recurring completion consistency: selecting a `State::Done` status on a
                // live repeating item advances it to its next occurrence via `Notebook::finish`
                // (matching `x`), while `State::Dropped` (`archived`/`dropped`) closes it permanently.
                let advance_repeating_done = d.status.as_deref().is_some_and(|target_st| {
                    self.snap.get(&d.item_id).is_some_and(|base| {
                        let eff_type = d.item_type.as_deref().unwrap_or(&base.item_type);
                        let eff_repeat = match &d.repeat {
                            Some(r) => r.as_deref(),
                            None => base.repeat.as_deref(),
                        };
                        self.snap.is_live(base)
                            && eff_repeat.is_some()
                            && self.snap.config().state(eff_type, target_st) == State::Done
                    })
                });

                let non_status_dirty = d.title.is_some()
                    || d.item_type.is_some()
                    || d.priority.is_some()
                    || d.focus.is_some()
                    || d.when.is_some()
                    || d.repeat.is_some()
                    || d.parent.is_some()
                    || d.tags.is_some()
                    || d.kb_ref.is_some()
                    || d.blocked_by.is_some()
                    || d.color.is_some();

                let save_res: Result<(Item, bool)> = if advance_repeating_done {
                    let pre_ok = if non_status_dirty {
                        let pre_patch = UpdatePatch {
                            title: d.title.clone(),
                            item_type: d.item_type.clone(),
                            status: PatchField::Keep,
                            priority: d.priority,
                            focus: d.focus,
                            when: d.when.clone(),
                            repeat: match d.repeat.clone() {
                                Some(Some(r)) => PatchField::Set(r),
                                Some(None) => PatchField::Clear,
                                None => PatchField::Keep,
                            },
                            parent: match d.parent.clone() {
                                Some(Some(p)) => PatchField::Set(p),
                                Some(None) => PatchField::Clear,
                                None => PatchField::Keep,
                            },
                            tags: d.tags.clone(),
                            kb_ref: match d.kb_ref.clone() {
                                Some(Some(r)) => PatchField::Set(r),
                                Some(None) => PatchField::Clear,
                                None => PatchField::Keep,
                            },
                            blocked_by: d.blocked_by.clone(),
                            color: match d.color.clone() {
                                Some(Some(c)) => PatchField::Set(c),
                                Some(None) => PatchField::Clear,
                                None => PatchField::Keep,
                            },
                            ..Default::default()
                        };
                        self.bridge.notebook().update(&d.item_id, pre_patch).map(|_| ())
                    } else {
                        Ok(())
                    };
                    pre_ok.and_then(|()| {
                        self.bridge
                            .notebook()
                            .finish(&d.item_id, None, None, false)
                            .map(|u| (u, true))
                    })
                } else {
                    let patch = UpdatePatch {
                        title: d.title.clone(),
                        item_type: d.item_type.clone(),
                        status: match d.status.clone() {
                            Some(s) => PatchField::Set(s),
                            None => PatchField::Keep,
                        },
                        priority: d.priority,
                        focus: d.focus,
                        when: d.when.clone(),
                        repeat: match d.repeat.clone() {
                            Some(Some(r)) => PatchField::Set(r),
                            Some(None) => PatchField::Clear,
                            None => PatchField::Keep,
                        },
                        parent: match d.parent.clone() {
                            Some(Some(p)) => PatchField::Set(p),
                            Some(None) => PatchField::Clear,
                            None => PatchField::Keep,
                        },
                        tags: d.tags.clone(),
                        kb_ref: match d.kb_ref.clone() {
                            Some(Some(r)) => PatchField::Set(r),
                            Some(None) => PatchField::Clear,
                            None => PatchField::Keep,
                        },
                        blocked_by: d.blocked_by.clone(),
                        color: match d.color.clone() {
                            Some(Some(c)) => PatchField::Set(c),
                            Some(None) => PatchField::Clear,
                            None => PatchField::Keep,
                        },
                        ..Default::default()
                    };
                    self.bridge.notebook().update(&d.item_id, patch).map(|u| (u, false))
                };

                match save_res {
                    Ok((updated, was_repeating_finish)) => {
                        self.clear_inspector_edit_state();
                        self.inspector.saved_flash = Some(Instant::now());
                        let _ = self.refresh_all();
                        self.focus = self.primary_focus_for_current_view();

                        if was_repeating_finish
                            && self
                                .snap
                                .get(&d.item_id)
                                .is_some_and(|i| self.snap.is_live(i))
                        {
                            self.set_toast(
                                format!("Completed “{}” (advanced)", updated.title),
                                ToastLevel::Ok,
                            );
                        } else if self.tasks.selected_id.as_deref() != Some(d.item_id.as_str()) {
                            self.set_toast(
                                format!(
                                    "Saved “{}” (hidden — press a to show closed, u to undo)",
                                    updated.title
                                ),
                                ToastLevel::Ok,
                            );
                        } else {
                            self.set_toast(format!("Saved “{}”", updated.title), ToastLevel::Ok);
                        }
                        true
                    }
                    Err(e) => {
                        self.inspector.field_error = Some(e.to_string());
                        false
                    }
                }
            }
            InspectorDraft::Kb(d) => {
                // Commit against the locked draft path (never against a drifted selection!).
                let target_entry = self
                    .kb
                    .current_entry
                    .as_ref()
                    .filter(|e| e.path() == d.path)
                    .cloned()
                    .or_else(|| {
                        self.kb_entry_by_path
                            .get(&d.path)
                            .and_then(|&idx| self.kb_all_entries.get(idx))
                            .cloned()
                    })
                    .or_else(|| self.bridge.vault_mut().get_entry(&d.path).ok());

                let res: Result<String> = match target_entry {
                    Some(KbEntry::Doc(_)) => {
                        let patch = DocMetaPatch {
                            title: d.title.clone(),
                            status: d.doc_status,
                            kind: d.kind.clone(),
                            topics: d.topics.clone(),
                            tags: d.tags.clone(),
                            repo: d.repo.clone(),
                            ..Default::default()
                        };
                        self.bridge
                            .vault_mut()
                            .update_doc_meta(&d.path, patch)
                            .map(|u| u.title)
                    }
                    Some(KbEntry::Source(_)) => {
                        let patch = SourceMetaPatch {
                            title: d.title.clone(),
                            reading_status: d.reading_status,
                            topics: d.topics.clone(),
                            tags: d.tags.clone(),
                            authors: d.authors.clone(),
                            year: d.year,
                            venue: d.venue.clone(),
                            url: d.url.clone(),
                            ..Default::default()
                        };
                        self.bridge
                            .vault_mut()
                            .update_source_meta(&d.path, patch)
                            .map(|u| u.title)
                    }
                    None => Err(BnError::not_found(format!("KB entry not found: {}", d.path))),
                };
                match res {
                    Ok(title) => {
                        self.clear_inspector_edit_state();
                        self.inspector.saved_flash = Some(Instant::now());
                        let _ = self.refresh_kb();
                        self.focus = self.primary_focus_for_current_view();
                        self.set_toast(format!("Saved “{title}”"), ToastLevel::Ok);
                        true
                    }
                    Err(e) => {
                        self.inspector.field_error = Some(e.to_string());
                        false
                    }
                }
            }
        }
    }

    fn handle_inspector_field_select_key(&mut self, key: KeyEvent) {
        let field_count = match self.workspace {
            Workspace::Tasks => TaskField::ALL.len(),
            Workspace::Kb => match self.inspector_target_kb_entry() {
                Some(ref entry) => kb_fields_for(entry).len(),
                None => {
                    self.clear_inspector_edit_state();
                    self.focus = Focus::KbEntries;
                    return;
                }
            },
        };

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('s') | KeyCode::Char('S') => {
                    self.save_inspector_draft();
                    return;
                }
                KeyCode::Char('d') | KeyCode::Char('D') => {
                    self.inspector.follow_field = false;
                    self.scroll_right_pane(8);
                    return;
                }
                KeyCode::Char('u') | KeyCode::Char('U') => {
                    self.inspector.follow_field = false;
                    self.scroll_right_pane(-8);
                    return;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Down | KeyCode::Tab => {
                self.inspector.field_idx = (self.inspector.field_idx + 1) % field_count;
                self.inspector.follow_field = true;
                self.inspector.field_error = None;
                self.inspector.live_hint = None;
            }
            KeyCode::Up | KeyCode::BackTab => {
                self.inspector.field_idx =
                    (self.inspector.field_idx + field_count - 1) % field_count;
                self.inspector.follow_field = true;
                self.inspector.field_error = None;
                self.inspector.live_hint = None;
            }
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right => {
                self.inspector.follow_field = true;
                self.activate_inspector_field();
            }
            KeyCode::Left => {
                self.request_exit_inspector_edit();
            }
            KeyCode::Char('c')
                if self.workspace == Workspace::Tasks && self.tasks.view == TasksView::Tree =>
            {
                let cur_field =
                    TaskField::ALL[self.inspector.field_idx.min(TaskField::ALL.len() - 1)];
                let cell = TreeCell::from_task_field(cur_field).unwrap_or(self.tasks.tree_cell);
                self.enter_tree_cell_edit(cell);
            }
            KeyCode::Char('l') | KeyCode::Char('L') => {
                self.show_legend = !self.show_legend;
            }
            KeyCode::Char('M') => {
                self.toggle_sound();
            }
            KeyCode::Char('o') if self.workspace == Workspace::Tasks => {
                if let Some(item) = self.inspector_target_task().cloned() {
                    self.open_task_target(&item);
                }
            }
            KeyCode::Char('E') => {
                if self.workspace == Workspace::Tasks {
                    if let Some(ed) = self.task_editor.as_ref().filter(|e| e.dirty) {
                        self.input_mode =
                            InputMode::Confirm(ConfirmAction::DiscardTaskDescChanges {
                                title: ed.target_title.clone(),
                            });
                        return;
                    }
                    if let Some(item) = self.inspector_target_task().cloned() {
                        self.pending_editor = Some(ExternalEditorRequest::TaskDescription {
                            item_id: item.id,
                            item_title: item.title,
                            initial_content: item.body,
                        });
                    }
                } else {
                    self.edit_current_in_external_editor();
                }
            }
            _ => {}
        }
    }

    fn activate_inspector_field(&mut self) {
        match self.workspace {
            Workspace::Tasks => {
                let field = TaskField::ALL[self.inspector.field_idx.min(TaskField::ALL.len() - 1)];
                if field == TaskField::Description {
                    self.open_task_desc_editor();
                } else if field == TaskField::AddLog {
                    if let Some(item) = self.inspector_target_task().cloned() {
                        self.open_capture(
                            CaptureKind::TaskLog {
                                item_id: item.id,
                                item_title: item.title,
                            },
                            String::new(),
                            None,
                        );
                    }
                } else if field.is_dropdown() {
                    self.open_task_field_dropdown(field);
                } else if field.is_toggle() {
                    self.toggle_task_focus_field();
                } else {
                    self.start_task_field_text_edit(field);
                }
            }
            Workspace::Kb => {
                let Some(entry) = self.effective_kb_for_inspector() else {
                    return;
                };
                let fields = kb_fields_for(&entry);
                let field = fields[self.inspector.field_idx.min(fields.len() - 1)];
                if field.is_dropdown() {
                    self.open_kb_status_dropdown(&entry);
                } else {
                    self.start_kb_field_text_edit(&entry, field);
                }
            }
        }
    }

    fn open_task_desc_editor(&mut self) {
        let Some(item) = self.inspector_target_task().cloned() else {
            return;
        };
        if let Some(ref existing) = self.task_editor {
            if existing.target_path == item.id {
                self.inspector.visible = true;
                if self.tasks.view == TasksView::Board {
                    self.board_inspector_open = true;
                }
                self.focus = Focus::TaskDescEditor;
                return;
            }
            if existing.dirty {
                let title = existing.target_title.clone();
                self.input_mode =
                    InputMode::Confirm(ConfirmAction::DiscardTaskDescChanges { title });
                return;
            }
        }

        // Scope `[[` wikilink autocomplete to the task's KB ref or nearest ancestor's KB ref.
        let scope_hint = item
            .kb_ref
            .as_deref()
            .or_else(|| {
                self.snap
                    .ancestors(&item.id)
                    .into_iter()
                    .rev()
                    .find_map(|a| a.kb_ref.as_deref())
            })
            .map(|r| {
                let cr = clean_kb_ref(r);
                let no_md = cr.strip_suffix(".md").unwrap_or(&cr);
                let no_idx = no_md.strip_suffix("/index").unwrap_or(no_md);
                normalize_topic(no_idx)
            })
            .filter(|s| !s.is_empty());

        let ed = MarkdownEditor::open(&item.id, &item.title, &item.body);
        self.task_editor = Some(ed);
        self.rebuild_link_candidates(scope_hint.as_deref());
        self.inspector.visible = true;
        if self.tasks.view == TasksView::Board {
            self.board_inspector_open = true;
        }
        self.focus = Focus::TaskDescEditor;
    }

    fn save_task_desc_editor(&mut self) -> bool {
        let Some((item_id, base_body, new_body)) = self
            .task_editor
            .as_ref()
            .map(|ed| (ed.target_path.clone(), ed.base_body.clone(), ed.text()))
        else {
            return false;
        };
        match self
            .bridge
            .notebook()
            .replace_text(&item_id, &base_body, &new_body, false)
        {
            Ok(updated) => {
                if let Some(ref mut ed) = self.task_editor {
                    ed.base_body = updated.body.clone();
                    ed.mark_saved();
                }
                self.inspector.saved_flash = Some(Instant::now());
                let _ = self.refresh_all();
                self.set_toast(
                    format!("Saved description for “{}”", updated.title),
                    ToastLevel::Ok,
                );
                true
            }
            Err(BnError::Conflict(msg)) => {
                if let Some(ref mut ed) = self.task_editor {
                    ed.dirty = true;
                }
                self.set_toast(
                    format!("Conflict: {msg} (draft kept open)"),
                    ToastLevel::Error,
                );
                false
            }
            Err(e) => {
                self.set_toast(format!("Save failed: {e}"), ToastLevel::Error);
                false
            }
        }
    }

    fn request_close_task_desc_editor(&mut self) {
        let Some((dirty, title)) = self
            .task_editor
            .as_ref()
            .map(|ed| (ed.dirty, ed.target_title.clone()))
        else {
            self.focus = Focus::InspectorFieldSelect;
            return;
        };

        if !dirty {
            self.task_editor = None;
            self.focus = Focus::InspectorFieldSelect;
        } else {
            self.input_mode = InputMode::Confirm(ConfirmAction::DiscardTaskDescChanges { title });
        }
    }

    fn handle_task_desc_editor_key(&mut self, key: KeyEvent) {
        let viewport_h = self.last_area.height.saturating_sub(6).max(6) as usize;
        let action = if let Some(ref mut ed) = self.task_editor {
            ed.handle_key(key, &self.link_candidates, viewport_h)
        } else {
            EditorAction::None
        };

        match action {
            EditorAction::None => {}
            EditorAction::Save => {
                self.save_task_desc_editor();
            }
            EditorAction::RequestClose => {
                self.request_close_task_desc_editor();
            }
            EditorAction::CiteFromRefPane => {}
        }
    }

    fn save_inspector_draft_in_place(&mut self) -> bool {
        let return_focus = self.inspector_return_focus();
        let was_tree_cell = self.inspector.return_to_tree_cell;
        let edited_id = match &self.inspector.draft {
            Some(InspectorDraft::Task(d)) => Some(d.item_id.clone()),
            _ => self.inspector.editing_target_id.clone(),
        };
        let edited_kb = match &self.inspector.draft {
            Some(InspectorDraft::Kb(d)) => Some(d.path.clone()),
            _ => self.inspector.editing_kb_path.clone(),
        };
        let ok = self.save_inspector_draft();
        if ok {
            // Stay in edit mode unless the saved item was hidden (e.g. marked done/archived).
            let still_visible = match (&edited_id, self.workspace) {
                (Some(id), Workspace::Tasks) => {
                    self.tasks.selected_id.as_deref() == Some(id.as_str())
                }
                _ => true,
            };
            if still_visible {
                self.inspector.return_to_tree_cell = was_tree_cell;
                self.focus = return_focus;
                if let Some(id) = edited_id {
                    self.inspector.editing_target_id = Some(id.clone());
                    self.inspector.editing_kb_path = None;
                    self.inspector.draft = Some(InspectorDraft::Task(TaskInspectorDraft::new(id)));
                } else if self.workspace == Workspace::Kb {
                    if let Some(path) = edited_kb.or_else(|| {
                        self.kb.current_entry.as_ref().map(|e| e.path().to_string())
                    }) {
                        self.inspector.editing_kb_path = Some(path.clone());
                        self.inspector.editing_target_id = None;
                        self.inspector.draft =
                            Some(InspectorDraft::Kb(KbInspectorDraft::new(path)));
                    }
                }
            }
        }
        ok
    }

    fn toggle_task_focus_field(&mut self) {
        let Some(base) = self.inspector_target_task().cloned() else {
            return;
        };
        let cur_focus = self
            .effective_task_for_inspector()
            .map(|i| i.focus)
            .unwrap_or(base.focus);
        let next_focus = !cur_focus;
        let draft = self.ensure_task_draft(&base.id);
        draft.focus = if next_focus == base.focus {
            None
        } else {
            Some(next_focus)
        };
        self.inspector.field_error = None;
        self.save_inspector_draft_in_place();
    }

    fn open_task_field_dropdown(&mut self, field: TaskField) {
        let Some(item) = self.effective_task_for_inspector() else {
            return;
        };
        let mut options: Vec<DropdownOption> = Vec::new();
        let title: String;

        match field {
            TaskField::Status => {
                title = "Status".to_string();
                let spec = self.snap.config().type_or_fallback(&item.item_type);
                let cur = if item.status.is_empty() {
                    spec.default_status().to_string()
                } else {
                    item.status.clone()
                };
                for (name, st) in &spec.statuses {
                    let tone = match st {
                        State::Active => DropdownTone::Accent,
                        State::Waiting => DropdownTone::Warn,
                        State::Done => DropdownTone::Ok,
                        State::Open | State::Dropped => DropdownTone::Dim,
                    };
                    let detail = if st.is_closed() && !self.tasks.show_closed {
                        "hides on save".to_string()
                    } else {
                        String::new()
                    };
                    options.push(DropdownOption {
                        value: name.clone(),
                        glyph: st.mark().to_string(),
                        label: name.clone(),
                        detail,
                        tone,
                        is_current: *name == cur,
                    });
                }
            }
            TaskField::Type => {
                title = "Type".to_string();
                for spec in &self.snap.config().types {
                    let glyph = if spec.mark.is_empty() {
                        "—".to_string()
                    } else {
                        spec.mark.clone()
                    };
                    let detail = if spec.passes {
                        format!("{} · auto-passes", spec.role.as_str())
                    } else {
                        spec.role.as_str().to_string()
                    };
                    options.push(DropdownOption {
                        value: spec.name.clone(),
                        glyph,
                        label: spec.name.clone(),
                        detail,
                        tone: if spec.mark.is_empty() {
                            DropdownTone::Dim
                        } else {
                            DropdownTone::Accent
                        },
                        is_current: spec.name == item.item_type,
                    });
                }
            }
            TaskField::Priority => {
                title = "Priority".to_string();
                for (p, glyph, tone) in [
                    (Priority::High, "!", DropdownTone::Alarm),
                    (Priority::Normal, "·", DropdownTone::Normal),
                    (Priority::Low, "↓", DropdownTone::Dim),
                ] {
                    options.push(DropdownOption {
                        value: p.as_str().to_string(),
                        glyph: glyph.to_string(),
                        label: p.as_str().to_string(),
                        detail: String::new(),
                        tone,
                        is_current: item.priority == p,
                    });
                }
            }
            TaskField::Color => {
                title = "Color".to_string();
                let inherited = item
                    .parent
                    .as_deref()
                    .and_then(|pid| self.snap.get(pid))
                    .and_then(|p| self.snap.color(p))
                    .map(|c| format!("currently {c}"))
                    .unwrap_or_else(|| "none".to_string());
                options.push(DropdownOption {
                    value: String::new(),
                    glyph: "·".to_string(),
                    label: "(inherit)".to_string(),
                    detail: inherited,
                    tone: DropdownTone::Dim,
                    is_current: item.color.is_none(),
                });
                for &c in &COLORS {
                    options.push(DropdownOption {
                        value: c.to_string(),
                        glyph: "■".to_string(),
                        label: c.to_string(),
                        detail: String::new(),
                        tone: DropdownTone::AreaColor(c),
                        is_current: item.color.as_deref() == Some(c),
                    });
                }
            }
            TaskField::Parent => {
                title = "Parent".to_string();
                let cur_parent = item.parent.clone();
                let forbidden: HashSet<String> = std::iter::once(item.id.clone())
                    .chain(
                        self.snap
                            .descendants(&item.id)
                            .into_iter()
                            .map(|d| d.id.clone()),
                    )
                    .collect();
                options.push(DropdownOption {
                    value: String::new(),
                    glyph: "·".to_string(),
                    label: "(root)".to_string(),
                    detail: "top-level".to_string(),
                    tone: DropdownTone::Dim,
                    is_current: cur_parent.is_none(),
                });
                for (cand, _) in self.snap.outline(None, false) {
                    if !self.snap.is_place(cand) || forbidden.contains(&cand.id) {
                        continue;
                    }
                    let anc = self.snap.path_titles(&cand.id);
                    let detail = if anc.is_empty() {
                        cand.item_type.clone()
                    } else {
                        anc.join(" › ")
                    };
                    options.push(DropdownOption {
                        value: cand.id.clone(),
                        glyph: if cand.item_type == "milestone" {
                            "◆".to_string()
                        } else {
                            "›".to_string()
                        },
                        label: cand.title.clone(),
                        detail,
                        tone: DropdownTone::Normal,
                        is_current: cur_parent.as_deref() == Some(cand.id.as_str()),
                    });
                }
            }
            _ => return,
        }

        if options.is_empty() {
            return;
        }
        let selected = options.iter().position(|o| o.is_current).unwrap_or(0);
        self.inspector.dropdown = Some(InspectorDropdown {
            title,
            options,
            selected,
        });
        self.inspector.field_error = None;
        self.focus = Focus::InspectorDropdown;
    }

    fn open_kb_status_dropdown(&mut self, entry: &KbEntry) {
        let mut options = Vec::new();
        let title: String;
        match entry {
            KbEntry::Doc(d) => {
                title = "Doc Status".to_string();
                options.push(DropdownOption {
                    value: String::new(),
                    glyph: PLAIN_NOTE_MARK.to_string(),
                    label: "note".to_string(),
                    detail: "no lifecycle status".to_string(),
                    tone: DropdownTone::Dim,
                    is_current: d.status.is_none(),
                });
                for st in DocStatus::ALL {
                    let tone = match st {
                        DocStatus::Active => DropdownTone::Accent,
                        DocStatus::Waiting => DropdownTone::Warn,
                        DocStatus::Done => DropdownTone::Ok,
                        DocStatus::Todo | DocStatus::Archived => DropdownTone::Dim,
                    };
                    options.push(DropdownOption {
                        value: st.as_str().to_string(),
                        glyph: st.mark().to_string(),
                        label: st.as_str().to_string(),
                        detail: String::new(),
                        tone,
                        is_current: d.status == Some(st),
                    });
                }
            }
            KbEntry::Source(s) => {
                title = "Reading Status".to_string();
                for st in ReadingStatus::ALL {
                    let tone = match st {
                        ReadingStatus::Reading => DropdownTone::Accent,
                        ReadingStatus::Read => DropdownTone::Ok,
                        ReadingStatus::Unread | ReadingStatus::Archived => DropdownTone::Dim,
                    };
                    options.push(DropdownOption {
                        value: st.as_str().to_string(),
                        glyph: st.mark().to_string(),
                        label: st.as_str().to_string(),
                        detail: String::new(),
                        tone,
                        is_current: s.status == st,
                    });
                }
            }
        }
        if options.is_empty() {
            return;
        }
        let selected = options.iter().position(|o| o.is_current).unwrap_or(0);
        self.inspector.dropdown = Some(InspectorDropdown {
            title,
            options,
            selected,
        });
        self.inspector.field_error = None;
        self.focus = Focus::InspectorDropdown;
    }

    fn handle_inspector_dropdown_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S'))
        {
            self.commit_inspector_dropdown();
            self.save_inspector_draft();
            return;
        }

        let Some(ref mut dd) = self.inspector.dropdown else {
            self.focus = Focus::InspectorFieldSelect;
            return;
        };
        let len = dd.options.len();
        if len == 0 {
            self.inspector.dropdown = None;
            self.focus = Focus::InspectorFieldSelect;
            return;
        }

        match key.code {
            KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                dd.selected = (dd.selected + 1) % len;
            }
            KeyCode::Up | KeyCode::Left | KeyCode::BackTab => {
                dd.selected = (dd.selected + len - 1) % len;
            }
            KeyCode::Home => {
                dd.selected = 0;
            }
            KeyCode::End => {
                dd.selected = len - 1;
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                self.commit_inspector_dropdown();
            }
            KeyCode::Char(ch) if ch.is_alphanumeric() => {
                let target = ch.to_ascii_lowercase();
                for offset in 1..=len {
                    let idx = (dd.selected + offset) % len;
                    let first = dd.options[idx]
                        .label
                        .trim_start_matches('(')
                        .chars()
                        .next()
                        .map(|c| c.to_ascii_lowercase());
                    if first == Some(target) {
                        dd.selected = idx;
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    /// Stage the chosen dropdown option into `self.inspector.draft` (no disk write until `Ctrl-S`).
    fn commit_inspector_dropdown(&mut self) {
        let Some(dd) = self.inspector.dropdown.take() else {
            self.focus = Focus::InspectorFieldSelect;
            return;
        };
        let Some(opt) = dd.options.get(dd.selected).cloned() else {
            self.focus = Focus::InspectorFieldSelect;
            return;
        };

        if opt.is_current {
            self.focus = self.inspector_return_focus();
            return;
        }

        match self.workspace {
            Workspace::Tasks => {
                let Some(base) = self.inspector_target_task().cloned() else {
                    self.clear_inspector_edit_state();
                    self.focus = self.primary_focus_for_current_view();
                    return;
                };
                let cur_eff = self.effective_task_for_inspector().unwrap_or_else(|| base.clone());
                let field = TaskField::ALL[self.inspector.field_idx.min(TaskField::ALL.len() - 1)];
                let cfg = self.snap.config().clone();
                let base_status = self.snap.status(&base);
                let draft = self.ensure_task_draft(&base.id);

                match field {
                    TaskField::Status => {
                        draft.status = if opt.value == base_status {
                            None
                        } else {
                            Some(opt.value)
                        };
                    }
                    TaskField::Type => {
                        let new_type = opt.value;
                        let new_spec = cfg.type_or_fallback(&new_type);
                        draft.item_type = if new_type == base.item_type {
                            None
                        } else {
                            Some(new_type)
                        };
                        // If current staged status isn't valid on the new type, preview the mapped status.
                        let cur_st_name = draft.status.as_deref().unwrap_or(&base_status);
                        if !new_spec.has_status(cur_st_name) {
                            let cur_state = cfg.state(&cur_eff.item_type, cur_st_name);
                            let mapped = new_spec
                                .status_for(cur_state)
                                .unwrap_or_else(|| new_spec.default_status())
                                .to_string();
                            draft.status = if mapped == base_status && draft.item_type.is_none() {
                                None
                            } else {
                                Some(mapped)
                            };
                        }
                    }
                    TaskField::Priority => {
                        if let Ok(p) = Priority::parse(&opt.value) {
                            draft.priority = if p == base.priority { None } else { Some(p) };
                        }
                    }
                    TaskField::Color => {
                        let next_c = (!opt.value.is_empty()).then_some(opt.value);
                        draft.color = if next_c == base.color {
                            None
                        } else {
                            Some(next_c)
                        };
                    }
                    TaskField::Parent => {
                        let next_p = (!opt.value.is_empty()).then_some(opt.value);
                        draft.parent = if next_p == base.parent {
                            None
                        } else {
                            Some(next_p)
                        };
                    }
                    _ => {}
                }
                self.inspector.field_error = None;
                self.save_inspector_draft_in_place();
            }
            Workspace::Kb => {
                let Some(base) = self.inspector_target_kb_entry() else {
                    self.clear_inspector_edit_state();
                    self.focus = Focus::KbEntries;
                    return;
                };
                match base {
                    KbEntry::Doc(d) => {
                        let next_st = if opt.value.is_empty() {
                            None
                        } else {
                            match DocStatus::parse(&opt.value) {
                                Ok(s) => Some(s),
                                Err(e) => {
                                    self.inspector.field_error = Some(e.to_string());
                                    self.focus = Focus::InspectorFieldSelect;
                                    return;
                                }
                            }
                        };
                        let draft = self.ensure_kb_draft(&d.path);
                        draft.doc_status = if next_st == d.status {
                            None
                        } else {
                            Some(next_st)
                        };
                    }
                    KbEntry::Source(s) => {
                        let next_rs = match ReadingStatus::parse(&opt.value) {
                            Ok(r) => r,
                            Err(e) => {
                                self.inspector.field_error = Some(e.to_string());
                                self.focus = Focus::InspectorFieldSelect;
                                return;
                            }
                        };
                        let draft = self.ensure_kb_draft(&s.path);
                        draft.reading_status = if next_rs == s.status {
                            None
                        } else {
                            Some(next_rs)
                        };
                    }
                }
                self.inspector.field_error = None;
                self.save_inspector_draft_in_place();
            }
        }
    }

    fn start_task_field_text_edit(&mut self, field: TaskField) {
        let Some(item) = self.effective_task_for_inspector() else {
            return;
        };
        let staged_when = self
            .inspector
            .task_draft_for(&item.id)
            .and_then(|d| d.when.clone());
        let initial = match field {
            TaskField::Title => item.title.clone(),
            TaskField::When => {
                if let Some(w) = staged_when {
                    w
                } else {
                    let (s, e) = self.snap.current_span(&item);
                    match (s, e) {
                        (Some(st), Some(en)) => format!("{st} to {en}"),
                        (Some(st), None) => st,
                        _ => String::new(),
                    }
                }
            }
            TaskField::Repeat => item.repeat.clone().unwrap_or_default(),
            TaskField::Parent => item
                .parent
                .as_deref()
                .and_then(|pid| self.snap.get(pid))
                .map(|p| self.snap.mention(p).trim_start_matches('@').to_string())
                .unwrap_or_default(),
            TaskField::Tags => item.tags.join(" "),
            TaskField::KbRef => item.kb_ref.clone().unwrap_or_default(),
            TaskField::BlockedBy => item.blocked_by.join(", "),
            _ => String::new(),
        };
        self.inspector.editor.set_text(initial);
        self.inspector.field_error = None;
        self.completion_tab_engaged = false;
        self.focus = Focus::InspectorFieldEdit;
        self.update_inspector_live_hint();
    }

    fn start_kb_field_text_edit(&mut self, entry: &KbEntry, field: KbMetaField) {
        let initial = match (entry, field) {
            (_, KbMetaField::Title) => entry.title().to_string(),
            (KbEntry::Doc(d), KbMetaField::Kind) => d.kind.clone().unwrap_or_default(),
            (KbEntry::Doc(d), KbMetaField::Topics) => {
                let norm_sc = normalize_topic(&d.scope);
                d.topics
                    .iter()
                    .filter(|t| **t != norm_sc)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            }
            (KbEntry::Doc(d), KbMetaField::Tags) => d.tags.join(" "),
            (KbEntry::Doc(d), KbMetaField::Repo) => d.repo.clone().unwrap_or_default(),
            (KbEntry::Source(s), KbMetaField::Topics) => s.topics.join(", "),
            (KbEntry::Source(s), KbMetaField::Tags) => s.tags.join(" "),
            (KbEntry::Source(s), KbMetaField::Authors) => {
                if s.authors.iter().any(|a| a.contains(',')) {
                    s.authors.join("; ")
                } else {
                    s.authors.join(", ")
                }
            }
            (KbEntry::Source(s), KbMetaField::Year) => {
                s.year.map(|y| y.to_string()).unwrap_or_default()
            }
            (KbEntry::Source(s), KbMetaField::Venue) => s.venue.clone().unwrap_or_default(),
            (KbEntry::Source(s), KbMetaField::Url) => s.url.clone().unwrap_or_default(),
            _ => String::new(),
        };
        self.inspector.editor.set_text(initial);
        self.inspector.field_error = None;
        self.inspector.live_hint = None;
        self.completion_tab_engaged = false;
        self.focus = Focus::InspectorFieldEdit;
    }

    fn handle_inspector_field_edit_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S'))
        {
            if self.commit_inspector_field_edit() {
                self.save_inspector_draft();
            }
            return;
        }

        if key.code == KeyCode::Enter {
            if self.inspector.editor.show_completions && self.completion_tab_engaged {
                accept_editor_completion(&mut self.inspector.editor);
                self.completion_tab_engaged = false;
                self.update_inspector_live_hint();
                return;
            }
            if self.commit_inspector_field_edit() {
                self.save_inspector_draft_in_place();
            }
            return;
        }

        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.cycle_inspector_field_completion(key.code == KeyCode::BackTab);
            return;
        }

        if apply_text_edit_key(&mut self.inspector.editor, key) {
            self.inspector.field_error = None;
            self.completion_tab_engaged = false;
            self.update_inspector_live_hint();
        }
    }

    fn cycle_inspector_field_completion(&mut self, reverse: bool) {
        if !self.inspector.editor.show_completions {
            let candidates = self.build_inspector_field_completions();
            if candidates.is_empty() {
                return;
            }
            if candidates.len() == 1 {
                self.inspector.editor.completions = candidates;
                self.inspector.editor.completion_idx = 0;
                accept_editor_completion(&mut self.inspector.editor);
                self.update_inspector_live_hint();
                return;
            }
            self.inspector.editor.completions = candidates;
            self.inspector.editor.completion_idx = 0;
            self.inspector.editor.show_completions = true;
            self.completion_tab_engaged = true;
        } else if !self.inspector.editor.completions.is_empty() {
            let len = self.inspector.editor.completions.len();
            if len == 1 {
                accept_editor_completion(&mut self.inspector.editor);
                self.completion_tab_engaged = false;
                self.update_inspector_live_hint();
            } else {
                self.inspector.editor.completion_idx = if reverse {
                    (self.inspector.editor.completion_idx + len - 1) % len
                } else {
                    (self.inspector.editor.completion_idx + 1) % len
                };
                self.completion_tab_engaged = true;
            }
        }
    }

    fn build_inspector_field_completions(&mut self) -> Vec<CompletionItem> {
        let draft = self.inspector.editor.input.trim().to_string();
        if self.workspace == Workspace::Tasks {
            let field = TaskField::ALL[self.inspector.field_idx.min(TaskField::ALL.len() - 1)];
            match field {
                TaskField::Parent => self.place_completions(draft.trim_start_matches('@'), false),
                TaskField::Tags => {
                    let last = draft.split_whitespace().last().unwrap_or("");
                    self.tag_completions(last.trim_start_matches('#'), false)
                }
                TaskField::KbRef => self.kb_ref_completions(&clean_kb_ref(&draft), false),
                _ => Vec::new(),
            }
        } else {
            let Some(ref entry) = self.inspector_target_kb_entry() else {
                return Vec::new();
            };
            let fields = kb_fields_for(entry);
            let field = fields[self.inspector.field_idx.min(fields.len() - 1)];
            match field {
                KbMetaField::Tags => {
                    let last = draft.split_whitespace().last().unwrap_or("");
                    self.tag_completions(last.trim_start_matches('#'), false)
                }
                KbMetaField::Topics => {
                    let byte_idx = self.inspector.editor.byte_index();
                    let before = &self.inspector.editor.input[..byte_idx];
                    let last = before.rsplit([',', ' ']).next().unwrap_or("");
                    self.scope_completions(last)
                }
                _ => Vec::new(),
            }
        }
    }

    fn update_inspector_live_hint(&mut self) {
        self.inspector.live_hint = None;
        if self.workspace != Workspace::Tasks {
            return;
        }
        let field = TaskField::ALL[self.inspector.field_idx.min(TaskField::ALL.len() - 1)];
        let draft = self.inspector.editor.input.trim().to_string();
        let now_naive = self.snap.now().naive_local();
        let today = self.snap.today();

        match field {
            TaskField::When => {
                if draft.is_empty() {
                    self.inspector.live_hint = Some("→ clears date".to_string());
                } else {
                    match dates::parse_span(&draft, now_naive) {
                        Ok((s, None)) => {
                            let hum = dates::humanize(&s, today);
                            self.inspector.live_hint = Some(format!("→ {hum} ({s})"));
                        }
                        Ok((s, Some(e))) => {
                            let hs = dates::humanize(&s, today);
                            let he = dates::humanize(&e, today);
                            self.inspector.live_hint =
                                Some(format!("→ {hs} – {he} ({s}..{e})"));
                        }
                        Err(_) => {
                            self.inspector.live_hint =
                                Some("? enter a date like 'fri 3pm', 'jan 12-14', '+3d'".into());
                        }
                    }
                }
            }
            TaskField::Repeat => {
                if draft.is_empty() {
                    self.inspector.live_hint = Some("→ clears repeat".to_string());
                } else {
                    match repeat::parse(&draft, now_naive) {
                        Ok(pr) => {
                            let d1 = pr
                                .start
                                .as_deref()
                                .and_then(|s| dates::day(s).ok())
                                .unwrap_or_else(|| pr.rule.first(today));
                            let pinned = pr.rule.pinned(d1);
                            let d2 = pinned.next(d1, d1);
                            let h1 = dates::humanize(&d1.format("%Y-%m-%d").to_string(), today);
                            let next_str = match d2 {
                                Some(second) => {
                                    let h2 = dates::humanize(
                                        &second.format("%Y-%m-%d").to_string(),
                                        today,
                                    );
                                    format!("{h1}, {h2}")
                                }
                                None => h1,
                            };
                            self.inspector.live_hint =
                                Some(format!("→ {} · next {next_str}", pr.rule));
                        }
                        Err(_) => {
                            self.inspector.live_hint = Some(
                                "? try 'every fri', 'every 2 weeks', 'every weekday'".into(),
                            );
                        }
                    }
                }
            }
            TaskField::Parent => {
                let q = draft.trim_start_matches('@').trim();
                if q.is_empty()
                    || q == "/"
                    || q.eq_ignore_ascii_case("root")
                    || q.eq_ignore_ascii_case("none")
                {
                    self.inspector.live_hint = Some("→ Top level (root)".into());
                } else if let Ok(place) = self.snap.place(q) {
                    self.inspector.live_hint =
                        Some(format!("→ {}", self.snap.path_string(&place.id)));
                } else {
                    self.inspector.live_hint = Some("? no matching place".into());
                }
            }
            TaskField::Tags => {
                let parsed = clean_tags_str(&draft);
                if parsed.is_empty() {
                    self.inspector.live_hint = Some("→ no tags".into());
                } else {
                    let chips = parsed
                        .iter()
                        .map(|t| format!("#{t}"))
                        .collect::<Vec<_>>()
                        .join(" ");
                    self.inspector.live_hint = Some(format!("→ {chips}"));
                }
            }
            TaskField::KbRef => {
                let cleaned = clean_kb_ref(&draft);
                if cleaned.is_empty() {
                    self.inspector.live_hint = Some("→ clears KB link".into());
                } else if let Ok(entry) = self.bridge.vault_mut().resolve(&cleaned) {
                    self.inspector.live_hint =
                        Some(format!("✓ found: {} ({})", entry.title(), entry.path()));
                } else if self
                    .kb
                    .scopes
                    .iter()
                    .any(|s| s.scope == normalize_topic(&cleaned))
                {
                    self.inspector.live_hint = Some(format!("✓ scope: {cleaned}"));
                } else {
                    self.inspector.live_hint = Some(format!("→ new path: {cleaned}"));
                }
            }
            _ => {}
        }
    }

    /// Validate and stage the active text field into `self.inspector.draft` (no disk write until `Ctrl-S`).
    fn commit_inspector_field_edit(&mut self) -> bool {
        let draft_text = self.inspector.editor.input.clone();
        if self.workspace == Workspace::Tasks {
            let Some(base) = self.inspector_target_task().cloned() else {
                return false;
            };
            let field = TaskField::ALL[self.inspector.field_idx.min(TaskField::ALL.len() - 1)];
            let now_naive = self.snap.now().naive_local();
            let today = self.snap.today();

            match field {
                TaskField::Title => {
                    let cleaned = clean_line(&draft_text);
                    if cleaned.is_empty() {
                        self.inspector.field_error = Some("Title cannot be empty".into());
                        return false;
                    }
                    let d = self.ensure_task_draft(&base.id);
                    d.title = if cleaned == base.title {
                        None
                    } else {
                        Some(cleaned)
                    };
                }
                TaskField::When => {
                    let trimmed = draft_text.trim().to_string();
                    let display = if trimmed.is_empty() {
                        String::new()
                    } else {
                        match dates::parse_span(&trimmed, now_naive) {
                            Ok((s, None)) => dates::humanize(&s, today),
                            Ok((s, Some(e))) => format!(
                                "{} – {}",
                                dates::humanize(&s, today),
                                dates::humanize(&e, today)
                            ),
                            Err(e) => {
                                self.inspector.field_error = Some(e.to_string());
                                return false;
                            }
                        }
                    };
                    let d = self.ensure_task_draft(&base.id);
                    d.when = Some(trimmed);
                    d.when_display = Some(display);
                }
                TaskField::Repeat => {
                    let trimmed = draft_text.trim().to_string();
                    if !trimmed.is_empty() {
                        if let Err(e) = repeat::parse(&trimmed, now_naive) {
                            self.inspector.field_error = Some(e.to_string());
                            return false;
                        }
                    }
                    let next_r = (!trimmed.is_empty()).then_some(trimmed);
                    let d = self.ensure_task_draft(&base.id);
                    d.repeat = if next_r == base.repeat {
                        None
                    } else {
                        Some(next_r)
                    };
                }
                TaskField::Parent => {
                    let q = draft_text.trim().trim_start_matches('@').trim();
                    let next_p = if q.is_empty()
                        || q == "/"
                        || q.eq_ignore_ascii_case("root")
                        || q.eq_ignore_ascii_case("none")
                    {
                        None
                    } else {
                        match self.snap.place(q) {
                            Ok(place) => Some(place.id.clone()),
                            Err(e) => {
                                self.inspector.field_error = Some(e.to_string());
                                return false;
                            }
                        }
                    };
                    let d = self.ensure_task_draft(&base.id);
                    d.parent = if next_p == base.parent {
                        None
                    } else {
                        Some(next_p)
                    };
                }
                TaskField::Tags => {
                    let next_tags = clean_tags_str(&draft_text);
                    let d = self.ensure_task_draft(&base.id);
                    d.tags = if next_tags == base.tags {
                        None
                    } else {
                        Some(next_tags)
                    };
                }
                TaskField::KbRef => {
                    let cleaned = clean_kb_ref(&draft_text);
                    let next_ref = (!cleaned.is_empty()).then_some(cleaned);
                    let d = self.ensure_task_draft(&base.id);
                    d.kb_ref = if next_ref == base.kb_ref {
                        None
                    } else {
                        Some(next_ref)
                    };
                }
                TaskField::BlockedBy => match validate_blockers(&self.snap, &base.id, &draft_text) {
                    Ok(ids) => {
                        let d = self.ensure_task_draft(&base.id);
                        d.blocked_by = if ids == base.blocked_by {
                            None
                        } else {
                            Some(ids)
                        };
                    }
                    Err(msg) => {
                        self.inspector.field_error = Some(msg);
                        return false;
                    }
                },
                _ => return true,
            }

            self.inspector.field_error = None;
            self.inspector.live_hint = None;
            self.inspector.editor.clear();
            true
        } else {
            let Some(base) = self.inspector_target_kb_entry() else {
                return false;
            };
            let fields = kb_fields_for(&base);
            let field = fields[self.inspector.field_idx.min(fields.len() - 1)];

            match base {
                KbEntry::Doc(doc) => match field {
                    KbMetaField::Title => {
                        let cleaned = clean_line(&draft_text);
                        if cleaned.is_empty() {
                            self.inspector.field_error = Some("Title cannot be empty".into());
                            return false;
                        }
                        let d = self.ensure_kb_draft(&doc.path);
                        d.title = if cleaned == doc.title {
                            None
                        } else {
                            Some(cleaned)
                        };
                    }
                    KbMetaField::Kind => {
                        let cleaned = clean_line(&draft_text);
                        let next_k = (!cleaned.is_empty()).then_some(cleaned);
                        let d = self.ensure_kb_draft(&doc.path);
                        d.kind = if next_k == doc.kind {
                            None
                        } else {
                            Some(next_k)
                        };
                    }
                    KbMetaField::Topics => {
                        let topics: Vec<String> = draft_text
                            .split([',', ' '])
                            .map(normalize_topic)
                            .filter(|t| !t.is_empty())
                            .collect();
                        let d = self.ensure_kb_draft(&doc.path);
                        d.topics = Some(topics);
                    }
                    KbMetaField::Tags => {
                        let tags = clean_tags_str(&draft_text);
                        let d = self.ensure_kb_draft(&doc.path);
                        d.tags = if tags == doc.tags { None } else { Some(tags) };
                    }
                    KbMetaField::Repo => {
                        let cleaned = clean_line(&draft_text);
                        let next_r = (!cleaned.is_empty()).then_some(cleaned);
                        let d = self.ensure_kb_draft(&doc.path);
                        d.repo = if next_r == doc.repo {
                            None
                        } else {
                            Some(next_r)
                        };
                    }
                    _ => {}
                },
                KbEntry::Source(src) => match field {
                    KbMetaField::Title => {
                        let cleaned = clean_line(&draft_text);
                        if cleaned.is_empty() {
                            self.inspector.field_error = Some("Title cannot be empty".into());
                            return false;
                        }
                        let d = self.ensure_kb_draft(&src.path);
                        d.title = if cleaned == src.title {
                            None
                        } else {
                            Some(cleaned)
                        };
                    }
                    KbMetaField::Topics => {
                        let topics: Vec<String> = draft_text
                            .split([',', ' '])
                            .map(normalize_topic)
                            .filter(|t| !t.is_empty())
                            .collect();
                        let d = self.ensure_kb_draft(&src.path);
                        d.topics = if topics == src.topics {
                            None
                        } else {
                            Some(topics)
                        };
                    }
                    KbMetaField::Tags => {
                        let tags = clean_tags_str(&draft_text);
                        let d = self.ensure_kb_draft(&src.path);
                        d.tags = if tags == src.tags { None } else { Some(tags) };
                    }
                    KbMetaField::Authors => {
                        let sep = if draft_text.contains(';') { ';' } else { ',' };
                        let authors: Vec<String> = draft_text
                            .split(sep)
                            .map(clean_line)
                            .filter(|a| !a.is_empty())
                            .collect();
                        let d = self.ensure_kb_draft(&src.path);
                        d.authors = if authors == src.authors {
                            None
                        } else {
                            Some(authors)
                        };
                    }
                    KbMetaField::Year => {
                        let trimmed = draft_text.trim();
                        let next_y = if trimmed.is_empty() {
                            None
                        } else {
                            match trimmed.parse::<i32>() {
                                Ok(y) if (1000..=2999).contains(&y) => Some(y),
                                _ => {
                                    self.inspector.field_error =
                                        Some("Year must be a 4-digit number".into());
                                    return false;
                                }
                            }
                        };
                        let d = self.ensure_kb_draft(&src.path);
                        d.year = if next_y == src.year {
                            None
                        } else {
                            Some(next_y)
                        };
                    }
                    KbMetaField::Venue => {
                        let cleaned = clean_line(&draft_text);
                        let next_v = (!cleaned.is_empty()).then_some(cleaned);
                        let d = self.ensure_kb_draft(&src.path);
                        d.venue = if next_v == src.venue {
                            None
                        } else {
                            Some(next_v)
                        };
                    }
                    KbMetaField::Url => {
                        let trimmed = draft_text.trim();
                        let next_u = if trimmed.is_empty() {
                            None
                        } else {
                            match check_url(trimmed) {
                                Ok(checked) => Some(checked),
                                Err(e) => {
                                    self.inspector.field_error = Some(e.to_string());
                                    return false;
                                }
                            }
                        };
                        let d = self.ensure_kb_draft(&src.path);
                        d.url = if next_u == src.url {
                            None
                        } else {
                            Some(next_u)
                        };
                    }
                    _ => {}
                },
            }

            self.inspector.field_error = None;
            self.inspector.live_hint = None;
            self.inspector.editor.clear();
            true
        }
    }

    // =========================================================================
    // Bottom Capture, Search, Command & Confirmation Bar (`docs/tui-ux.md` §8)
    // =========================================================================

    fn open_capture(&mut self, kind: CaptureKind, seed: String, cursor_override: Option<usize>) {
        self.capture.set_text(seed);
        if let Some(c) = cursor_override {
            self.capture.cursor = c.min(self.capture.input.chars().count());
        }
        self.completion_tab_engaged = false;
        self.input_mode = InputMode::Capture(kind);
        self.refresh_capture_live_state(false);
    }

    fn open_search_bar(&mut self) {
        match self.workspace {
            Workspace::Tasks => {
                self.search_prev_query = self.tasks.search_query.clone();
                self.search_prev_task_id = self.tasks.selected_id.clone();
                self.capture.set_text(self.tasks.search_query.clone());
            }
            Workspace::Kb => {
                self.search_prev_query = self.kb.search_query.clone();
                self.search_prev_kb_path = self.kb.selected_path.clone();
                self.capture.set_text(self.kb.search_query.clone());
            }
        }
        self.completion_tab_engaged = false;
        self.input_mode = InputMode::Search;
    }

    fn open_command_bar(&mut self) {
        self.capture.clear();
        self.completion_tab_engaged = false;
        self.input_mode = InputMode::Command;
    }

    fn handle_capture_bar_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let open_in_editor =
            ctrl && matches!(key.code, KeyCode::Char('e') | KeyCode::Char('E'));

        if open_in_editor
            && matches!(
                self.input_mode,
                InputMode::Capture(CaptureKind::KbNote { .. } | CaptureKind::KbActiveDoc { .. })
            )
        {
            self.submit_capture_bar(true);
            return;
        }

        if self.capture.show_completions && self.completion_tab_engaged {
            match key.code {
                KeyCode::Down => {
                    let len = self.capture.completions.len();
                    if len > 0 {
                        self.capture.completion_idx = (self.capture.completion_idx + 1) % len;
                    }
                    return;
                }
                KeyCode::Up => {
                    let len = self.capture.completions.len();
                    if len > 0 {
                        self.capture.completion_idx =
                            (self.capture.completion_idx + len - 1) % len;
                    }
                    return;
                }
                KeyCode::Enter => {
                    accept_editor_completion(&mut self.capture);
                    self.completion_tab_engaged = false;
                    self.refresh_capture_live_state(false);
                    return;
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Enter {
            self.submit_capture_bar(false);
            return;
        }

        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.handle_bar_tab_completion(key.code == KeyCode::BackTab);
            return;
        }

        if apply_text_edit_key(&mut self.capture, key) {
            self.completion_tab_engaged = false;
            self.refresh_capture_live_state(true);
        }
    }

    fn handle_search_bar_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('m') | KeyCode::Char('M'))
        {
            self.toggle_kb_mine();
            return;
        }

        if key.code == KeyCode::Enter {
            self.input_mode = InputMode::Normal;
            self.capture.clear();
            return;
        }

        if apply_text_edit_key(&mut self.capture, key) {
            let q = self.capture.input.clone();
            match self.workspace {
                Workspace::Tasks => {
                    self.tasks.search_query = q;
                    if self.tasks.view == TasksView::History {
                        self.tasks.history_idx = 0;
                        self.refresh_selected_history_diff();
                    } else {
                        self.ensure_valid_task_selection();
                    }
                }
                Workspace::Kb => {
                    self.kb.search_query = q;
                    self.refresh_kb_search_only();
                }
            }
        }
    }

    fn handle_command_bar_key(&mut self, key: KeyEvent) {
        if self.capture.show_completions && self.completion_tab_engaged {
            match key.code {
                KeyCode::Down => {
                    let len = self.capture.completions.len();
                    if len > 0 {
                        self.capture.completion_idx = (self.capture.completion_idx + 1) % len;
                    }
                    return;
                }
                KeyCode::Up => {
                    let len = self.capture.completions.len();
                    if len > 0 {
                        self.capture.completion_idx =
                            (self.capture.completion_idx + len - 1) % len;
                    }
                    return;
                }
                KeyCode::Enter => {
                    accept_editor_completion(&mut self.capture);
                    self.completion_tab_engaged = false;
                    return;
                }
                _ => {}
            }
        }

        if key.code == KeyCode::Enter {
            let cmd = self.capture.input.trim().to_string();
            self.input_mode = InputMode::Normal;
            self.capture.clear();
            self.completion_tab_engaged = false;
            if !cmd.is_empty() {
                self.execute_command(&cmd);
            }
            return;
        }

        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.handle_bar_tab_completion(key.code == KeyCode::BackTab);
            return;
        }

        if apply_text_edit_key(&mut self.capture, key) {
            self.completion_tab_engaged = false;
            self.refresh_capture_live_state(true);
        }
    }

    fn handle_confirm_key(&mut self, key: KeyEvent) {
        let InputMode::Confirm(action) = self.input_mode.clone() else {
            return;
        };
        self.input_mode = InputMode::Normal;

        if let ConfirmAction::DiscardInspectorChanges { .. } = action {
            match key.code {
                KeyCode::Char('s') | KeyCode::Char('S') => {
                    if self.save_inspector_draft() && self.pending_quit_after_discard {
                        self.request_quit();
                    } else {
                        self.pending_quit_after_discard = false;
                    }
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.clear_inspector_edit_state();
                    self.focus = self.primary_focus_for_current_view();
                    self.set_toast("Discarded unsaved edits", ToastLevel::Info);
                    if self.pending_quit_after_discard {
                        self.request_quit();
                    }
                }
                _ => {
                    self.pending_quit_after_discard = false;
                    // Keep editing in `Focus::InspectorFieldSelect`.
                }
            }
            return;
        }

        if let ConfirmAction::DiscardTaskDescChanges { .. } = action {
            match key.code {
                KeyCode::Char('s') | KeyCode::Char('S') => {
                    if self.save_task_desc_editor() {
                        self.task_editor = None;
                        self.focus = Focus::InspectorFieldSelect;
                        if self.pending_quit_after_discard {
                            self.request_quit();
                        }
                    } else {
                        self.pending_quit_after_discard = false;
                    }
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.task_editor = None;
                    self.focus = Focus::InspectorFieldSelect;
                    self.set_toast("Discarded description edits", ToastLevel::Info);
                    if self.pending_quit_after_discard {
                        self.request_quit();
                    }
                }
                _ => {
                    self.pending_quit_after_discard = false;
                    // Keep editing in `Focus::TaskDescEditor`.
                }
            }
            return;
        }

        if let ConfirmAction::DiscardEditorChanges { .. } = action {
            match key.code {
                KeyCode::Char('s') | KeyCode::Char('S') => {
                    if self.save_active_editor() {
                        self.editor = None;
                        self.focus = Focus::KbPreview;
                        if self.pending_quit_after_discard {
                            self.request_quit();
                        }
                    } else {
                        self.pending_quit_after_discard = false;
                    }
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.editor = None;
                    self.focus = Focus::KbPreview;
                    self.set_toast("Discarded unsaved edits", ToastLevel::Info);
                    if self.pending_quit_after_discard {
                        self.request_quit();
                    }
                }
                _ => {
                    self.pending_quit_after_discard = false;
                    // Keep editing in `Focus::KbEditor`.
                }
            }
            return;
        }

        if !matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
            self.set_toast("Cancelled", ToastLevel::Info);
            return;
        }

        match action {
            ConfirmAction::DeleteTask { id, title, .. } => {
                match self.bridge.notebook().delete(&id, true) {
                    Ok(gone) => {
                        let _ = self.refresh_all();
                        let msg = if gone.len() > 1 {
                            format!("Deleted “{title}” and {} subtask(s)", gone.len() - 1)
                        } else {
                            format!("Deleted “{title}”")
                        };
                        self.set_toast(msg, ToastLevel::Ok);
                    }
                    Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
                }
            }
            ConfirmAction::CloseContainer { id, title, .. } => {
                match self.bridge.notebook().toggle(&id) {
                    Ok(updated) => {
                        let st = updated.status.clone();
                        let _ = self.refresh_all();
                        self.set_toast(
                            format!("“{title}” → {st} (press a to view closed, u to undo)"),
                            ToastLevel::Ok,
                        );
                    }
                    Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
                }
            }
            ConfirmAction::DeleteKb { path, title, .. } => {
                match self.bridge.vault_mut().delete_entry(&path) {
                    Ok(_) => {
                        let _ = self.refresh_all();
                        self.set_toast(format!("Deleted KB entry “{title}”"), ToastLevel::Ok);
                    }
                    Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
                }
            }
            ConfirmAction::UndoCommit { rev, .. } => {
                self.execute_undo_rev(&rev);
            }
            ConfirmAction::RestoreCommit {
                rev,
                summary,
                paths,
            } => {
                self.execute_restore_commit(&rev, &summary, &paths);
            }
            ConfirmAction::DiscardEditorChanges { .. }
            | ConfirmAction::DiscardTaskDescChanges { .. }
            | ConfirmAction::DiscardInspectorChanges { .. } => {}
        }
    }

    fn handle_doctor_key(&mut self, key: KeyEvent) {
        let InputMode::Doctor { ref mut scroll, .. } = self.input_mode else {
            return;
        };
        match key.code {
            KeyCode::Down => {
                *scroll = scroll.saturating_add(1);
            }
            KeyCode::Up => {
                *scroll = scroll.saturating_sub(1);
            }
            KeyCode::PageDown => {
                *scroll = scroll.saturating_add(10);
            }
            KeyCode::PageUp => {
                *scroll = scroll.saturating_sub(10);
            }
            KeyCode::Home => {
                *scroll = 0;
            }
            KeyCode::End => {
                *scroll = u16::MAX;
            }
            KeyCode::Char('q') | KeyCode::Enter => {
                self.input_mode = InputMode::Normal;
            }
            _ => {}
        }
    }

    fn refresh_capture_live_state(&mut self, passive_popup: bool) {
        match &self.input_mode {
            InputMode::Capture(kind) if kind.is_task_capture() => {
                let line = self.capture.input.trim();
                if line.is_empty() {
                    self.capture.preview = None;
                } else {
                    match capture::parse_line_with_templates(
                        line,
                        &self.snap,
                        &self.template_names,
                    ) {
                        Ok(mut parsed) => {
                            if parsed.parent_id.is_none() && parsed.parent_query.is_none() {
                                match kind {
                                    CaptureKind::TaskSibling {
                                        parent_id: Some(pid),
                                    }
                                    | CaptureKind::TaskInColumn {
                                        parent_id: Some(pid),
                                        ..
                                    } => {
                                        if let Some(p) = self.snap.get(pid) {
                                            parsed.parent_id = Some(p.id.clone());
                                            parsed.parent_title = Some(p.title.clone());
                                        }
                                    }
                                    CaptureKind::TaskChild {
                                        parent_id,
                                        parent_title,
                                    } => {
                                        parsed.parent_id = Some(parent_id.clone());
                                        parsed.parent_title = Some(parent_title.clone());
                                    }
                                    CaptureKind::TaskFromKb {
                                        default_parent_title: Some(ptitle),
                                        ..
                                    } => {
                                        parsed.parent_title = Some(ptitle.clone());
                                    }
                                    _ => {}
                                }
                            }
                            if let CaptureKind::TaskOnDate { date } = kind {
                                if parsed.due.is_none() && parsed.start.is_none() {
                                    parsed.due = Some(date.format("%Y-%m-%d").to_string());
                                }
                            }
                            if let CaptureKind::TaskInColumn { status, .. } = kind {
                                if parsed.status.is_none() {
                                    parsed.status = Some(status.clone());
                                }
                            }
                            self.capture.preview = Some(parsed);
                        }
                        Err(e) => {
                            self.capture.preview = None;
                            self.capture.error = Some(e.to_string());
                        }
                    }
                }
            }
            _ => {
                self.capture.preview = None;
            }
        }

        if passive_popup {
            let candidates = self.compute_passive_bar_completions();
            if candidates.is_empty() {
                self.capture.show_completions = false;
                self.capture.completions.clear();
                self.capture.completion_idx = 0;
            } else {
                self.capture.completions = candidates;
                self.capture.completion_idx = 0;
                self.capture.show_completions = true;
            }
        }
    }

    fn handle_bar_tab_completion(&mut self, reverse: bool) {
        if !self.capture.show_completions || self.capture.completions.is_empty() {
            let candidates = self.compute_explicit_bar_completions();
            if candidates.is_empty() {
                return;
            }
            if candidates.len() == 1 {
                self.capture.completions = candidates;
                self.capture.completion_idx = 0;
                accept_editor_completion(&mut self.capture);
                self.completion_tab_engaged = false;
                self.refresh_capture_live_state(false);
                return;
            }
            self.capture.completions = candidates;
            self.capture.completion_idx = 0;
            self.capture.show_completions = true;
            self.completion_tab_engaged = true;
        } else {
            let len = self.capture.completions.len();
            if len == 1 {
                accept_editor_completion(&mut self.capture);
                self.completion_tab_engaged = false;
                self.refresh_capture_live_state(false);
            } else if !self.completion_tab_engaged {
                self.completion_tab_engaged = true;
            } else {
                self.capture.completion_idx = if reverse {
                    (self.capture.completion_idx + len - 1) % len
                } else {
                    (self.capture.completion_idx + 1) % len
                };
            }
        }
    }

    fn compute_passive_bar_completions(&mut self) -> Vec<CompletionItem> {
        match &self.input_mode {
            InputMode::Command => {
                let q = self.capture.input.trim_start_matches(':');
                if q.is_empty() || q.contains(' ') {
                    if let Some(rest) = q.strip_prefix("zoom ") {
                        return self.place_completions(rest.trim_start_matches('@'), false);
                    }
                    return Vec::new();
                }
                command_completions(q)
            }
            InputMode::Capture(kind) => {
                if matches!(kind, CaptureKind::MoveTask { .. }) {
                    let q = self.capture.input.trim().trim_start_matches('@');
                    return if q.is_empty() {
                        Vec::new()
                    } else {
                        self.place_completions(q, true)
                    };
                }
                let tok = active_token_before_cursor(&self.capture).to_string();
                if let Some(rest) = tok.strip_prefix("[[") {
                    if !rest.contains("]]") {
                        return self.kb_ref_completions(rest, true);
                    }
                } else if let Some(rest) = tok.strip_prefix('@') {
                    return self.place_completions(rest, true);
                } else if let Some(rest) = tok.strip_prefix('#') {
                    return self.tag_completions(rest, true);
                } else if let Some(rest) = tok.strip_prefix('/') {
                    if kind.is_task_capture() && rest.len() >= 2 {
                        return self.slash_kind_completions(rest);
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn compute_explicit_bar_completions(&mut self) -> Vec<CompletionItem> {
        match &self.input_mode {
            InputMode::Command => {
                let q = self.capture.input.trim_start_matches(':');
                if let Some(rest) = q.strip_prefix("zoom ") {
                    self.place_completions(rest.trim_start_matches('@'), false)
                } else {
                    command_completions(q)
                }
            }
            InputMode::Capture(kind) => {
                if matches!(kind, CaptureKind::MoveTask { .. }) {
                    let q = self.capture.input.trim().trim_start_matches('@');
                    return self.place_completions(q, true);
                }
                if matches!(kind, CaptureKind::MoveKb { .. }) {
                    return self.scope_completions(self.capture.input.trim());
                }
                let tok = active_token_before_cursor(&self.capture).to_string();
                if let Some(rest) = tok.strip_prefix("[[") {
                    self.kb_ref_completions(rest, true)
                } else if let Some(rest) = tok.strip_prefix('@') {
                    self.place_completions(rest, true)
                } else if let Some(rest) = tok.strip_prefix('#') {
                    self.tag_completions(rest, true)
                } else if let Some(rest) = tok.strip_prefix('/') {
                    self.slash_kind_completions(rest)
                } else {
                    self.place_completions(&tok, true)
                }
            }
            _ => Vec::new(),
        }
    }

    fn place_completions(&self, query: &str, with_at_prefix: bool) -> Vec<CompletionItem> {
        let q = fold(query);
        let mut out = Vec::new();
        for (item, _) in self.snap.outline(None, false) {
            if !self.snap.is_place(item) {
                continue;
            }
            let mention = self.snap.mention(item);
            let bare = mention.trim_start_matches('@');
            let path = self.snap.path_string(&item.id);
            if q.is_empty()
                || fold(bare).contains(&q)
                || fold(&item.title).contains(&q)
                || fold(&path).contains(&q)
            {
                let insert = if with_at_prefix {
                    mention.clone()
                } else {
                    bare.to_string()
                };
                out.push(CompletionItem {
                    insert,
                    label: mention,
                    detail: path,
                });
                if out.len() >= 12 {
                    break;
                }
            }
        }
        out
    }

    fn tag_completions(&self, query: &str, with_hash: bool) -> Vec<CompletionItem> {
        let q = query.to_ascii_lowercase();
        let mut tags: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for item in self.snap.items() {
            for t in &item.tags {
                if seen.insert(t.clone()) {
                    tags.push(t.clone());
                }
            }
        }
        for e in &self.kb.entries {
            let etags = match e {
                KbEntry::Doc(d) => &d.tags,
                KbEntry::Source(s) => &s.tags,
            };
            for t in etags {
                if seen.insert(t.clone()) {
                    tags.push(t.clone());
                }
            }
        }
        tags.sort();

        tags.into_iter()
            .filter(|t| q.is_empty() || t.starts_with(&q) || t.contains(&q))
            .take(10)
            .map(|t| CompletionItem {
                insert: if with_hash {
                    format!("#{t}")
                } else {
                    t.clone()
                },
                label: format!("#{t}"),
                detail: "tag".into(),
            })
            .collect()
    }

    fn slash_kind_completions(&self, query: &str) -> Vec<CompletionItem> {
        let q = query.to_ascii_lowercase();
        let mut out = Vec::new();
        for spec in &self.snap.config().types {
            if q.is_empty() || spec.name.starts_with(&q) {
                out.push(CompletionItem {
                    insert: format!("/{}", spec.name),
                    label: format!("/{}", spec.name),
                    detail: format!("type · {}", spec.label),
                });
            }
        }
        for tpl in &self.template_names {
            if q.is_empty() || tpl.to_ascii_lowercase().starts_with(&q) {
                out.push(CompletionItem {
                    insert: format!("/{tpl}"),
                    label: format!("/{tpl}"),
                    detail: "template".into(),
                });
            }
        }
        if q.is_empty() || "did".starts_with(&q) {
            out.push(CompletionItem {
                insert: "/did".into(),
                label: "/did".into(),
                detail: "record already-completed task".into(),
            });
        }
        out
    }

    fn kb_ref_completions(&mut self, query: &str, wrap_brackets: bool) -> Vec<CompletionItem> {
        let q = fold(query);
        let mut out = Vec::new();

        for s in &self.kb.scopes {
            if q.is_empty() || fold(&s.scope).contains(&q) {
                let ins = if wrap_brackets {
                    format!("[[{}]]", s.scope)
                } else {
                    s.scope.clone()
                };
                out.push(CompletionItem {
                    insert: ins,
                    label: format!("[[{}]]", s.scope),
                    detail: format!(
                        "scope · {} docs, {} sources",
                        s.doc_count, s.source_count
                    ),
                });
                if out.len() >= 6 {
                    break;
                }
            }
        }

        for e in &self.kb_all_entries {
            let target = match e {
                KbEntry::Source(s) => s.slug.clone(),
                KbEntry::Doc(d) => d.path.strip_suffix(".md").unwrap_or(&d.path).to_string(),
            };
            if q.is_empty() || fold(&target).contains(&q) || fold(e.title()).contains(&q) {
                let ins = if wrap_brackets {
                    format!("[[{target}]]")
                } else {
                    target.clone()
                };
                out.push(CompletionItem {
                    insert: ins,
                    label: format!("[[{target}]]"),
                    detail: e.title().to_string(),
                });
                if out.len() >= 12 {
                    break;
                }
            }
        }

        out
    }

    fn scope_completions(&self, query: &str) -> Vec<CompletionItem> {
        let q = fold(query);
        self.kb
            .scopes
            .iter()
            .filter(|s| q.is_empty() || fold(&s.scope).contains(&q))
            .take(10)
            .map(|s| CompletionItem {
                insert: format!("{}/", s.scope),
                label: s.scope.clone(),
                detail: "KB scope".into(),
            })
            .collect()
    }

    fn submit_capture_bar(&mut self, open_editor_after: bool) {
        let InputMode::Capture(kind) = self.input_mode.clone() else {
            return;
        };
        let raw = self.capture.input.trim().to_string();
        if raw.is_empty() && !matches!(kind, CaptureKind::MoveTask { .. }) {
            self.input_mode = InputMode::Normal;
            self.capture.clear();
            return;
        }

        match kind {
            CaptureKind::TaskSibling { parent_id } => {
                let parsed = match self.bridge.notebook().parse(&raw) {
                    Ok(p) => p,
                    Err(e) => {
                        self.capture.error = Some(e.to_string());
                        return;
                    }
                };
                let overrides = AddParams {
                    parent: if parsed.parent_query.is_some() {
                        None
                    } else {
                        parent_id
                    },
                    ..Default::default()
                };
                match self.bridge.notebook().capture(&raw, Some(overrides)) {
                    Ok(created) => {
                        self.finish_task_capture(created);
                    }
                    Err(e) => self.capture.error = Some(e.to_string()),
                }
            }
            CaptureKind::TaskChild { parent_id, .. } => {
                let parsed = match self.bridge.notebook().parse(&raw) {
                    Ok(p) => p,
                    Err(e) => {
                        self.capture.error = Some(e.to_string());
                        return;
                    }
                };
                let overrides = AddParams {
                    parent: if parsed.parent_query.is_some() {
                        None
                    } else {
                        Some(parent_id.clone())
                    },
                    ..Default::default()
                };
                match self.bridge.notebook().capture(&raw, Some(overrides)) {
                    Ok(created) => {
                        self.tasks.folded.remove(&parent_id);
                        self.finish_task_capture(created);
                    }
                    Err(e) => self.capture.error = Some(e.to_string()),
                }
            }
            CaptureKind::TaskOnDate { date } => {
                let parsed = match self.bridge.notebook().parse(&raw) {
                    Ok(p) => p,
                    Err(e) => {
                        self.capture.error = Some(e.to_string());
                        return;
                    }
                };
                let mut overrides = AddParams {
                    parent: if parsed.parent_query.is_some() {
                        None
                    } else {
                        self.tasks.zoom_root.clone()
                    },
                    ..Default::default()
                };
                if parsed.due.is_none() && parsed.start.is_none() && parsed.done_on.is_none() {
                    overrides.due = Some(date.format("%Y-%m-%d").to_string());
                }
                match self.bridge.notebook().capture(&raw, Some(overrides)) {
                    Ok(created) => {
                        self.finish_task_capture(created);
                    }
                    Err(e) => self.capture.error = Some(e.to_string()),
                }
            }
            CaptureKind::TaskInColumn { status, parent_id } => {
                let parsed = match self.bridge.notebook().parse(&raw) {
                    Ok(p) => p,
                    Err(e) => {
                        self.capture.error = Some(e.to_string());
                        return;
                    }
                };
                let overrides = AddParams {
                    status: if parsed.status.is_some() {
                        None
                    } else {
                        Some(status)
                    },
                    parent: if parsed.parent_query.is_some() {
                        None
                    } else {
                        parent_id
                    },
                    ..Default::default()
                };
                match self.bridge.notebook().capture(&raw, Some(overrides)) {
                    Ok(created) => {
                        self.finish_task_capture(created);
                    }
                    Err(e) => self.capture.error = Some(e.to_string()),
                }
            }
            CaptureKind::TaskFromKb { kb_ref, .. } => {
                match self.bridge.spawn_task(&kb_ref, &raw, None, None, None) {
                    Ok(created) => {
                        self.input_mode = InputMode::Normal;
                        self.capture.clear();
                        self.tasks.selected_id = Some(created.id.clone());
                        let _ = self.refresh_all();
                        self.set_toast(
                            format!("Spawned task “{}”", created.title),
                            ToastLevel::Ok,
                        );
                    }
                    Err(e) => self.capture.error = Some(e.to_string()),
                }
            }
            CaptureKind::TaskLog {
                item_id,
                item_title,
            } => match self.bridge.notebook().add_note(&item_id, &raw) {
                Ok(_) => {
                    self.input_mode = InputMode::Normal;
                    self.capture.clear();
                    let _ = self.refresh_tasks();
                    self.set_toast(
                        format!("Added log note to “{item_title}”"),
                        ToastLevel::Ok,
                    );
                }
                Err(e) => self.capture.error = Some(e.to_string()),
            },
            CaptureKind::MoveTask {
                item_id,
                item_title,
            } => {
                let dest = raw.trim().trim_start_matches('@').trim();
                let dest_opt = (!dest.is_empty()).then_some(dest);
                match self.bridge.notebook().mv(&item_id, dest_opt) {
                    Ok(updated) => {
                        self.input_mode = InputMode::Normal;
                        self.capture.clear();
                        if let Some(ref pid) = updated.parent {
                            self.tasks.folded.remove(pid);
                        }
                        let _ = self.refresh_tasks();
                        self.tasks.selected_id = Some(item_id);
                        self.set_toast(format!("Moved “{item_title}”"), ToastLevel::Ok);
                    }
                    Err(e) => self.capture.error = Some(e.to_string()),
                }
            }
            CaptureKind::KbNote { scope } => {
                self.submit_kb_note(raw, scope, None, open_editor_after);
            }
            CaptureKind::KbActiveDoc { scope } => {
                self.submit_kb_note(raw, scope, Some(DocStatus::Active), open_editor_after);
            }
            CaptureKind::KbSource { scope } => {
                self.submit_kb_source_async(raw, scope);
            }
            CaptureKind::KbIdea { scope } => {
                self.submit_kb_idea(&raw, scope.as_deref());
            }
            CaptureKind::MoveKb { old_path } => {
                match self.bridge.move_kb_entry(&old_path, &raw) {
                    Ok((report, updated_tasks)) => {
                        self.input_mode = InputMode::Normal;
                        self.capture.clear();
                        self.kb.selected_path = Some(report.new_path.clone());
                        let _ = self.refresh_all();
                        let extra = if updated_tasks.is_empty() {
                            String::new()
                        } else {
                            format!(" ({} task ref(s) updated)", updated_tasks.len())
                        };
                        self.set_toast(
                            format!("Moved → {}{extra}", report.new_path),
                            ToastLevel::Ok,
                        );
                    }
                    Err(e) => self.capture.error = Some(e.to_string()),
                }
            }
        }
    }

    fn finish_task_capture(&mut self, created: Item) {
        let title = created.title.clone();
        let created_id = created.id.clone();
        self.input_mode = InputMode::Normal;
        self.capture.clear();
        if self.tasks.view == TasksView::Now && created.due.is_none() && created.start.is_none() {
            self.tasks.undated_folded = false;
        }
        self.tasks.selected_id = Some(created_id);
        let _ = self.refresh_all();
        self.set_toast(format!("Added “{title}”"), ToastLevel::Ok);
    }

    fn submit_kb_note(
        &mut self,
        raw: String,
        scope: Option<String>,
        status: Option<DocStatus>,
        mut open_editor: bool,
    ) {
        let mut trimmed = raw.trim();
        if let Some(without_bang) = trimmed.strip_suffix("!e") {
            trimmed = without_bang.trim();
            open_editor = true;
        }
        let (clean_title_or_path, topics, tags) = extract_kb_inline_tokens(trimmed);
        if clean_title_or_path.is_empty() {
            self.capture.error = Some("Note title or path cannot be empty".into());
            return;
        }

        match self.bridge.vault_mut().create_note(
            &clean_title_or_path,
            scope.as_deref(),
            status,
            None,
            None,
            &topics,
            &tags,
            None,
        ) {
            Ok(doc) => {
                let created_path = doc.path.clone();
                self.input_mode = InputMode::Normal;
                self.capture.clear();
                self.kb.selected_path = Some(created_path.clone());
                self.focus = Focus::KbPreview;
                let _ = self.refresh_kb();
                let visible_now = self.kb.selected_path.as_deref() == Some(created_path.as_str());
                if visible_now {
                    self.set_toast(format!("Created {created_path}"), ToastLevel::Ok);
                } else {
                    let filter_desc = if self.kb.selected_scope.is_some() {
                        format!("{} filter", self.kb.scope_filter.label())
                    } else {
                        format!("{} lens", self.kb.lens.label())
                    };
                    self.set_toast(
                        format!("Created {created_path} (hidden by {filter_desc} — press 1 for All)"),
                        ToastLevel::Ok,
                    );
                }
                if open_editor {
                    self.edit_kb_path_in_external_editor(&created_path);
                }
            }
            Err(e) => self.capture.error = Some(e.to_string()),
        }
    }

    fn submit_kb_source_async(&mut self, raw: String, scope: Option<String>) {
        let (source_input, mut topics, tags) = extract_kb_inline_tokens(&raw);
        if source_input.is_empty() {
            self.capture.error =
                Some("Enter a URL, arXiv ID, DOI, tweet link, or file path".into());
            return;
        }
        if let Some(sc) = scope {
            let norm = normalize_topic(&sc);
            if !norm.is_empty() && !topics.contains(&norm) {
                topics.insert(0, norm);
            }
        }

        self.input_mode = InputMode::Normal;
        self.capture.clear();

        let label = format!("Fetching {}", views::truncate_width(&source_input, 24));
        self.bg_job = Some(BgJob {
            label,
            started: Instant::now(),
        });

        let home = self.bridge.notebook().home().to_path_buf();
        let actor = self.bridge.notebook().actor().to_string();
        let tx = self.bg_tx.clone();
        let input_clone = source_input.clone();

        thread::spawn(move || {
            let result = Vault::open(&home, actor).and_then(|mut v| {
                v.add_source_input(
                    &input_clone,
                    &UreqClient,
                    &topics,
                    &tags,
                    None,
                    false,
                    false,
                )
            });
            let _ = tx.send(BgEvent::SourceFetchFinished {
                input: input_clone,
                result,
            });
        });
    }

    fn submit_kb_idea(&mut self, raw: &str, scope: Option<&str>) {
        let idea = clean_line(raw);
        if idea.is_empty() {
            return;
        }
        let norm_scope = scope.map(normalize_topic).filter(|s| !s.is_empty());
        let rel_path = match &norm_scope {
            Some(sc) => format!("{sc}/ideas.md"),
            None => "inbox.md".to_string(),
        };
        let heading = match &norm_scope {
            Some(sc) => format!("{sc} — Ideas"),
            None => "Inbox".to_string(),
        };

        let abs = match self.bridge.vault().abs_path(&rel_path) {
            Ok(p) => p,
            Err(e) => {
                self.capture.error = Some(e.to_string());
                return;
            }
        };

        let res: Result<()> = if !abs.exists() {
            let body = format!("# {heading}\n\n- {idea}\n");
            self.bridge
                .vault_mut()
                .create_note(&rel_path, None, None, None, None, &[], &[], Some(&body))
                .map(|_| ())
        } else {
            fs::read_to_string(&abs)
                .map_err(BnError::from)
                .and_then(|mut existing| {
                    if !existing.ends_with('\n') && !existing.is_empty() {
                        existing.push('\n');
                    }
                    existing.push_str(&format!("- {idea}\n"));
                    fs::write(&abs, existing.as_bytes()).map_err(BnError::from)
                })
                .map(|()| {
                    self.settle_repo_changes();
                    let _ = self.bridge.vault_mut().sync_index();
                })
        };

        match res {
            Ok(()) => {
                self.input_mode = InputMode::Normal;
                self.capture.clear();
                self.kb.selected_path = Some(rel_path.clone());
                let _ = self.refresh_kb();
                self.set_toast(format!("Appended idea → {rel_path}"), ToastLevel::Ok);
            }
            Err(e) => self.capture.error = Some(e.to_string()),
        }
    }

    fn execute_command(&mut self, raw: &str) {
        let cmd_line = raw.trim().trim_start_matches(':').trim();
        if cmd_line.is_empty() {
            return;
        }
        let (verb, rest) = match cmd_line.split_once(char::is_whitespace) {
            Some((v, r)) => (v.to_ascii_lowercase(), r.trim()),
            None => (cmd_line.to_ascii_lowercase(), ""),
        };

        match verb.as_str() {
            "q" | "quit" | "exit" => {
                self.request_quit();
            }
            "q!" | "quit!" | "exit!" => {
                self.pending_quit_after_discard = false;
                self.should_quit = true;
            }
            "theme" => {
                self.theme = match rest.to_ascii_lowercase().as_str() {
                    "dark" => Theme::dark(),
                    "light" => Theme::light(),
                    _ => self.theme.toggled(),
                };
                let name = match self.theme.mode {
                    crate::tui::theme::ThemeMode::Dark => "dark",
                    crate::tui::theme::ThemeMode::Light => "light",
                };
                self.set_toast(format!("Theme: {name}"), ToastLevel::Info);
            }
            "sound" | "mute" => {
                let target = if verb == "mute" && rest.is_empty() {
                    Some(false)
                } else {
                    match rest.to_ascii_lowercase().as_str() {
                        "on" | "1" | "true" | "unmute" => Some(true),
                        "off" | "0" | "false" | "mute" => Some(false),
                        _ => None,
                    }
                };
                let on = match target {
                    Some(v) => {
                        self.sound.set_enabled(v);
                        v
                    }
                    None => self.sound.toggle(),
                };
                if on {
                    self.pending_sound = Some(SoundKind::Tap);
                    self.set_toast("Sound ON (M to mute)", ToastLevel::Info);
                } else {
                    self.pending_sound = None;
                    self.set_toast("Sound muted (M to unmute)", ToastLevel::Info);
                }
            }
            "doctor" => match self.bridge.doctor() {
                Ok(report) => {
                    let mut lines = Vec::new();
                    if report.is_clean() {
                        lines.push("✓ Healthy — 0 problems across Tasks, KB, and Bridge.".into());
                    } else {
                        lines.push(format!(
                            "! Found {} issue(s) across notebook & vault:",
                            report.total_count()
                        ));
                        lines.push(String::new());
                        if !report.task_problems.is_empty() {
                            lines.push(format!(
                                "Plane 1 Tasks ({}):",
                                report.task_problems.len()
                            ));
                            for p in report.task_problems {
                                let loc = p.path.or(p.id).unwrap_or_else(|| "tasks".into());
                                lines.push(format!("  • [{loc}] {}", p.message));
                            }
                            lines.push(String::new());
                        }
                        if !report.kb_problems.is_empty() {
                            lines.push(format!("Plane 2 KB ({}):", report.kb_problems.len()));
                            for p in report.kb_problems {
                                let loc = p.path.unwrap_or_else(|| "kb".into());
                                lines.push(format!("  • [{loc}] {}", p.message));
                            }
                            lines.push(String::new());
                        }
                        if !report.bridge_problems.is_empty() {
                            lines.push(format!(
                                "Cross-Plane Bridge ({}):",
                                report.bridge_problems.len()
                            ));
                            for p in report.bridge_problems {
                                lines.push(format!("  • {}", p.message));
                            }
                        }
                    }
                    self.input_mode = InputMode::Doctor { lines, scroll: 0 };
                }
                Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
            },
            "index" | "reextract" => {
                let re_extract = verb == "reextract";
                let label = if re_extract {
                    "Re-extracting & indexing KB…".to_string()
                } else {
                    "Rebuilding KB index…".to_string()
                };
                self.bg_job = Some(BgJob {
                    label,
                    started: Instant::now(),
                });
                let home = self.bridge.notebook().home().to_path_buf();
                let actor = self.bridge.notebook().actor().to_string();
                let tx = self.bg_tx.clone();
                thread::spawn(move || {
                    if let Ok(mut v) = Vault::open(&home, actor) {
                        if let Ok(count) = v.rebuild_index(re_extract) {
                            let _ = tx.send(BgEvent::IndexRebuilt {
                                count,
                                re_extracted: re_extract,
                            });
                        }
                    }
                });
            }
            "mine" => {
                self.toggle_kb_mine();
            }
            "zoom" => {
                let target = rest.trim_start_matches('@').trim();
                if target.is_empty()
                    || target == "/"
                    || target.eq_ignore_ascii_case("root")
                    || target.eq_ignore_ascii_case("all")
                {
                    self.workspace = Workspace::Tasks;
                    self.zoom_to_root();
                    self.set_toast("Zoomed out to Everything", ToastLevel::Info);
                } else {
                    match self.snap.place(target) {
                        Ok(item) => {
                            let id = item.id.clone();
                            let title = item.title.clone();
                            self.workspace = Workspace::Tasks;
                            self.zoom_into(&id);
                            self.set_toast(format!("Zoomed into “{title}”"), ToastLevel::Ok);
                        }
                        Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
                    }
                }
            }
            "open" => match self.workspace {
                Workspace::Tasks => {
                    if let Some(item) = self.current_task().cloned() {
                        self.open_task_target(&item);
                    }
                }
                Workspace::Kb => {
                    self.open_current_kb_entry();
                }
            },
            "help" => {
                self.open_help_overlay();
            }
            other => {
                self.set_toast(format!("Unknown command :{other}"), ToastLevel::Warn);
            }
        }
    }

    fn toggle_kb_mine(&mut self) {
        self.kb.include_full_text = !self.kb.include_full_text;
        self.refresh_kb_search_only();
        let msg = if self.kb.include_full_text {
            "KB search: notes + extracted source full text"
        } else {
            "KB search: personal notes & metadata only (:mine)"
        };
        self.set_toast(msg, ToastLevel::Info);
    }

    // =========================================================================
    // Plane-Isolated Undo, Redo & History Restore
    // =========================================================================

    fn undo_active_plane(&mut self) {
        match self.workspace {
            Workspace::Tasks => match self.bridge.notebook().undo(None) {
                Ok(c) => {
                    let _ = self.refresh_all();
                    self.set_toast(c.summary, ToastLevel::Ok);
                }
                Err(e) => self.set_toast(e.to_string(), ToastLevel::Warn),
            },
            Workspace::Kb => match self.undo_kb_commit(None) {
                Ok(c) => {
                    let _ = self.refresh_all();
                    self.set_toast(c.summary, ToastLevel::Ok);
                }
                Err(e) => self.set_toast(e.to_string(), ToastLevel::Warn),
            },
        }
    }

    fn redo_active_plane(&mut self) {
        let plane = match self.workspace {
            Workspace::Tasks => "tasks",
            Workspace::Kb => "kb",
        };
        let Some(undo_rev) = self.find_last_redoable_commit(plane) else {
            self.set_toast("Nothing to redo", ToastLevel::Info);
            return;
        };
        let res = match self.workspace {
            Workspace::Tasks => self.bridge.notebook().undo(Some(&undo_rev)),
            Workspace::Kb => self.undo_kb_commit(Some(&undo_rev)),
        };
        match res {
            Ok(c) => {
                let _ = self.refresh_all();
                self.set_toast(c.summary, ToastLevel::Ok);
            }
            Err(e) => self.set_toast(e.to_string(), ToastLevel::Warn),
        }
    }

    fn find_last_redoable_commit(&self, target_plane: &str) -> Option<String> {
        let commits = self
            .bridge
            .notebook()
            .history()
            .log(None, None, None, Some(100))
            .ok()?;
        let mut already_reverted: HashSet<String> = HashSet::new();

        for c in commits {
            if c.plane != target_plane || c.op == "init" {
                continue;
            }
            if already_reverted.contains(&c.rev) {
                if let Some(u) = c.undoes {
                    already_reverted.insert(u);
                }
                continue;
            }
            if c.undoes.is_some() && c.summary.starts_with("Undid: ") {
                return Some(c.rev);
            }
            if let Some(u) = c.undoes {
                // This is a `Redid:` commit; mark the `Undid:` commit as consumed and keep scanning.
                already_reverted.insert(u);
                continue;
            }
            // Any fresh non-undo mutation after an undo invalidates linear redo.
            return None;
        }
        None
    }

    fn handle_history_undo(&mut self) {
        let target_opt: Option<(Commit, bool)> = {
            let filtered = views::history::filtered_commits(&self.tasks);
            let Some(&sel) = filtered.get(self.tasks.history_idx) else {
                return;
            };
            // Check whether `sel` is the latest commit on its plane.
            let is_latest_on_plane = self
                .tasks
                .commits
                .iter()
                .find(|c| c.plane == sel.plane)
                .is_some_and(|head_on_plane| head_on_plane.rev == sel.rev);
            Some((sel.clone(), is_latest_on_plane))
        };

        let Some((commit, is_latest)) = target_opt else {
            return;
        };
        if commit.op == "init" {
            self.set_toast("Cannot undo initial commit", ToastLevel::Warn);
            return;
        }

        if is_latest {
            self.execute_undo_rev(&commit.rev);
        } else {
            self.input_mode = InputMode::Confirm(ConfirmAction::UndoCommit {
                rev: commit.rev,
                summary: commit.summary,
            });
        }
    }

    fn execute_undo_rev(&mut self, rev: &str) {
        let plane = self
            .tasks
            .commits
            .iter()
            .find(|c| c.rev == rev)
            .map(|c| c.plane.as_str())
            .unwrap_or("tasks");

        let res = if plane == "kb" {
            self.undo_kb_commit(Some(rev))
        } else {
            self.bridge.notebook().undo(Some(rev))
        };

        match res {
            Ok(c) => {
                let _ = self.refresh_all();
                self.reload_history();
                self.set_toast(c.summary, ToastLevel::Ok);
            }
            Err(e) => self.set_toast(e.to_string(), ToastLevel::Error),
        }
    }

    fn undo_kb_commit(&mut self, rev: Option<&str>) -> Result<Commit> {
        let actor = self.bridge.notebook().actor().to_string();
        let store_arc = self.bridge.notebook().store().clone();
        let new_rev = {
            let mut store = store_arc
                .lock()
                .map_err(|_| BnError::io("internal notebook store lock was poisoned"))?;
            let (_, change_res) = store.run_change(&actor, None, "undo", "kb", |tx| {
                let hist = tx.store().history().clone();
                let commit = match rev {
                    Some(r) => hist
                        .log(None, None, Some(r), Some(1))?
                        .into_iter()
                        .next()
                        .ok_or_else(|| BnError::not_found(format!("there is no revision “{r}”")))?,
                    None => {
                        let commits = hist.log(None, None, None, None)?;
                        crate::tasks::history::find_last_undoable_commit(&commits, "kb")
                            .cloned()
                            .ok_or_else(|| BnError::invalid("there is nothing left to undo in KB"))?
                    }
                };

                if commit.op == "init" {
                    return Err(BnError::invalid("there is nothing left to undo in KB"));
                }

                let kb_paths: BTreeMap<String, (Option<String>, Option<String>)> = commit
                    .paths
                    .iter()
                    .filter(|(p, _)| p.starts_with("kb/"))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if kb_paths.is_empty() {
                    return Err(BnError::invalid("that commit changed no KB files"));
                }

                let current_tree = hist.tree(None)?;
                for (path, (_, after)) in &kb_paths {
                    if current_tree.get(path) != after.as_ref() {
                        return Err(BnError::conflict(format!(
                            "“{}” has been superseded by later KB changes; undo those first or use restore",
                            commit.summary
                        )));
                    }
                }

                let needed_shas: Vec<String> = kb_paths
                    .values()
                    .filter_map(|(before, _)| before.clone())
                    .collect();
                let blobs = hist.blobs(&needed_shas)?;

                for (path, (before, _)) in &kb_paths {
                    match before {
                        None => {
                            tx.write_bytes(path, None, false)?;
                        }
                        Some(sha) => {
                            let bytes = blobs.get(sha).ok_or_else(|| {
                                BnError::git(format!("blob {sha} is missing from git history"))
                            })?;
                            tx.write_bytes(path, Some(bytes), false)?;
                        }
                    }
                }

                tx.set_undoes(&commit.rev);
                let is_redo = commit.undoes.is_some() && commit.summary.starts_with("Undid: ");
                let base_summary = commit
                    .summary
                    .strip_prefix("Undid: ")
                    .or_else(|| commit.summary.strip_prefix("Redid: "))
                    .unwrap_or(&commit.summary);
                let prefix = if is_redo { "Redid" } else { "Undid" };
                tx.set_summary(format!("{prefix}: {base_summary}"));
                Ok(())
            })?;
            change_res
                .rev
                .ok_or_else(|| BnError::git("KB undo commit produced no revision"))?
        };

        let _ = self.bridge.vault_mut().sync_index();
        self.bridge
            .notebook()
            .history()
            .log(None, None, Some(&new_rev), Some(1))?
            .into_iter()
            .next()
            .ok_or_else(|| BnError::git("could not read back KB undo commit"))
    }

    fn handle_history_restore_prompt(&mut self) {
        let filtered = views::history::filtered_commits(&self.tasks);
        let Some(&sel) = filtered.get(self.tasks.history_idx) else {
            return;
        };
        if sel.paths.is_empty() {
            self.set_toast("Commit has no file changes to restore", ToastLevel::Warn);
            return;
        }
        let paths: Vec<String> = sel.paths.keys().cloned().collect();
        self.input_mode = InputMode::Confirm(ConfirmAction::RestoreCommit {
            rev: sel.rev.clone(),
            summary: sel.summary.clone(),
            paths,
        });
    }

    fn execute_restore_commit(&mut self, rev: &str, summary: &str, _paths: &[String]) {
        let commit_opt = self
            .bridge
            .notebook()
            .history()
            .log(None, None, Some(rev), Some(1))
            .ok()
            .and_then(|mut v| v.pop());
        let Some(commit) = commit_opt else {
            self.set_toast(format!("Revision {rev} not found"), ToastLevel::Error);
            return;
        };

        let mut restored_count = 0usize;
        let mut kb_to_restore: Vec<(String, String)> = Vec::new();
        let has_task_items = commit
            .paths
            .keys()
            .any(|p| p.starts_with("items/") && p.ends_with(".yaml"));

        if has_task_items {
            match self.bridge.notebook().restore_commit_items(rev) {
                Ok(n) => restored_count += n,
                Err(e) => {
                    self.set_toast(e.to_string(), ToastLevel::Error);
                    return;
                }
            }
        }

        for (path, (before, after)) in &commit.paths {
            if path.starts_with("kb/") && !path.starts_with("kb/sources/files/") {
                if let Some(sha) = after.as_ref().or(before.as_ref()) {
                    kb_to_restore.push((path.clone(), sha.clone()));
                }
            }
        }

        if !kb_to_restore.is_empty() {
            let actor = self.bridge.notebook().actor().to_string();
            let store_arc = self.bridge.notebook().store().clone();
            let short_rev: String = rev.chars().take(7).collect();
            let kb_res: Result<usize> = store_arc
                .lock()
                .map_err(|_| BnError::io("store lock poisoned"))
                .and_then(|mut store| {
                    let (cnt, _) = store.run_change(
                        &actor,
                        Some(&format!("Restored KB files from {short_rev} ({summary})")),
                        "restore",
                        "kb",
                        |tx| {
                            let shas: Vec<String> =
                                kb_to_restore.iter().map(|(_, s)| s.clone()).collect();
                            let blobs = tx.store().history().blobs(&shas)?;
                            let mut n = 0usize;
                            for (p, sha) in &kb_to_restore {
                                if let Some(bytes) = blobs.get(sha) {
                                    tx.write_bytes(p, Some(bytes), false)?;
                                    n += 1;
                                }
                            }
                            Ok(n)
                        },
                    )?;
                    Ok(cnt)
                });
            if let Ok(n) = kb_res {
                restored_count += n;
                let _ = self.bridge.vault_mut().sync_index();
            }
        }

        let _ = self.refresh_all();
        self.reload_history();
        if restored_count > 0 {
            self.set_toast(
                format!("Restored {restored_count} file(s) from “{summary}”"),
                ToastLevel::Ok,
            );
        } else {
            self.set_toast("Nothing could be restored from that commit", ToastLevel::Warn);
        }
    }

    fn settle_repo_changes(&self) {
        if let Ok(mut store) = self.bridge.notebook().store().lock() {
            let _ = store.settle();
        }
    }

    // =========================================================================
    // Mouse Interaction (`docs/tui-ux.md` §10)
    // =========================================================================

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        // Handle scroll wheel & close inside Doctor overlay.
        if let InputMode::Doctor { ref mut scroll, .. } = self.input_mode {
            match mouse.kind {
                MouseEventKind::ScrollDown => *scroll = scroll.saturating_add(3),
                MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(3),
                MouseEventKind::Down(MouseButton::Left) => {
                    self.input_mode = InputMode::Normal;
                }
                _ => {}
            }
            return;
        }

        // Handle scroll wheel & close inside Help overlay.
        if let InputMode::Help { ref mut scroll } = self.input_mode {
            match mouse.kind {
                MouseEventKind::ScrollDown => *scroll = scroll.saturating_add(3),
                MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(3),
                MouseEventKind::Down(MouseButton::Left) => {
                    self.input_mode = InputMode::Normal;
                }
                _ => {}
            }
            return;
        }

        // Do NOT mutate list selection underneath an open Capture / Search / Command / Confirm bar!
        if self.input_mode != InputMode::Normal {
            return;
        }

        match mouse.kind {
            MouseEventKind::ScrollUp => {
                let before = self.sound_snapshot();
                self.pending_sound = None;
                self.handle_mouse_scroll(mouse.column, mouse.row, -3);
                self.emit_ui_sound(before, None);
            }
            MouseEventKind::ScrollDown => {
                let before = self.sound_snapshot();
                self.pending_sound = None;
                self.handle_mouse_scroll(mouse.column, mouse.row, 3);
                self.emit_ui_sound(before, None);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let before = self.sound_snapshot();
                self.pending_sound = None;
                self.handle_mouse_left_click(mouse.column, mouse.row);
                self.emit_ui_sound(before, None);
            }
            _ => {}
        }
    }

    fn sound_snapshot(&self) -> SoundSnapshot {
        SoundSnapshot {
            workspace: self.workspace,
            tasks_view: self.tasks.view,
            kb_lens: self.kb.lens,
            focus: self.focus,
            input_mode_tag: std::mem::discriminant(&self.input_mode),
            selected_id: self.tasks.selected_id.clone(),
            selected_kb_path: self.kb.selected_path.clone(),
            cal_date: self.tasks.cal_date,
            cal_agenda_idx: self.tasks.cal_agenda_idx,
            board_col: self.tasks.board_col,
            board_row: self.tasks.board_row,
            history_idx: self.tasks.history_idx,
            folded_count: self.tasks.folded.len()
                + self.kb.folded_scopes.len()
                + usize::from(self.tasks.undated_folded),
            field_idx: self.inspector.field_idx,
            dropdown_selected: self.inspector.dropdown.as_ref().map(|d| d.selected),
            tree_cell: self.tasks.tree_cell,
            scope_idx: self.kb.scope_idx,
            connection_idx: self.kb.connection_idx,
            show_legend: self.show_legend,
            show_closed: self.tasks.show_closed,
            focus_only: self.tasks.focus_only,
            zoom_root: self.tasks.zoom_root.clone(),
            theme_mode: self.theme.mode,
            split_pinned: self.split.pinned.is_some(),
            toast_at: self.toast.as_ref().map(|t| t.created),
            toast_level: self.toast.as_ref().map(|t| t.level),
            completion_idx: self.capture.completion_idx,
            completion_open: self.capture.show_completions,
        }
    }

    fn emit_ui_sound(&mut self, before: SoundSnapshot, key_code: Option<KeyCode>) {
        if self.should_quit {
            return;
        }
        if let Some(kind) = self.pending_sound.take() {
            self.sound.play(kind);
            return;
        }
        if !self.sound.is_enabled() {
            return;
        }

        let after = self.sound_snapshot();

        // 1. Fresh toast feedback (save / complete / focus / create / undo / error).
        if after.toast_at != before.toast_at {
            match after.toast_level {
                Some(ToastLevel::Ok) => {
                    self.sound.play(SoundKind::Confirm);
                    return;
                }
                Some(ToastLevel::Error | ToastLevel::Warn) => {
                    self.sound.play(SoundKind::Back);
                    return;
                }
                _ => {}
            }
        }

        // 2. Esc unwinding any layer plays the soft downward detent.
        if key_code == Some(KeyCode::Esc) && after != before {
            self.sound.play(SoundKind::Back);
            return;
        }

        // 3. While staying inside text-typing modes, stay quiet on normal character input
        //    (only tick when cycling completion suggestions).
        let typing_same_mode = before.input_mode_tag == after.input_mode_tag
            && before.focus == after.focus
            && (before.input_mode_tag != std::mem::discriminant(&InputMode::Normal)
                || matches!(
                    before.focus,
                    Focus::InspectorFieldEdit | Focus::KbEditor | Focus::TaskDescEditor
                ));
        if typing_same_mode {
            if after.completion_open
                && (after.completion_idx != before.completion_idx
                    || !before.completion_open)
            {
                self.sound.play(SoundKind::Tick);
            }
            return;
        }

        // 4. Mode / view / workspace / overlay / filter transitions -> warm Tap.
        let mode_changed = after.workspace != before.workspace
            || after.tasks_view != before.tasks_view
            || after.kb_lens != before.kb_lens
            || after.focus != before.focus
            || after.input_mode_tag != before.input_mode_tag
            || after.show_legend != before.show_legend
            || after.show_closed != before.show_closed
            || after.focus_only != before.focus_only
            || after.zoom_root != before.zoom_root
            || after.theme_mode != before.theme_mode
            || after.split_pinned != before.split_pinned;
        if mode_changed {
            self.sound.play(SoundKind::Tap);
            return;
        }

        // 5. Navigation / folding / dropdown browsing / cell stepping -> crisp Tick.
        let nav_changed = after.selected_id != before.selected_id
            || after.selected_kb_path != before.selected_kb_path
            || after.cal_date != before.cal_date
            || after.cal_agenda_idx != before.cal_agenda_idx
            || after.board_col != before.board_col
            || after.board_row != before.board_row
            || after.history_idx != before.history_idx
            || after.folded_count != before.folded_count
            || after.field_idx != before.field_idx
            || after.dropdown_selected != before.dropdown_selected
            || after.tree_cell != before.tree_cell
            || after.scope_idx != before.scope_idx
            || after.connection_idx != before.connection_idx;
        if nav_changed {
            self.sound.play(SoundKind::Tick);
        }
    }

    fn move_tree_selection(&mut self, step: isize) {
        let rows = views::tree::build_tree_rows(&self.snap, &self.tasks);
        if rows.is_empty() {
            return;
        }
        let cur = self
            .tasks
            .selected_id
            .as_deref()
            .and_then(|id| rows.iter().position(|r| r.id == id))
            .unwrap_or(0);
        let next = (cur as isize + step).clamp(0, rows.len() as isize - 1) as usize;
        self.tasks.selected_id = Some(rows[next].id.clone());
        self.inspector.scroll = 0;
    }

    fn move_now_selection(&mut self, step: isize) {
        let rows = views::now::build_now_rows(&self.snap, &self.tasks);
        let item_ids: Vec<String> = rows
            .iter()
            .filter_map(|r| match r {
                NowRow::Item { id, .. } => Some(id.clone()),
                NowRow::Header { .. } => None,
            })
            .collect();
        if item_ids.is_empty() {
            return;
        }
        let cur = self
            .tasks
            .selected_id
            .as_deref()
            .and_then(|id| item_ids.iter().position(|x| x == id))
            .unwrap_or(0);
        let next = (cur as isize + step).clamp(0, item_ids.len() as isize - 1) as usize;
        self.tasks.selected_id = Some(item_ids[next].clone());
        self.inspector.scroll = 0;
    }

    fn move_kb_entry(&mut self, step: isize) {
        let paths: Vec<String> = if !self.kb.search_query.is_empty() {
            self.kb.search_hits.iter().map(|h| h.path.clone()).collect()
        } else {
            self.kb.entries.iter().map(|e| e.path().to_string()).collect()
        };
        if paths.is_empty() {
            return;
        }
        let cur = self
            .kb
            .selected_path
            .as_deref()
            .and_then(|p| paths.iter().position(|x| x == p))
            .unwrap_or(0);
        let next = (cur as isize + step).clamp(0, paths.len() as isize - 1) as usize;
        self.select_kb_entry(&paths[next]);
    }

    fn handle_mouse_scroll(&mut self, col: u16, row: u16, delta: i32) {
        if self.focus == Focus::InspectorDropdown {
            if let Some(ref mut dd) = self.inspector.dropdown {
                if !dd.options.is_empty() {
                    let step = delta.signum() as isize;
                    dd.selected = (dd.selected as isize + step)
                        .clamp(0, dd.options.len() as isize - 1) as usize;
                }
            }
            return;
        }

        let pane = self.regions.pane_at(col, row).unwrap_or(self.focus);

        // Lock edit target identity: while actively editing a field/cell in Inspector or TreeCellEdit,
        // mouse-wheel events over list panes MUST NOT mutate `selected_id` or `kb.selected_path`!
        let lock_selection = matches!(
            self.focus,
            Focus::InspectorFieldEdit
                | Focus::InspectorFieldSelect
                | Focus::TreeCellEdit
                | Focus::InspectorDropdown
        );
        if lock_selection
            && !matches!(
                pane,
                Focus::InspectorView
                    | Focus::InspectorFieldSelect
                    | Focus::InspectorFieldEdit
                    | Focus::InspectorDropdown
                    | Focus::KbPreview
                    | Focus::TaskDescEditor
                    | Focus::KbEditor
            )
        {
            return;
        }

        match pane {
            Focus::CalendarGrid => {
                // Smoothly scroll 1 week row per wheel tick instead of jumping full months.
                let days = if delta < 0 { -7 } else { 7 };
                if let (Some(next_top), Some(next_date)) = (
                    self.tasks.cal_top_week.checked_add_signed(TimeDelta::days(days)),
                    self.tasks.cal_date.checked_add_signed(TimeDelta::days(days)),
                ) {
                    use chrono::Datelike;
                    if (1900..=2999).contains(&next_date.year()) {
                        self.tasks.cal_top_week = next_top;
                        self.set_calendar_date(next_date);
                    }
                }
            }
            Focus::CalendarAgenda => {
                let entries = views::calendar::day_entries_for(
                    &self.snap,
                    &self.tasks,
                    self.tasks.cal_date,
                );
                if !entries.is_empty() {
                    let next = (self.tasks.cal_agenda_idx as isize + delta.signum() as isize)
                        .clamp(0, entries.len() as isize - 1) as usize;
                    self.tasks.cal_agenda_idx = next;
                    self.sync_calendar_selected_id();
                }
            }
            Focus::HistoryDiff => {
                self.tasks.history_diff_scroll =
                    add_u16_signed(self.tasks.history_diff_scroll, delta);
            }
            Focus::InspectorView
            | Focus::InspectorFieldSelect
            | Focus::InspectorFieldEdit
            | Focus::InspectorDropdown => {
                if self.workspace == Workspace::Kb {
                    self.kb.preview_scroll = add_u16_signed(self.kb.preview_scroll, delta);
                } else {
                    self.inspector.follow_field = false;
                    self.inspector.scroll = add_u16_signed(self.inspector.scroll, delta);
                }
            }
            Focus::KbPreview => {
                self.kb.preview_scroll = add_u16_signed(self.kb.preview_scroll, delta);
            }
            Focus::TaskDescEditor => {
                if let Some(ref mut ed) = self.task_editor {
                    let max_scroll = ed.lines.len().saturating_sub(1);
                    ed.scroll = add_usize_signed(ed.scroll, delta).min(max_scroll);
                    ed.follow_cursor = false;
                }
            }
            Focus::KbEditor => {
                if let Some(ref mut ed) = self.editor {
                    let max_scroll = ed.lines.len().saturating_sub(1);
                    ed.scroll = add_usize_signed(ed.scroll, delta).min(max_scroll);
                    ed.follow_cursor = false;
                }
            }
            Focus::PinnedPane => {
                self.scroll_pinned_pane(delta);
            }
            Focus::KbConnections => {
                if !self.kb.connections.is_empty() {
                    let step = if delta < 0 { -1isize } else { 1isize };
                    self.kb.connection_idx = (self.kb.connection_idx as isize + step)
                        .clamp(0, self.kb.connections.len() as isize - 1)
                        as usize;
                }
            }
            Focus::KbScopes => {
                // Scroll the Scopes viewport without silently switching the active scope!
                let max_scroll = self.kb.scope_rows.len().saturating_sub(1);
                self.kb.scope_scroll = add_usize_signed(self.kb.scope_scroll, delta).min(max_scroll);
                self.kb.scope_scroll_manual = true;
            }
            Focus::KbEntries => {
                let step = delta.signum() as isize;
                self.move_kb_entry(step);
            }
            Focus::Main | Focus::TreeCellEdit => match self.tasks.view {
                TasksView::Tree => {
                    let step = delta.signum() as isize;
                    self.move_tree_selection(step);
                }
                TasksView::Now => {
                    let step = delta.signum() as isize;
                    self.move_now_selection(step);
                }
                TasksView::History => {
                    let commits_len = views::history::filtered_commits(&self.tasks).len();
                    if commits_len > 0 {
                        let step = delta.signum() as isize;
                        self.tasks.history_idx = (self.tasks.history_idx as isize + step)
                            .clamp(0, commits_len as isize - 1)
                            as usize;
                        self.tasks.history_diff_scroll = 0;
                        self.refresh_selected_history_diff();
                    }
                }
                TasksView::Board => {
                    let col_len = views::board::board_columns(&self.snap, &self.tasks)
                        .get(self.tasks.board_col)
                        .map(|(_, list)| list.len())
                        .unwrap_or(0);
                    if col_len > 0 {
                        let step = if delta < 0 { -1isize } else { 1isize };
                        self.tasks.board_row = (self.tasks.board_row as isize + step)
                            .clamp(0, col_len as isize - 1)
                            as usize;
                        self.sync_board_selected_id();
                    }
                }
                TasksView::Calendar => {}
            },
        }
    }

    fn handle_mouse_left_click(&mut self, col: u16, row: u16) {
        let Some(target) = self.regions.hit_test(col, row).cloned() else {
            return;
        };

        let now = Instant::now();
        let is_double = self.last_click.as_ref().is_some_and(|(t, px, py, pt)| {
            now.duration_since(*t) <= Duration::from_millis(350)
                && col.abs_diff(*px) <= 1
                && row.abs_diff(*py) <= 1
                && *pt == target
        });
        if is_double {
            self.last_click = None;
        } else {
            self.last_click = Some((now, col, row, target.clone()));
        }

        // Clicking outside an open dropdown dismisses it cleanly without leaking to fields underneath!
        if self.focus == Focus::InspectorDropdown
            && !matches!(target, HitTarget::DropdownOption { .. })
        {
            self.inspector.dropdown = None;
            self.focus = self.inspector_return_focus();
            return;
        }

        // Guard dirty TaskDescEditor against task/view/tab clicks that would hide or switch away.
        if let Some(title) = self
            .task_editor
            .as_ref()
            .filter(|e| e.dirty)
            .map(|e| e.target_title.clone())
        {
            if matches!(target, HitTarget::Pane(Focus::TaskDescEditor)) {
                self.focus = Focus::TaskDescEditor;
                return;
            }
            if !matches!(target, HitTarget::ToggleSound | HitTarget::ToggleLegend) {
                self.input_mode =
                    InputMode::Confirm(ConfirmAction::DiscardTaskDescChanges { title });
                return;
            }
        }

        // While actively typing in an Inspector field, clicking another Inspector field or outside
        // commits the typed input first (keeping focus on validation error) instead of wiping it!
        if self.focus == Focus::InspectorFieldEdit {
            if let HitTarget::InspectorField { idx } = target {
                if idx == self.inspector.field_idx {
                    return;
                }
                if !self.commit_inspector_field_edit() {
                    return;
                }
                if !self.save_inspector_draft_in_place() {
                    return;
                }
            } else {
                if !self.commit_inspector_field_edit() {
                    return;
                }
                if !self.save_inspector_draft() {
                    return;
                }
                if matches!(target, HitTarget::Pane(Focus::InspectorView)) {
                    return;
                }
            }
        }

        // Clicking outside Inspector while unsaved edits exist prompts instead of silently discarding.
        if self.inspector.has_unsaved_edits()
            && !matches!(
                target,
                HitTarget::InspectorField { .. }
                    | HitTarget::DropdownOption { .. }
                    | HitTarget::Pane(Focus::InspectorView)
            )
        {
            self.request_exit_inspector_edit();
            return;
        }

        // Close a clean (non-dirty) task description editor when clicking onto another task/view.
        if self.task_editor.as_ref().is_some_and(|e| !e.dirty)
            && matches!(
                target,
                HitTarget::TreeRow { .. }
                    | HitTarget::NowRow { .. }
                    | HitTarget::CalendarCell { .. }
                    | HitTarget::CalendarAgendaRow { .. }
                    | HitTarget::BoardCard { .. }
                    | HitTarget::TasksViewTab(_)
            )
        {
            self.task_editor = None;
        }

        match target {
            HitTarget::WorkspaceTab(ws) => {
                if self.workspace != ws {
                    self.toggle_workspace();
                }
            }
            HitTarget::TasksViewTab(v) => {
                self.switch_tasks_view(v);
            }
            HitTarget::KbLensTab(lens) => {
                self.switch_kb_lens(lens);
            }
            HitTarget::BreadcrumbRoot => {
                if self.workspace == Workspace::Tasks {
                    self.zoom_to_root();
                } else {
                    self.kb.selected_scope = None;
                    self.kb.scope_scroll_manual = false;
                    self.refilter_kb_from_cache();
                }
            }
            HitTarget::BreadcrumbItem(val) => {
                if self.workspace == Workspace::Tasks {
                    self.zoom_into(&val);
                } else {
                    self.kb.selected_scope = Some(val);
                    self.kb.scope_scroll_manual = false;
                    self.refilter_kb_from_cache();
                }
            }
            HitTarget::ClearFilters => {
                self.handle_esc();
            }
            HitTarget::ToggleSound => {
                self.toggle_sound();
            }
            HitTarget::ToggleLegend => {
                self.show_legend = !self.show_legend;
            }
            HitTarget::Pane(pane_focus) => {
                if pane_focus == Focus::KbEditor && self.editor.is_none() {
                    self.focus = Focus::KbPreview;
                } else if pane_focus == Focus::TaskDescEditor && self.task_editor.is_none() {
                    self.focus = Focus::Main;
                } else if pane_focus == Focus::InspectorView && self.workspace == Workspace::Tasks {
                    // Clicking blank Inspector space doesn't enter a weird read-only RHS highlight
                    // (clicking any specific field enters inline edit directly).
                    if self.focus.is_inspector_edit() {
                        self.request_exit_inspector_edit();
                    }
                } else {
                    self.focus = pane_focus;
                }
            }
            HitTarget::TreeRow { id, on_chevron } => {
                self.focus = Focus::Main;
                self.tasks.selected_id = Some(id.clone());
                self.inspector.scroll = 0;
                if on_chevron {
                    toggle_set(&mut self.tasks.folded, &id);
                } else if is_double {
                    if self.snap.get(&id).is_some_and(|i| self.snap.is_place(i)) {
                        self.zoom_into(&id);
                    } else {
                        self.enter_inspector_edit(0);
                    }
                }
            }
            HitTarget::NowRow { idx } => {
                self.focus = Focus::Main;
                let rows = views::now::build_now_rows(&self.snap, &self.tasks);
                if let Some(r) = rows.get(idx) {
                    match r {
                        NowRow::Header { foldable: true, .. } => {
                            self.tasks.undated_folded = !self.tasks.undated_folded;
                            self.ensure_valid_task_selection();
                        }
                        NowRow::Item { id, .. } => {
                            self.tasks.selected_id = Some(id.clone());
                            self.inspector.scroll = 0;
                            if is_double {
                                self.enter_inspector_edit(0);
                            }
                        }
                        _ => {}
                    }
                }
            }
            HitTarget::CalendarCell { date } => {
                self.set_calendar_date(date);
                self.focus = if is_double {
                    Focus::CalendarAgenda
                } else {
                    Focus::CalendarGrid
                };
            }
            HitTarget::CalendarAgendaRow { idx } => {
                self.focus = Focus::CalendarAgenda;
                self.tasks.cal_agenda_idx = idx;
                self.sync_calendar_selected_id();
                self.inspector.scroll = 0;
                if is_double {
                    self.enter_inspector_edit(0);
                }
            }
            HitTarget::BoardCard { col: c, row: r } => {
                self.focus = Focus::Main;
                self.tasks.board_col = c;
                self.tasks.board_row = r;
                self.sync_board_selected_id();
                self.inspector.scroll = 0;
                if is_double {
                    self.board_inspector_open = true;
                    self.focus = Focus::InspectorView;
                }
            }
            HitTarget::HistoryCommit { idx } => {
                self.focus = Focus::Main;
                self.tasks.history_idx = idx;
                self.tasks.history_diff_scroll = 0;
                self.refresh_selected_history_diff();
            }
            HitTarget::DropdownOption { idx } => {
                if let Some(ref mut dd) = self.inspector.dropdown {
                    if idx < dd.options.len() {
                        dd.selected = idx;
                    }
                }
                self.commit_inspector_dropdown();
            }
            HitTarget::InspectorField { idx } => {
                if self.focus == Focus::InspectorFieldEdit && self.inspector.field_idx == idx {
                    return;
                }
                self.enter_inspector_edit(idx);
                self.activate_inspector_field();
            }
            HitTarget::KbScopeRow { idx, on_chevron } => {
                self.focus = Focus::KbScopes;
                self.select_kb_scope_row(idx, on_chevron);
            }
            HitTarget::KbEntryRow { path } => {
                self.focus = Focus::KbEntries;
                self.select_kb_entry(&path);
                if is_double {
                    if self
                        .kb
                        .current_entry
                        .as_ref()
                        .is_some_and(KbEntry::is_source)
                    {
                        self.open_current_kb_entry();
                    } else {
                        self.edit_current_in_external_editor();
                    }
                }
            }
            HitTarget::KbConnectionRow { idx } => {
                self.focus = Focus::KbConnections;
                self.kb.connection_idx = idx;
                if is_double {
                    self.activate_kb_connection();
                }
            }
            HitTarget::PinnedSourceRow { idx } => {
                self.focus = Focus::PinnedPane;
                if let Some(PinnedPane::Sources {
                    ref mut selected_idx,
                    ..
                }) = self.split.pinned
                {
                    if !self.pinned_sources_cache.is_empty() {
                        *selected_idx = idx.min(self.pinned_sources_cache.len() - 1);
                    }
                }
                if is_double {
                    if self.editor.is_some() {
                        self.pinned_pane_cite();
                    } else if let Some(src) = self.pinned_sources_cache.get(idx).cloned() {
                        self.select_kb_entry(&src.path);
                        self.focus = Focus::KbPreview;
                    }
                }
            }
            HitTarget::PinnedTaskRow { idx } => {
                self.focus = Focus::PinnedPane;
                if let Some(PinnedPane::Tasks {
                    ref mut selected_idx,
                    ..
                }) = self.split.pinned
                {
                    if !self.pinned_tasks_cache.is_empty() {
                        *selected_idx = idx.min(self.pinned_tasks_cache.len() - 1);
                    }
                }
                if is_double {
                    if let Some(tv) = self.pinned_tasks_cache.get(idx).cloned() {
                        self.jump_to_plane1_task(&tv.id, &tv.title);
                    }
                }
            }
        }
    }

    fn set_toast(&mut self, text: impl Into<String>, level: ToastLevel) {
        self.toast = Some(Toast {
            text: text.into(),
            level,
            created: Instant::now(),
        });
    }
}

// =============================================================================
// Pure Helpers
// =============================================================================

fn kb_fields_for(entry: &KbEntry) -> &'static [KbMetaField] {
    match entry {
        KbEntry::Doc(_) => &KbMetaField::DOC_FIELDS,
        KbEntry::Source(_) => &KbMetaField::SOURCE_FIELDS,
    }
}

fn entry_scope(entry: &KbEntry) -> Option<String> {
    match entry {
        KbEntry::Doc(d) if !d.scope.is_empty() => Some(d.scope.clone()),
        KbEntry::Source(s) => s.topics.first().cloned(),
        _ => None,
    }
}

fn citation_target_for_entry(entry: &KbEntry) -> String {
    match entry {
        KbEntry::Source(s) => s.slug.clone(),
        KbEntry::Doc(d) => d.path.strip_suffix(".md").unwrap_or(&d.path).to_string(),
    }
}

fn is_active_work_entry(entry: &KbEntry, task_counts: &HashMap<String, usize>) -> bool {
    match entry {
        KbEntry::Doc(d) => {
            d.status.is_some_and(DocStatus::is_live)
                || (d.status.is_none() && task_counts.get(&d.path).copied().unwrap_or(0) > 0)
        }
        KbEntry::Source(_) => false,
    }
}

fn is_unread_or_inbox_source(s: &crate::kb::model::Source) -> bool {
    s.status == ReadingStatus::Unread || s.topics.is_empty()
}

fn compute_kb_task_counts(snap: &Snapshot, entries: &[KbEntry]) -> HashMap<String, usize> {
    // Collect live tasks along with their own or inherited normalized KB refs.
    let mut live_task_refs: Vec<Vec<String>> = Vec::new();
    for item in snap.items() {
        if !snap.is_live(item) {
            continue;
        }
        let mut refs = Vec::new();
        if let Some(ref r) = item.kb_ref {
            let norm = clean_kb_ref(r);
            if !norm.is_empty() {
                refs.push(fold(&norm));
            }
        }
        for anc in snap.ancestors(&item.id) {
            if let Some(ref r) = anc.kb_ref {
                let norm = clean_kb_ref(r);
                if !norm.is_empty() {
                    let f = fold(&norm);
                    if !refs.contains(&f) {
                        refs.push(f);
                    }
                }
            }
        }
        if !refs.is_empty() {
            live_task_refs.push(refs);
        }
    }

    let mut counts = HashMap::with_capacity(entries.len());
    if live_task_refs.is_empty() {
        return counts;
    }

    for entry in entries {
        let path_fold = fold(entry.path());
        let no_md_fold = fold(entry.path().strip_suffix(".md").unwrap_or(entry.path()));
        let slug_fold = fold(entry.slug());

        let scope_index_fold: Option<String> = match entry {
            KbEntry::Doc(d) if d.slug == "index" && !d.scope.is_empty() => {
                Some(fold(&d.scope))
            }
            _ => None,
        };

        let mut count = 0usize;
        for task_refs in &live_task_refs {
            let matched = task_refs.iter().any(|tr| {
                let tr_no_md = tr.strip_suffix(".md").unwrap_or(tr);
                if *tr == path_fold || tr_no_md == no_md_fold {
                    return true;
                }
                if entry.is_source() && tr_no_md == slug_fold {
                    return true;
                }
                if let Some(ref sc) = scope_index_fold {
                    if tr_no_md == sc || tr_no_md.starts_with(&format!("{sc}/")) {
                        return true;
                    }
                }
                false
            });
            if matched {
                count += 1;
            }
        }
        if count > 0 {
            counts.insert(entry.path().to_string(), count);
        }
    }

    counts
}

fn build_commit_unified_diff(
    history: &crate::tasks::history::History,
    commit: &Commit,
) -> String {
    if commit.paths.is_empty() {
        return "(no files changed in this commit)".to_string();
    }

    let mut needed_shas = Vec::new();
    for (before, after) in commit.paths.values() {
        if let Some(b) = before {
            needed_shas.push(b.clone());
        }
        if let Some(a) = after {
            needed_shas.push(a.clone());
        }
    }

    let blobs = match history.blobs(&needed_shas) {
        Ok(map) => map,
        Err(e) => return format!("(could not read blobs from git: {e})"),
    };

    let mut out = String::new();
    for (path, (before_opt, after_opt)) in &commit.paths {
        let old_hdr = if before_opt.is_some() {
            format!("a/{path}")
        } else {
            "/dev/null".to_string()
        };
        let new_hdr = if after_opt.is_some() {
            format!("b/{path}")
        } else {
            "/dev/null".to_string()
        };

        let before_bytes: Option<&[u8]> = match before_opt {
            None => Some(&[]),
            Some(sha) => blobs.get(sha).map(Vec::as_slice),
        };
        let after_bytes: Option<&[u8]> = match after_opt {
            None => Some(&[]),
            Some(sha) => blobs.get(sha).map(Vec::as_slice),
        };

        let (Some(b_raw), Some(a_raw)) = (before_bytes, after_bytes) else {
            out.push_str(&format!("--- {old_hdr}\n+++ {new_hdr}\n(blob unavailable)\n\n"));
            continue;
        };

        let (Ok(old_str), Ok(new_str)) = (std::str::from_utf8(b_raw), std::str::from_utf8(a_raw))
        else {
            out.push_str(&format!(
                "--- {old_hdr}\n+++ {new_hdr}\n(binary file changed)\n\n"
            ));
            continue;
        };

        let udiff = TextDiff::from_lines(old_str, new_str)
            .unified_diff()
            .context_radius(3)
            .header(&old_hdr, &new_hdr)
            .to_string();
        out.push_str(&udiff);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }

    out.trim_end().to_string()
}

fn tasks_for_kb_entry_fast(
    snap: &Snapshot,
    lookup: Option<&VaultLookup>,
    scope_or_path: &str,
    include_closed: bool,
) -> Vec<ItemView> {
    let normalize_ref = |raw: &str| -> String {
        let trimmed = raw.trim().trim_matches(|c| c == '[' || c == ']');
        let before_alias = trimmed.split('|').next().unwrap_or(trimmed);
        let before_anchor = before_alias.split('#').next().unwrap_or(before_alias).trim();
        let s = before_anchor.replace('\\', "/");
        let s = s
            .strip_prefix("kb:")
            .or_else(|| s.strip_prefix("kb/"))
            .unwrap_or(&s);
        s.trim_matches('/').to_string()
    };
    let normalize_scope = |raw: &str| -> String {
        let norm = normalize_ref(raw);
        let low = norm.to_ascii_lowercase();
        let stripped = if low.ends_with("/index.md") {
            &norm[..norm.len() - "/index.md".len()]
        } else if low.ends_with("/index") {
            &norm[..norm.len() - "/index".len()]
        } else {
            &norm
        };
        normalize_topic(stripped)
    };
    fn strip_md(p: &str) -> &str {
        p.strip_suffix(".md")
            .or_else(|| p.strip_suffix(".MD"))
            .unwrap_or(p)
    }
    let is_specific = |p: &str| -> bool {
        let low = p.to_ascii_lowercase();
        low.ends_with(".md") && !low.ends_with("/index.md")
    };
    let ref_matches = |item_ref: &str,
                       target_norm: &str,
                       target_stem: &str,
                       target_scope: Option<&str>|
     -> bool {
        let item_norm = normalize_ref(item_ref);
        let item_stem = strip_md(&item_norm);
        if fold(&item_norm) == fold(target_norm) || fold(item_stem) == fold(target_stem) {
            return true;
        }
        if let Some(src_slug) = target_norm
            .strip_prefix("sources/")
            .and_then(|s| s.strip_suffix(".md"))
        {
            if fold(&item_norm) == fold(src_slug) {
                return true;
            }
        }
        if let Some(sc) = target_scope {
            if !sc.is_empty() {
                let item_sc = normalize_scope(&item_norm);
                if topic_matches_scope(&item_sc, sc) {
                    return true;
                }
                if let Some((dir, _)) = item_norm.rsplit_once('/') {
                    if topic_matches_scope(&normalize_topic(dir), sc) {
                        return true;
                    }
                }
            }
        }
        false
    };

    let raw_trimmed = scope_or_path.trim().trim_matches(|c| c == '[' || c == ']');
    let raw_has_md = raw_trimmed.to_ascii_lowercase().ends_with(".md");
    let raw_scope = normalize_scope(raw_trimmed);

    let target_norm = if let Some(lk) = lookup {
        if let Ok(meta) = lk.resolve_exact_meta(raw_trimmed) {
            if !raw_has_md && meta.path.to_ascii_lowercase().ends_with("/index.md") {
                raw_scope.clone()
            } else {
                meta.path.clone()
            }
        } else if !raw_has_md && lk.has_scope(&raw_scope) {
            raw_scope.clone()
        } else if let Ok(meta) = lk.resolve_fuzzy_meta(raw_trimmed) {
            meta.path.clone()
        } else {
            normalize_ref(raw_trimmed)
        }
    } else {
        normalize_ref(raw_trimmed)
    };

    let is_specific_file = is_specific(&target_norm);
    let target_stem = strip_md(&target_norm);
    let target_scope = if is_specific_file {
        None
    } else {
        Some(normalize_scope(&target_norm))
    };

    let mut seen = HashSet::new();
    let mut matched: Vec<&Item> = Vec::new();

    for item in snap.items() {
        if !include_closed && !snap.is_live(item) {
            continue;
        }
        let direct_match = item.kb_ref.as_deref().is_some_and(|r| {
            if ref_matches(r, &target_norm, target_stem, target_scope.as_deref()) {
                return true;
            }
            if let Some(lk) = lookup {
                if let Ok(meta) = lk.resolve_exact_meta(r) {
                    if fold(&meta.path) == fold(&target_norm) {
                        return true;
                    }
                    if let Some(sc) = target_scope.as_deref() {
                        if !sc.is_empty()
                            && meta.topics.iter().any(|t| topic_matches_scope(t, sc))
                        {
                            return true;
                        }
                    }
                }
            }
            false
        });

        let child_overrides_specific = is_specific_file
            && item
                .kb_ref
                .as_deref()
                .is_some_and(|r| !r.trim().is_empty());

        let ancestor_match = if direct_match {
            true
        } else if child_overrides_specific {
            false
        } else {
            snap.ancestors(&item.id).iter().any(|anc| {
                anc.kb_ref.as_deref().is_some_and(|r| {
                    ref_matches(r, &target_norm, target_stem, target_scope.as_deref())
                })
            })
        };

        if ancestor_match && seen.insert(item.id.clone()) {
            matched.push(item);
        }
    }

    matched.sort_by(|a, b| {
        let a_live = snap.is_live(a);
        let b_live = snap.is_live(b);
        b_live
            .cmp(&a_live)
            .then_with(|| b.focus.cmp(&a.focus))
            .then_with(|| {
                let a_act = snap.state(a) == State::Active;
                let b_act = snap.state(b) == State::Active;
                b_act.cmp(&a_act)
            })
            .then_with(|| {
                let a_date = snap.current(a).unwrap_or_else(|| "9999-99-99".to_string());
                let b_date = snap.current(b).unwrap_or_else(|| "9999-99-99".to_string());
                a_date.cmp(&b_date)
            })
            .then_with(|| fold(&a.title).cmp(&fold(&b.title)))
    });

    matched.into_iter().map(|i| snap.describe(i)).collect()
}

fn sanitize_single_line_paste(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        if ch == '\n' || ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn validate_blockers(
    snap: &Snapshot,
    item_id: &str,
    draft: &str,
) -> std::result::Result<Vec<String>, String> {
    let trimmed = draft.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let sep = if trimmed.contains(',') { ',' } else { ' ' };
    let mut resolved_ids = Vec::new();
    for raw in trimmed.split(sep) {
        let tok = raw.trim().trim_start_matches('@');
        if tok.is_empty() {
            continue;
        }
        let blocker = snap.resolve(tok, true).map_err(|e| e.to_string())?;
        if blocker.id == item_id {
            return Err("An item cannot block itself".into());
        }
        if blocker.repeat.is_some() {
            return Err(format!(
                "Repeating item “{}” cannot be a blocker",
                blocker.title
            ));
        }
        // Transitive cycle check across `blocked_by` edges.
        if has_blocker_path(snap, &blocker.id, item_id) {
            return Err(format!(
                "Blocker cycle: “{}” already depends on this item",
                blocker.title
            ));
        }
        resolved_ids.push(blocker.id.clone());
    }
    Ok(dedup_strings(resolved_ids))
}

fn has_blocker_path(snap: &Snapshot, start_id: &str, target_id: &str) -> bool {
    let mut visited = HashSet::new();
    let mut stack = vec![start_id];
    while let Some(cur) = stack.pop() {
        if cur == target_id {
            return true;
        }
        if !visited.insert(cur) {
            continue;
        }
        if let Some(item) = snap.get(cur) {
            for next in &item.blocked_by {
                stack.push(next.as_str());
            }
        }
    }
    false
}

fn apply_text_edit_key(state: &mut CaptureState, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if ctrl {
        match key.code {
            KeyCode::Char('a') | KeyCode::Char('A') => {
                state.move_home();
                return true;
            }
            KeyCode::Char('e') | KeyCode::Char('E') => {
                state.move_end();
                return true;
            }
            KeyCode::Char('w') | KeyCode::Char('W') => {
                state.delete_word_back();
                return true;
            }
            KeyCode::Char('u') | KeyCode::Char('U') => {
                state.kill_to_start();
                return true;
            }
            KeyCode::Char('h') | KeyCode::Char('H') => {
                state.backspace();
                return true;
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                state.delete_forward();
                return true;
            }
            _ => return false,
        }
    }

    if alt {
        return false;
    }

    match key.code {
        KeyCode::Char(ch) => {
            state.insert_char(ch);
            true
        }
        KeyCode::Backspace => {
            state.backspace();
            true
        }
        KeyCode::Delete => {
            state.delete_forward();
            true
        }
        KeyCode::Left => {
            state.move_left();
            true
        }
        KeyCode::Right => {
            state.move_right();
            true
        }
        KeyCode::Home => {
            state.move_home();
            true
        }
        KeyCode::End => {
            state.move_end();
            true
        }
        _ => false,
    }
}

fn active_token_before_cursor(state: &CaptureState) -> &str {
    let byte_idx = state.byte_index();
    let prefix = &state.input[..byte_idx];
    // Check if inside an unclosed `[[...` token (which may contain `/` or `-`).
    if let Some(open_wikilink) = prefix.rfind("[[") {
        let since_open = &prefix[open_wikilink..];
        if !since_open.contains("]]") && !since_open.contains('\n') {
            return since_open;
        }
    }
    let start = prefix
        .char_indices()
        .rev()
        .find(|&(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    &prefix[start..]
}

fn accept_editor_completion(state: &mut CaptureState) {
    let Some(item) = state.completions.get(state.completion_idx).cloned() else {
        state.show_completions = false;
        return;
    };

    let end_byte = state.byte_index();
    let prefix = &state.input[..end_byte];

    let after_delim = || {
        prefix
            .char_indices()
            .rev()
            .find(|&(_, c)| c.is_whitespace() || c == ',')
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0)
    };

    let start_byte = if item.insert.starts_with("[[") {
        prefix.rfind("[[").unwrap_or_else(after_delim)
    } else if prefix.starts_with(':') && !prefix[1..].contains(char::is_whitespace) {
        1
    } else {
        after_delim()
    };

    let mut replacement = item.insert;
    let after = &state.input[end_byte..];
    if !replacement.ends_with(' ') && !replacement.ends_with('/') && !after.starts_with(' ') {
        replacement.push(' ');
    }

    let prefix_chars = state.input[..start_byte].chars().count();
    let rep_chars = replacement.chars().count();
    state.input.replace_range(start_byte..end_byte, &replacement);
    state.cursor = prefix_chars + rep_chars;
    state.show_completions = false;
    state.completions.clear();
    state.completion_idx = 0;
}

fn command_completions(prefix: &str) -> Vec<CompletionItem> {
    const CMDS: [(&str, &str); 11] = [
        ("theme", "Toggle dark / light theme (or :theme dark|light)"),
        ("sound", "Toggle tactile click sound (or :sound on|off)"),
        ("doctor", "Run Plane 1 + KB + Bridge health diagnostics"),
        ("index", "Rebuild KB SQLite FTS5 index"),
        ("reextract", "Re-extract local source PDFs & rebuild KB index"),
        ("mine", "Toggle KB full-text vs personal notes search"),
        ("zoom ", "Hoist Tasks views into a container (:zoom <place>)"),
        ("open", "Open current task link or KB artifact natively"),
        ("q", "Quit bn (prompts if unsaved edits exist)"),
        ("q!", "Force quit bn immediately (discards unsaved edits)"),
        ("quit", "Quit bn"),
    ];
    let q = prefix.to_ascii_lowercase();
    CMDS.iter()
        .filter(|(cmd, _)| q.is_empty() || cmd.trim().starts_with(&q))
        .map(|(cmd, desc)| CompletionItem {
            insert: (*cmd).to_string(),
            label: format!(":{}", cmd.trim()),
            detail: (*desc).to_string(),
        })
        .collect()
}

fn extract_kb_inline_tokens(raw: &str) -> (String, Vec<String>, Vec<String>) {
    let mut words = Vec::new();
    let mut topics = Vec::new();
    let mut tags = Vec::new();

    for tok in raw.split_whitespace() {
        if let Some(rest) = tok.strip_prefix('@') {
            let norm = normalize_topic(rest);
            if !norm.is_empty() {
                topics.push(norm);
                continue;
            }
        } else if let Some(rest) = tok.strip_prefix('#') {
            let parsed = clean_tags_str(rest);
            if !parsed.is_empty() {
                tags.extend(parsed);
                continue;
            }
        }
        words.push(tok);
    }

    (
        words.join(" "),
        dedup_strings(topics),
        dedup_strings(tags),
    )
}

fn expand_tilde_local(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn toggle_set(set: &mut HashSet<String>, val: &str) {
    if !set.remove(val) {
        set.insert(val.to_string());
    }
}

fn add_u16_signed(cur: u16, delta: i32) -> u16 {
    if delta < 0 {
        cur.saturating_sub(delta.unsigned_abs() as u16)
    } else {
        cur.saturating_add(delta as u16)
    }
}

fn add_usize_signed(cur: usize, delta: i32) -> usize {
    if delta < 0 {
        cur.saturating_sub(delta.unsigned_abs() as usize)
    } else {
        cur.saturating_add(delta as usize)
    }
}

#[derive(PartialEq, Eq)]
struct SoundSnapshot {
    workspace: Workspace,
    tasks_view: TasksView,
    kb_lens: KbLens,
    focus: Focus,
    input_mode_tag: std::mem::Discriminant<InputMode>,
    selected_id: Option<String>,
    selected_kb_path: Option<String>,
    cal_date: NaiveDate,
    cal_agenda_idx: usize,
    board_col: usize,
    board_row: usize,
    history_idx: usize,
    folded_count: usize,
    field_idx: usize,
    dropdown_selected: Option<usize>,
    tree_cell: TreeCell,
    scope_idx: usize,
    connection_idx: usize,
    show_legend: bool,
    show_closed: bool,
    focus_only: bool,
    zoom_root: Option<String>,
    theme_mode: crate::tui::theme::ThemeMode,
    split_pinned: bool,
    toast_at: Option<Instant>,
    toast_level: Option<ToastLevel>,
    completion_idx: usize,
    completion_open: bool,
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tempfile::TempDir;

    use super::*;
    use crate::demo::create_demo;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    fn type_str(app: &mut App, s: &str) {
        for ch in s.chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
    }

    #[test]
    fn renders_all_views_and_breakpoints_without_panicking() {
        let tmp = TempDir::new().unwrap();
        let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
        let mut app = App::new(bridge).unwrap();

        for (w, h) in [(140, 36), (105, 28), (94, 26), (80, 24), (30, 10), (1, 1)] {
            let backend = TestBackend::new(w, h);
            let mut term = Terminal::new(backend).unwrap();

            // Plane 1 views 1..=5
            for ch in ['1', '2', '3', '4', '5'] {
                app.handle_key(key(KeyCode::Char(ch)));
                term.draw(|f| app.render(f)).unwrap();
            }

            // Plane 2 KB lenses 1..=4
            app.handle_key(key(KeyCode::Tab));
            assert_eq!(app.workspace(), Workspace::Kb);
            for ch in ['1', '2', '3', '4'] {
                app.handle_key(key(KeyCode::Char(ch)));
                term.draw(|f| app.render(f)).unwrap();
            }

            // Back to Tasks
            app.handle_key(key(KeyCode::Tab));
            assert_eq!(app.workspace(), Workspace::Tasks);
        }
    }

    #[test]
    fn capture_inline_edit_board_move_undo_redo_and_cross_plane_jump() {
        let tmp = TempDir::new().unwrap();
        let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
        let mut app = App::new(bridge).unwrap();

        // 1. Capture a new task with `n`
        app.handle_key(key(KeyCode::Char('n')));
        assert!(matches!(app.input_mode(), InputMode::Capture(_)));
        type_str(&mut app, "Verify submodular bound tomorrow !high *");
        assert!(app.capture_state().preview.is_some());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.input_mode(), &InputMode::Normal);

        let created_id = app.selected_task_id().unwrap().to_string();
        assert_eq!(
            app.snapshot().get(&created_id).unwrap().title,
            "Verify submodular bound"
        );

        // 2. Inline Inspector edit Title via `Enter` -> `Enter` -> edit -> `Ctrl-S`
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.focus(), Focus::InspectorFieldSelect);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.focus(), Focus::InspectorFieldEdit);
        app.handle_key(ctrl('u'));
        type_str(&mut app, "Verify tight spectral bound");
        app.handle_key(ctrl('s'));
        assert_eq!(app.focus(), Focus::Main);
        assert_eq!(
            app.snapshot().get(&created_id).unwrap().title,
            "Verify tight spectral bound"
        );

        // 3. Undo (`u`) and Redo (`U`) on Tasks plane
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(
            app.snapshot().get(&created_id).unwrap().title,
            "Verify submodular bound"
        );
        app.handle_key(key(KeyCode::Char('U')));
        assert_eq!(
            app.snapshot().get(&created_id).unwrap().title,
            "Verify tight spectral bound"
        );

        // 4. Calendar `n` pre-seeds ISO date at tail with cursor at 0
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(app.tasks_view(), TasksView::Calendar);
        app.handle_key(key(KeyCode::Char(']'))); // next month
        let target_date = app.tasks_state().cal_date;
        app.handle_key(key(KeyCode::Char('n')));
        type_str(&mut app, "Lab review 2pm-3pm");
        app.handle_key(key(KeyCode::Enter));
        let cal_item_id = app.selected_task_id().unwrap().to_string();
        let cal_item = app.snapshot().get(&cal_item_id).unwrap();
        assert_eq!(cal_item.title, "Lab review");
        assert_eq!(
            cal_item.start.as_deref(),
            Some(format!("{}T14:00", target_date.format("%Y-%m-%d")).as_str())
        );

        // 5. Board `<` / `>` moves card across columns and follows it
        app.handle_key(key(KeyCode::Char('4')));
        assert_eq!(app.tasks_view(), TasksView::Board);
        let before_col = app.tasks_state().board_col;
        if let Some(card_id) = app.selected_task_id().map(str::to_string) {
            app.handle_key(key(KeyCode::Char('>')));
            assert_eq!(app.tasks_state().board_col, before_col + 1);
            assert_eq!(app.selected_task_id(), Some(card_id.as_str()));
        }

        // 6. Cross-plane KB search, spawn task (`T`), and connection jump (`g` -> `Enter`)
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.workspace(), Workspace::Kb);
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "CELF");
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.kb_state().search_hits.is_empty());
        assert!(
            app.kb_state()
                .search_hits
                .iter()
                .any(|h| h.matched_full_text)
        );

        // Clear search via layered Esc
        app.handle_key(key(KeyCode::Esc));
        assert!(app.kb_state().search_query.is_empty());

        // Spawn task from KB entry (`T`)
        app.handle_key(key(KeyCode::Char('T')));
        type_str(&mut app, "Replicate table 2");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.workspace(), Workspace::Kb);

        // Focus Connections (`g`) and jump straight to the spawned task in Plane 1 (`Enter`)
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.focus(), Focus::KbConnections);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.workspace(), Workspace::Tasks);
    }

    #[test]
    fn in_tui_markdown_editor_autocomplete_save_and_dirty_guard() {
        let tmp = TempDir::new().unwrap();
        let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
        let mut app = App::new(bridge).unwrap();

        // Switch to KB mode and select `scify/legibility/eval-harness.md` (does not yet cite Ortiz).
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.workspace(), Workspace::Kb);
        let target_path = "scify/legibility/eval-harness.md";
        app.select_kb_entry(target_path);
        assert_eq!(app.selected_kb_path(), Some(target_path));

        // Capture original YAML frontmatter on disk before editing.
        let abs = app.bridge().vault().abs_path(target_path).unwrap();
        let raw_before = fs::read_to_string(&abs).unwrap();
        let (top_before, _) = crate::kb::frontmatter::split(&raw_before);
        assert!(!top_before.is_empty(), "demo active doc should have YAML frontmatter");

        // Locate Ortiz source path so we can assert backlinks after save.
        let ortiz_path = app
            .bridge_mut()
            .vault_mut()
            .list_entries(&KbFilter {
                sources_only: true,
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .find(|e| e.slug().contains("ortiz"))
            .unwrap()
            .path()
            .to_string();

        // Open the in-TUI Markdown Editor with `i`.
        app.handle_key(key(KeyCode::Char('i')));
        assert!(app.is_editing_markdown());
        assert_eq!(app.focus(), Focus::KbEditor);

        // Move to end of line 0, insert a newline, and type `See [[ort`.
        app.handle_key(key(KeyCode::End));
        app.handle_key(key(KeyCode::Enter));
        type_str(&mut app, "See [[ort");

        {
            let ed = app.editor().expect("editor should be active");
            assert!(ed.autocomplete_active, "typing `[[ort` should activate autocomplete");
            assert!(!ed.suggestions.is_empty());
            assert!(
                ed.suggestions[0].insert_target.contains("ortiz"),
                "expected Ortiz ranked first, got {:?}",
                ed.suggestions[0]
            );
            assert!(ed.suggestions[0].in_current_scope);
        }

        // Accept first suggestion with `Tab`.
        app.handle_key(key(KeyCode::Tab));
        let inserted_slug = {
            let ed = app.editor().unwrap();
            assert!(!ed.autocomplete_active);
            assert!(ed.dirty);
            let txt = ed.text();
            assert!(txt.contains("See [[ortiz"));
            let start = txt.find("See [[").unwrap() + 6;
            let end = txt[start..].find("]]").unwrap() + start;
            txt[start..end].to_string()
        };

        // Save with `Ctrl-S`.
        app.handle_key(ctrl('s'));
        assert!(!app.editor().unwrap().dirty);

        // Verify disk file preserved YAML frontmatter losslessly and saved the new wikilink.
        let raw_after = fs::read_to_string(&abs).unwrap();
        let (top_after, body_after) = crate::kb::frontmatter::split(&raw_after);
        assert_eq!(top_after, top_before);
        assert!(body_after.contains(&format!("[[{inserted_slug}]]")));

        // Verify SQLite KB backlinks now include `eval-harness.md` on Ortiz's source.
        let backlinks = app.bridge_mut().vault_mut().backlinks(&ortiz_path).unwrap();
        assert!(
            backlinks.iter().any(|b| b.path() == target_path),
            "expected backlink from {target_path} on {ortiz_path}"
        );

        // Make an unsaved edit and press `Esc` -> triggers `DiscardEditorChanges` confirmation!
        type_str(&mut app, " unsaved scratch");
        assert!(app.editor().unwrap().dirty);
        app.handle_key(key(KeyCode::Esc));
        assert!(matches!(
            app.input_mode(),
            InputMode::Confirm(ConfirmAction::DiscardEditorChanges { .. })
        ));

        // Pressing `y` discards unsaved edits cleanly without modifying the saved disk file.
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.input_mode(), &InputMode::Normal);
        assert!(!app.is_editing_markdown());
        assert_eq!(app.focus(), Focus::KbPreview);
        let raw_final = fs::read_to_string(&abs).unwrap();
        assert!(!raw_final.contains("unsaved scratch"));
    }

    #[test]
    fn split_pane_sources_pin_cite_and_zen_render_cleanly() {
        let tmp = TempDir::new().unwrap();
        let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
        let mut app = App::new(bridge).unwrap();

        let render_all_sizes = |app: &mut App| {
            for (w, h) in [(140, 40), (100, 30), (80, 24)] {
                let backend = TestBackend::new(w, h);
                let mut term = Terminal::new(backend).unwrap();
                term.draw(|f| app.render(f)).unwrap();
            }
        };

        // Switch to KB mode and select a note in `scify/legibility`.
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.workspace(), Workspace::Kb);
        app.select_kb_entry("scify/legibility/eval-harness.md");

        // Pin Sources via `|`.
        app.handle_key(key(KeyCode::Char('|')));
        assert!(matches!(
            app.split_state().pinned,
            Some(PinnedPane::Sources { .. })
        ));
        render_all_sizes(&mut app);

        // Open editor with `i`.
        app.handle_key(key(KeyCode::Char('i')));
        assert!(app.is_editing_markdown());
        assert_eq!(app.focus(), Focus::KbEditor);
        render_all_sizes(&mut app);

        // Switch focus to pinned Sources with `Ctrl-w w` and cite via `y`.
        app.handle_key(ctrl('w'));
        assert!(app.split_state().awaiting_ctrl_w);
        render_all_sizes(&mut app);
        app.handle_key(key(KeyCode::Char('w')));
        assert!(!app.split_state().awaiting_ctrl_w);
        assert_eq!(app.focus(), Focus::PinnedPane);

        let before_len = app.editor().unwrap().text().len();
        app.handle_key(key(KeyCode::Char('y')));
        let after_y = app.editor().unwrap().text();
        assert!(after_y.len() > before_len);
        assert!(after_y.contains("[["));

        // Switch back to editor with `Ctrl-w w` and cite directly with `Ctrl-]`.
        app.handle_key(ctrl('w'));
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.focus(), Focus::KbEditor);

        let len_before_ctrl_bracket = app.editor().unwrap().text().len();
        app.handle_key(ctrl(']'));
        assert!(app.editor().unwrap().text().len() > len_before_ctrl_bracket);
        render_all_sizes(&mut app);

        // Toggle Zen mode with `Ctrl-w z`.
        app.handle_key(ctrl('w'));
        app.handle_key(key(KeyCode::Char('z')));
        assert!(app.split_state().zen_maximized);
        render_all_sizes(&mut app);

        // Exit Zen first with `Ctrl-w q` (pinned split remains open).
        app.handle_key(ctrl('w'));
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.split_state().zen_maximized);
        assert!(app.split_state().pinned.is_some());
        render_all_sizes(&mut app);

        // Close pinned split with `Ctrl-w q`.
        app.handle_key(ctrl('w'));
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.split_state().pinned.is_none());
        render_all_sizes(&mut app);

        // Also exercise `Ctrl-w t` (Pinned Tasks) and `Ctrl-w p` (Pinned Entry) rendering.
        app.handle_key(ctrl('w'));
        app.handle_key(key(KeyCode::Char('t')));
        assert!(matches!(
            app.split_state().pinned,
            Some(PinnedPane::Tasks { .. })
        ));
        render_all_sizes(&mut app);

        app.handle_key(ctrl('w'));
        app.handle_key(key(KeyCode::Char('p')));
        assert!(matches!(
            app.split_state().pinned,
            Some(PinnedPane::Entry { .. })
        ));
        render_all_sizes(&mut app);
    }
}
