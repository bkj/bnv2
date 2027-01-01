//! Transactional Plane 1 API (`Notebook`).
//!
//! Every Plane 1 mutation flows through [`Notebook`] inside an atomic, flock-protected,
//! git-committed [`Store::run_change`] transaction. Plane 1 stays 100% pure — zero
//! Markdown/KB filesystem logic lives here (`Item.kb_ref` is an opaque validated string).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use chrono::{DateTime, Local, NaiveDate, TimeDelta};
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::error::{BnError, Candidate, Result};
use crate::tasks::capture::{self, Captured};
use crate::tasks::config::{Config, DEFAULT_CONFIG, DateField, Role, TypeSpec, parse_config};
use crate::tasks::dates;
pub use crate::tasks::history::find_last_undoable_commit;
use crate::tasks::history::{Commit, History, MAX_FILE_MB};
use crate::tasks::model::{
    Attachment, AttachmentKind, COLORS, Item, Note, Priority, State, check_url, clean_kb_ref,
    clean_line, clean_number, clean_tags_iter, clean_text, dedup_strings, fold, is_valid_color,
    stamp,
};
use crate::tasks::repeat;
use crate::tasks::snapshot::Snapshot;
use crate::tasks::store::{Store, dump_item, is_valid_id, parse_item, person};

/// Wall-clock source for deterministic testing and live execution.
pub type Clock = Arc<dyn Fn() -> DateTime<Local> + Send + Sync>;

static URL_TITLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https?://(?:www\.)?").unwrap());
static SAFE_FILENAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N} .()_+-]").unwrap());

/// Three-state field patch distinguishing untouched, updated, and explicitly cleared values.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PatchField<T> {
    #[default]
    Keep,
    Set(T),
    Clear,
}

impl<T> PatchField<T> {
    pub fn is_keep(&self) -> bool {
        matches!(self, Self::Keep)
    }

    pub fn is_set(&self) -> bool {
        matches!(self, Self::Set(_))
    }

    pub fn is_clear(&self) -> bool {
        matches!(self, Self::Clear)
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> PatchField<U> {
        match self {
            Self::Keep => PatchField::Keep,
            Self::Set(v) => PatchField::Set(f(v)),
            Self::Clear => PatchField::Clear,
        }
    }
}

/// Arguments for [`Notebook::add`].
#[derive(Debug, Clone, Default)]
pub struct AddParams {
    pub title: String,
    pub item_type: Option<String>,
    pub parent: Option<String>,
    pub template: Option<String>,
    /// When `true`, skips the item type's default template.
    pub no_template: bool,
    pub state: Option<State>,
    pub status: Option<String>,
    pub priority: Option<Priority>,
    pub focus: Option<bool>,
    pub due: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub repeat: Option<String>,
    pub tags: Vec<String>,
    pub color: Option<String>,
    pub kb_ref: Option<String>,
    pub blocked_by: Vec<String>,
    pub description: Option<String>,
    pub links: Vec<String>,
    pub order: Option<f64>,
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Arguments for [`Notebook::update`].
#[derive(Debug, Clone, Default)]
pub struct UpdatePatch {
    pub title: Option<String>,
    pub item_type: Option<String>,
    pub parent: PatchField<String>,
    pub state: Option<State>,
    pub status: PatchField<String>,
    pub priority: Option<Priority>,
    pub focus: Option<bool>,
    /// When `true`, toggles `focus` relative to the locked item inside the transaction.
    pub focus_toggle: bool,
    pub due: PatchField<String>,
    pub start: PatchField<String>,
    pub end: PatchField<String>,
    /// Relative date shifts (e.g. `"+1d"`, `"-2w"`) evaluated against the locked item inside the transaction.
    pub due_shift: Option<String>,
    pub start_shift: Option<String>,
    pub end_shift: Option<String>,
    pub when_shift: Option<String>,
    /// Convenience date setter parsed via `dates::parse_span` into `due` or `start`/`end`.
    /// An empty string clears the governing date field.
    pub when: Option<String>,
    pub repeat: PatchField<String>,
    pub tags: Option<Vec<String>>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
    pub color: PatchField<String>,
    pub kb_ref: PatchField<String>,
    pub blocked_by: Option<Vec<String>>,
    pub add_blocked_by: Vec<String>,
    pub remove_blocked_by: Vec<String>,
    pub description: PatchField<String>,
    pub order: PatchField<f64>,
    pub extra_set: BTreeMap<String, serde_json::Value>,
    pub extra_remove: Vec<String>,
    /// Optimistic concurrency check against [`Notebook::version`] (HEAD commit SHA).
    pub expect_version: Option<String>,
}

/// A structural or semantic issue discovered by [`Notebook::problems`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub id: Option<String>,
    pub path: Option<String>,
    pub message: String,
}

/// Default actor credited in git commits: `BN_ACTOR`, `"claude"` if `CLAUDECODE` is set, else OS user.
pub fn default_actor() -> String {
    if let Ok(val) = std::env::var("BN_ACTOR") {
        let cleaned = clean_line(&val);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    if std::env::var_os("CLAUDECODE").is_some() {
        return "claude".to_string();
    }
    person()
}

/// High-level transactional handle to a Plane 1 notebook.
#[derive(Clone)]
pub struct Notebook {
    home: PathBuf,
    history: History,
    store: Arc<Mutex<Store>>,
    actor: String,
    clock: Clock,
}

impl std::fmt::Debug for Notebook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notebook")
            .field("home", &self.home)
            .field("actor", &self.actor)
            .finish()
    }
}

impl Notebook {
    /// Initialize a brand-new notebook in a new or empty directory.
    pub fn create(home: impl AsRef<Path>, actor: Option<String>) -> Result<Self> {
        let actor = actor
            .map(|a| clean_line(&a))
            .filter(|a| !a.is_empty())
            .unwrap_or_else(default_actor);
        let mut store = Store::new(home.as_ref().to_path_buf());
        store.create(&actor)?;
        let resolved_home = store.home().to_path_buf();
        let history = store.history().clone();
        Ok(Self {
            home: resolved_home,
            history,
            store: Arc::new(Mutex::new(store)),
            actor,
            clock: Arc::new(Local::now),
        })
    }

    /// Open an existing notebook at `home`.
    pub fn open(home: impl AsRef<Path>, actor: Option<String>) -> Result<Self> {
        let actor = actor
            .map(|a| clean_line(&a))
            .filter(|a| !a.is_empty())
            .unwrap_or_else(default_actor);
        let store = Store::new(home.as_ref().to_path_buf());
        if !store.exists() {
            return Err(BnError::not_found(format!(
                "there is no notebook at {}; run `bn init` to start one",
                store.home().display()
            )));
        }
        let resolved_home = store.home().to_path_buf();
        let history = store.history().clone();
        Ok(Self {
            home: resolved_home,
            history,
            store: Arc::new(Mutex::new(store)),
            actor,
            clock: Arc::new(Local::now),
        })
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Return a handle sharing the same store cache/lock but crediting changes to `actor`.
    pub fn acting_as(&self, actor: impl Into<String>) -> Self {
        let cleaned = clean_line(&actor.into());
        Self {
            home: self.home.clone(),
            history: self.history.clone(),
            store: Arc::clone(&self.store),
            actor: if cleaned.is_empty() {
                self.actor.clone()
            } else {
                cleaned
            },
            clock: Arc::clone(&self.clock),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn actor(&self) -> &str {
        &self.actor
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn store(&self) -> &Arc<Mutex<Store>> {
        &self.store
    }

    pub fn now(&self) -> DateTime<Local> {
        (self.clock)()
    }

    fn lock_store(&self) -> Result<MutexGuard<'_, Store>> {
        self.store
            .lock()
            .map_err(|_| BnError::io("internal notebook store lock was poisoned"))
    }

    // --- Reading ---

    pub fn config(&self) -> Result<Config> {
        let mut store = self.lock_store()?;
        store.config()
    }

    /// Current git `HEAD` SHA, or empty string if no commits exist yet.
    pub fn version(&self) -> Result<String> {
        Ok(self.history.head()?.unwrap_or_default())
    }

    /// Monotonically increasing on-disk cache version counter.
    pub fn cache_version(&self) -> Result<u64> {
        let mut store = self.lock_store()?;
        store.version()
    }

    /// Readable templates from `templates/*.yaml`, keyed by template name.
    pub fn templates(&self) -> Result<BTreeMap<String, serde_yaml::Value>> {
        let store = self.lock_store()?;
        let mut out = BTreeMap::new();
        for name in store.template_names() {
            if let Ok(val) = store.template(&name) {
                out.insert(name, val);
            }
        }
        Ok(out)
    }

    pub fn template_names(&self) -> Result<Vec<String>> {
        let store = self.lock_store()?;
        Ok(store.template_names())
    }

    /// Build a fresh read-only [`Snapshot`] of all items at `self.now()`.
    pub fn snapshot(&self) -> Result<Snapshot> {
        let mut store = self.lock_store()?;
        let config = store.config()?;
        let items: Vec<Item> = store.items()?.into_values().collect();
        Ok(Snapshot::new(items, config, self.now()))
    }

    /// Look up a single item with fuzzy resolution.
    pub fn get(&self, ref_str: &str) -> Result<Item> {
        let snap = self.snapshot()?;
        snap.resolve(ref_str, true).cloned()
    }

    /// Parse a quick-capture line against the current snapshot and templates without writing.
    pub fn parse(&self, line: &str) -> Result<Captured> {
        let (snap, names) = {
            let mut store = self.lock_store()?;
            let config = store.config()?;
            let items: Vec<Item> = store.items()?.into_values().collect();
            let names = store.template_names();
            (Snapshot::new(items, config, self.now()), names)
        };
        capture::parse_line_with_templates(line, &snap, &names)
    }

    /// Inspect disk and semantic invariants, reporting every problem for `bn doctor`.
    pub fn problems(&self) -> Result<Vec<Problem>> {
        let mut found = Vec::new();
        let (has_valid_config, snap, store_problems, template_names, template_checks) = {
            let mut store = self.lock_store()?;
            let (has_valid_config, config) = match store.config() {
                Ok(c) => (true, c),
                Err(e) => {
                    found.push(Problem {
                        id: None,
                        path: Some("config.yaml".into()),
                        message: e.to_string(),
                    });
                    (false, parse_config(DEFAULT_CONFIG).expect("default config is valid"))
                }
            };
            let items: Vec<Item> = store.items()?.into_values().collect();
            let store_problems = store.problems().clone();
            let names = store.template_names();
            let mut tpl_res = Vec::new();
            for name in &names {
                tpl_res.push((name.clone(), store.template(name)));
            }
            (
                has_valid_config,
                Snapshot::new(items, config, self.now()),
                store_problems,
                names,
                tpl_res,
            )
        };

        // 1. Store-level parse & collision errors.
        for (id, msg) in store_problems {
            found.push(Problem {
                id: Some(id.clone()),
                path: Some(format!("items/{id}.yaml")),
                message: msg,
            });
        }

        // 2. Stray non-YAML files in items/.
        let items_dir = self.home.join("items");
        if let Ok(entries) = fs::read_dir(&items_dir) {
            let mut stray: Vec<String> = entries
                .flatten()
                .filter_map(|e| {
                    let fname = e.file_name().to_string_lossy().into_owned();
                    if !fname.starts_with('.') && !fname.ends_with(".yaml") {
                        Some(fname)
                    } else {
                        None
                    }
                })
                .collect();
            stray.sort();
            for fname in stray {
                found.push(Problem {
                    id: None,
                    path: Some(format!("items/{fname}")),
                    message: "not named like an item (.yaml), so it is ignored".into(),
                });
            }
        }

        // 3. Per-item semantic checks.
        let cfg = snap.config();
        let mut sorted_items: Vec<&Item> = snap.items().iter().collect();
        sorted_items.sort_by(|a, b| a.id.cmp(&b.id));

        for item in sorted_items {
            let item_path = format!("items/{}.yaml", item.id);
            let push = |out: &mut Vec<Problem>, msg: String| {
                out.push(Problem {
                    id: Some(item.id.clone()),
                    path: Some(item_path.clone()),
                    message: msg,
                });
            };

            if has_valid_config {
                match cfg.get_type(&item.item_type) {
                    None => push(
                        &mut found,
                        format!("type `{}` is not defined in config.yaml", item.item_type),
                    ),
                    Some(spec) => {
                        if !item.status.is_empty()
                            && !spec.has_status(&item.status)
                            && spec.status_named(&item.status).is_none()
                        {
                            push(
                                &mut found,
                                format!(
                                    "status `{}` is not valid for type `{}`",
                                    item.status, item.item_type
                                ),
                            );
                        }
                    }
                }
            }

            if let Some(ref c) = item.color {
                if !is_valid_color(c) {
                    push(
                        &mut found,
                        format!("unknown colour `{c}`; use one of {}", COLORS.join(", ")),
                    );
                }
            }

            if item.end.is_some() && item.start.is_none() {
                push(&mut found, "has an `end` date without a `start` date".into());
            }

            if let Some(ref d) = item.due {
                if let Err(e) = dates::check(d) {
                    push(&mut found, format!("invalid `due`: {e}"));
                }
            }
            if let Some(ref s) = item.start {
                if let Err(e) = dates::check(s) {
                    push(&mut found, format!("invalid `start`: {e}"));
                }
            }
            if let Some(ref e_str) = item.end {
                if let Err(e) = dates::check(e_str) {
                    push(&mut found, format!("invalid `end`: {e}"));
                } else if let Some(ref s_str) = item.start {
                    if let (Ok(sm), Ok(em)) =
                        (dates::moment(s_str, false), dates::moment(e_str, true))
                    {
                        if em < sm {
                            push(&mut found, "ends before it starts".into());
                        }
                    }
                }
            }

            if let Some(ref rep) = item.repeat {
                if let Err(e) = repeat::read_stored(rep) {
                    push(&mut found, format!("invalid `repeat`: {e}"));
                }
                if item.due.is_none() && item.start.is_none() {
                    push(
                        &mut found,
                        "has `repeat` without a `due` or `start` date".into(),
                    );
                }
            }

            if let Some(ref pid) = item.parent {
                if snap.get(pid).is_none() {
                    push(
                        &mut found,
                        format!("parent `{pid}` does not exist"),
                    );
                } else if item_has_parent_cycle(item, &snap) {
                    push(&mut found, "parent chain forms a cycle".into());
                }
            }

            for bid in &item.blocked_by {
                if bid == &item.id {
                    push(&mut found, "item cannot block itself".into());
                } else if let Some(blocker) = snap.get(bid) {
                    if blocker.repeat.is_some() {
                        push(
                            &mut found,
                            format!("`blocked_by` references repeating item `{bid}`"),
                        );
                    }
                } else {
                    push(
                        &mut found,
                        format!("`blocked_by` references missing item `{bid}`"),
                    );
                }
            }
            if item_has_blocker_cycle(item, &snap) {
                push(&mut found, "`blocked_by` forms a dependency cycle".into());
            }

            for att in &item.attachments {
                if att.kind == AttachmentKind::File {
                    let fpath = self.home.join("files").join(&item.id).join(&att.target);
                    if !fpath.is_file() {
                        push(
                            &mut found,
                            format!("attached file `{}` is missing on disk", att.target),
                        );
                    }
                }
            }
        }

        // 4. Template checks.
        for (name, res) in template_checks {
            let tpath = format!("templates/{name}.yaml");
            match res {
                Err(e) => found.push(Problem {
                    id: None,
                    path: Some(tpath),
                    message: e.to_string(),
                }),
                Ok(val) => {
                    if has_valid_config {
                        if let Err(e) = validate_template_value(&val, cfg) {
                            found.push(Problem {
                                id: None,
                                path: Some(tpath),
                                message: e.to_string(),
                            });
                        }
                    }
                }
            }
        }

        // 5. Config template references.
        if has_valid_config {
            for spec in &cfg.types {
                if let Some(ref tpl) = spec.template {
                    if !template_names.contains(tpl) {
                        found.push(Problem {
                            id: None,
                            path: Some("config.yaml".into()),
                            message: format!(
                                "type `{}` references missing template `{tpl}`",
                                spec.name
                            ),
                        });
                    }
                }
            }
        }

        // 6. Git repository health.
        if let Some(trouble) = self.history.trouble() {
            found.push(Problem {
                id: None,
                path: Some(".git".into()),
                message: trouble,
            });
        }

        Ok(found)
    }

    // --- Mutations ---

    /// Parse a one-line capture expression and create the resulting item atomically.
    pub fn capture(&self, line: &str, overrides: Option<AddParams>) -> Result<Item> {
        let type_override = overrides
            .as_ref()
            .and_then(|ov| ov.item_type.as_deref())
            .map(clean_line)
            .filter(|s| !s.is_empty());
        let has_override_parent = overrides
            .as_ref()
            .and_then(|ov| ov.parent.as_deref())
            .is_some_and(|p| !p.trim().is_empty());

        let parsed = {
            let mut store = self.lock_store()?;
            let config = store.config()?;
            let items: Vec<Item> = store.items()?.into_values().collect();
            let names = store.template_names();
            let snap = Snapshot::new(items, config, self.now());
            capture::parse_line_with_options(line, &snap, &names, type_override.as_deref())?
        };
        if let Some(ref unclear) = parsed.unclear {
            let only_place_unclear = has_override_parent
                && parsed.parent_query.is_some()
                && parsed.parent_id.is_none()
                && unclear.starts_with("“@");
            if !only_place_unclear {
                return Err(BnError::ambiguous(unclear.clone(), Vec::new()));
            }
        }
        if !has_override_parent {
            if let Some(ref pq) = parsed.parent_query {
                if parsed.parent_id.is_none() {
                    return Err(BnError::not_found(format!(
                        "there is no place matching “@{pq}”"
                    )));
                }
            }
        }

        let mut params = AddParams {
            title: parsed.title.clone(),
            item_type: parsed.item_type.clone(),
            parent: parsed.parent_id.clone(),
            template: parsed.template.clone(),
            no_template: false,
            state: parsed.state,
            status: parsed.status.clone(),
            priority: parsed.priority,
            focus: if parsed.focus { Some(true) } else { None },
            due: parsed.due.clone(),
            start: parsed.start.clone(),
            end: parsed.end.clone(),
            repeat: parsed.repeat.clone(),
            tags: parsed.tags.clone(),
            color: None,
            kb_ref: parsed.kb_ref.clone(),
            blocked_by: Vec::new(),
            description: None,
            links: parsed.links.clone(),
            order: None,
            extra: BTreeMap::new(),
        };

        if let Some(ov) = overrides {
            if !ov.title.trim().is_empty() {
                params.title = ov.title;
            }
            if ov.item_type.is_some() {
                params.item_type = ov.item_type;
            }
            if ov.parent.is_some() {
                params.parent = ov.parent;
            }
            if ov.template.is_some() {
                params.template = ov.template;
            }
            if ov.no_template {
                params.no_template = true;
            }
            if ov.state.is_some() {
                params.state = ov.state;
            }
            if ov.status.is_some() {
                params.status = ov.status;
            }
            if ov.priority.is_some() {
                params.priority = ov.priority;
            }
            if ov.focus.is_some() {
                params.focus = ov.focus;
            }
            let ov_has_due = ov.due.is_some();
            let ov_has_start = ov.start.is_some();
            let ov_has_end = ov.end.is_some();
            if ov_has_due {
                params.due = ov.due;
                if !ov_has_start {
                    params.start = None;
                    if !ov_has_end {
                        params.end = None;
                    }
                }
            }
            if ov_has_start {
                params.start = ov.start;
                if !ov_has_due {
                    params.due = None;
                }
                if !ov_has_end {
                    params.end = None;
                }
            }
            if ov_has_end {
                params.end = ov.end;
            }
            if ov.repeat.is_some() {
                params.repeat = ov.repeat;
            }
            if !ov.tags.is_empty() {
                params.tags.extend(ov.tags);
            }
            if ov.color.is_some() {
                params.color = ov.color;
            }
            if ov.kb_ref.is_some() {
                params.kb_ref = ov.kb_ref;
            }
            if !ov.blocked_by.is_empty() {
                params.blocked_by.extend(ov.blocked_by);
            }
            if ov.description.is_some() {
                params.description = ov.description;
            }
            if !ov.links.is_empty() {
                params.links.extend(ov.links);
            }
            if ov.order.is_some() {
                params.order = ov.order;
            }
            if !ov.extra.is_empty() {
                params.extra.extend(ov.extra);
            }
        }

        // Handle `/did` with optional past completion date in one atomic transaction.
        let done_on = parsed.done_on.clone();
        if params.state == Some(State::Done) && done_on.is_some() {
            let now = self.now();
            let actor = self.actor.clone();
            let mut store = self.lock_store()?;
            let config = store.config()?;
            let (mut item, _) = store.run_change(&actor, None, "add", "tasks", |tx| {
                let mut created = create_item_in_tx(tx, &config, now, &actor, params)?;
                if let Some(ref d) = done_on {
                    created.closed = Some(d.clone());
                    tx.write_item(&created)?;
                }
                tx.set_summary(format!("Did: {}", created.title));
                Ok(created)
            })?;
            // Keep return value synced.
            item.closed = item.closed.or(done_on);
            return Ok(item);
        }

        self.add(params)
    }

    /// Create a new item (and any template children) atomically.
    pub fn add(&self, params: AddParams) -> Result<Item> {
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;
        let (item, _) = store.run_change(&actor, None, "add", "tasks", |tx| {
            create_item_in_tx(tx, &config, now, &actor, params)
        })?;
        Ok(item)
    }

    /// Update fields on an existing item atomically.
    pub fn update(&self, ref_str: &str, patch: UpdatePatch) -> Result<Item> {
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "update", "tasks", |tx| {
            if let Some(ref expected) = patch.expect_version {
                let current_head = tx.store().history().head()?.unwrap_or_default();
                let exp_trimmed = expected.trim();
                let resolved_expected = tx
                    .store()
                    .history()
                    .resolve(exp_trimmed)
                    .unwrap_or_else(|_| exp_trimmed.to_string());
                if current_head != resolved_expected {
                    return Err(BnError::conflict(
                        "notebook changed since you loaded it; refresh and try again",
                    ));
                }
            }

            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let old = snap.resolve(ref_str, true)?.clone();
            let new = apply_update_patch(&snap, &old, &patch, now, &actor)?;
            if new == old {
                return Ok(old);
            }
            let summary = describe_diff(&snap, &old, &new);
            tx.add_part(format!("{}: {summary}", old.title));
            tx.write_item(&new)?;
            Ok(new)
        })?;
        Ok(item)
    }

    /// Toggle an item between live and finished (reopening if closed, finishing if live).
    pub fn toggle(&self, ref_str: &str) -> Result<Item> {
        let (id, is_closed, default_status) = {
            let snap = self.snapshot()?;
            let item = snap.resolve(ref_str, true)?;
            let kind = snap.effective_type(item);
            let raw_closed = kind.state(&item.status).is_closed();
            let eff_closed = snap.state(item).is_closed();
            if eff_closed && !raw_closed && kind.passes {
                return Err(BnError::invalid(format!(
                    "“{}” already passed; reschedule its start date to reopen it",
                    item.title
                )));
            }
            (
                item.id.clone(),
                eff_closed,
                kind.default_status().to_string(),
            )
        };
        if is_closed {
            self.update(
                &id,
                UpdatePatch {
                    status: PatchField::Set(default_status),
                    ..Default::default()
                },
            )
        } else {
            self.finish(&id, None, None, false)
        }
    }

    /// Finish (or cancel/drop) an item, properly advancing repeating schedules from `on` (or today).
    pub fn finish(
        &self,
        ref_str: &str,
        remark: Option<&str>,
        on: Option<&str>,
        cancel: bool,
    ) -> Result<Item> {
        let now = self.now();
        let now_naive = now.naive_local();
        let today = now.date_naive();
        let actor = self.actor.clone();
        let cleaned_remark = remark.map(clean_text).filter(|s| !s.is_empty());

        let parsed_on: Option<String> = match on {
            Some(raw) if !raw.trim().is_empty() => Some(dates::past(raw, now_naive)?),
            _ => None,
        };
        let finish_day: NaiveDate = match parsed_on.as_deref() {
            Some(s) => dates::day(s)?,
            None => today,
        };
        let finish_stamp = parsed_on.clone().unwrap_or_else(|| stamp(now));

        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "finish", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let old = snap.resolve(ref_str, true)?.clone();
            let kind = snap.effective_type(&old);

            if !cancel {
                if let Some(ref rep) = old.repeat {
                    // Anchor on the stored on-disk schedule (not dynamically projected `current_span`)
                    // so completing an elapsed `passes: true` repeating event advances once
                    // and shifts children by the exact stored-to-next delta.
                    let stored_s = snap.stored_date(&old);
                    let stored_e = snap.stored_end(&old);
                    let base_str = stored_s
                        .map(str::to_string)
                        .unwrap_or_else(|| finish_day.format("%Y-%m-%d").to_string());
                    let base_day = dates::day(&base_str)?;
                    let rule = repeat::read_stored(rep)?.pinned(base_day);
                    let after = if rule.after_done {
                        finish_day
                    } else {
                        base_day.max(finish_day)
                    };

                    if let Some(next_day) = rule.next(base_day, after) {
                        let (moved_s, moved_e) = dates::on_day(
                            &next_day.format("%Y-%m-%d").to_string(),
                            &base_str,
                            stored_e,
                        )?;

                        let mut next_item = old.clone();
                        match snap.date_field(&old) {
                            DateField::Due => {
                                next_item.due = Some(moved_s.clone());
                            }
                            DateField::Start => {
                                next_item.start = Some(moved_s.clone());
                                next_item.end = moved_e;
                            }
                        }
                        next_item.repeat = Some(rule.to_string());
                        next_item.status = kind.default_status().to_string();
                        next_item.focus = false;
                        next_item.closed = Some(finish_stamp.clone());

                        let note_text = match cleaned_remark {
                            Some(ref r) => format!("completed {}: {r}", finish_day),
                            None => format!("completed {}", finish_day),
                        };
                        next_item.notes.push(Note {
                            id: random_short_id(&next_item.notes),
                            at: finish_stamp.clone(),
                            by: actor.clone(),
                            text: note_text,
                        });
                        next_item.updated = stamp(now);
                        next_item.updated_by = actor.clone();

                        reopen_children_for_next_round(tx, &snap, &old, base_day, next_day, now, &actor)?;

                        tx.add_part(format!(
                            "{}: done, next {}",
                            old.title,
                            dates::humanize(&moved_s, today)
                        ));
                        tx.write_item(&next_item)?;
                        return Ok(next_item);
                    }
                }
            }

            // Non-repeating item, cancelled series, or repeating series whose `until` ended.
            let target_state = if cancel { State::Dropped } else { State::Done };
            let target_status = kind
                .status_for(target_state)
                .ok_or_else(|| {
                    BnError::invalid(format!(
                        "type `{}` has no `{target_state}` status",
                        kind.name
                    ))
                })?
                .to_string();

            let mut updated = old.clone();
            updated.status = target_status.clone();
            updated.focus = false;
            updated.closed = Some(finish_stamp.clone());
            if let Some(ref r) = cleaned_remark {
                updated.notes.push(Note {
                    id: random_short_id(&updated.notes),
                    at: finish_stamp.clone(),
                    by: actor.clone(),
                    text: r.clone(),
                });
            }
            updated.updated = stamp(now);
            updated.updated_by = actor.clone();

            let summary = match cleaned_remark {
                Some(ref r) => format!("{}: {target_status}. {r}", old.title),
                None => format!("{}: {target_status}", old.title),
            };
            tx.add_part(summary);
            tx.write_item(&updated)?;
            Ok(updated)
        })?;
        Ok(item)
    }

    /// Advance a repeating item to its next occurrence without marking it completed.
    pub fn skip(&self, ref_str: &str) -> Result<Item> {
        let now = self.now();
        let today = now.date_naive();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "skip", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let old = snap.resolve(ref_str, true)?.clone();
            let Some(ref rep) = old.repeat else {
                return Err(BnError::invalid(format!(
                    "“{}” does not repeat",
                    old.title
                )));
            };
            let (cur_s, cur_e) = snap.current_span(&old);
            let base_str = cur_s
                .clone()
                .unwrap_or_else(|| today.format("%Y-%m-%d").to_string());
            let base_day = dates::day(&base_str)?;
            let stored_day = snap
                .stored_date(&old)
                .and_then(|s| dates::day(s).ok())
                .unwrap_or(base_day);
            let rule = repeat::read_stored(rep)?.pinned(stored_day);
            let Some(next_day) = rule.next(stored_day, base_day.max(today)) else {
                return Err(BnError::invalid(format!(
                    "“{}” has no further occurrences",
                    old.title
                )));
            };
            let (moved_s, moved_e) = dates::on_day(
                &next_day.format("%Y-%m-%d").to_string(),
                &base_str,
                cur_e.as_deref(),
            )?;

            let mut next_item = old.clone();
            match snap.date_field(&old) {
                DateField::Due => {
                    next_item.due = Some(moved_s.clone());
                }
                DateField::Start => {
                    next_item.start = Some(moved_s.clone());
                    next_item.end = moved_e;
                }
            }
            next_item.repeat = Some(rule.to_string());
            next_item.notes.push(Note {
                id: random_short_id(&next_item.notes),
                at: stamp(now),
                by: actor.clone(),
                text: format!("skipped {}", base_day),
            });
            next_item.updated = stamp(now);
            next_item.updated_by = actor.clone();

            reopen_children_for_next_round(tx, &snap, &old, stored_day, next_day, now, &actor)?;

            tx.add_part(format!(
                "{}: skipped, next {}",
                old.title,
                dates::humanize(&moved_s, today)
            ));
            tx.write_item(&next_item)?;
            Ok(next_item)
        })?;
        Ok(item)
    }

    /// Mark an item active (`doing` / `State::Active`) and focused.
    pub fn start(&self, ref_str: &str) -> Result<Item> {
        let (id, active_status) = {
            let snap = self.snapshot()?;
            let item = snap.resolve(ref_str, true)?;
            let kind = snap.effective_type(item);
            let status = kind
                .status_for(State::Active)
                .unwrap_or_else(|| kind.default_status())
                .to_string();
            (item.id.clone(), status)
        };
        self.update(
            &id,
            UpdatePatch {
                state: Some(State::Active),
                status: PatchField::Set(active_status),
                focus: Some(true),
                ..Default::default()
            },
        )
    }

    /// Set or toggle `focus` on an item (toggles evaluate under the write lock).
    pub fn focus(&self, ref_str: &str, on: Option<bool>) -> Result<Item> {
        self.update(
            ref_str,
            UpdatePatch {
                focus: on,
                focus_toggle: on.is_none(),
                ..Default::default()
            },
        )
    }

    /// Move an item under `dest`, or to top-level when `dest` is `None` / `"/"` / `"root"` / `"none"`.
    pub fn mv(&self, ref_str: &str, dest: Option<&str>) -> Result<Item> {
        let parent_patch = match dest.map(str::trim) {
            None => PatchField::Clear,
            Some(d)
                if d.is_empty()
                    || d == "/"
                    || d.eq_ignore_ascii_case("root")
                    || d.eq_ignore_ascii_case("none") =>
            {
                PatchField::Clear
            }
            Some(d) => PatchField::Set(d.to_string()),
        };
        self.update(
            ref_str,
            UpdatePatch {
                parent: parent_patch,
                ..Default::default()
            },
        )
    }

    /// Reorder an item among its siblings by `direction` (e.g. `-1` up, `+1` down).
    /// Returns the reordered sibling list.
    pub fn reorder(&self, ref_str: &str, direction: i32) -> Result<Vec<Item>> {
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (siblings, _) = store.run_change(&actor, None, "reorder", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let target = snap.resolve(ref_str, true)?;
            let parent_id = snap.parent_id(&target.id).map(str::to_string);
            let mut siblings: Vec<Item> = snap
                .children(parent_id.as_deref())
                .into_iter()
                .cloned()
                .collect();

            if siblings.len() <= 1 || direction == 0 {
                return Ok(siblings);
            }
            let Some(idx) = siblings.iter().position(|i| i.id == target.id) else {
                return Ok(siblings);
            };
            let max_idx = (siblings.len() - 1) as isize;
            let new_idx = (idx as isize + direction as isize).clamp(0, max_idx) as usize;
            if new_idx == idx {
                return Ok(siblings);
            }

            let moved = siblings.remove(idx);
            let moved_title = moved.title.clone();
            siblings.insert(new_idx, moved);

            for (pos, sib) in siblings.iter_mut().enumerate() {
                let desired = ((pos + 1) as f64) * 10.0;
                if (sib.order - desired).abs() > f64::EPSILON {
                    sib.order = desired;
                    sib.updated = stamp(now);
                    sib.updated_by = actor.clone();
                    tx.write_item(sib)?;
                }
            }
            tx.add_part(format!("{moved_title}: reordered"));
            Ok(siblings)
        })?;

        Ok(siblings)
    }

    /// Delete an item (requiring strict exact match) and optionally its descendants.
    /// Also strips orphaned `blocked_by` references pointing to any deleted ID.
    pub fn delete(&self, ref_str: &str, recursive: bool) -> Result<Vec<Item>> {
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (deleted, _) = store.run_change(&actor, None, "rm", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            // Strict resolution (`fuzzy = false`) for destructive deletes.
            let target = snap.resolve(ref_str, false)?.clone();
            let descendants: Vec<Item> = snap
                .descendants(&target.id)
                .into_iter()
                .cloned()
                .collect();

            if !descendants.is_empty() && !recursive {
                return Err(BnError::invalid(format!(
                    "“{}” has {} item(s) inside; pass recursive to delete them too",
                    target.title,
                    descendants.len()
                )));
            }

            let mut gone = Vec::with_capacity(1 + descendants.len());
            gone.push(target.clone());
            gone.extend(descendants);

            let gone_ids: HashSet<String> = gone.iter().map(|i| i.id.clone()).collect();

            for item in &gone {
                tx.write_bytes(&format!("items/{}.yaml", item.id), None, false)?;
                tx.remove_files(&item.id)?;
            }

            // Clean up orphaned `blocked_by` links on surviving items.
            let survivors: Vec<Item> = tx
                .items()?
                .values()
                .filter(|i| !gone_ids.contains(&i.id))
                .cloned()
                .collect();
            for mut surv in survivors {
                let orig_len = surv.blocked_by.len();
                surv.blocked_by.retain(|bid| !gone_ids.contains(bid));
                if surv.blocked_by.len() != orig_len {
                    surv.updated = stamp(now);
                    surv.updated_by = actor.clone();
                    tx.write_item(&surv)?;
                }
            }

            let extra_msg = if gone.len() > 1 {
                format!(" and {} inside", gone.len() - 1)
            } else {
                String::new()
            };
            tx.add_part(format!(
                "Deleted {}: {}{extra_msg}",
                target.item_type, target.title
            ));
            Ok(gone)
        })?;
        Ok(deleted)
    }

    // --- Notes ---

    /// Append a log note to an item.
    pub fn add_note(&self, ref_str: &str, text: &str) -> Result<Item> {
        let cleaned = clean_text(text);
        if cleaned.is_empty() {
            return Err(BnError::invalid("the log entry is empty"));
        }
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "note", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let mut item = snap.resolve(ref_str, true)?.clone();
            let note = Note {
                id: random_short_id(&item.notes),
                at: stamp(now),
                by: actor.clone(),
                text: cleaned.clone(),
            };
            item.notes.push(note);
            item.updated = stamp(now);
            item.updated_by = actor.clone();
            tx.add_part(format!("{}: logged note", item.title));
            tx.write_item(&item)?;
            Ok(item)
        })?;
        Ok(item)
    }

    /// Edit (or delete, if `text` is empty) the log note at 0-based `index`.
    pub fn edit_note(&self, ref_str: &str, index: usize, text: &str) -> Result<Item> {
        let cleaned = clean_text(text);
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "note", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let mut item = snap.resolve(ref_str, true)?.clone();
            if index >= item.notes.len() {
                return Err(BnError::not_found(format!(
                    "there is no note #{} on “{}”",
                    index + 1,
                    item.title
                )));
            }
            if cleaned.is_empty() {
                item.notes.remove(index);
                tx.add_part(format!("{}: removed note", item.title));
            } else {
                item.notes[index].text = cleaned.clone();
                tx.add_part(format!("{}: edited note", item.title));
            }
            item.updated = stamp(now);
            item.updated_by = actor.clone();
            tx.write_item(&item)?;
            Ok(item)
        })?;
        Ok(item)
    }

    // --- Attachments ---

    /// Copy `src_path` into `files/<id>/` and record a file attachment on the item.
    pub fn attach_file(
        &self,
        ref_str: &str,
        src_path: &Path,
        name: Option<&str>,
    ) -> Result<Item> {
        if !src_path.is_file() {
            return Err(BnError::not_found(format!(
                "there is no file at “{}”",
                src_path.display()
            )));
        }
        let meta = fs::metadata(src_path)?;
        if meta.len() > MAX_FILE_MB * 1024 * 1024 {
            return Err(BnError::invalid(format!(
                "files over {MAX_FILE_MB} MB cannot be copied in; attach a link instead"
            )));
        }
        let bytes = fs::read(src_path)?;
        let raw_name = name
            .map(str::to_string)
            .or_else(|| {
                src_path
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "file".to_string());

        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "attach", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let mut item = snap.resolve(ref_str, true)?.clone();
            let safe_name = free_attachment_name(tx.store().home(), &item.id, &raw_name);
            let title = name
                .map(clean_line)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| safe_name.clone());

            tx.write_bytes(
                &format!("files/{}/{safe_name}", item.id),
                Some(&bytes),
                false,
            )?;

            let att = Attachment {
                id: random_att_id(&item.attachments),
                kind: AttachmentKind::File,
                title: title.clone(),
                target: safe_name,
                at: stamp(now),
                by: actor.clone(),
            };
            item.attachments.push(att);
            item.updated = stamp(now);
            item.updated_by = actor.clone();
            tx.add_part(format!("{}: attached {title}", item.title));
            tx.write_item(&item)?;
            Ok(item)
        })?;
        Ok(item)
    }

    /// Record a validated URL link attachment on an item.
    pub fn attach_link(&self, ref_str: &str, url: &str, name: Option<&str>) -> Result<Item> {
        let checked = check_url(url)?;
        let default_title = URL_TITLE_RE
            .replace(&checked, "")
            .trim_end_matches('/')
            .to_string();
        let title = name
            .map(clean_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if default_title.is_empty() {
                    checked.clone()
                } else {
                    default_title
                }
            });

        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "attach", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let mut item = snap.resolve(ref_str, true)?.clone();
            let att = Attachment {
                id: random_att_id(&item.attachments),
                kind: AttachmentKind::Link,
                title: title.clone(),
                target: checked.clone(),
                at: stamp(now),
                by: actor.clone(),
            };
            item.attachments.push(att);
            item.updated = stamp(now);
            item.updated_by = actor.clone();
            tx.add_part(format!("{}: attached {title}", item.title));
            tx.write_item(&item)?;
            Ok(item)
        })?;
        Ok(item)
    }

    /// Remove an attachment matched by id, target filename/URL, title, or 1-based index.
    /// Deletes the underlying file in `files/<id>/` if no remaining attachment references it.
    pub fn detach(&self, ref_str: &str, target: &str) -> Result<Item> {
        let query = target.trim();
        if query.is_empty() {
            return Err(BnError::invalid("attachment target cannot be empty"));
        }
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "detach", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let mut item = snap.resolve(ref_str, true)?.clone();

            let pos = item
                .attachments
                .iter()
                .position(|a| a.id == query)
                .or_else(|| item.attachments.iter().position(|a| a.target == query))
                .or_else(|| {
                    item.attachments
                        .iter()
                        .position(|a| a.title.eq_ignore_ascii_case(query))
                })
                .or_else(|| {
                    query
                        .parse::<usize>()
                        .ok()
                        .and_then(|one_based| one_based.checked_sub(1))
                        .filter(|&idx| idx < item.attachments.len())
                })
                .ok_or_else(|| {
                    BnError::not_found(format!(
                        "there is no attachment “{query}” on “{}”",
                        item.title
                    ))
                })?;

            let removed = item.attachments.remove(pos);
            if removed.kind == AttachmentKind::File {
                let still_referenced = item
                    .attachments
                    .iter()
                    .any(|a| a.kind == AttachmentKind::File && a.target == removed.target);
                if !still_referenced {
                    tx.write_bytes(
                        &format!("files/{}/{}", item.id, removed.target),
                        None,
                        false,
                    )?;
                }
            }
            item.updated = stamp(now);
            item.updated_by = actor.clone();
            tx.add_part(format!("{}: removed attachment {}", item.title, removed.title));
            tx.write_item(&item)?;
            Ok(item)
        })?;
        Ok(item)
    }

    // --- History, Undo & Restore ---

    /// Read git commit history (optionally filtered by `since`, `limit`, or `item_ref`).
    ///
    /// Note: consistent with [`History::log`], `limit == None` returns all matching commits
    /// while `limit == Some(0)` returns an empty list (CLI `-n 0` should pass `None`).
    pub fn log_history(
        &self,
        since: Option<&str>,
        limit: Option<usize>,
        item_ref: Option<&str>,
    ) -> Result<Vec<Commit>> {
        // Settle any pending hand edits cleanly if git is healthy.
        if self.history.trouble().is_none() {
            let mut store = self.lock_store()?;
            let _ = store.settle();
        }

        let paths = if let Some(r) = item_ref {
            let id = match self.get(r) {
                Ok(item) => item.id,
                Err(BnError::NotFound(_)) if is_valid_id(r) => r.to_string(),
                Err(e) => return Err(e),
            };
            Some(vec![format!("items/{id}.yaml")])
        } else {
            None
        };

        self.history
            .log(paths.as_deref(), since, None, limit)
    }

    /// Undo the latest Plane 1 commit (skipping KB commits and already-undone commits),
    /// or undo a specific commit `rev` (passing an undo commit's rev redoes it).
    pub fn undo(&self, rev: Option<&str>) -> Result<Commit> {
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (_, change_res) = store.run_change(&actor, None, "undo", "tasks", |tx| {
            let hist = tx.store().history().clone();
            let commit = match rev {
                Some(r) => hist
                    .log(None, None, Some(r), Some(1))?
                    .into_iter()
                    .next()
                    .ok_or_else(|| BnError::not_found(format!("there is no revision “{r}”")))?,
                None => find_last_undoable_tasks_commit(&hist)?,
            };

            if commit.op == "init" {
                return Err(BnError::invalid("there is nothing left to undo"));
            }
            if commit.paths.is_empty() {
                return Err(BnError::invalid(format!(
                    "“{}” changed nothing, so there is nothing to undo",
                    commit.summary
                )));
            }

            let current_tree = hist.tree(None)?;
            let target_paths: BTreeMap<String, (Option<String>, Option<String>)> = {
                let tasks_only: BTreeMap<_, _> = commit
                    .paths
                    .iter()
                    .filter(|(p, _)| is_tasks_path(p))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if tasks_only.is_empty() {
                    commit.paths.clone()
                } else {
                    tasks_only
                }
            };

            // Keep plane metadata accurate when reverting an explicit KB-only commit.
            if !target_paths.is_empty()
                && target_paths
                    .keys()
                    .all(|p| p == "kb" || p.starts_with("kb/"))
            {
                tx.set_plane("kb");
            }

            for (path, (_, after)) in &target_paths {
                if current_tree.get(path) != after.as_ref() {
                    return Err(BnError::conflict(format!(
                        "“{}” has been superseded by later changes; undo those first or use restore",
                        commit.summary
                    )));
                }
            }

            let pre_snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let pre_parent_cycled: HashSet<String> = pre_snap
                .items()
                .iter()
                .filter(|i| item_has_parent_cycle(i, &pre_snap))
                .map(|i| i.id.clone())
                .collect();
            let pre_blocker_cycled: HashSet<String> = pre_snap
                .items()
                .iter()
                .filter(|i| item_has_blocker_cycle(i, &pre_snap))
                .map(|i| i.id.clone())
                .collect();

            // Safety check 1: Refuse undoing a creation if surviving items depend on it as parent.
            let going_ids: HashSet<String> = target_paths
                .iter()
                .filter_map(|(path, (before, _))| {
                    if before.is_none() {
                        item_id_from_path(path).map(str::to_string)
                    } else {
                        None
                    }
                })
                .collect();

            for item in tx.items()?.values() {
                if !going_ids.contains(&item.id) {
                    if let Some(ref pid) = item.parent {
                        if going_ids.contains(pid) {
                            return Err(BnError::conflict(format!(
                                "undoing “{}” would leave “{}” without a parent; move or delete it first",
                                commit.summary, item.title
                            )));
                        }
                    }
                }
            }

            // Predict post-undo surviving item IDs so we catch restorations into deleted parents/blockers.
            let mut post_ids: HashSet<String> = tx.items()?.keys().cloned().collect();
            for (path, (before, _)) in &target_paths {
                if let Some(id) = item_id_from_path(path) {
                    if before.is_some() {
                        post_ids.insert(id.to_string());
                    } else {
                        post_ids.remove(id);
                    }
                }
            }

            let needed_shas: Vec<String> = target_paths
                .values()
                .filter_map(|(before, _)| before.clone())
                .collect();
            let blobs = hist.blobs(&needed_shas)?;

            for (path, (before, _)) in &target_paths {
                match before {
                    None => {
                        tx.write_bytes(path, None, false)?;
                    }
                    Some(sha) => {
                        let bytes = blobs.get(sha).ok_or_else(|| {
                            BnError::git(format!("blob {sha} is missing from git history"))
                        })?;
                        // Safety check 2: If restoring an item whose parent or blocker was deleted
                        // in a later commit, scrub dangling links cleanly instead of corrupting state.
                        if let Some(id) = item_id_from_path(path) {
                            if let Ok(text) = std::str::from_utf8(bytes) {
                                if let Ok(mut restored) = parse_item(text, id) {
                                    let mut modified = false;
                                    if let Some(ref pid) = restored.parent {
                                        if !post_ids.contains(pid) {
                                            restored.parent = None;
                                            modified = true;
                                        }
                                    }
                                    let orig_blockers = restored.blocked_by.len();
                                    restored
                                        .blocked_by
                                        .retain(|bid| bid != id && post_ids.contains(bid));
                                    if restored.blocked_by.len() != orig_blockers {
                                        modified = true;
                                    }
                                    if modified {
                                        tx.write_item(&restored)?;
                                        continue;
                                    }
                                }
                            }
                        }
                        tx.write_bytes(path, Some(bytes), false)?;
                    }
                }
            }

            // Safety check 3: Scrub dangling `blocked_by` references from surviving items
            // when undoing an item creation removes those IDs.
            if !going_ids.is_empty() {
                let survivors: Vec<Item> = tx
                    .items()?
                    .values()
                    .filter(|i| !going_ids.contains(&i.id))
                    .cloned()
                    .collect();
                for mut surv in survivors {
                    let orig_len = surv.blocked_by.len();
                    surv.blocked_by.retain(|bid| !going_ids.contains(bid));
                    if surv.blocked_by.len() != orig_len {
                        surv.updated = stamp(now);
                        surv.updated_by = actor.clone();
                        tx.write_item(&surv)?;
                    }
                }
            }

            // Guard against introducing a parent or blocker cycle via out-of-order undo.
            let post_snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            for item in post_snap.items() {
                if !pre_parent_cycled.contains(&item.id) && item_has_parent_cycle(item, &post_snap)
                {
                    return Err(BnError::conflict(format!(
                        "undoing “{}” would create a parent cycle; undo later changes first",
                        commit.summary
                    )));
                }
                if !pre_blocker_cycled.contains(&item.id)
                    && item_has_blocker_cycle(item, &post_snap)
                {
                    return Err(BnError::conflict(format!(
                        "undoing “{}” would create a blocker cycle; undo later changes first",
                        commit.summary
                    )));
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

        let new_rev = change_res
            .rev
            .ok_or_else(|| BnError::git("undo commit produced no revision"))?;
        self.history
            .log(None, None, Some(&new_rev), Some(1))?
            .into_iter()
            .next()
            .ok_or_else(|| BnError::git("could not read back undo commit"))
    }

    /// Recover a deleted (or historical) item from git history, clearing dangling/cyclic
    /// parent and blocker links and syncing tracked attachment files.
    pub fn restore(&self, id: &str, rev: Option<&str>) -> Result<Item> {
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "restore", "tasks", |tx| {
            let hist = tx.store().history().clone();
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let target_id = resolve_restore_target_id(id, rev, &snap, &hist)?;
            let rel_item = format!("items/{target_id}.yaml");
            let head_tree = hist.tree(None)?;

            let (source_rev, mut restored, tree_rev_for_files) = match rev {
                Some(r) => {
                    let resolved = hist.resolve(r)?;
                    let tree = hist.tree(Some(&resolved))?;
                    let sha = tree.get(&rel_item).cloned().ok_or_else(|| {
                        BnError::not_found(format!(
                            "item “{target_id}” did not exist at {}",
                            &resolved[..7.min(resolved.len())]
                        ))
                    })?;
                    let blobs = hist.blobs(&[sha.clone()])?;
                    let item_bytes = blobs.get(&sha).ok_or_else(|| {
                        BnError::git(format!("missing item blob {sha} in history"))
                    })?;
                    let item_text = std::str::from_utf8(item_bytes)
                        .map_err(|_| BnError::invalid("historical item file is not valid UTF-8"))?;
                    let parsed = parse_item(item_text, &target_id)?;
                    (resolved.clone(), parsed, Some(resolved))
                }
                None => {
                    // Walk commits newest-first past any unparseable/corrupt YAML blobs
                    // (e.g. a hand-corrupted file auto-committed before `restore`).
                    let commits = hist.log(Some(&[rel_item.clone()]), None, None, None)?;
                    let mut candidates: Vec<(String, String, Option<String>)> = Vec::new();
                    let mut seen_shas: HashSet<String> = HashSet::new();
                    for c in commits {
                        if let Some((before, after)) = c.paths.get(&rel_item) {
                            let parent_rev = || {
                                hist.git(
                                    &["rev-parse", "-q", "--verify", &format!("{}^", c.rev)],
                                    None,
                                    &[0, 1],
                                )
                                .ok()
                                .map(|b| String::from_utf8_lossy(&b).trim().to_string())
                                .filter(|s| !s.is_empty())
                            };
                            if let Some(asha) = after {
                                if seen_shas.insert(asha.clone()) {
                                    candidates.push((c.rev.clone(), asha.clone(), Some(c.rev.clone())));
                                }
                            }
                            if let Some(bsha) = before {
                                if seen_shas.insert(bsha.clone()) {
                                    candidates.push((c.rev.clone(), bsha.clone(), parent_rev()));
                                }
                            }
                        }
                    }
                    let all_shas: Vec<String> =
                        candidates.iter().map(|(_, s, _)| s.clone()).collect();
                    let blobs = hist.blobs(&all_shas)?;
                    let mut found: Option<(String, Item, Option<String>)> = None;
                    for (crev, sha, tree_rev) in candidates {
                        if let Some(bytes) = blobs.get(&sha) {
                            if let Ok(text) = std::str::from_utf8(bytes) {
                                if let Ok(parsed) = parse_item(text, &target_id) {
                                    found = Some((crev, parsed, tree_rev));
                                    break;
                                }
                            }
                        }
                    }
                    found.ok_or_else(|| {
                        BnError::not_found(format!(
                            "no valid history found for item “{target_id}”"
                        ))
                    })?
                }
            };

            let files_tree = match tree_rev_for_files.as_deref() {
                Some(tr) => hist.tree(Some(tr)).unwrap_or_default(),
                None => BTreeMap::new(),
            };
            restore_item_attachments(
                tx,
                &hist,
                &target_id,
                &mut restored,
                &files_tree,
                &head_tree,
            )?;

            // Clear dangling or cyclic parent cleanly.
            if let Some(ref pid) = restored.parent {
                let is_self_or_desc = pid == &target_id
                    || snap
                        .get(&target_id)
                        .is_some_and(|_| snap.descendants(&target_id).iter().any(|d| d.id == *pid));
                if is_self_or_desc || snap.get(pid).is_none() {
                    restored.parent = None;
                }
            }

            // Scrub dangling, repeating, or cyclic `blocked_by` references.
            restored.blocked_by.retain(|bid| {
                bid != &target_id
                    && snap.get(bid).is_some_and(|b| b.repeat.is_none())
                    && !has_blocker_path(&snap, bid, &target_id)
            });

            restored.updated = stamp(now);
            restored.updated_by = actor.clone();

            let short_rev = &source_rev[..7.min(source_rev.len())];
            tx.add_part(format!("{}: restored from {short_rev}", restored.title));
            tx.write_item(&restored)?;
            Ok(restored)
        })?;
        Ok(item)
    }

    /// Restore every Plane 1 item touched by commit `rev` in a single atomic transaction:
    /// - Deletions restore the commit's before-image (from `rev^`).
    /// - Additions and edits restore the commit's after-image (from `rev`).
    ///
    /// Parent and `blocked_by` links are validated against the combined post-restore item set
    /// so restoring a deleted branch preserves parent-child links regardless of ID ordering.
    pub fn restore_commit_items(&self, rev: &str) -> Result<usize> {
        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (count, _) = store.run_change(&actor, None, "restore", "tasks", |tx| {
            let hist = tx.store().history().clone();
            let commit = hist
                .log(None, None, Some(rev), Some(1))?
                .into_iter()
                .next()
                .ok_or_else(|| BnError::not_found(format!("there is no revision “{rev}”")))?;

            let mut specs: Vec<(String, String, bool)> = Vec::new();
            for (path, (before, after)) in &commit.paths {
                if let Some(id) = item_id_from_path(path) {
                    if let Some(asha) = after {
                        specs.push((id.to_string(), asha.clone(), false));
                    } else if let Some(bsha) = before {
                        specs.push((id.to_string(), bsha.clone(), true));
                    }
                }
            }
            if specs.is_empty() {
                return Ok(0);
            }

            let head_tree = hist.tree(None)?;
            let commit_tree = hist.tree(Some(&commit.rev)).unwrap_or_default();
            let parent_tree = if specs.iter().any(|(_, _, from_parent)| *from_parent) {
                let parent_rev = hist
                    .git(
                        &["rev-parse", "-q", "--verify", &format!("{}^", commit.rev)],
                        None,
                        &[0, 1],
                    )
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).trim().to_string())
                    .filter(|s| !s.is_empty());
                match parent_rev.as_deref() {
                    Some(pr) => hist.tree(Some(pr)).unwrap_or_default(),
                    None => BTreeMap::new(),
                }
            } else {
                BTreeMap::new()
            };

            let item_shas: Vec<String> = specs.iter().map(|(_, s, _)| s.clone()).collect();
            let item_blobs = hist.blobs(&item_shas)?;

            let mut restored_map: BTreeMap<String, (Item, bool)> = BTreeMap::new();
            for (id, sha, from_parent) in specs {
                let bytes = item_blobs.get(&sha).ok_or_else(|| {
                    BnError::git(format!("missing item blob {sha} in history"))
                })?;
                let text = std::str::from_utf8(bytes)
                    .map_err(|_| BnError::invalid("historical item file is not valid UTF-8"))?;
                let parsed = parse_item(text, &id)?;
                restored_map.insert(id, (parsed, from_parent));
            }

            // Build combined post-restore map so parent & blocker links validate against
            // BOTH existing surviving items AND every item being restored together.
            let mut combined: BTreeMap<String, Item> = tx.items()?.clone();
            for (id, (item, _)) in &restored_map {
                combined.insert(id.clone(), item.clone());
            }

            // Clean dangling/cyclic parents and blockers across the restored set.
            let restored_ids: Vec<String> = restored_map.keys().cloned().collect();
            for id in &restored_ids {
                let post_snap = Snapshot::new(
                    combined.values().cloned().collect(),
                    config.clone(),
                    now,
                );
                let (item, _) = restored_map.get_mut(id).unwrap();
                if let Some(ref pid) = item.parent {
                    if pid == id
                        || !combined.contains_key(pid)
                        || item_has_parent_cycle(item, &post_snap)
                    {
                        item.parent = None;
                        if let Some(c) = combined.get_mut(id) {
                            c.parent = None;
                        }
                    }
                }
                item.blocked_by.retain(|bid| {
                    bid != id
                        && combined.get(bid).is_some_and(|b| b.repeat.is_none())
                        && !has_blocker_path(&post_snap, bid, id)
                });
                if let Some(c) = combined.get_mut(id) {
                    c.blocked_by = item.blocked_by.clone();
                }
            }

            let count = restored_map.len();
            let short_rev = &commit.rev[..7.min(commit.rev.len())];
            for (id, (mut item, from_parent)) in restored_map {
                let files_tree = if from_parent {
                    &parent_tree
                } else {
                    &commit_tree
                };
                restore_item_attachments(
                    tx,
                    &hist,
                    &id,
                    &mut item,
                    files_tree,
                    &head_tree,
                )?;
                item.updated = stamp(now);
                item.updated_by = actor.clone();
                tx.write_item(&item)?;
            }

            tx.set_summary(format!("Restored {count} item(s) from {short_rev}"));
            Ok(count)
        })?;
        Ok(count)
    }

    // --- Editor Round-trip (`as_text` / `replace_text`) ---

    /// Export either the plain description (`record_mode == false`) or full YAML record (`true`).
    pub fn as_text(&self, ref_str: &str, record_mode: bool) -> Result<String> {
        let item = self.get(ref_str)?;
        if record_mode {
            dump_item(&item)
        } else {
            Ok(item.body)
        }
    }

    /// Save edited text back to an item.
    ///
    /// - When `record_mode == false`: replaces `body` (explicitly allowing clearing to `""`),
    ///   rejecting concurrent edits to `body` with [`BnError::Conflict`].
    /// - When `record_mode == true`: performs a 3-way merge of YAML fields against `original`
    ///   so concurrent edits to untouched fields are preserved while conflicting edits raise
    ///   [`BnError::Conflict`].
    pub fn replace_text(
        &self,
        ref_str: &str,
        original: &str,
        edited: &str,
        record_mode: bool,
    ) -> Result<Item> {
        if !record_mode {
            let expected_before = clean_text(original);
            let cleaned_edited = clean_text(edited);
            if edited == original || cleaned_edited == expected_before {
                return self.get(ref_str);
            }
            let now = self.now();
            let actor = self.actor.clone();
            let mut store = self.lock_store()?;
            let config = store.config()?;

            let (item, _) = store.run_change(&actor, None, "edit", "tasks", |tx| {
                let snap = Snapshot::new(
                    tx.items()?.values().cloned().collect(),
                    config.clone(),
                    now,
                );
                let old = snap.resolve(ref_str, true)?.clone();
                if old.body != expected_before && old.body != cleaned_edited {
                    return Err(BnError::conflict(format!(
                        "the description of “{}” was also changed while you were editing",
                        old.title
                    )));
                }
                if old.body == cleaned_edited {
                    return Ok(old);
                }
                let mut new = old.clone();
                new.body = cleaned_edited.clone();
                new.updated = stamp(now);
                new.updated_by = actor.clone();
                let summary = describe_diff(&snap, &old, &new);
                tx.add_part(format!("{}: {summary}", old.title));
                tx.write_item(&new)?;
                Ok(new)
            })?;
            return Ok(item);
        }

        let now = self.now();
        let actor = self.actor.clone();
        let mut store = self.lock_store()?;
        let config = store.config()?;

        let (item, _) = store.run_change(&actor, None, "edit", "tasks", |tx| {
            let snap = Snapshot::new(
                tx.items()?.values().cloned().collect(),
                config.clone(),
                now,
            );
            let current = snap.resolve(ref_str, true)?.clone();
            let orig_item = parse_item(original, &current.id)?;
            let edit_item = parse_item(edited, &current.id)?;

            let mut merged = current.clone();

            macro_rules! merge_field {
                ($field:ident, $label:expr) => {
                    if edit_item.$field != orig_item.$field {
                        if current.$field != orig_item.$field && current.$field != edit_item.$field
                        {
                            return Err(BnError::conflict(format!(
                                "the {} of “{}” was also changed while you were editing",
                                $label, current.title
                            )));
                        }
                        merged.$field = edit_item.$field.clone();
                    }
                };
            }

            merge_field!(title, "title");
            merge_field!(item_type, "type");
            merge_field!(status, "status");
            merge_field!(parent, "parent");
            merge_field!(priority, "priority");
            merge_field!(focus, "focus");
            merge_field!(due, "due");
            merge_field!(start, "start");
            merge_field!(end, "end");
            merge_field!(repeat, "repeat");
            merge_field!(tags, "tags");
            merge_field!(color, "color");
            merge_field!(kb_ref, "ref");
            merge_field!(blocked_by, "blocked_by");
            merge_field!(order, "order");
            merge_field!(body, "description");

            // 3-way merge `extra` map per key.
            let mut all_extra_keys: HashSet<&String> = HashSet::new();
            all_extra_keys.extend(orig_item.extra.keys());
            all_extra_keys.extend(edit_item.extra.keys());
            for k in all_extra_keys {
                let ov = orig_item.extra.get(k);
                let ev = edit_item.extra.get(k);
                if ev != ov {
                    let cv = current.extra.get(k);
                    if cv != ov && cv != ev {
                        return Err(BnError::conflict(format!(
                            "extra field `{k}` of “{}” was also changed while you were editing",
                            current.title
                        )));
                    }
                    match ev {
                        Some(v) => {
                            merged.extra.insert(k.clone(), v.clone());
                        }
                        None => {
                            merged.extra.remove(k);
                        }
                    }
                }
            }

            merged.notes = merge_by_id(
                &orig_item.notes,
                &edit_item.notes,
                &current.notes,
                |n| n.id.as_str(),
            );
            merged.attachments = merge_by_id(
                &orig_item.attachments,
                &edit_item.attachments,
                &current.attachments,
                |a| a.id.as_str(),
            );

            // Validate merged record against config & invariants.
            validate_merged_item(&snap, &current, &mut merged, now, tx.store().home())?;

            if merged == current {
                return Ok(current);
            }

            // Delete local files for removed file attachments.
            let had_files: HashSet<&str> = current
                .attachments
                .iter()
                .filter(|a| a.kind == AttachmentKind::File)
                .map(|a| a.target.as_str())
                .collect();
            let has_files: HashSet<&str> = merged
                .attachments
                .iter()
                .filter(|a| a.kind == AttachmentKind::File)
                .map(|a| a.target.as_str())
                .collect();
            for gone in had_files.difference(&has_files) {
                tx.write_bytes(&format!("files/{}/{gone}", current.id), None, false)?;
            }

            merged.updated = stamp(now);
            merged.updated_by = actor.clone();
            let summary = describe_diff(&snap, &current, &merged);
            tx.add_part(format!("{}: {summary}", current.title));
            tx.write_item(&merged)?;
            Ok(merged)
        })?;
        Ok(item)
    }
}

// --- Internal helpers ---

fn create_item_in_tx(
    tx: &mut crate::tasks::store::ChangeTx<'_>,
    config: &Config,
    now: DateTime<Local>,
    actor: &str,
    params: AddParams,
) -> Result<Item> {
    let snap = Snapshot::new(
        tx.items()?.values().cloned().collect(),
        config.clone(),
        now,
    );

    // Load template layout if requested or configured on the type.
    let template_name = if params.no_template {
        None
    } else if let Some(ref t) = params.template {
        Some(t.clone())
    } else {
        let initial_type = params
            .item_type
            .as_deref()
            .unwrap_or(&config.default_type);
        config.get_type(initial_type).and_then(|s| s.template.clone())
    };

    let (tpl_fields, tpl_children) = match template_name {
        Some(ref name) => {
            let val = tx.store().template(name)?;
            extract_template_parts(&val)?
        }
        None => (TemplateFields::default(), Vec::new()),
    };

    let item_type = params
        .item_type
        .or(tpl_fields.item_type)
        .unwrap_or_else(|| config.default_type.clone());
    let spec = config.get_type(&item_type).ok_or_else(|| {
        BnError::invalid(format!(
            "there is no type “{item_type}”; use one of {}",
            config.type_names().join(", ")
        ))
    })?;

    let title = clean_line(&params.title);
    if title.is_empty() {
        return Err(BnError::invalid("the title is empty"));
    }

    let id = generate_unique_id(tx)?;

    // Resolve parent if provided.
    let parent = match params.parent.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(p) => Some(snap.place(p)?.id.clone()),
    };

    // Determine initial status.
    let status = resolve_status(
        spec,
        params.status.as_deref().or(tpl_fields.status.as_deref()),
        params.state,
    )?;

    let priority = params.priority.or(tpl_fields.priority).unwrap_or(Priority::Normal);
    let mut focus = params.focus.or(tpl_fields.focus).unwrap_or(false);

    let now_naive = now.naive_local();
    let today = now.date_naive();

    let mut due = parse_opt_date(params.due.as_deref().or(tpl_fields.due.as_deref()), now_naive)?;
    let mut start =
        parse_opt_date(params.start.as_deref().or(tpl_fields.start.as_deref()), now_naive)?;
    let raw_end = params
        .end
        .as_deref()
        .or(tpl_fields.end.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut end: Option<String> = None;

    // Repeat rule parsing + initial date fitting.
    let mut repeat_str: Option<String> = None;
    if let Some(raw_rep) = params
        .repeat
        .as_deref()
        .or(tpl_fields.repeat.as_deref())
        .filter(|s| !s.trim().is_empty())
    {
        let parsed = repeat::parse(raw_rep, now_naive)?;
        let rule = parsed.rule;
        let active_field = if start.is_some() || parsed.end.is_some() || spec.date == DateField::Start
        {
            DateField::Start
        } else {
            DateField::Due
        };
        if active_field == DateField::Start {
            if let Some(ref existing_s) = start {
                if let Some(ref ps) = parsed.start {
                    if ps.contains('T') && !existing_s.contains('T') {
                        let (ms, me) = dates::on_day(existing_s, ps, parsed.end.as_deref())?;
                        start = Some(ms);
                        if raw_end.is_none() && me.is_some() {
                            end = me;
                        }
                    }
                }
            } else {
                start = parsed.start.or_else(|| {
                    Some(rule.first(today).format("%Y-%m-%d").to_string())
                });
                if raw_end.is_none() {
                    end = parsed.end;
                }
            }
            let base_d = dates::day(start.as_deref().unwrap())?;
            repeat_str = Some(rule.pinned(base_d).to_string());
        } else {
            if let Some(ref existing_d) = due {
                if let Some(ref ps) = parsed.start {
                    if ps.contains('T') && !existing_d.contains('T') {
                        let (md, _) = dates::on_day(existing_d, ps, None)?;
                        due = Some(md);
                    }
                }
            } else {
                due = parsed.start.or_else(|| {
                    Some(rule.first(today).format("%Y-%m-%d").to_string())
                });
            }
            let base_d = dates::day(due.as_deref().unwrap())?;
            repeat_str = Some(rule.pinned(base_d).to_string());
        }
    }

    if let Some(eraw) = raw_end {
        let Some(st) = start.as_deref() else {
            return Err(BnError::invalid(
                "cannot set `end` without a `start` date",
            ));
        };
        end = Some(dates::parse_end(eraw, st, now_naive)?);
    }

    if end.is_some() && start.is_none() {
        return Err(BnError::invalid(
            "cannot set `end` without a `start` date",
        ));
    }
    if let (Some(s), Some(e)) = (&start, &end) {
        if dates::moment(e, true)? < dates::moment(s, false)? {
            return Err(BnError::invalid("end date cannot be before start date"));
        }
    }

    // Color validation + auto-assignment for top-level areas.
    let mut color = match params.color.as_deref().or(tpl_fields.color.as_deref()) {
        Some(c) if !c.trim().is_empty() => {
            let lower = clean_line(c).to_ascii_lowercase();
            if !is_valid_color(&lower) {
                return Err(BnError::invalid(format!(
                    "unknown colour “{c}”; use one of {}",
                    COLORS.join(", ")
                )));
            }
            Some(lower)
        }
        _ => None,
    };
    if parent.is_none() && color.is_none() && spec.role == Role::Group {
        let top_items = snap.children(None);
        let chosen = COLORS
            .iter()
            .copied()
            .min_by_key(|c| {
                top_items
                    .iter()
                    .filter(|i| i.color.as_deref() == Some(*c))
                    .count()
            })
            .unwrap_or("blue");
        color = Some(chosen.to_string());
    }

    // Tags, kb_ref, blocked_by, description, links, order, extra.
    let mut all_tags = tpl_fields.tags;
    all_tags.extend(params.tags);
    let tags = clean_tags_iter(all_tags.iter().map(String::as_str));

    let kb_ref = params
        .kb_ref
        .or(tpl_fields.kb_ref)
        .map(|r| clean_kb_ref(&r))
        .filter(|r| !r.is_empty());

    let mut blocked_by = Vec::new();
    for raw_b in params.blocked_by {
        let blocker = snap.resolve(&raw_b, true)?;
        if blocker.id == id {
            return Err(BnError::invalid("an item cannot block itself"));
        }
        if blocker.repeat.is_some() {
            return Err(BnError::invalid(format!(
                "repeating item “{}” cannot be a blocker",
                blocker.title
            )));
        }
        blocked_by.push(blocker.id.clone());
    }
    blocked_by = dedup_strings(blocked_by);

    let body = params
        .description
        .or(tpl_fields.body)
        .map(|b| clean_text(&b))
        .unwrap_or_default();

    let mut attachments = Vec::new();
    for raw_link in params.links {
        let checked = check_url(&raw_link)?;
        let title_str = URL_TITLE_RE
            .replace(&checked, "")
            .trim_end_matches('/')
            .to_string();
        attachments.push(Attachment {
            id: random_att_id(&attachments),
            kind: AttachmentKind::Link,
            title: if title_str.is_empty() {
                checked.clone()
            } else {
                title_str
            },
            target: checked,
            at: stamp(now),
            by: actor.to_string(),
        });
    }

    let order = match params.order.or(tpl_fields.order) {
        Some(o) => clean_number(o)?,
        None => {
            let max_order = snap
                .children(parent.as_deref())
                .iter()
                .map(|i| i.order)
                .filter(|o| o.is_finite())
                .fold(0.0_f64, f64::max);
            clean_number(max_order + 10.0)?
        }
    };

    let mut extra = tpl_fields.extra;
    extra.extend(params.extra);

    let initial_state = spec.state(&status);
    let closed = if initial_state.is_closed() {
        focus = false;
        Some(stamp(now))
    } else {
        None
    };

    let now_stamp = stamp(now);
    let item = Item {
        id: id.clone(),
        item_type: item_type.clone(),
        title: title.clone(),
        status,
        parent,
        priority,
        focus,
        due,
        start,
        end,
        repeat: repeat_str,
        tags,
        color,
        kb_ref,
        blocked_by,
        order,
        created: now_stamp.clone(),
        created_by: actor.to_string(),
        updated: now_stamp,
        updated_by: actor.to_string(),
        closed,
        extra,
        body,
        notes: Vec::new(),
        attachments,
    };

    tx.add_part(format!("Added {item_type}: {title}"));
    tx.write_item(&item)?;

    // Expand template children inside the exact same transaction.
    for child_val in tpl_children {
        add_template_child(tx, config, now, actor, &item.id, &child_val)?;
    }

    Ok(item)
}

fn add_template_child(
    tx: &mut crate::tasks::store::ChangeTx<'_>,
    config: &Config,
    now: DateTime<Local>,
    actor: &str,
    parent_id: &str,
    spec_val: &serde_yaml::Value,
) -> Result<()> {
    let (fields, children) = extract_template_parts(spec_val)?;
    let title = fields.title.unwrap_or_default();
    if clean_line(&title).is_empty() {
        return Err(BnError::invalid("template child is missing a title"));
    }
    let child_params = AddParams {
        title,
        item_type: fields.item_type,
        parent: Some(parent_id.to_string()),
        template: None,
        no_template: true,
        state: None,
        status: fields.status,
        priority: fields.priority,
        focus: fields.focus,
        due: fields.due,
        start: fields.start,
        end: fields.end,
        repeat: fields.repeat,
        tags: fields.tags,
        color: fields.color,
        kb_ref: fields.kb_ref,
        blocked_by: Vec::new(),
        description: fields.body,
        links: Vec::new(),
        order: fields.order,
        extra: fields.extra,
    };
    let created = create_item_in_tx(tx, config, now, actor, child_params)?;
    for sub in children {
        add_template_child(tx, config, now, actor, &created.id, &sub)?;
    }
    Ok(())
}

fn apply_update_patch(
    snap: &Snapshot,
    old: &Item,
    patch: &UpdatePatch,
    now: DateTime<Local>,
    actor: &str,
) -> Result<Item> {
    let cfg = snap.config();
    let now_naive = now.naive_local();
    let today = now.date_naive();
    let mut new = old.clone();

    if let Some(ref title) = patch.title {
        let cleaned = clean_line(title);
        if cleaned.is_empty() {
            return Err(BnError::invalid("the title is empty"));
        }
        new.title = cleaned;
    }

    let type_changed = if let Some(ref t) = patch.item_type {
        let lower = clean_line(t).to_ascii_lowercase();
        if cfg.get_type(&lower).is_none() {
            return Err(BnError::invalid(format!(
                "there is no type “{t}”; use one of {}",
                cfg.type_names().join(", ")
            )));
        }
        let changed = lower != new.item_type;
        new.item_type = lower;
        changed
    } else {
        false
    };

    let spec = cfg.type_or_fallback(&new.item_type);

    // Parent update (with cycle prevention).
    match &patch.parent {
        PatchField::Keep => {}
        PatchField::Clear => {
            new.parent = None;
        }
        PatchField::Set(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed == "/"
                || trimmed.eq_ignore_ascii_case("root")
                || trimmed.eq_ignore_ascii_case("none")
            {
                new.parent = None;
            } else {
                let target_parent = snap.place(trimmed)?;
                if target_parent.id == old.id
                    || snap
                        .ancestors(&target_parent.id)
                        .iter()
                        .any(|a| a.id == old.id)
                {
                    return Err(BnError::invalid(format!(
                        "“{}” cannot be moved inside itself",
                        old.title
                    )));
                }
                new.parent = Some(target_parent.id.clone());
            }
        }
    }

    // Status & state update.
    match (&patch.status, patch.state) {
        (PatchField::Set(s), _) => {
            new.status = resolve_status(&spec, Some(s.as_str()), None)?;
        }
        (PatchField::Clear, Some(st)) => {
            new.status = resolve_status(&spec, None, Some(st))?;
        }
        (PatchField::Clear, None) => {
            new.status = spec.default_status().to_string();
        }
        (PatchField::Keep, Some(st)) => {
            new.status = resolve_status(&spec, None, Some(st))?;
        }
        (PatchField::Keep, None) if type_changed => {
            let old_state = cfg.state(&old.item_type, &old.status);
            if !spec.has_status(&new.status) {
                new.status = spec
                    .status_for(old_state)
                    .unwrap_or_else(|| spec.default_status())
                    .to_string();
            }
        }
        (PatchField::Keep, None) => {}
    }

    if let Some(p) = patch.priority {
        new.priority = p;
    }
    if patch.focus_toggle {
        new.focus = !old.focus;
    } else if let Some(f) = patch.focus {
        new.focus = f;
    }

    // Convenience `when` field.
    let mut when_set_span = false;
    if let Some(ref w) = patch.when {
        let trimmed = w.trim();
        if trimmed.is_empty() {
            match snap.date_field(&new) {
                DateField::Due => {
                    new.due = None;
                }
                DateField::Start => {
                    new.start = None;
                    new.end = None;
                }
            }
        } else {
            let (s, e) = dates::parse_span(trimmed, now_naive)?;
            if e.is_some() {
                when_set_span = true;
                new.start = Some(s);
                new.end = e;
                new.due = None;
            } else {
                match spec.date {
                    DateField::Start => {
                        new.start = Some(s);
                        new.due = None;
                    }
                    DateField::Due => {
                        new.due = Some(s);
                        new.start = None;
                        new.end = None;
                    }
                }
            }
        }
    }

    // Explicit `due` and `start` patches.
    match &patch.due {
        PatchField::Keep => {}
        PatchField::Clear => new.due = None,
        PatchField::Set(s) => new.due = Some(dates::parse(s, now_naive)?),
    }
    match &patch.start {
        PatchField::Keep => {}
        PatchField::Clear => new.start = None,
        PatchField::Set(s) => new.start = Some(dates::parse(s, now_naive)?),
    }

    // Relative date shifts evaluated against the locked item's current dates.
    if let Some(ref ws) = patch.when_shift {
        let field = match spec.date {
            DateField::Due => {
                if new.due.is_some() {
                    DateField::Due
                } else if new.start.is_some() {
                    DateField::Start
                } else {
                    DateField::Due
                }
            }
            DateField::Start => {
                if new.start.is_some() {
                    DateField::Start
                } else if new.due.is_some() {
                    DateField::Due
                } else {
                    DateField::Start
                }
            }
        };
        match field {
            DateField::Due => {
                new.due = Some(dates::shift(new.due.as_deref(), ws, today)?);
            }
            DateField::Start => {
                new.start = Some(dates::shift(new.start.as_deref(), ws, today)?);
            }
        }
    }
    if let Some(ref ds) = patch.due_shift {
        new.due = Some(dates::shift(new.due.as_deref(), ds, today)?);
    }
    if let Some(ref ss) = patch.start_shift {
        new.start = Some(dates::shift(new.start.as_deref(), ss, today)?);
    }

    // Explicit `end` patch anchored to `new.start` (not wall-clock `now`).
    match &patch.end {
        PatchField::Keep => {}
        PatchField::Clear => new.end = None,
        PatchField::Set(s) => {
            let Some(st) = new.start.as_deref() else {
                return Err(BnError::invalid(
                    "cannot set `end` without a `start` date",
                ));
            };
            new.end = Some(dates::parse_end(s, st, now_naive)?);
        }
    }
    if let Some(ref es) = patch.end_shift {
        if new.start.is_none() {
            return Err(BnError::invalid(
                "cannot set `end` without a `start` date",
            ));
        }
        let base = new.end.as_deref().or(new.start.as_deref());
        new.end = Some(dates::shift(base, es, today)?);
    }

    // If `start` shifted (including via single-date `when=`) and `end` was not explicitly
    // replaced, preserve duration via `dates::follow`.
    if !when_set_span
        && patch.end.is_keep()
        && patch.end_shift.is_none()
        && new.start != old.start
        && old.start.is_some()
        && old.end.is_some()
    {
        match new.start.as_deref() {
            Some(ns) => {
                new.end = dates::follow(
                    old.start.as_deref().unwrap(),
                    old.end.as_deref().unwrap(),
                    ns,
                )?;
            }
            None => {
                new.end = None;
            }
        }
    }

    // Repeat update + fitting (including applying explicit repeat times onto existing schedules).
    match &patch.repeat {
        PatchField::Keep => {}
        PatchField::Clear => new.repeat = None,
        PatchField::Set(raw_rep) => {
            if raw_rep.trim().is_empty() {
                new.repeat = None;
            } else {
                if let Some(dep) = snap
                    .items()
                    .iter()
                    .find(|i| i.id != old.id && i.blocked_by.contains(&old.id))
                {
                    return Err(BnError::invalid(format!(
                        "“{}” blocks “{}”, so it cannot repeat",
                        old.title, dep.title
                    )));
                }
                let parsed = repeat::parse(raw_rep, now_naive)?;
                let rule = parsed.rule;
                let has_date = new.due.is_some() || new.start.is_some();
                if !has_date {
                    let init_start = parsed
                        .start
                        .unwrap_or_else(|| rule.first(today).format("%Y-%m-%d").to_string());
                    if parsed.end.is_some() || spec.date == DateField::Start {
                        new.start = Some(init_start);
                        new.end = parsed.end;
                    } else {
                        new.due = Some(init_start);
                    }
                } else if let Some(ref ps) = parsed.start {
                    // Apply explicit repeat times (e.g. `every wed 2pm-3pm`) onto the existing schedule.
                    if ps.contains('T') {
                        let anchor_str = new
                            .start
                            .as_deref()
                            .or(new.due.as_deref())
                            .unwrap()
                            .to_string();
                        let anchor_day = dates::day(&anchor_str)?;
                        let day_str = anchor_day.format("%Y-%m-%d").to_string();
                        let (moved_s, moved_e) =
                            dates::on_day(&day_str, ps, parsed.end.as_deref())?;
                        if parsed.end.is_some()
                            || new.start.is_some()
                            || spec.date == DateField::Start
                        {
                            let prev_start = new.start.clone();
                            let prev_end = new.end.clone();
                            new.start = Some(moved_s.clone());
                            if parsed.end.is_some() {
                                new.end = moved_e;
                            } else if let (Some(ps_old), Some(pe_old)) =
                                (prev_start.as_deref(), prev_end.as_deref())
                            {
                                new.end = dates::follow(ps_old, pe_old, &moved_s)?;
                            }
                            if parsed.end.is_some() && old.start.is_none() {
                                new.due = None;
                            }
                        } else {
                            new.due = Some(moved_s);
                        }
                    }
                }
                let anchor_str = new
                    .start
                    .as_deref()
                    .or(new.due.as_deref())
                    .unwrap();
                let anchor_day = dates::day(anchor_str)?;
                new.repeat = Some(rule.pinned(anchor_day).to_string());
            }
        }
    }

    // Clear repeat if all dates were removed.
    if new.repeat.is_some() && new.due.is_none() && new.start.is_none() {
        new.repeat = None;
    }

    // Reject orphan `end` without `start`, and reject `end < start`.
    if new.end.is_some() && new.start.is_none() {
        return Err(BnError::invalid(
            "cannot set `end` without a `start` date",
        ));
    }
    if let (Some(s), Some(e)) = (&new.start, &new.end) {
        if dates::moment(e, true)? < dates::moment(s, false)? {
            return Err(BnError::invalid("end date cannot be before start date"));
        }
    }

    // Tags.
    if let Some(ref replace_tags) = patch.tags {
        new.tags = clean_tags_iter(replace_tags.iter().map(String::as_str));
    }
    if !patch.add_tags.is_empty() {
        let mut combined = new.tags.clone();
        combined.extend(patch.add_tags.iter().cloned());
        new.tags = clean_tags_iter(combined.iter().map(String::as_str));
    }
    if !patch.remove_tags.is_empty() {
        let to_remove: HashSet<String> =
            clean_tags_iter(patch.remove_tags.iter().map(String::as_str))
                .into_iter()
                .collect();
        new.tags.retain(|t| !to_remove.contains(t));
    }

    // Color.
    match &patch.color {
        PatchField::Keep => {}
        PatchField::Clear => new.color = None,
        PatchField::Set(c) => {
            let lower = clean_line(c).to_ascii_lowercase();
            if lower.is_empty() {
                new.color = None;
            } else if !is_valid_color(&lower) {
                return Err(BnError::invalid(format!(
                    "unknown colour “{c}”; use one of {}",
                    COLORS.join(", ")
                )));
            } else {
                new.color = Some(lower);
            }
        }
    }

    // KB ref.
    match &patch.kb_ref {
        PatchField::Keep => {}
        PatchField::Clear => new.kb_ref = None,
        PatchField::Set(r) => {
            let cleaned = clean_kb_ref(r);
            new.kb_ref = if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            };
        }
    }

    // Blocked_by (with centralized repeating-blocker and direct/transitive cycle validation).
    let mut blockers_touched = false;
    if let Some(ref replace_blockers) = patch.blocked_by {
        blockers_touched = true;
        let mut resolved = Vec::new();
        for raw in replace_blockers {
            let b = snap.resolve(raw, true)?;
            resolved.push(b.id.clone());
        }
        new.blocked_by = dedup_strings(resolved);
    }
    if !patch.add_blocked_by.is_empty() {
        blockers_touched = true;
        let mut combined = new.blocked_by.clone();
        for raw in &patch.add_blocked_by {
            let b = snap.resolve(raw, true)?;
            combined.push(b.id.clone());
        }
        new.blocked_by = dedup_strings(combined);
    }
    if !patch.remove_blocked_by.is_empty() {
        let mut remove_ids: HashSet<String> = HashSet::new();
        for raw in &patch.remove_blocked_by {
            // Allow removing by raw ID even if the target was deleted (fixes v1 sharp edge!).
            remove_ids.insert(raw.trim().to_string());
            if let Ok(b) = snap.resolve(raw, true) {
                remove_ids.insert(b.id.clone());
            }
        }
        new.blocked_by.retain(|bid| !remove_ids.contains(bid));
    }
    if blockers_touched {
        validate_blocker_ids(snap, &old.id, &new.blocked_by)?;
    }

    // Description (`body`).
    match &patch.description {
        PatchField::Keep => {}
        PatchField::Clear => new.body = String::new(),
        PatchField::Set(d) => new.body = clean_text(d),
    }

    // Order.
    match patch.order {
        PatchField::Keep => {}
        PatchField::Clear => new.order = 0.0,
        PatchField::Set(o) => new.order = clean_number(o)?,
    }

    // Extra fields.
    for (k, v) in &patch.extra_set {
        new.extra.insert(k.clone(), v.clone());
    }
    for k in &patch.extra_remove {
        new.extra.remove(k);
    }

    // Handle closed / focus state transitions.
    let was_closed = cfg.state(&old.item_type, &old.status).is_closed();
    let is_closed = spec.state(&new.status).is_closed();
    if is_closed {
        if !(was_closed && old.closed.is_some()) {
            new.closed = Some(stamp(now));
        }
        new.focus = false;
    } else if was_closed {
        new.closed = None;
    }

    if new != *old {
        new.updated = stamp(now);
        new.updated_by = actor.to_string();
    }

    Ok(new)
}

fn reopen_children_for_next_round(
    tx: &mut crate::tasks::store::ChangeTx<'_>,
    snap: &Snapshot,
    parent: &Item,
    old_day: NaiveDate,
    new_day: NaiveDate,
    now: DateTime<Local>,
    actor: &str,
) -> Result<()> {
    let shift_days = (new_day - old_day).num_days();
    let shift_date = |opt: &Option<String>| -> Option<String> {
        opt.as_deref().map(|s| {
            if let Ok(d) = dates::day(s) {
                let moved = d + TimeDelta::days(shift_days);
                let target = moved.format("%Y-%m-%d").to_string();
                dates::on_day(&target, s, None)
                    .map(|(shifted, _)| shifted)
                    .unwrap_or(target)
            } else {
                s.to_string()
            }
        })
    };

    for desc in snap.descendants(&parent.id) {
        if desc.repeat.is_some() {
            continue;
        }
        let kind = snap.effective_type(desc);
        if kind.state(&desc.status) == State::Dropped {
            continue;
        }
        let under_dropped_subcontainer = snap
            .ancestors(&desc.id)
            .into_iter()
            .skip_while(|a| a.id != parent.id)
            .skip(1)
            .any(|a| snap.effective_type(a).state(&a.status) == State::Dropped);
        if under_dropped_subcontainer {
            continue;
        }
        let mut updated = desc.clone();
        updated.due = shift_date(&desc.due);
        updated.start = shift_date(&desc.start);
        updated.end = shift_date(&desc.end);
        if kind.state(&desc.status) == State::Done {
            updated.status = kind.default_status().to_string();
            updated.closed = None;
        }
        if updated != *desc {
            updated.updated = stamp(now);
            updated.updated_by = actor.to_string();
            tx.write_item(&updated)?;
        }
    }
    Ok(())
}

fn resolve_status(spec: &TypeSpec, status: Option<&str>, state: Option<State>) -> Result<String> {
    if let Some(raw) = status {
        let cleaned = clean_line(raw);
        if cleaned.is_empty() {
            return Ok(spec.default_status().to_string());
        }
        if let Some(named) = spec.status_named(&cleaned) {
            return Ok(named.to_string());
        }
        if let Some(st) = State::parse(&cleaned) {
            if let Some(found) = spec.status_for(st) {
                return Ok(found.to_string());
            }
        }
        let valid: Vec<&str> = spec.statuses.iter().map(|(s, _)| s.as_str()).collect();
        return Err(BnError::invalid(format!(
            "“{cleaned}” is not a status of type `{}`; use one of {}",
            spec.name,
            valid.join(", ")
        )));
    }
    if let Some(st) = state {
        if let Some(found) = spec.status_for(st) {
            return Ok(found.to_string());
        }
        return Err(BnError::invalid(format!(
            "type `{}` has no status for state `{st}`",
            spec.name
        )));
    }
    Ok(spec.default_status().to_string())
}

fn parse_opt_date(raw: Option<&str>, now: chrono::NaiveDateTime) -> Result<Option<String>> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(s) => Ok(Some(dates::parse(s, now)?)),
    }
}

fn generate_unique_id(tx: &mut crate::tasks::store::ChangeTx<'_>) -> Result<String> {
    let mut rng = rand::thread_rng();
    let items_dir = tx.store().home().join("items");
    let existing = tx.items()?;
    for _ in 0..1000 {
        // 8 lowercase hex characters starting with a-f so YAML never misreads it as a number.
        let lead = 0xau32 + (rng.next_u32() % 6);
        let rest = rng.next_u32() & 0x0fff_ffff;
        let candidate = format!("{lead:x}{rest:07x}");
        if !existing.contains_key(&candidate)
            && !items_dir.join(format!("{candidate}.yaml")).exists()
        {
            return Ok(candidate);
        }
    }
    Err(BnError::io("could not generate a unique item id"))
}

fn random_short_id(notes: &[Note]) -> String {
    let existing: HashSet<&str> = notes.iter().map(|n| n.id.as_str()).collect();
    let mut rng = rand::thread_rng();
    loop {
        let cand = format!("n{:06x}", rng.next_u32() & 0x00ff_ffff);
        if !existing.contains(cand.as_str()) {
            return cand;
        }
    }
}

fn random_att_id(atts: &[Attachment]) -> String {
    let existing: HashSet<&str> = atts.iter().map(|a| a.id.as_str()).collect();
    let mut rng = rand::thread_rng();
    loop {
        let cand = format!("a{:06x}", rng.next_u32() & 0x00ff_ffff);
        if !existing.contains(cand.as_str()) {
            return cand;
        }
    }
}

fn free_attachment_name(home: &Path, item_id: &str, raw_name: &str) -> String {
    let base = Path::new(raw_name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let nfc: String = base.nfc().collect();
    let sanitized = SAFE_FILENAME_RE
        .replace_all(&nfc, "-")
        .trim_matches(|c: char| c == ' ' || c == '.')
        .to_string();
    let fallback = if sanitized.is_empty() {
        "file".to_string()
    } else {
        sanitized
    };

    let p = Path::new(&fallback);
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let ext = p
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();

    let dir = home.join("files").join(item_id);
    let mut candidate = format!("{stem}{ext}");
    let mut count = 1usize;
    while dir.join(&candidate).exists() {
        count += 1;
        candidate = format!("{stem}-{count}{ext}");
    }
    candidate
}

fn item_has_parent_cycle(item: &Item, snap: &Snapshot) -> bool {
    let mut visited = HashSet::new();
    let mut cur = item.parent.as_deref();
    while let Some(pid) = cur {
        if pid == item.id.as_str() {
            return true;
        }
        if !visited.insert(pid) {
            // Reached a cycle among ancestors that does not include `item.id`.
            return false;
        }
        cur = snap.get(pid).and_then(|p| p.parent.as_deref());
    }
    false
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

fn item_has_blocker_cycle(item: &Item, snap: &Snapshot) -> bool {
    item.blocked_by
        .iter()
        .any(|bid| bid == &item.id || has_blocker_path(snap, bid, &item.id))
}

fn validate_blocker_ids(snap: &Snapshot, item_id: &str, blocker_ids: &[String]) -> Result<()> {
    for bid in blocker_ids {
        if bid == item_id {
            return Err(BnError::invalid("an item cannot block itself"));
        }
        let Some(blocker) = snap.get(bid) else {
            return Err(BnError::invalid(format!(
                "`blocked_by` references unknown item “{bid}”"
            )));
        };
        if blocker.repeat.is_some() {
            return Err(BnError::invalid(format!(
                "repeating item “{}” cannot be a blocker",
                blocker.title
            )));
        }
        if has_blocker_path(snap, &blocker.id, item_id) {
            return Err(BnError::invalid(format!(
                "blocker cycle: “{}” already depends on this item",
                blocker.title
            )));
        }
    }
    Ok(())
}

fn resolve_restore_target_id(
    id: &str,
    rev: Option<&str>,
    snap: &Snapshot,
    hist: &History,
) -> Result<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Err(BnError::invalid("item reference cannot be empty"));
    }

    // 1. Exact ID on disk.
    if snap.get(trimmed).is_some() {
        return Ok(trimmed.to_string());
    }

    // 2. Strict match against current items (exact title / path / slug).
    match snap.resolve(trimmed, false) {
        Ok(item) => return Ok(item.id.clone()),
        Err(err @ BnError::Ambiguous { .. }) => return Err(err),
        Err(_) => {}
    }

    // 3. Scan historical deleted/missing `items/*.yaml` blobs for exact folded title match.
    let query_folded = fold(trimmed);
    let commits = hist.log(Some(&["items".to_string()]), None, None, None)?;
    let mut missing_candidates: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for c in &commits {
        for (path, (before, after)) in &c.paths {
            let Some(item_id) = item_id_from_path(path) else {
                continue;
            };
            if snap.get(item_id).is_some() {
                continue;
            }
            let entry = missing_candidates.entry(item_id.to_string()).or_default();
            if entry.len() >= 16 {
                continue;
            }
            if let Some(asha) = after {
                if !entry.iter().any(|(s, _)| s == asha) {
                    entry.push((asha.clone(), c.at.clone()));
                }
            }
            if let Some(bsha) = before {
                if entry.len() < 16 && !entry.iter().any(|(s, _)| s == bsha) {
                    entry.push((bsha.clone(), c.at.clone()));
                }
            }
        }
    }

    if !missing_candidates.is_empty() {
        let all_shas: Vec<String> = missing_candidates
            .values()
            .flat_map(|v| v.iter().map(|(s, _)| s.clone()))
            .collect();
        let blobs = hist.blobs(&all_shas)?;
        let mut matches: Vec<(Item, String)> = Vec::new();
        for (item_id, shas) in &missing_candidates {
            for (sha, at) in shas {
                if let Some(bytes) = blobs.get(sha) {
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        if let Ok(parsed) = parse_item(text, item_id) {
                            if fold(&parsed.title) == query_folded {
                                matches.push((parsed, at.clone()));
                            }
                            break;
                        }
                    }
                }
            }
        }
        if matches.len() == 1 {
            return Ok(matches[0].0.id.clone());
        }
        if matches.len() > 1 {
            let candidates: Vec<Candidate> = matches
                .into_iter()
                .map(|(item, at)| {
                    let day_label = dates::day(&at)
                        .map(|d| d.to_string())
                        .unwrap_or_else(|_| at);
                    Candidate {
                        mention: format!("@{}", item.id),
                        id: item.id,
                        item_type: item.item_type,
                        title: item.title,
                        status: format!("deleted {day_label}"),
                        path: Vec::new(),
                    }
                })
                .collect();
            return Err(BnError::ambiguous(
                format!(
                    "“{trimmed}” matches {} deleted items; specify an id",
                    candidates.len()
                ),
                candidates,
            ));
        }
    }

    // 3b. When an explicit `--rev` is given, also check titles at that revision
    // (handles restoring an item by its former title before a later rename).
    if let Some(r) = rev {
        let resolved = hist.resolve(r)?;
        let tree = hist.tree(Some(&resolved))?;
        if is_valid_id(trimmed) && tree.contains_key(&format!("items/{trimmed}.yaml")) {
            return Ok(trimmed.to_string());
        }
        let mut rev_items: Vec<(String, String)> = Vec::new();
        for (p, sha) in &tree {
            if let Some(item_id) = item_id_from_path(p) {
                rev_items.push((item_id.to_string(), sha.clone()));
            }
        }
        let shas: Vec<String> = rev_items.iter().map(|(_, s)| s.clone()).collect();
        let blobs = hist.blobs(&shas)?;
        let mut rev_matches: Vec<Item> = Vec::new();
        for (item_id, sha) in rev_items {
            if let Some(bytes) = blobs.get(&sha) {
                if let Ok(text) = std::str::from_utf8(bytes) {
                    if let Ok(parsed) = parse_item(text, &item_id) {
                        if fold(&parsed.title) == query_folded {
                            rev_matches.push(parsed);
                        }
                    }
                }
            }
        }
        if rev_matches.len() == 1 {
            return Ok(rev_matches[0].id.clone());
        }
        if rev_matches.len() > 1 {
            let candidates: Vec<Candidate> = rev_matches
                .into_iter()
                .map(|item| Candidate {
                    mention: format!("@{}", item.id),
                    id: item.id,
                    item_type: item.item_type,
                    title: item.title,
                    status: item.status,
                    path: Vec::new(),
                })
                .collect();
            return Err(BnError::ambiguous(
                format!(
                    "“{trimmed}” matches {} items at {r}; specify an id",
                    candidates.len()
                ),
                candidates,
            ));
        }
    }

    // 4. Fallback to raw valid item ID (e.g. a deleted or hand-corrupted ID).
    if is_valid_id(trimmed) {
        return Ok(trimmed.to_string());
    }

    Err(BnError::not_found(format!(
        "no item has the id or full title “{trimmed}”"
    )))
}

fn restore_item_attachments(
    tx: &mut crate::tasks::store::ChangeTx<'_>,
    hist: &History,
    target_id: &str,
    restored: &mut Item,
    files_tree: &BTreeMap<String, String>,
    head_tree: &BTreeMap<String, String>,
) -> Result<()> {
    let files_prefix = format!("files/{target_id}/");
    let mut shas_to_fetch: Vec<String> = Vec::new();
    for att in &restored.attachments {
        if att.kind == AttachmentKind::File {
            let rel_file = format!("{files_prefix}{}", att.target);
            if let Some(fsha) = files_tree.get(&rel_file) {
                shas_to_fetch.push(fsha.clone());
            }
        }
    }
    let blobs = hist.blobs(&shas_to_fetch)?;

    for att in &mut restored.attachments {
        if att.kind == AttachmentKind::File {
            let rel_file = format!("{files_prefix}{}", att.target);
            if let Some(fsha) = files_tree.get(&rel_file) {
                if let Some(fbytes) = blobs.get(fsha) {
                    let disk_path = tx.store().home().join(&rel_file);
                    if disk_path.is_file() {
                        if fs::read(&disk_path).ok().as_deref() != Some(fbytes.as_slice()) {
                            if head_tree.contains_key(&rel_file) {
                                // Tracked file in git: safely restore historical bytes in place.
                                tx.write_bytes(&rel_file, Some(fbytes), false)?;
                            } else {
                                // Untracked local file: preserve it by allocating a free name.
                                let new_name = free_attachment_name(
                                    tx.store().home(),
                                    target_id,
                                    &att.target,
                                );
                                tx.write_bytes(
                                    &format!("{files_prefix}{new_name}"),
                                    Some(fbytes),
                                    false,
                                )?;
                                att.target = new_name;
                            }
                        }
                    } else {
                        tx.write_bytes(&rel_file, Some(fbytes), false)?;
                    }
                }
            }
        }
    }

    // Remove tracked `files/<id>/*` blobs from HEAD that are no longer referenced
    // by the restored item's attachments.
    let referenced: HashSet<&str> = restored
        .attachments
        .iter()
        .filter(|a| a.kind == AttachmentKind::File)
        .map(|a| a.target.as_str())
        .collect();
    for path in head_tree.keys() {
        if let Some(fname) = path.strip_prefix(&files_prefix) {
            if !referenced.contains(fname) {
                tx.write_bytes(path, None, false)?;
            }
        }
    }

    Ok(())
}

fn is_tasks_path(path: &str) -> bool {
    path == "config.yaml"
        || path.starts_with("items/")
        || path.starts_with("files/")
        || path.starts_with("templates/")
}

fn item_id_from_path(path: &str) -> Option<&str> {
    path.strip_prefix("items/")?.strip_suffix(".yaml")
}

fn find_last_undoable_tasks_commit(hist: &History) -> Result<Commit> {
    let commits = hist.log(None, None, None, None)?;
    find_last_undoable_commit(&commits, "tasks")
        .cloned()
        .ok_or_else(|| BnError::invalid("there is nothing left to undo"))
}

fn merge_by_id<T: Clone + PartialEq>(
    orig: &[T],
    edited: &[T],
    current: &[T],
    id_of: impl Fn(&T) -> &str,
) -> Vec<T> {
    let before: BTreeMap<&str, &T> = orig.iter().map(|r| (id_of(r), r)).collect();
    let after: BTreeMap<&str, &T> = edited.iter().map(|r| (id_of(r), r)).collect();

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for cur in current {
        let cid = id_of(cur);
        if let Some(&after_rec) = after.get(cid) {
            let chosen = if before.get(cid).copied() != Some(after_rec) {
                after_rec.clone()
            } else {
                cur.clone()
            };
            seen.insert(cid.to_string());
            out.push(chosen);
        } else if !before.contains_key(cid) {
            // Added concurrently while editing -> preserve!
            seen.insert(cid.to_string());
            out.push(cur.clone());
        }
        // Else: existed in `orig` and removed in `edited` -> omit.
    }

    for rec in edited {
        let rid = id_of(rec);
        if !before.contains_key(rid) && seen.insert(rid.to_string()) {
            out.push(rec.clone());
        }
    }

    out
}

fn validate_merged_item(
    snap: &Snapshot,
    current: &Item,
    merged: &mut Item,
    now: DateTime<Local>,
    home: &Path,
) -> Result<()> {
    let cfg = snap.config();
    let now_naive = now.naive_local();

    let spec = cfg.get_type(&merged.item_type).ok_or_else(|| {
        BnError::invalid(format!(
            "there is no type “{}” in config.yaml",
            merged.item_type
        ))
    })?;
    merged.status = resolve_status(spec, Some(&merged.status), None)?;

    if let Some(ref pid) = merged.parent {
        let p = snap.get(pid).ok_or_else(|| {
            BnError::invalid(format!("parent “{pid}” does not exist"))
        })?;
        if p.id == current.id || snap.ancestors(&p.id).iter().any(|a| a.id == current.id) {
            return Err(BnError::invalid("an item cannot be placed inside itself"));
        }
    }

    if let Some(ref c) = merged.color {
        if !is_valid_color(c) {
            return Err(BnError::invalid(format!("unknown colour “{c}”")));
        }
    }

    if let Some(ref d) = merged.due {
        merged.due = Some(dates::check(d)?);
    }
    if let Some(ref s) = merged.start {
        merged.start = Some(dates::check(s)?);
    }
    if let Some(ref e) = merged.end {
        merged.end = Some(dates::check(e)?);
    }
    if merged.end.is_some() && merged.start.is_none() {
        return Err(BnError::invalid("cannot set `end` without a `start` date"));
    }
    if let (Some(s), Some(e)) = (&merged.start, &merged.end) {
        if dates::moment(e, true)? < dates::moment(s, false)? {
            return Err(BnError::invalid("end date cannot be before start date"));
        }
    }

    if let Some(ref rep) = merged.repeat {
        if merged.due.is_none() && merged.start.is_none() {
            return Err(BnError::invalid(
                "a repeating item needs a `due` or `start` date",
            ));
        }
        if let Some(dep) = snap
            .items()
            .iter()
            .find(|i| i.id != current.id && i.blocked_by.contains(&current.id))
        {
            return Err(BnError::invalid(format!(
                "“{}” blocks “{}”, so it cannot repeat",
                merged.title, dep.title
            )));
        }
        merged.repeat = Some(repeat::check(rep, now_naive)?);
    }

    validate_blocker_ids(snap, &current.id, &merged.blocked_by)?;

    // Enforce closed / focus lifecycle transitions consistently with `apply_update_patch`.
    let was_closed = cfg.state(&current.item_type, &current.status).is_closed();
    let is_closed = spec.state(&merged.status).is_closed();
    if is_closed {
        if !(was_closed && merged.closed.is_some()) {
            merged.closed = Some(stamp(now));
        }
        merged.focus = false;
    } else if was_closed {
        merged.closed = None;
    }

    // Verify any newly referenced file attachments exist on disk.
    let had_files: HashSet<&str> = current
        .attachments
        .iter()
        .filter(|a| a.kind == AttachmentKind::File)
        .map(|a| a.target.as_str())
        .collect();
    for att in &merged.attachments {
        if att.kind == AttachmentKind::File && !had_files.contains(att.target.as_str()) {
            let p = home.join("files").join(&current.id).join(&att.target);
            if !p.is_file() {
                return Err(BnError::not_found(format!(
                    "there is no attached file “{}”",
                    att.target
                )));
            }
        }
    }

    Ok(())
}

fn describe_diff(snap: &Snapshot, old: &Item, new: &Item) -> String {
    let mut parts = Vec::new();
    if old.title != new.title {
        parts.push(format!("renamed to {}", new.title));
    }
    if old.item_type != new.item_type {
        parts.push(format!("type {} → {}", old.item_type, new.item_type));
    }
    if old.status != new.status {
        parts.push(format!("status {} → {}", old.status, new.status));
    }
    if old.parent != new.parent {
        let dest = new
            .parent
            .as_deref()
            .and_then(|pid| snap.get(pid).map(|p| p.title.as_str()))
            .unwrap_or("top level");
        parts.push(format!("moved to {dest}"));
    }
    if old.priority != new.priority {
        parts.push(format!("priority {} → {}", old.priority, new.priority));
    }
    if old.focus != new.focus {
        parts.push(if new.focus { "focused" } else { "unfocused" }.into());
    }
    if old.due != new.due {
        parts.push(match new.due.as_deref() {
            Some(d) => format!("due {}", dates::humanize(d, snap.today())),
            None => "due removed".into(),
        });
    }
    if old.start != new.start {
        parts.push(match new.start.as_deref() {
            Some(s) => format!("start {}", dates::humanize(s, snap.today())),
            None => "start removed".into(),
        });
    }
    if old.end != new.end {
        parts.push(match new.end.as_deref() {
            Some(e) => format!("end {}", dates::humanize(e, snap.today())),
            None => "end removed".into(),
        });
    }
    if old.repeat != new.repeat {
        parts.push(match new.repeat.as_deref() {
            Some(r) => format!("repeats {r}"),
            None => "repeat removed".into(),
        });
    }
    if old.tags != new.tags {
        parts.push("tags updated".into());
    }
    if old.kb_ref != new.kb_ref {
        parts.push("ref updated".into());
    }
    if old.blocked_by != new.blocked_by {
        parts.push("dependencies updated".into());
    }
    if old.body != new.body {
        parts.push("description edited".into());
    }
    if old.notes != new.notes {
        parts.push("log edited".into());
    }
    if old.attachments != new.attachments {
        parts.push("attachments edited".into());
    }
    if parts.is_empty() {
        "updated".to_string()
    } else {
        parts.join(", ")
    }
}

#[derive(Debug, Default)]
struct TemplateFields {
    title: Option<String>,
    item_type: Option<String>,
    status: Option<String>,
    priority: Option<Priority>,
    focus: Option<bool>,
    due: Option<String>,
    start: Option<String>,
    end: Option<String>,
    repeat: Option<String>,
    tags: Vec<String>,
    color: Option<String>,
    kb_ref: Option<String>,
    body: Option<String>,
    order: Option<f64>,
    extra: BTreeMap<String, serde_json::Value>,
}

fn extract_template_parts(
    val: &serde_yaml::Value,
) -> Result<(TemplateFields, Vec<serde_yaml::Value>)> {
    if let Some(s) = val.as_str() {
        return Ok((
            TemplateFields {
                title: Some(s.to_string()),
                ..Default::default()
            },
            Vec::new(),
        ));
    }
    let map = val
        .as_mapping()
        .ok_or_else(|| BnError::invalid("template entry must be a mapping or title string"))?;

    let mut fields = TemplateFields::default();
    let mut children = Vec::new();

    for (k, v) in map {
        let key = k
            .as_str()
            .ok_or_else(|| BnError::invalid("template field keys must be strings"))?;
        match key {
            "title" => fields.title = v.as_str().map(str::to_string),
            "type" => fields.item_type = v.as_str().map(str::to_string),
            "status" => fields.status = v.as_str().map(str::to_string),
            "priority" => {
                if let Some(s) = v.as_str() {
                    fields.priority = Some(Priority::parse(s)?);
                }
            }
            "focus" => fields.focus = v.as_bool(),
            "due" => fields.due = v.as_str().map(str::to_string),
            "start" => fields.start = v.as_str().map(str::to_string),
            "end" => fields.end = v.as_str().map(str::to_string),
            "repeat" => fields.repeat = v.as_str().map(str::to_string),
            "color" => fields.color = v.as_str().map(str::to_string),
            "ref" => fields.kb_ref = v.as_str().map(str::to_string),
            "body" | "description" => fields.body = v.as_str().map(str::to_string),
            "order" => fields.order = v.as_f64(),
            "tags" => {
                if let Some(seq) = v.as_sequence() {
                    for elem in seq {
                        if let Some(s) = elem.as_str() {
                            fields.tags.push(s.to_string());
                        }
                    }
                } else if let Some(s) = v.as_str() {
                    fields.tags.push(s.to_string());
                }
            }
            "extra" => {
                if let Some(em) = v.as_mapping() {
                    for (ek, ev) in em {
                        if let Some(eks) = ek.as_str() {
                            if let Ok(jv) = serde_json::to_value(ev) {
                                fields.extra.insert(eks.to_string(), jv);
                            }
                        }
                    }
                }
            }
            "children" => match v {
                serde_yaml::Value::Sequence(seq) => children.extend(seq.iter().cloned()),
                serde_yaml::Value::Null => {}
                other => children.push(other.clone()),
            },
            other => {
                return Err(BnError::invalid(format!(
                    "template contains unknown field “{other}”"
                )));
            }
        }
    }

    Ok((fields, children))
}

fn validate_template_value(val: &serde_yaml::Value, config: &Config) -> Result<()> {
    let (fields, children) = extract_template_parts(val)?;
    if let Some(ref t) = fields.item_type {
        if config.get_type(t).is_none() {
            return Err(BnError::invalid(format!(
                "template uses unknown type `{t}`"
            )));
        }
    }
    for child in &children {
        let (cf, _) = extract_template_parts(child)?;
        if cf.title.as_deref().map(clean_line).unwrap_or_default().is_empty() {
            return Err(BnError::invalid("template child has no title"));
        }
        validate_template_value(child, config)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use tempfile::TempDir;

    use super::*;
    use crate::tasks::history::FileContent;

    fn fixed_clock(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> Clock {
        let dt = Local.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap();
        Arc::new(move || dt)
    }

    fn temp_nb() -> (TempDir, Notebook) {
        let dir = TempDir::new().unwrap();
        let nb = Notebook::create(dir.path(), Some("alice".into()))
            .unwrap()
            .with_clock(fixed_clock(2026, 12, 31, 10, 0));
        (dir, nb)
    }

    #[test]
    fn create_add_capture_and_template_expansion() {
        let (_dir, nb) = temp_nb();
        let area = nb
            .add(AddParams {
                title: "Research".into(),
                item_type: Some("area".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(area.id.len(), 8);
        assert!(area.color.is_some()); // Auto-assigned area color.

        let opp = nb
            .capture("Harbor forecast @research /opportunity [[harbor/plan]]", None)
            .unwrap();
        assert_eq!(opp.item_type, "project");
        assert_eq!(opp.parent.as_deref(), Some(area.id.as_str()));
        assert_eq!(opp.kb_ref.as_deref(), Some("harbor/plan"));

        let snap = nb.snapshot().unwrap();
        // Opportunity template creates 5 children atomically.
        assert_eq!(snap.children(Some(&opp.id)).len(), 5);
        assert!(nb.problems().unwrap().is_empty());
    }

    #[test]
    fn update_rejects_orphan_end_and_expect_version_conflict() {
        let (_dir, nb) = temp_nb();
        let task = nb
            .add(AddParams {
                title: "Draft paper".into(),
                ..Default::default()
            })
            .unwrap();

        // Orphan `end` without `start` is rejected.
        let err = nb
            .update(
                &task.id,
                UpdatePatch {
                    end: PatchField::Set("2027-01-10".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, BnError::Invalid(_)));

        // Optimistic version conflict check.
        let stale = nb.version().unwrap();
        nb.focus(&task.id, Some(true)).unwrap();
        let conflict = nb
            .update(
                &task.id,
                UpdatePatch {
                    title: Some("Renamed".into()),
                    expect_version: Some(stale),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(conflict, BnError::Conflict(_)));
    }

    #[test]
    fn finish_on_date_advances_repeating_item_and_preserves_remark() {
        let (_dir, nb) = temp_nb();
        let recurring = nb
            .add(AddParams {
                title: "Water plants".into(),
                due: Some("2026-12-28".into()),
                repeat: Some("every 3 days after done".into()),
                ..Default::default()
            })
            .unwrap();

        // Completed on Dec 29 -> next occurrence should be Dec 29 + 3d = 2027-01-01 (NOT Dec 31 + 3d!).
        let advanced = nb
            .finish(&recurring.id, Some("used fertilizer"), Some("2026-12-29"), false)
            .unwrap();
        assert_eq!(advanced.status, "todo");
        assert_eq!(advanced.due.as_deref(), Some("2027-01-01"));
        assert_eq!(advanced.closed.as_deref(), Some("2026-12-29"));
        assert_eq!(advanced.notes.len(), 1);
        assert_eq!(advanced.notes[0].at, "2026-12-29");
        assert!(advanced.notes[0].text.contains("used fertilizer"));

        // Skip advances to 2027-01-04.
        let skipped = nb.skip(&recurring.id).unwrap();
        assert_eq!(skipped.due.as_deref(), Some("2027-01-04"));
    }

    #[test]
    fn reorder_mv_delete_and_blocked_by_cleanup() {
        let (_dir, nb) = temp_nb();
        let p = nb
            .add(AddParams {
                title: "Project X".into(),
                item_type: Some("project".into()),
                ..Default::default()
            })
            .unwrap();
        let t1 = nb
            .add(AddParams {
                title: "First".into(),
                parent: Some(p.id.clone()),
                ..Default::default()
            })
            .unwrap();
        let t2 = nb
            .add(AddParams {
                title: "Second".into(),
                parent: Some(p.id.clone()),
                blocked_by: vec![t1.id.clone()],
                ..Default::default()
            })
            .unwrap();

        // Reorder t2 up before t1.
        let reordered = nb.reorder(&t2.id, -1).unwrap();
        assert_eq!(reordered[0].id, t2.id);
        assert_eq!(reordered[1].id, t1.id);

        // Non-recursive delete on project with children fails.
        assert!(nb.delete(&p.id, false).is_err());

        // Deleting t1 cleans up t2.blocked_by.
        nb.delete(&t1.id, false).unwrap();
        let t2_after = nb.get(&t2.id).unwrap();
        assert!(t2_after.blocked_by.is_empty());

        // Move t2 to top level.
        let moved = nb.mv(&t2.id, Some("root")).unwrap();
        assert_eq!(moved.parent, None);
    }

    #[test]
    fn undo_skips_kb_commits_and_clears_dangling_parent_on_restore() {
        let (dir, nb) = temp_nb();
        let proj = nb
            .add(AddParams {
                title: "Parent Project".into(),
                item_type: Some("project".into()),
                ..Default::default()
            })
            .unwrap();
        let child = nb
            .add(AddParams {
                title: "Child Task".into(),
                parent: Some(proj.id.clone()),
                ..Default::default()
            })
            .unwrap();

        // Commit 1: delete child.
        nb.delete(&child.id, false).unwrap();
        let del_child_rev = nb.version().unwrap();

        // Commit 2: delete parent.
        nb.delete(&proj.id, false).unwrap();

        // Commit 3: simulate a Plane 2 KB commit.
        let kb_file = dir.path().join("kb/note.md");
        fs::create_dir_all(kb_file.parent().unwrap()).unwrap();
        fs::write(&kb_file, "# KB note\n").unwrap();
        let mut kb_map = BTreeMap::new();
        kb_map.insert(
            "kb/note.md".to_string(),
            FileContent::Bytes(b"# KB note\n".to_vec()),
        );
        nb.history()
            .commit("KB edit", "alice", "kb-edit", "kb", None, &kb_map)
            .unwrap();

        // Undo(None) must skip the KB commit and undo Commit 2 (restoring `proj`),
        // leaving `kb/note.md` untouched!
        let undo_commit = nb.undo(None).unwrap();
        assert!(undo_commit.summary.starts_with("Undid:"));
        assert!(nb.get(&proj.id).is_ok());
        assert!(kb_file.is_file());

        // Now delete proj again and undo Commit 1 (child deletion) out-of-order:
        // child is restored with parent cleared (no dangling parent problem!).
        nb.delete(&proj.id, false).unwrap();
        nb.undo(Some(&del_child_rev)).unwrap();
        let restored_child = nb.get(&child.id).unwrap();
        assert_eq!(restored_child.parent, None);
        assert!(nb.problems().unwrap().is_empty());
    }

    #[test]
    fn restore_recovers_deleted_item_without_dangling_parent() {
        let (_dir, nb) = temp_nb();
        let proj = nb
            .add(AddParams {
                title: "Temp Project".into(),
                item_type: Some("project".into()),
                ..Default::default()
            })
            .unwrap();
        let child = nb
            .add(AddParams {
                title: "Recoverable Task".into(),
                parent: Some(proj.id.clone()),
                ..Default::default()
            })
            .unwrap();

        nb.delete(&proj.id, true).unwrap();
        assert!(nb.get(&child.id).is_err());

        let restored = nb.restore(&child.id, None).unwrap();
        assert_eq!(restored.title, "Recoverable Task");
        assert_eq!(restored.parent, None);
        assert!(nb.problems().unwrap().is_empty());
    }

    #[test]
    fn replace_text_clears_description_and_merges_record_edits() {
        let (_dir, nb) = temp_nb();
        let task = nb
            .add(AddParams {
                title: "Write RFC".into(),
                description: Some("Initial draft notes".into()),
                ..Default::default()
            })
            .unwrap();

        // Plain-text mode clears description cleanly to "".
        let orig_desc = nb.as_text(&task.id, false).unwrap();
        let cleared = nb.replace_text(&task.id, &orig_desc, "", false).unwrap();
        assert_eq!(cleared.body, "");

        // Record mode 3-way merge preserves concurrent edits to untouched fields.
        let orig_yaml = nb.as_text(&task.id, true).unwrap();
        // Concurrent edit sets focus=true.
        nb.focus(&task.id, Some(true)).unwrap();
        // Editor changes only the title.
        let edited_yaml = orig_yaml.replace("Write RFC", "Write v2 RFC");
        let merged = nb
            .replace_text(&task.id, &orig_yaml, &edited_yaml, true)
            .unwrap();
        assert_eq!(merged.title, "Write v2 RFC");
        assert!(merged.focus);
    }

    #[test]
    fn attachments_and_notes_roundtrip() {
        let (dir, nb) = temp_nb();
        let task = nb
            .add(AddParams {
                title: "Review contract".into(),
                ..Default::default()
            })
            .unwrap();

        let src = dir.path().join("external.txt");
        fs::write(&src, b"hello attachment").unwrap();

        let t = nb.attach_file(&task.id, &src, Some("Spec")).unwrap();
        assert_eq!(t.attachments.len(), 1);
        assert_eq!(t.attachments[0].kind, AttachmentKind::File);
        let stored_file = nb
            .home()
            .join("files")
            .join(&task.id)
            .join(&t.attachments[0].target);
        assert!(stored_file.is_file());

        let t = nb
            .attach_link(&task.id, "https://example.org/doc", Some("Docs"))
            .unwrap();
        assert_eq!(t.attachments.len(), 2);

        // Detach by 1-based index removes file from disk too.
        let t = nb.detach(&task.id, "1").unwrap();
        assert_eq!(t.attachments.len(), 1);
        assert!(!stored_file.exists());

        // Notes add & edit & delete.
        let t = nb.add_note(&task.id, "First note").unwrap();
        assert_eq!(t.notes.len(), 1);
        let t = nb.edit_note(&task.id, 0, "Updated note").unwrap();
        assert_eq!(t.notes[0].text, "Updated note");
        let t = nb.edit_note(&task.id, 0, "").unwrap();
        assert!(t.notes.is_empty());
    }
}
