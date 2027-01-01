//! Shared TUI state types, focus/input enums, inline inspector state, capture bar state,
//! cached view models, background events, and mouse hit-test regions.
//!
//! Designed directly from `docs/tui-ux.md` so all views (`views/*`), `app.rs`, and `mod.rs`
//! share a single strongly-typed contract.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use chrono::{Datelike, Local, NaiveDate};
use ratatui::layout::Rect;

use crate::kb::model::{DocStatus, KbEntry, ReadingStatus, ScopeSummary, SearchHit};
use crate::kb::vault::AddSourceOutcome;
use crate::tasks::capture::Captured;
use crate::tasks::config::DateField;
use crate::tasks::dates;
use crate::tasks::history::Commit;
use crate::tasks::model::{Item, Priority};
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
    TreeCellEdit,
    CalendarGrid,
    CalendarAgenda,
    HistoryDiff,
    InspectorView,
    InspectorFieldSelect,
    InspectorFieldEdit,
    InspectorDropdown,
    TaskDescEditor,
    KbScopes,
    KbEntries,
    KbPreview,
    KbConnections,
    KbEditor,
    PinnedPane,
}

impl Focus {
    pub fn is_inspector_edit(self) -> bool {
        matches!(
            self,
            Focus::InspectorFieldSelect | Focus::InspectorFieldEdit | Focus::InspectorDropdown
        )
    }

    pub fn is_any_task_edit(self) -> bool {
        self.is_inspector_edit() || self == Focus::TreeCellEdit
    }

    pub fn is_inspector(self) -> bool {
        matches!(
            self,
            Focus::InspectorView
                | Focus::InspectorFieldSelect
                | Focus::InspectorFieldEdit
                | Focus::InspectorDropdown
                | Focus::TaskDescEditor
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
    CloseContainer {
        id: String,
        title: String,
        live_children: usize,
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
    DiscardTaskDescChanges {
        title: String,
    },
    DiscardInspectorChanges {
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
            ConfirmAction::CloseContainer {
                title,
                live_children,
                ..
            } => format!(
                "Mark “{title}” done (hides {live_children} live subtask{})?",
                if *live_children == 1 { "" } else { "s" }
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
            ConfirmAction::DiscardEditorChanges { title }
            | ConfirmAction::DiscardTaskDescChanges { title }
            | ConfirmAction::DiscardInspectorChanges { title } => {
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
    Help {
        scroll: u16,
    },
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

/// Editable fields & section actions in the Plane 1 RHS Inspector, ordered causally so
/// fields that govern downstream options appear first, followed by Description and + Add log:
/// `Title` → `Type` → `Status` → `Priority` → `Focus` → `When` → `Repeat` → `Parent`
/// → `Color` → `Tags` → `KB Ref` → `Blocked by` → `Description` → `AddLog`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskField {
    Title,
    Type,
    Status,
    Priority,
    Focus,
    When,
    Repeat,
    Parent,
    Color,
    Tags,
    KbRef,
    BlockedBy,
    Description,
    AddLog,
}

impl TaskField {
    /// Metadata rows rendered in the top section of the RHS Inspector.
    pub const METADATA: [TaskField; 12] = [
        TaskField::Title,
        TaskField::Type,
        TaskField::Status,
        TaskField::Priority,
        TaskField::Focus,
        TaskField::When,
        TaskField::Repeat,
        TaskField::Parent,
        TaskField::Color,
        TaskField::Tags,
        TaskField::KbRef,
        TaskField::BlockedBy,
    ];

    /// All navigable targets in the RHS Inspector (metadata + Description + Add log).
    pub const ALL: [TaskField; 14] = [
        TaskField::Title,
        TaskField::Type,
        TaskField::Status,
        TaskField::Priority,
        TaskField::Focus,
        TaskField::When,
        TaskField::Repeat,
        TaskField::Parent,
        TaskField::Color,
        TaskField::Tags,
        TaskField::KbRef,
        TaskField::BlockedBy,
        TaskField::Description,
        TaskField::AddLog,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|f| *f == self).unwrap_or(0)
    }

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
            Self::Description => "Description",
            Self::AddLog => "Add log",
        }
    }

    pub fn is_dropdown(self) -> bool {
        matches!(
            self,
            Self::Status | Self::Type | Self::Priority | Self::Parent | Self::Color
        )
    }

    pub fn is_toggle(self) -> bool {
        matches!(self, Self::Focus)
    }

    pub fn is_action(self) -> bool {
        matches!(self, Self::Description | Self::AddLog)
    }

    pub fn is_enum_or_toggle(self) -> bool {
        self.is_dropdown() || self.is_toggle()
    }
}

/// Spreadsheet-style cells addressable left-to-right on a row in LHS Tree Direct Edit mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TreeCell {
    Focus,
    Priority,
    Status,
    #[default]
    Title,
    KbRef,
    Repeat,
    When,
}

impl TreeCell {
    pub const ALL: [TreeCell; 7] = [
        TreeCell::Focus,
        TreeCell::Priority,
        TreeCell::Status,
        TreeCell::Title,
        TreeCell::KbRef,
        TreeCell::Repeat,
        TreeCell::When,
    ];

    pub fn to_task_field(self) -> TaskField {
        match self {
            TreeCell::Focus => TaskField::Focus,
            TreeCell::Priority => TaskField::Priority,
            TreeCell::Status => TaskField::Status,
            TreeCell::Title => TaskField::Title,
            TreeCell::KbRef => TaskField::KbRef,
            TreeCell::Repeat => TaskField::Repeat,
            TreeCell::When => TaskField::When,
        }
    }

    pub fn from_task_field(field: TaskField) -> Option<Self> {
        match field {
            TaskField::Focus => Some(TreeCell::Focus),
            TaskField::Priority => Some(TreeCell::Priority),
            TaskField::Status | TaskField::Type | TaskField::BlockedBy => Some(TreeCell::Status),
            TaskField::Title | TaskField::Color => Some(TreeCell::Title),
            TaskField::KbRef => Some(TreeCell::KbRef),
            TaskField::Repeat => Some(TreeCell::Repeat),
            TaskField::When => Some(TreeCell::When),
            TaskField::Parent | TaskField::Tags | TaskField::Description | TaskField::AddLog => {
                None
            }
        }
    }

    pub fn step(self, delta: isize) -> Self {
        let idx = Self::ALL.iter().position(|c| *c == self).unwrap_or(3) as isize;
        let next = (idx + delta).clamp(0, (Self::ALL.len() - 1) as isize) as usize;
        Self::ALL[next]
    }

    pub fn label(self) -> &'static str {
        self.to_task_field().label()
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

    pub fn is_dropdown(self) -> bool {
        matches!(self, Self::Status)
    }

    pub fn is_enum(self) -> bool {
        self.is_dropdown()
    }
}

/// Semantic accent for a dropdown option's glyph or swatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DropdownTone {
    #[default]
    Normal,
    Dim,
    Accent,
    Warn,
    Ok,
    Alarm,
    AreaColor(&'static str),
}

/// One selectable choice inside an Inspector dropdown picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropdownOption {
    /// Stored value committed on Enter (empty string clears optional fields).
    pub value: String,
    /// Leading glyph or swatch (e.g. `○`, `◐`, `◆`, `■`).
    pub glyph: String,
    /// Primary display label.
    pub label: String,
    /// Secondary muted detail.
    pub detail: String,
    /// Visual tone for the glyph/swatch.
    pub tone: DropdownTone,
    /// Whether this option is the currently saved value.
    pub is_current: bool,
}

/// Active inline dropdown picker anchored to the selected Inspector field.
#[derive(Debug, Clone, Default)]
pub struct InspectorDropdown {
    pub title: String,
    pub options: Vec<DropdownOption>,
    pub selected: usize,
}

/// Staged unsaved edits to a Plane 1 item while in Inspector Edit Mode (`e`).
/// Nothing is written to disk until the user explicitly saves (`Ctrl-S`).
#[derive(Debug, Clone, Default)]
pub struct TaskInspectorDraft {
    pub item_id: String,
    pub title: Option<String>,
    pub status: Option<String>,
    pub item_type: Option<String>,
    pub priority: Option<Priority>,
    pub focus: Option<bool>,
    /// Raw date/span string passed to `UpdatePatch::when` on save.
    pub when: Option<String>,
    /// Human-readable display preview of staged `when` (`""` means cleared).
    pub when_display: Option<String>,
    pub repeat: Option<Option<String>>,
    pub parent: Option<Option<String>>,
    pub tags: Option<Vec<String>>,
    pub kb_ref: Option<Option<String>>,
    pub blocked_by: Option<Vec<String>>,
    pub color: Option<Option<String>>,
}

impl TaskInspectorDraft {
    pub fn new(item_id: impl Into<String>) -> Self {
        Self {
            item_id: item_id.into(),
            ..Default::default()
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.title.is_some()
            || self.status.is_some()
            || self.item_type.is_some()
            || self.priority.is_some()
            || self.focus.is_some()
            || self.when.is_some()
            || self.repeat.is_some()
            || self.parent.is_some()
            || self.tags.is_some()
            || self.kb_ref.is_some()
            || self.blocked_by.is_some()
            || self.color.is_some()
    }

    pub fn is_field_dirty(&self, field: TaskField) -> bool {
        match field {
            TaskField::Title => self.title.is_some(),
            TaskField::Status => self.status.is_some(),
            TaskField::Type => self.item_type.is_some(),
            TaskField::Priority => self.priority.is_some(),
            TaskField::Focus => self.focus.is_some(),
            TaskField::When => self.when.is_some(),
            TaskField::Repeat => self.repeat.is_some(),
            TaskField::Parent => self.parent.is_some(),
            TaskField::Tags => self.tags.is_some(),
            TaskField::KbRef => self.kb_ref.is_some(),
            TaskField::BlockedBy => self.blocked_by.is_some(),
            TaskField::Color => self.color.is_some(),
            TaskField::Description | TaskField::AddLog => false,
        }
    }

    /// Overlay staged draft values onto a cloned `Item` for live RHS preview before saving.
    pub fn apply_to_item(&self, base: &Item) -> Item {
        let mut out = base.clone();
        if let Some(ref t) = self.title {
            out.title = t.clone();
        }
        if let Some(ref s) = self.status {
            out.status = s.clone();
        }
        if let Some(ref ty) = self.item_type {
            out.item_type = ty.clone();
        }
        if let Some(p) = self.priority {
            out.priority = p;
        }
        if let Some(f) = self.focus {
            out.focus = f;
        }
        if let Some(ref r) = self.repeat {
            out.repeat = r.clone();
        }
        if let Some(ref p) = self.parent {
            out.parent = p.clone();
        }
        if let Some(ref tags) = self.tags {
            out.tags = tags.clone();
        }
        if let Some(ref kr) = self.kb_ref {
            out.kb_ref = kr.clone();
        }
        if let Some(ref bb) = self.blocked_by {
            out.blocked_by = bb.clone();
        }
        if let Some(ref c) = self.color {
            out.color = c.clone();
        }
        out
    }
}

/// Staged unsaved edits to a Plane 2 KB Doc or Source while in Inspector Edit Mode (`e`).
#[derive(Debug, Clone, Default)]
pub struct KbInspectorDraft {
    pub path: String,
    pub title: Option<String>,
    pub doc_status: Option<Option<DocStatus>>,
    pub reading_status: Option<ReadingStatus>,
    pub kind: Option<Option<String>>,
    pub topics: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub repo: Option<Option<String>>,
    pub authors: Option<Vec<String>>,
    pub year: Option<Option<i32>>,
    pub venue: Option<Option<String>>,
    pub url: Option<Option<String>>,
}

impl KbInspectorDraft {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            ..Default::default()
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.title.is_some()
            || self.doc_status.is_some()
            || self.reading_status.is_some()
            || self.kind.is_some()
            || self.topics.is_some()
            || self.tags.is_some()
            || self.repo.is_some()
            || self.authors.is_some()
            || self.year.is_some()
            || self.venue.is_some()
            || self.url.is_some()
    }

    pub fn is_field_dirty(&self, field: KbMetaField) -> bool {
        match field {
            KbMetaField::Title => self.title.is_some(),
            KbMetaField::Status => self.doc_status.is_some() || self.reading_status.is_some(),
            KbMetaField::Kind => self.kind.is_some(),
            KbMetaField::Topics => self.topics.is_some(),
            KbMetaField::Tags => self.tags.is_some(),
            KbMetaField::Repo => self.repo.is_some(),
            KbMetaField::Authors => self.authors.is_some(),
            KbMetaField::Year => self.year.is_some(),
            KbMetaField::Venue => self.venue.is_some(),
            KbMetaField::Url => self.url.is_some(),
        }
    }

    /// Overlay staged draft values onto a cloned `KbEntry` for live preview before saving.
    pub fn apply_to_entry(&self, base: &KbEntry) -> KbEntry {
        let mut out = base.clone();
        match &mut out {
            KbEntry::Doc(d) => {
                if let Some(ref t) = self.title {
                    d.title = t.clone();
                }
                if let Some(st) = self.doc_status {
                    d.status = st;
                }
                if let Some(ref k) = self.kind {
                    d.kind = k.clone();
                }
                if let Some(ref topics) = self.topics {
                    d.topics = topics.clone();
                }
                if let Some(ref tags) = self.tags {
                    d.tags = tags.clone();
                }
                if let Some(ref r) = self.repo {
                    d.repo = r.clone();
                }
            }
            KbEntry::Source(s) => {
                if let Some(ref t) = self.title {
                    s.title = t.clone();
                }
                if let Some(st) = self.reading_status {
                    s.status = st;
                }
                if let Some(ref topics) = self.topics {
                    s.topics = topics.clone();
                }
                if let Some(ref tags) = self.tags {
                    s.tags = tags.clone();
                }
                if let Some(ref a) = self.authors {
                    s.authors = a.clone();
                }
                if let Some(y) = self.year {
                    s.year = y;
                }
                if let Some(ref v) = self.venue {
                    s.venue = v.clone();
                }
                if let Some(ref u) = self.url {
                    s.url = u.clone();
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
pub enum InspectorDraft {
    Task(TaskInspectorDraft),
    Kb(KbInspectorDraft),
}

impl InspectorDraft {
    pub fn is_dirty(&self) -> bool {
        match self {
            InspectorDraft::Task(d) => d.is_dirty(),
            InspectorDraft::Kb(d) => d.is_dirty(),
        }
    }
}

/// Live state for the zero-modal Inline Inspector (shared across Tasks & KB).
#[derive(Debug, Clone, Default)]
pub struct InspectorState {
    pub visible: bool,
    pub scroll: u16,
    /// When true, the next render pass auto-scrolls `scroll` to keep `field_idx` visible.
    pub follow_field: bool,
    /// Selected field index in `TaskField::ALL` or `KbMetaField::{DOC,SOURCE}_FIELDS`.
    pub field_idx: usize,
    /// Locked Plane 1 item ID while actively editing in Inspector or TreeCellEdit.
    pub editing_target_id: Option<String>,
    /// Locked Plane 2 KB entry path while actively editing KB metadata in Inspector.
    pub editing_kb_path: Option<String>,
    /// Screen rect of the actively edited field row (for anchoring Tab-completion popups).
    pub active_field_rect: Option<Rect>,
    /// Inline text draft while in `Focus::InspectorFieldEdit`.
    pub editor: CaptureState,
    /// Active dropdown picker while in `Focus::InspectorDropdown`.
    pub dropdown: Option<InspectorDropdown>,
    /// Staged unsaved edits across fields until the user explicitly saves (`Ctrl-S`).
    pub draft: Option<InspectorDraft>,
    /// When true, closing a dropdown or text edit returns to LHS `Focus::TreeCellEdit`.
    pub return_to_tree_cell: bool,
    /// Live validation preview (e.g. parsed date span or next 2 repeats).
    pub live_hint: Option<String>,
    /// Inline validation error shown directly beneath the active field.
    pub field_error: Option<String>,
    /// Timestamp of the last inline field save (for 1.5s `✓ saved` badge).
    pub saved_flash: Option<Instant>,
}

impl InspectorState {
    pub fn has_unsaved_edits(&self) -> bool {
        self.draft.as_ref().is_some_and(InspectorDraft::is_dirty)
    }

    pub fn task_draft_for(&self, id: &str) -> Option<&TaskInspectorDraft> {
        match &self.draft {
            Some(InspectorDraft::Task(d)) if d.item_id == id => Some(d),
            _ => None,
        }
    }

    pub fn kb_draft_for(&self, path: &str) -> Option<&KbInspectorDraft> {
        match &self.draft {
            Some(InspectorDraft::Kb(d)) if d.path == path => Some(d),
            _ => None,
        }
    }

    /// Build a live, ephemeral preview `Item` combining any staged draft AND any in-flight
    /// RHS dropdown highlight (`Focus::InspectorDropdown`) or inline text buffer
    /// (`Focus::InspectorFieldEdit`). Zero disk writes — cancelling with `Esc` reverts cleanly.
    pub fn live_preview_task(&self, snap: &Snapshot, base: &Item, focus: Focus) -> Option<Item> {
        let draft = self.task_draft_for(&base.id)?;
        let mut out = draft.apply_to_item(base);
        if let Some(ref staged_when) = draft.when {
            apply_when_str_preview(snap, &mut out, staged_when);
        }

        if focus == Focus::InspectorDropdown {
            if let Some(ref dd) = self.dropdown {
                if let Some(opt) = dd.options.get(dd.selected) {
                    let field = TaskField::ALL[self.field_idx.min(TaskField::ALL.len() - 1)];
                    match field {
                        TaskField::Status => {
                            out.status = opt.value.clone();
                        }
                        TaskField::Type => {
                            let new_type = opt.value.clone();
                            let cfg = snap.config();
                            let new_spec = cfg.type_or_fallback(&new_type);
                            let prev_type = out.item_type.clone();
                            let prev_status = snap.status(&out);
                            out.item_type = new_type;
                            if !new_spec.has_status(&prev_status) {
                                let cur_state = cfg.state(&prev_type, &prev_status);
                                out.status = new_spec
                                    .status_for(cur_state)
                                    .unwrap_or_else(|| new_spec.default_status())
                                    .to_string();
                            }
                        }
                        TaskField::Priority => {
                            if let Ok(p) = Priority::parse(&opt.value) {
                                out.priority = p;
                            }
                        }
                        TaskField::Color => {
                            out.color = if opt.value.is_empty() {
                                None
                            } else {
                                Some(opt.value.clone())
                            };
                        }
                        TaskField::Parent => {
                            out.parent = if opt.value.is_empty() {
                                None
                            } else {
                                Some(opt.value.clone())
                            };
                        }
                        _ => {}
                    }
                }
            }
        } else if focus == Focus::InspectorFieldEdit {
            let raw = self.editor.input.as_str();
            let trimmed = raw.trim();
            let field = TaskField::ALL[self.field_idx.min(TaskField::ALL.len() - 1)];
            match field {
                TaskField::Title => {
                    out.title = raw.to_string();
                }
                TaskField::When => {
                    apply_when_str_preview(snap, &mut out, trimmed);
                }
                TaskField::Repeat => {
                    out.repeat = (!trimmed.is_empty()).then(|| trimmed.to_string());
                }
                TaskField::KbRef => {
                    let cleaned = trimmed
                        .trim_start_matches("[[")
                        .trim_end_matches("]]")
                        .trim();
                    out.kb_ref = (!cleaned.is_empty()).then(|| cleaned.to_string());
                }
                TaskField::Tags => {
                    out.tags = trimmed
                        .split(|c: char| c.is_whitespace() || c == ',')
                        .map(|t| t.trim().trim_start_matches('#').to_ascii_lowercase())
                        .filter(|t| !t.is_empty())
                        .collect();
                }
                TaskField::Parent => {
                    let q = trimmed.trim_start_matches('@').trim();
                    if q.is_empty()
                        || q == "/"
                        || q.eq_ignore_ascii_case("root")
                        || q.eq_ignore_ascii_case("none")
                    {
                        out.parent = None;
                    } else if let Ok(place) = snap.place(q) {
                        out.parent = Some(place.id.clone());
                    }
                }
                TaskField::BlockedBy => {
                    if trimmed.is_empty() {
                        out.blocked_by.clear();
                    } else {
                        let mut ids = Vec::new();
                        for tok in trimmed.split(|c: char| c == ',' || c.is_whitespace()) {
                            let tok = tok.trim();
                            if tok.is_empty() {
                                continue;
                            }
                            if let Ok(found) = snap.resolve(tok, true) {
                                if found.id != base.id && !ids.contains(&found.id) {
                                    ids.push(found.id.clone());
                                }
                            }
                        }
                        if !ids.is_empty() {
                            out.blocked_by = ids;
                        }
                    }
                }
                _ => {}
            }
        }

        Some(out)
    }

    /// Build a live, ephemeral preview `KbEntry` combining staged draft + active RHS
    /// dropdown highlight or text buffer (zero disk writes; `Esc` reverts cleanly).
    pub fn live_preview_kb(&self, base: &KbEntry, focus: Focus) -> Option<KbEntry> {
        let draft = self.kb_draft_for(base.path())?;
        let mut out = draft.apply_to_entry(base);

        if focus == Focus::InspectorDropdown {
            if let Some(ref dd) = self.dropdown {
                if let Some(opt) = dd.options.get(dd.selected) {
                    match &mut out {
                        KbEntry::Doc(d) => {
                            d.status = if opt.value.is_empty() {
                                None
                            } else {
                                DocStatus::parse(&opt.value).ok()
                            };
                        }
                        KbEntry::Source(s) => {
                            if let Ok(rs) = ReadingStatus::parse(&opt.value) {
                                s.status = rs;
                            }
                        }
                    }
                }
            }
        } else if focus == Focus::InspectorFieldEdit {
            let raw = self.editor.input.as_str();
            let trimmed = raw.trim();
            let fields: &[KbMetaField] = match &out {
                KbEntry::Doc(_) => &KbMetaField::DOC_FIELDS,
                KbEntry::Source(_) => &KbMetaField::SOURCE_FIELDS,
            };
            let field = fields[self.field_idx.min(fields.len() - 1)];
            match (&mut out, field) {
                (KbEntry::Doc(d), KbMetaField::Title) => d.title = raw.to_string(),
                (KbEntry::Source(s), KbMetaField::Title) => s.title = raw.to_string(),
                (KbEntry::Doc(d), KbMetaField::Kind) => {
                    d.kind = (!trimmed.is_empty()).then(|| trimmed.to_string());
                }
                (KbEntry::Doc(d), KbMetaField::Repo) => {
                    d.repo = (!trimmed.is_empty()).then(|| trimmed.to_string());
                }
                (KbEntry::Source(s), KbMetaField::Venue) => {
                    s.venue = (!trimmed.is_empty()).then(|| trimmed.to_string());
                }
                (KbEntry::Source(s), KbMetaField::Url) => {
                    s.url = (!trimmed.is_empty()).then(|| trimmed.to_string());
                }
                (KbEntry::Source(s), KbMetaField::Year) => {
                    if trimmed.is_empty() {
                        s.year = None;
                    } else if let Ok(y) = trimmed.parse::<i32>() {
                        s.year = Some(y);
                    }
                }
                (KbEntry::Doc(d), KbMetaField::Topics) => {
                    d.topics = trimmed
                        .split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .collect();
                }
                (KbEntry::Source(s), KbMetaField::Topics) => {
                    s.topics = trimmed
                        .split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .collect();
                }
                (KbEntry::Doc(d), KbMetaField::Tags) => {
                    d.tags = trimmed
                        .split(|c: char| c.is_whitespace() || c == ',')
                        .map(|t| t.trim().trim_start_matches('#').to_ascii_lowercase())
                        .filter(|t| !t.is_empty())
                        .collect();
                }
                (KbEntry::Source(s), KbMetaField::Tags) => {
                    s.tags = trimmed
                        .split(|c: char| c.is_whitespace() || c == ',')
                        .map(|t| t.trim().trim_start_matches('#').to_ascii_lowercase())
                        .filter(|t| !t.is_empty())
                        .collect();
                }
                (KbEntry::Source(s), KbMetaField::Authors) => {
                    let sep = if trimmed.contains(';') { ';' } else { ',' };
                    s.authors = trimmed
                        .split(sep)
                        .map(|a| a.trim().to_string())
                        .filter(|a| !a.is_empty())
                        .collect();
                }
                _ => {}
            }
        }

        Some(out)
    }
}

fn apply_when_str_preview(snap: &Snapshot, item: &mut Item, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        item.due = None;
        item.start = None;
        item.end = None;
        return;
    }
    if let Ok((s, e)) = dates::parse_span(trimmed, snap.now().naive_local()) {
        match snap.effective_type(item).date {
            DateField::Start => {
                item.start = Some(s);
                item.end = e;
                item.due = None;
            }
            DateField::Due => {
                if e.is_some() {
                    item.start = Some(s);
                    item.end = e;
                    item.due = None;
                } else {
                    item.due = Some(s);
                    item.start = None;
                    item.end = None;
                }
            }
        }
    }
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

/// Return the Sunday on or before `date` (for Sun–Sat calendar weeks).
pub fn sunday_of_week(date: NaiveDate) -> NaiveDate {
    let lead = i64::from(date.weekday().num_days_from_sunday());
    date - chrono::TimeDelta::days(lead)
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
    /// Active column cell when in LHS Tree Direct Cell-Edit mode (`Focus::TreeCellEdit`).
    pub tree_cell: TreeCell,
    pub tree_scroll: usize,
    pub now_scroll: usize,
    pub undated_folded: bool,
    /// Calendar cursor date (selected day).
    pub cal_date: NaiveDate,
    /// Sunday starting the top visible week row in the rolling calendar grid.
    pub cal_top_week: NaiveDate,
    /// Number of week rows currently displayed in the calendar viewport.
    pub cal_visible_weeks: usize,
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
        let top_week = sunday_of_week(today) - chrono::TimeDelta::days(7);
        Self {
            view: TasksView::Tree,
            zoom_root: None,
            folded: HashSet::new(),
            show_closed: false,
            focus_only: false,
            search_query: String::new(),
            selected_id: None,
            tree_cell: TreeCell::Title,
            tree_scroll: 0,
            now_scroll: 0,
            undated_folded: true,
            cal_date: today,
            cal_top_week: top_week,
            cal_visible_weeks: 6,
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

    /// Scroll `cal_top_week` by whole weeks only as needed to keep `cal_date` visible.
    pub fn ensure_cal_date_visible(&mut self) {
        let weeks = self.cal_visible_weeks.max(1) as i64;
        let first = sunday_of_week(self.cal_top_week);
        self.cal_top_week = first;
        let last = first + chrono::TimeDelta::days(weeks * 7 - 1);
        if self.cal_date < first {
            self.cal_top_week = sunday_of_week(self.cal_date);
        } else if self.cal_date > last {
            self.cal_top_week = sunday_of_week(self.cal_date) - chrono::TimeDelta::days((weeks - 1) * 7);
        }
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
    /// True after mouse-wheel scrolling over Scopes so render does not snap back to `scope_idx`.
    pub scope_scroll_manual: bool,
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
    ToggleSound,
    ToggleLegend,
    Pane(Focus),
    TreeRow { id: String, on_chevron: bool },
    NowRow { idx: usize },
    CalendarCell { date: NaiveDate },
    CalendarAgendaRow { idx: usize },
    BoardCard { col: usize, row: usize },
    HistoryCommit { idx: usize },
    InspectorField { idx: usize },
    DropdownOption { idx: usize },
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
