//! Shared TUI state types, focus/input enums, inline inspector state, capture bar state,
//! cached view models, background events, and mouse hit-test regions.
//!
//! Designed directly from `docs/tui-ux.md` so all views (`views/*`), `app.rs`, and `mod.rs`
//! share a single strongly-typed contract.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use chrono::{Datelike, Local, NaiveDate};
use ratatui::layout::Rect;

use crate::kb::model::{KbEntry, ScopeSummary, SearchHit};
use crate::kb::vault::AddSourceOutcome;
use crate::tasks::capture::Captured;
use crate::tasks::history::Commit;
use crate::tasks::snapshot::Snapshot;

/// Top-level workspace (`Tab` toggles seamlessly while preserving both states).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Workspace {
    #[default]
    Tasks,
    Kb,
}

/// Plane 1 Tasks views (`1`–`5`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TasksView {
    #[default]
    Tree,
    Now,
    Calendar,
    Board,
    History,
}

impl TasksView {
    pub const ALL: [TasksView; 5] = [
        TasksView::Tree,
        TasksView::Now,
        TasksView::Calendar,
        TasksView::Board,
        TasksView::History,
    ];

    pub fn number(self) -> u8 {
        match self {
            TasksView::Tree => 1,
            TasksView::Now => 2,
            TasksView::Calendar => 3,
            TasksView::Board => 4,
            TasksView::History => 5,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TasksView::Tree => "Tree",
            TasksView::Now => "Now",
            TasksView::Calendar => "Cal",
            TasksView::Board => "Board",
            TasksView::History => "Hist",
        }
    }
}

/// Plane 2 KB virtual lenses (`1`–`4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KbLens {
    #[default]
    All,
    Active,
    Sources,
    Unread,
}

impl KbLens {
    pub const ALL: [KbLens; 4] = [
        KbLens::All,
        KbLens::Active,
        KbLens::Sources,
        KbLens::Unread,
    ];

    pub fn number(self) -> u8 {
        match self {
            KbLens::All => 1,
            KbLens::Active => 2,
            KbLens::Sources => 3,
            KbLens::Unread => 4,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            KbLens::All => "All",
            KbLens::Active => "Active",
            KbLens::Sources => "Sources",
            KbLens::Unread => "Unread",
        }
    }
}

/// Sub-filter when browsing a KB scope (`f` cycles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KbScopeFilter {
    #[default]
    All,
    Active,
    Sources,
    Notes,
}

impl KbScopeFilter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Active,
            Self::Active => Self::Sources,
            Self::Sources => Self::Notes,
            Self::Notes => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Active => "active",
            Self::Sources => "sources",
            Self::Notes => "notes",
        }
    }
}

/// History view plane filter (`f` cycles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HistoryPlaneFilter {
    #[default]
    All,
    Tasks,
    Kb,
}

impl HistoryPlaneFilter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Tasks,
            Self::Tasks => Self::Kb,
            Self::Kb => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Tasks => "tasks",
            Self::Kb => "kb",
        }
    }
}

/// Responsive width breakpoint tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutTier {
    /// >= 120 columns
    Wide,
    /// 90..=119 columns
    Medium,
    /// < 90 columns (target 80x24)
    Compact,
}

impl LayoutTier {
    pub fn from_width(w: u16) -> Self {
        if w >= 120 {
            Self::Wide
        } else if w >= 90 {
            Self::Medium
        } else {
            Self::Compact
        }
    }
}

/// Currently focused pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Focus {
    #[default]
    Main,
    CalendarGrid,
    CalendarAgenda,
    HistoryDiff,
    InspectorView,
    InspectorFieldSelect,
    InspectorFieldEdit,
    KbScopes,
    KbEntries,
    KbPreview,
    KbConnections,
    KbEditor,
    PinnedPane,
}

impl Focus {
    pub fn is_inspector_edit(self) -> bool {
        matches!(self, Focus::InspectorFieldSelect | Focus::InspectorFieldEdit)
    }

    pub fn is_inspector(self) -> bool {
        matches!(
            self,
            Focus::InspectorView | Focus::InspectorFieldSelect | Focus::InspectorFieldEdit
        )
    }
}

/// What the bottom Capture Bar is currently creating or modifying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureKind {
    TaskSibling { parent_id: Option<String> },
    TaskChild { parent_id: String, parent_title: String },
    TaskOnDate { date: NaiveDate },
    TaskInColumn { status: String, parent_id: Option<String> },
    TaskFromKb { kb_ref: String, default_parent_title: Option<String> },
    TaskLog { item_id: String, item_title: String },
    MoveTask { item_id: String, item_title: String },
    KbNote { scope: Option<String> },
    KbActiveDoc { scope: Option<String> },
    KbSource { scope: Option<String> },
    KbIdea { scope: Option<String> },
    MoveKb { old_path: String },
}

impl CaptureKind {
    pub fn badge(&self) -> String {
        match self {
            CaptureKind::TaskSibling { .. } => "+ Task".to_string(),
            CaptureKind::TaskChild { parent_title, .. } => format!("+ Child of {parent_title}"),
            CaptureKind::TaskOnDate { date } => format!("+ Cal: {}", date.format("%Y-%m-%d")),
            CaptureKind::TaskInColumn { status, .. } => format!("+ Task [{status}]"),
            CaptureKind::TaskFromKb { .. } => "+ Task from KB".to_string(),
            CaptureKind::TaskLog { .. } => "+ Log".to_string(),
            CaptureKind::MoveTask { .. } => "Move task to".to_string(),
            CaptureKind::KbNote { scope: Some(s) } => format!("+ Note in {s}"),
            CaptureKind::KbNote { scope: None } => "+ Note".to_string(),
            CaptureKind::KbActiveDoc { scope: Some(s) } => format!("+ Active doc in {s}"),
            CaptureKind::KbActiveDoc { scope: None } => "+ Active doc".to_string(),
            CaptureKind::KbSource { scope: Some(s) } => format!("+ Source ({s})"),
            CaptureKind::KbSource { scope: None } => "+ Source".to_string(),
            CaptureKind::KbIdea { scope: Some(s) } => format!("+ Idea → {s}"),
            CaptureKind::KbIdea { scope: None } => "+ Idea → inbox".to_string(),
            CaptureKind::MoveKb { .. } => "Move KB to".to_string(),
        }
    }

    pub fn is_task_capture(&self) -> bool {
        matches!(
            self,
            CaptureKind::TaskSibling { .. }
                | CaptureKind::TaskChild { .. }
                | CaptureKind::TaskOnDate { .. }
                | CaptureKind::TaskInColumn { .. }
                | CaptureKind::TaskFromKb { .. }
        )
    }
}

/// Destructive action awaiting bottom-bar confirmation (`y` / `n`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
    DeleteTask {
        id: String,
        title: String,
        child_count: usize,
    },
    DeleteKb {
        path: String,
        title: String,
        backlinks: usize,
        linked_tasks: usize,
    },
    UndoCommit {
        rev: String,
        summary: String,
    },
    RestoreCommit {
        rev: String,
        summary: String,
        paths: Vec<String>,
    },
    DiscardEditorChanges {
        title: String,
    },
}

impl ConfirmAction {
    pub fn prompt(&self) -> String {
        match self {
            ConfirmAction::DeleteTask {
                title,
                child_count: 0,
                ..
            } => format!("Delete “{title}”?"),
            ConfirmAction::DeleteTask {
                title,
                child_count,
                ..
            } => format!(
                "Delete “{title}” and {child_count} subtask{}?",
                if *child_count == 1 { "" } else { "s" }
            ),
            ConfirmAction::DeleteKb {
                title,
                backlinks,
                linked_tasks,
                ..
            } => {
                let mut details = Vec::new();
                if *backlinks > 0 {
                    details.push(format!(
                        "{backlinks} backlink{}",
                        if *backlinks == 1 { "" } else { "s" }
                    ));
                }
                if *linked_tasks > 0 {
                    details.push(format!(
                        "{linked_tasks} linked task{}",
                        if *linked_tasks == 1 { "" } else { "s" }
                    ));
                }
                if details.is_empty() {
                    format!("Delete KB entry “{title}”?")
                } else {
                    format!("Delete KB entry “{title}” ({})?", details.join(", "))
                }
            }
            ConfirmAction::UndoCommit { rev, summary } => {
                let short = &rev[..rev.len().min(7)];
                format!("Undo commit {short} “{summary}”?")
            }
            ConfirmAction::RestoreCommit {
                rev,
                summary,
                paths,
            } => {
                let short = &rev[..rev.len().min(7)];
                format!(
                    "Restore {} file(s) from {short} “{summary}”?",
                    paths.len()
                )
            }
            ConfirmAction::DiscardEditorChanges { title } => {
                format!(
                    "Unsaved edits in “{title}” — [s] Save · [y] Discard · [Esc] Keep editing"
                )
            }
        }
    }
}

/// Active input overlay / bottom bar mode.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InputMode {
    #[default]
    Normal,
    Capture(CaptureKind),
    Search,
    Command,
    Confirm(ConfirmAction),
    Help,
    Doctor {
        lines: Vec<String>,
        scroll: u16,
    },
}

/// Completion suggestion shown above the Capture/Command bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    /// Text inserted to replace the active token (e.g. `"@scify/legibility"`).
    pub insert: String,
    /// Primary display label.
    pub label: String,
    /// Secondary muted detail (e.g. breadcrumb path or type label).
    pub detail: String,
}

/// Full text buffer + cursor + live preview for the bottom bar.
#[derive(Debug, Clone, Default)]
pub struct CaptureState {
    pub input: String,
    /// Character index (not byte index!) of the cursor in `input`.
    pub cursor: usize,
    pub preview: Option<Captured>,
    pub completions: Vec<CompletionItem>,
    pub completion_idx: usize,
    pub show_completions: bool,
    pub error: Option<String>,
}

impl CaptureState {
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.input = text.into();
        self.cursor = self.input.chars().count();
        self.error = None;
        self.show_completions = false;
        self.completions.clear();
        self.completion_idx = 0;
    }

    pub fn clear(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.preview = None;
        self.completions.clear();
        self.completion_idx = 0;
        self.show_completions = false;
        self.error = None;
    }

    pub fn byte_index(&self) -> usize {
        self.input
            .char_indices()
            .nth(self.cursor)
            .map(|(idx, _)| idx)
            .unwrap_or(self.input.len())
    }

    pub fn insert_char(&mut self, ch: char) {
        let idx = self.byte_index();
        self.input.insert(idx, ch);
        self.cursor += 1;
        self.error = None;
    }

    pub fn insert_str(&mut self, s: &str) {
        let idx = self.byte_index();
        self.input.insert_str(idx, s);
        self.cursor += s.chars().count();
        self.error = None;
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.cursor - 1;
        let start = self
            .input
            .char_indices()
            .nth(prev)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let end = self.byte_index();
        self.input.replace_range(start..end, "");
        self.cursor = prev;
        self.error = None;
    }

    pub fn delete_forward(&mut self) {
        let len = self.input.chars().count();
        if self.cursor >= len {
            return;
        }
        let start = self.byte_index();
        let end = self
            .input
            .char_indices()
            .nth(self.cursor + 1)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len());
        self.input.replace_range(start..end, "");
        self.error = None;
    }

    pub fn move_left(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
        }
    }

    pub fn move_right(&mut self) {
        let len = self.input.chars().count();
        if self.cursor < len {
            self.cursor += 1;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.input.chars().count();
    }

    pub fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.input.chars().collect();
        let mut i = self.cursor;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        let start = self
            .input
            .char_indices()
            .nth(i)
            .map(|(b, _)| b)
            .unwrap_or(0);
        let end = self.byte_index();
        self.input.replace_range(start..end, "");
        self.cursor = i;
        self.error = None;
    }

    pub fn kill_to_start(&mut self) {
        let end = self.byte_index();
        self.input.replace_range(0..end, "");
        self.cursor = 0;
        self.error = None;
    }
}

/// Editable fields in the Plane 1 Inline Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskField {
    Title,
    Status,
    Type,
    Priority,
    Focus,
    When,
    Repeat,
    Parent,
    Tags,
    KbRef,
    BlockedBy,
    Color,
}

impl TaskField {
    pub const ALL: [TaskField; 12] = [
        TaskField::Title,
        TaskField::Status,
        TaskField::Type,
        TaskField::Priority,
        TaskField::Focus,
        TaskField::When,
        TaskField::Repeat,
        TaskField::Parent,
        TaskField::Tags,
        TaskField::KbRef,
        TaskField::BlockedBy,
        TaskField::Color,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::Status => "Status",
            Self::Type => "Type",
            Self::Priority => "Priority",
            Self::Focus => "Focus",
            Self::When => "When",
            Self::Repeat => "Repeat",
            Self::Parent => "Parent",
            Self::Tags => "Tags",
            Self::KbRef => "KB Ref",
            Self::BlockedBy => "Blocked by",
            Self::Color => "Color",
        }
    }

    pub fn is_enum_or_toggle(self) -> bool {
        matches!(
            self,
            Self::Status | Self::Type | Self::Priority | Self::Focus | Self::Color
        )
    }
}

/// Editable header metadata fields in the Plane 2 KB Inline Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KbMetaField {
    Title,
    Status,
    Kind,
    Topics,
    Tags,
    Repo,
    Authors,
    Year,
    Venue,
    Url,
}

impl KbMetaField {
    pub const DOC_FIELDS: [KbMetaField; 6] = [
        KbMetaField::Title,
        KbMetaField::Status,
        KbMetaField::Kind,
        KbMetaField::Topics,
        KbMetaField::Tags,
        KbMetaField::Repo,
    ];

    pub const SOURCE_FIELDS: [KbMetaField; 8] = [
        KbMetaField::Title,
        KbMetaField::Status,
        KbMetaField::Topics,
        KbMetaField::Tags,
        KbMetaField::Authors,
        KbMetaField::Year,
        KbMetaField::Venue,
        KbMetaField::Url,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::Status => "Status",
            Self::Kind => "Kind",
            Self::Topics => "Topics",
            Self::Tags => "Tags",
            Self::Repo => "Repo",
            Self::Authors => "Authors",
            Self::Year => "Year",
            Self::Venue => "Venue",
            Self::Url => "URL",
        }
    }

    pub fn is_enum(self) -> bool {
        matches!(self, Self::Status)
    }
}

/// Live state for the zero-modal Inline Inspector (shared across Tasks & KB).
#[derive(Debug, Clone, Default)]
pub struct InspectorState {
    pub visible: bool,
    pub scroll: u16,
    /// Selected field index in `TaskField::ALL` or `KbMetaField::{DOC,SOURCE}_FIELDS`.
    pub field_idx: usize,
    /// Inline text draft while in `Focus::InspectorFieldEdit`.
    pub editor: CaptureState,
    /// Live validation preview (e.g. parsed date span or next 2 repeats).
    pub live_hint: Option<String>,
    /// Inline validation error shown directly beneath the active field.
    pub field_error: Option<String>,
    /// Timestamp of the last inline field save (for 1.5s `✓ saved` badge).
    pub saved_flash: Option<Instant>,
}

/// Severity of an ephemeral status-bar toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub level: ToastLevel,
    pub created: Instant,
}

/// Flattened row in View 1 (`Tree`).
#[derive(Debug, Clone)]
pub struct TreeRow {
    pub id: String,
    pub depth: usize,
    pub has_children: bool,
    pub is_folded: bool,
    /// For each ancestor depth level, whether a vertical guide `│` should continue.
    pub guides: Vec<bool>,
    pub is_last_sibling: bool,
}

/// Flattened row in View 2 (`Now`).
#[derive(Debug, Clone)]
pub enum NowRow {
    Header {
        bucket: crate::tasks::snapshot::Bucket,
        count: usize,
        foldable: bool,
        folded: bool,
    },
    Item {
        id: String,
        bucket: crate::tasks::snapshot::Bucket,
    },
}

/// Interactive state for Plane 1 (`Tasks`).
#[derive(Debug, Clone)]
pub struct TasksState {
    pub view: TasksView,
    /// Active zoom/hoist root ID (`None` = Everything).
    pub zoom_root: Option<String>,
    /// Folded container IDs in Tree view.
    pub folded: HashSet<String>,
    /// Show completed/dropped items (`a` / `.` toggle).
    pub show_closed: bool,
    /// Focus-only filter (`f` toggle).
    pub focus_only: bool,
    /// Active committed or live search query (`/`).
    pub search_query: String,
    /// Currently selected Plane 1 item ID (preserved across refreshes & workspace switches!).
    pub selected_id: Option<String>,
    pub tree_scroll: usize,
    pub now_scroll: usize,
    pub undated_folded: bool,
    /// Calendar cursor date (determines visible month and selected day).
    pub cal_date: NaiveDate,
    pub cal_agenda_idx: usize,
    /// Board state.
    pub board_col: usize,
    pub board_row: usize,
    pub board_col_offset: usize,
    /// History state.
    pub history_plane: HistoryPlaneFilter,
    pub history_idx: usize,
    pub history_scroll: usize,
    pub history_diff_scroll: u16,
    pub commits: Vec<Commit>,
    pub selected_diff: String,
    pub selected_diff_rev: Option<String>,
}

impl Default for TasksState {
    fn default() -> Self {
        let today = Local::now().date_naive();
        Self {
            view: TasksView::Tree,
            zoom_root: None,
            folded: HashSet::new(),
            show_closed: false,
            focus_only: false,
            search_query: String::new(),
            selected_id: None,
            tree_scroll: 0,
            now_scroll: 0,
            undated_folded: true,
            cal_date: today,
            cal_agenda_idx: 0,
            board_col: 0,
            board_row: 0,
            board_col_offset: 0,
            history_plane: HistoryPlaneFilter::All,
            history_idx: 0,
            history_scroll: 0,
            history_diff_scroll: 0,
            commits: Vec::new(),
            selected_diff: String::new(),
            selected_diff_rev: None,
        }
    }
}

impl TasksState {
    pub fn cal_year(&self) -> i32 {
        self.cal_date.year()
    }

    pub fn cal_month(&self) -> u32 {
        self.cal_date.month()
    }
}

/// Row in the KB Left Scope Tree pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRow {
    Lens {
        lens: KbLens,
        count: usize,
    },
    Divider,
    Scope {
        scope: String,
        label: String,
        depth: usize,
        total: usize,
        active_count: usize,
        has_children: bool,
        folded: bool,
    },
}

/// Target inside the KB Preview Connections section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionTarget {
    Task { id: String, title: String, when: Option<String>, focus: bool, mark: String },
    Backlink { path: String, title: String },
    Outgoing { raw_target: String, resolved_path: Option<String>, title: String },
}

/// Interactive state for Plane 2 (`KB`).
#[derive(Debug, Clone, Default)]
pub struct KbState {
    pub lens: KbLens,
    /// Selected hierarchical scope (`None` when browsing a virtual lens).
    pub selected_scope: Option<String>,
    pub scope_filter: KbScopeFilter,
    pub folded_scopes: HashSet<String>,
    pub scope_rows: Vec<ScopeRow>,
    pub scope_idx: usize,
    pub scope_scroll: usize,
    /// Scopes summary from Vault.
    pub scopes: Vec<ScopeSummary>,
    /// Entries matching current lens/scope.
    pub entries: Vec<KbEntry>,
    /// Live FTS5 search query & hits (non-empty `search_query` shows hits in Entries pane).
    pub search_query: String,
    pub include_full_text: bool,
    pub search_hits: Vec<SearchHit>,
    /// Selected entry path (preserved across reloads!).
    pub selected_path: Option<String>,
    pub entries_scroll: usize,
    /// Cached full selected entry + extracted text + connections.
    pub current_entry: Option<KbEntry>,
    pub current_extracted_text: Option<String>,
    pub viewing_extracted: bool,
    pub preview_scroll: u16,
    pub show_connections: bool,
    pub connections: Vec<ConnectionTarget>,
    pub connection_idx: usize,
    /// Live Plane 1 linked task counts per KB path/scope for Entries card badges.
    pub task_counts: HashMap<String, usize>,
    /// Navigation stack for `Ctrl-o` back jumps across wikilinks.
    pub nav_history: Vec<String>,
    /// Compact/Medium drawer toggle for Scopes pane (`[`).
    pub scopes_drawer_open: bool,
}

impl KbState {
    pub fn new() -> Self {
        Self {
            include_full_text: true,
            show_connections: true,
            ..Self::default()
        }
    }
}

/// Content displayed in the left-hand Pinned Reference Split pane (KB mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinnedPane {
    /// Live browseable list of KB sources (optionally filtered/ranked to a scope).
    Sources {
        scope: Option<String>,
        selected_idx: usize,
        scroll: usize,
    },
    /// A specific pinned KB document or source (can toggle `v` for extracted PDF text!).
    Entry {
        path: String,
        viewing_extracted: bool,
        scroll: u16,
    },
    /// Live Plane 1 tasks (scoped to current KB scope or Focus+Agenda).
    Tasks {
        scope_label: String,
        selected_idx: usize,
        scroll: usize,
    },
}

/// Light tiling / pinned split-pane state for KB mode.
#[derive(Debug, Clone, Default)]
pub struct SplitState {
    pub pinned: Option<PinnedPane>,
    pub zen_maximized: bool,
    /// True immediately after pressing `Ctrl-w`, awaiting chord second key (`w`, `h`, `l`, `s`, `t`, `p`, `z`, `q`).
    pub awaiting_ctrl_w: bool,
}

/// Events posted from background worker threads back to the main TUI event loop.
#[derive(Debug)]
pub enum BgEvent {
    SourceFetchFinished {
        input: String,
        result: crate::error::Result<AddSourceOutcome>,
    },
    IndexRebuilt {
        count: usize,
        re_extracted: bool,
    },
}

/// Active background job indicator for the Top Bar spinner.
#[derive(Debug, Clone)]
pub struct BgJob {
    pub label: String,
    pub started: Instant,
}

/// Clickable / scrollable UI region populated on every render pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    WorkspaceTab(Workspace),
    TasksViewTab(TasksView),
    KbLensTab(KbLens),
    BreadcrumbRoot,
    BreadcrumbItem(String),
    ClearFilters,
    Pane(Focus),
    TreeRow { id: String, on_chevron: bool },
    NowRow { idx: usize },
    CalendarCell { date: NaiveDate },
    CalendarAgendaRow { idx: usize },
    BoardCard { col: usize, row: usize },
    HistoryCommit { idx: usize },
    InspectorField { idx: usize },
    KbScopeRow { idx: usize, on_chevron: bool },
    KbEntryRow { path: String },
    KbConnectionRow { idx: usize },
    PinnedSourceRow { idx: usize },
    PinnedTaskRow { idx: usize },
}

/// Per-frame mouse hit-test table.
#[derive(Debug, Clone, Default)]
pub struct LayoutRegions {
    pub hits: Vec<(Rect, HitTarget)>,
}

impl LayoutRegions {
    pub fn clear(&mut self) {
        self.hits.clear();
    }

    pub fn push(&mut self, rect: Rect, target: HitTarget) {
        if rect.width > 0 && rect.height > 0 {
            self.hits.push((rect, target));
        }
    }

    /// Return the topmost (most specific) hit target containing `(col, row)`.
    pub fn hit_test(&self, col: u16, row: u16) -> Option<&HitTarget> {
        self.hits
            .iter()
            .rev()
            .find(|(r, _)| {
                col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
            })
            .map(|(_, t)| t)
    }

    /// Return the enclosing pane for mouse wheel scrolling.
    pub fn pane_at(&self, col: u16, row: u16) -> Option<Focus> {
        self.hits
            .iter()
            .rev()
            .find_map(|(r, t)| match t {
                HitTarget::Pane(f)
                    if col >= r.x
                        && col < r.x + r.width
                        && row >= r.y
                        && row < r.y + r.height =>
                {
                    Some(*f)
                }
                _ => None,
            })
    }
}

/// Helper to build the breadcrumb chain `(id, title)` for the current Tasks zoom root.
pub fn zoom_breadcrumbs(snap: &Snapshot, zoom_root: Option<&str>) -> Vec<(String, String)> {
    let Some(root_id) = zoom_root else {
        return Vec::new();
    };
    let Some(item) = snap.get(root_id) else {
        return Vec::new();
    };
    let mut crumbs: Vec<(String, String)> = snap
        .ancestors(&item.id)
        .into_iter()
        .map(|a| (a.id.clone(), a.title.clone()))
        .collect();
    crumbs.push((item.id.clone(), item.title.clone()));
    crumbs
}
