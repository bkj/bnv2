//! On-disk notebook store: file scanning, caching, locking, atomic writes, and crash recovery.
//!
//! Disk layout:
//! - `config.yaml`
//! - `items/<id>.yaml`
//! - `files/<id>/...`
//! - `templates/*.yaml`
//! - `kb/` (Plane 2 workspace; Plane 1 stays pure and only splits hand commits by plane)
//! - `.cache/` (gitignored)
//! - `.git/`

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use fs2::FileExt;
use rand::RngCore;
use regex::Regex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::error::{BnError, Result};
use crate::tasks::config::{Config, DEFAULT_CONFIG, default_templates, parse_config};
use crate::tasks::history::{FileContent, History, blob_of};
use crate::tasks::model::{Item, clean_line, fold};

/// Maximum seconds to wait for another process holding `.git/bn.lock`.
pub const PATIENCE_SECS: u64 = 30;

const GITIGNORE: &str = ".DS_Store\n*~\n*.swp\n*.swo\n.#*\n#*#\n.cache/\nkb/sources/files/**\n";

const INIT_ALLOWED_ENTRIES: [&str; 8] = [
    ".DS_Store",
    ".git",
    ".gitignore",
    "items",
    "files",
    "templates",
    "kb",
    ".cache",
];

static ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9]{2,16}$").unwrap());

/// Return the default notebook home: `$BN_HOME` if set and non-empty, otherwise `~/.bn2`.
pub fn default_home() -> PathBuf {
    if let Some(val) = std::env::var_os("BN_HOME") {
        if !val.is_empty() {
            return expand_tilde(PathBuf::from(val));
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".bn2")
}

/// Return the current OS user from `USER` / `LOGNAME`, falling back to `"someone"`.
pub fn person() -> String {
    for key in ["USER", "LOGNAME"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "someone".to_string()
}

/// Check whether `id` is a valid item identifier (`^[a-z0-9]{2,16}$`).
pub fn is_valid_id(id: &str) -> bool {
    ID_RE.is_match(id)
}

const KNOWN_ITEM_KEYS: &[&str] = &[
    "id",
    "type",
    "title",
    "status",
    "parent",
    "priority",
    "focus",
    "due",
    "start",
    "end",
    "repeat",
    "tags",
    "color",
    "ref",
    "blocked_by",
    "order",
    "created",
    "created_by",
    "updated",
    "updated_by",
    "closed",
    "extra",
    "body",
    "notes",
    "attachments",
];

/// Parse an item YAML document, rejecting duplicate mapping keys, preserving unknown top-level
/// keys inside [`Item::extra`], and normalizing via [`Item::normalize`].
pub fn parse_item(text: &str, id: &str) -> Result<Item> {
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let NoDupYaml(mut value) = serde_yaml::from_str::<NoDupYaml>(stripped)
        .map_err(|e| BnError::invalid(format!("invalid YAML: {e}")))?;

    let map = value
        .as_mapping_mut()
        .ok_or_else(|| BnError::invalid("expected a YAML mapping"))?;

    let id_key = serde_yaml::Value::String("id".to_string());
    match map.get(&id_key) {
        None | Some(serde_yaml::Value::Null) => {
            map.insert(id_key, serde_yaml::Value::String(id.to_string()));
        }
        Some(_) => {}
    }

    let mut unknown_keys: Vec<serde_yaml::Value> = Vec::new();
    for k in map.keys() {
        let ks = k
            .as_str()
            .ok_or_else(|| BnError::invalid("item YAML keys must be strings"))?;
        if !KNOWN_ITEM_KEYS.contains(&ks) {
            unknown_keys.push(k.clone());
        }
    }

    let mut extra_from_top: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for k in unknown_keys {
        if let Some(v) = map.remove(&k) {
            let ks = k.as_str().unwrap().to_string();
            let jv = serde_json::to_value(&v).map_err(|e| {
                BnError::invalid(format!("unsupported value for field `{ks}`: {e}"))
            })?;
            extra_from_top.insert(ks, jv);
        }
    }

    let mut item: Item = serde_yaml::from_value(value)
        .map_err(|e| BnError::invalid(format!("invalid item fields: {e}")))?;
    for (k, v) in extra_from_top {
        if item.extra.contains_key(&k) {
            return Err(BnError::invalid(format!(
                "duplicate field `{k}` in both top-level YAML and `extra`"
            )));
        }
        item.extra.insert(k, v);
    }
    item.normalize(id)
}

/// Serialize an [`Item`] to clean YAML.
pub fn dump_item(item: &Item) -> Result<String> {
    serde_yaml::to_string(item)
        .map_err(|e| BnError::invalid(format!("could not serialize item: {e}")))
}

/// Summary and optional commit revision produced by [`Store::run_change`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeResult {
    pub rev: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSig {
    mtime_ns: i128,
    size: u64,
    ino: u64,
    mode: u32,
}

#[derive(Debug, Clone, Copy)]
enum Expected {
    Any,
    Exact(Option<FileSig>),
}

struct LockGuard(File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Handle to a notebook directory on disk.
#[derive(Debug)]
pub struct Store {
    home: PathBuf,
    history: History,
    version: u64,
    problems: BTreeMap<String, String>,
    items: BTreeMap<String, Item>,
    seen: BTreeMap<String, FileSig>,
    colliding: BTreeSet<String>,
    config: Option<Config>,
    config_seen: Option<FileSig>,
}

impl Store {
    pub fn new(home: PathBuf) -> Self {
        let resolved = resolve_path(home);
        let history = History::new(resolved.clone());
        Self {
            home: resolved,
            history,
            version: 0,
            problems: BTreeMap::new(),
            items: BTreeMap::new(),
            seen: BTreeMap::new(),
            colliding: BTreeSet::new(),
            config: None,
            config_seen: None,
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn exists(&self) -> bool {
        self.home.join("config.yaml").is_file()
    }

    /// Initialize a new notebook layout and record the initial git commit.
    pub fn create(&mut self, actor: &str) -> Result<()> {
        if self.exists() {
            return Err(BnError::conflict(format!(
                "there is already a notebook at {}",
                self.home.display()
            )));
        }

        if self.home.exists() {
            let entries = fs::read_dir(&self.home).map_err(|e| {
                BnError::io(format!(
                    "could not inspect {}: {e}",
                    self.home.display()
                ))
            })?;
            for entry in entries {
                let entry = entry.map_err(|e| BnError::io(e.to_string()))?;
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if !INIT_ALLOWED_ENTRIES.contains(&name_str.as_ref()) {
                    return Err(BnError::conflict(format!(
                        "{} is not empty; choose a new or empty folder",
                        self.home.display()
                    )));
                }
            }
            let items_dir = self.home.join("items");
            if items_dir.is_dir() {
                let has_items = fs::read_dir(&items_dir)
                    .map_err(|e| BnError::io(e.to_string()))?
                    .next()
                    .is_some();
                if has_items {
                    return Err(BnError::conflict(format!(
                        "{} is not empty; choose a new or empty folder",
                        self.home.display()
                    )));
                }
            }
        }

        for folder in [
            "items",
            "files",
            "templates",
            "kb/sources/files",
            ".cache/text",
        ] {
            fs::create_dir_all(self.home.join(folder)).map_err(|e| {
                BnError::io(format!(
                    "could not start a notebook in {}: {e}",
                    self.home.display()
                ))
            })?;
        }

        self.history.init()?;

        fs::write(self.home.join(".gitignore"), GITIGNORE).map_err(|e| {
            BnError::io(format!(
                "could not write .gitignore in {}: {e}",
                self.home.display()
            ))
        })?;
        for (name, text) in default_templates() {
            fs::write(self.home.join("templates").join(format!("{name}.yaml")), text).map_err(
                |e| {
                    BnError::io(format!(
                        "could not write template {name} in {}: {e}",
                        self.home.display()
                    ))
                },
            )?;
        }
        fs::write(self.home.join("config.yaml"), DEFAULT_CONFIG).map_err(|e| {
            BnError::io(format!(
                "could not write config.yaml in {}: {e}",
                self.home.display()
            ))
        })?;

        let pending = self.history.pending()?;
        self.history
            .commit("Started this notebook", actor, "init", "tasks", None, &pending)?;
        Ok(())
    }

    /// Refresh on-disk signatures and return the monotonically increasing cache version.
    pub fn version(&mut self) -> Result<u64> {
        self.scan()?;
        let cfg_sig = signature_of(&self.home.join("config.yaml"));
        if cfg_sig != self.config_seen {
            if let Some(sig) = cfg_sig {
                if let Ok(text) = fs::read_to_string(self.home.join("config.yaml")) {
                    let stripped = text.strip_prefix('\u{feff}').unwrap_or(&text);
                    if let Ok(parsed) = parse_config(stripped) {
                        self.config = Some(parsed);
                        self.config_seen = Some(sig);
                        self.version += 1;
                    }
                }
            } else {
                self.config = None;
                self.config_seen = None;
                self.version += 1;
            }
        }
        Ok(self.version)
    }

    /// Read and cache `config.yaml`.
    pub fn config(&mut self) -> Result<Config> {
        let path = self.home.join("config.yaml");
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(BnError::not_found(format!(
                    "there is no notebook at {}; run `bn init` to start one",
                    self.home.display()
                )));
            }
            Err(e) => {
                return Err(BnError::invalid(format!(
                    "config.yaml could not be read ({e})"
                )));
            }
        };

        let sig = signature_from_meta(&meta);
        if self.config_seen != Some(sig) || self.config.is_none() {
            let text = fs::read_to_string(&path)
                .map_err(|e| BnError::invalid(format!("config.yaml could not be read ({e})")))?;
            let stripped = text.strip_prefix('\u{feff}').unwrap_or(&text);
            let parsed = parse_config(stripped)?;
            self.config = Some(parsed);
            self.config_seen = Some(sig);
            self.version += 1;
        }

        self.config
            .clone()
            .ok_or_else(|| BnError::invalid("config.yaml could not be loaded"))
    }

    /// Incrementally scan `items/*.yaml` and return all readable items.
    ///
    /// Bad YAML files and ID collisions are recorded in [`Store::problems`] without stopping the rest.
    pub fn items(&mut self) -> Result<BTreeMap<String, Item>> {
        self.scan()?;
        Ok(self.items.clone())
    }

    /// Per-file parse/collision errors discovered during the last scan.
    pub fn problems(&self) -> &BTreeMap<String, String> {
        &self.problems
    }

    /// Return sorted template names from `templates/*.yaml`.
    pub fn template_names(&self) -> Vec<String> {
        let dir = self.home.join("templates");
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if s.ends_with(".yaml") && !s.starts_with('.') {
                names.push(s[..s.len() - 5].to_string());
            }
        }
        names.sort();
        names
    }

    /// Parse `templates/<name>.yaml` as a YAML mapping.
    pub fn template(&self, name: &str) -> Result<serde_yaml::Value> {
        if !is_plain_filename(name) {
            return Err(BnError::invalid(format!(
                "templates/{name}.yaml is not a valid template name"
            )));
        }
        let path = self.home.join("templates").join(format!("{name}.yaml"));
        let text = fs::read_to_string(&path).map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                BnError::not_found(format!("there is no template “{name}”"))
            } else {
                BnError::invalid(format!("templates/{name}.yaml could not be read ({e})"))
            }
        })?;
        let stripped = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if stripped.trim().is_empty() {
            return Ok(serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
        }
        let NoDupYaml(val) = serde_yaml::from_str::<NoDupYaml>(stripped)
            .map_err(|e| BnError::invalid(format!("templates/{name}.yaml: {e}")))?;
        match val {
            serde_yaml::Value::Null => Ok(serde_yaml::Value::Mapping(serde_yaml::Mapping::new())),
            serde_yaml::Value::Mapping(_) => Ok(val),
            _ => Err(BnError::invalid(format!(
                "templates/{name}.yaml should be a list of `field: value` lines"
            ))),
        }
    }

    /// Resolve an attached file `files/<id>/<name>`, guarding against path traversal.
    pub fn file_path(&self, id: &str, name: &str) -> Result<PathBuf> {
        if !is_valid_id(id) || !is_plain_filename(name) {
            return Err(BnError::not_found(format!(
                "there is no attached file “{name}”"
            )));
        }
        let path = self.home.join("files").join(id).join(name);
        if !path.is_file() {
            return Err(BnError::not_found(format!(
                "there is no attached file “{name}”"
            )));
        }
        Ok(path)
    }

    /// Execute an atomic, flock-protected transactional change and commit it to git.
    pub fn run_change<F, T>(
        &mut self,
        actor: &str,
        summary: Option<&str>,
        op: &str,
        plane: &str,
        f: F,
    ) -> Result<(T, ChangeResult)>
    where
        F: FnOnce(&mut ChangeTx<'_>) -> Result<T>,
    {
        let _lock = self.acquire_lock()?;
        if let Some(trouble) = self.history.trouble() {
            return Err(BnError::git(trouble));
        }
        self.recover()?;
        let pending = self.history.pending()?;
        self.commit_by_hand(pending)?;

        let mut tx = ChangeTx::new(self, summary, op, plane);
        let result = tx.step(|tx| {
            let value = f(tx)?;
            let desc = tx.describe();
            let rev = if !tx.content.is_empty() || tx.undoes.is_some() {
                if !tx.unseen.is_empty() {
                    let unseen_files = bytes_map_to_file_contents(&tx.unseen);
                    tx.store.commit_by_hand(unseen_files)?;
                }
                let commit_files = bytes_map_to_file_contents(&tx.content);
                tx.store.history.commit(
                    &desc,
                    actor,
                    &tx.op,
                    &tx.plane,
                    tx.undoes.as_deref(),
                    &commit_files,
                )?
            } else {
                None
            };
            Ok((value, ChangeResult { rev, summary: desc }))
        });

        let stuck = tx.stuck;
        drop(tx);
        if !stuck {
            let _ = fs::remove_file(self.journal_path());
        }
        drop(_lock);
        result
    }

    /// Acquire the exclusive lock and commit any pending hand edits, cleanly split by plane.
    pub fn settle(&mut self) -> Result<()> {
        let _lock = self.acquire_lock()?;
        if let Some(trouble) = self.history.trouble() {
            return Err(BnError::git(trouble));
        }
        self.recover()?;
        let pending = self.history.pending()?;
        self.commit_by_hand(pending)?;
        Ok(())
    }

    // --- Internal scanning & recovery ---

    fn scan(&mut self) -> Result<()> {
        let items_dir = self.home.join("items");
        let mut new_seen: BTreeMap<String, FileSig> = BTreeMap::new();
        let mut by_fold: BTreeMap<String, Vec<String>> = BTreeMap::new();

        match fs::read_dir(&items_dir) {
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(e) => e,
                        Err(e) => {
                            return Err(BnError::io(format!(
                                "{} could not be read: {e}",
                                items_dir.display()
                            )));
                        }
                    };
                    let fname = entry.file_name();
                    let name = fname.to_string_lossy();
                    if !name.ends_with(".yaml") || name.starts_with('.') {
                        continue;
                    }
                    let stem = name[..name.len() - 5].to_string();
                    match fs::metadata(entry.path()) {
                        Ok(meta) => {
                            let sig = signature_from_meta(&meta);
                            by_fold.entry(fold(&stem)).or_default().push(stem.clone());
                            new_seen.insert(stem, sig);
                        }
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        Err(e) => {
                            return Err(BnError::io(format!(
                                "{} could not be read: {e}",
                                items_dir.display()
                            )));
                        }
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(BnError::io(format!(
                    "{} could not be read: {e}",
                    items_dir.display()
                )));
            }
        }

        let mut new_colliding: BTreeSet<String> = BTreeSet::new();
        let mut collision_msgs: BTreeMap<String, String> = BTreeMap::new();
        for names in by_fold.values() {
            if names.len() > 1 {
                for name in names {
                    new_colliding.insert(name.clone());
                    let others: Vec<&str> = names
                        .iter()
                        .filter(|other| *other != name)
                        .map(String::as_str)
                        .collect();
                    collision_msgs.insert(
                        name.clone(),
                        format!(
                            "collides with {} (same id ignoring case or unicode form)",
                            others.join(", ")
                        ),
                    );
                }
            }
        }

        if new_seen != self.seen || new_colliding != self.colliding {
            let mut all_ids: BTreeSet<String> = BTreeSet::new();
            all_ids.extend(self.seen.keys().cloned());
            all_ids.extend(new_seen.keys().cloned());
            all_ids.extend(self.colliding.iter().cloned());
            all_ids.extend(new_colliding.iter().cloned());

            let mut items = self.items.clone();
            let mut problems = self.problems.clone();

            for id in all_ids {
                let was_colliding = self.colliding.contains(&id);
                let is_colliding = new_colliding.contains(&id);

                if is_colliding {
                    items.remove(&id);
                    if let Some(msg) = collision_msgs.get(&id) {
                        problems.insert(id, msg.clone());
                    }
                    continue;
                }

                if !was_colliding && self.seen.get(&id) == new_seen.get(&id) {
                    continue;
                }

                items.remove(&id);
                problems.remove(&id);

                if new_seen.contains_key(&id) {
                    match self.read_item(&id) {
                        Ok(item) => {
                            items.insert(id, item);
                        }
                        Err(err) => {
                            problems.insert(id, err.to_string());
                        }
                    }
                }
            }

            self.items = items;
            self.seen = new_seen;
            self.colliding = new_colliding;
            self.problems = problems;
            self.version += 1;
        }

        Ok(())
    }

    fn read_item(&self, id: &str) -> Result<Item> {
        if !is_valid_id(id) {
            return Err(BnError::invalid("file names should be short lowercase ids"));
        }
        let path = self.home.join("items").join(format!("{id}.yaml"));
        let text = fs::read_to_string(&path)
            .map_err(|e| BnError::invalid(format!("could not be read ({e})")))?;
        parse_item(&text, id)
    }

    fn journal_path(&self) -> PathBuf {
        self.home.join(".git").join("bn-journal")
    }

    fn acquire_lock(&self) -> Result<LockGuard> {
        let lock_path = self.home.join(".git").join("bn.lock");
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| {
                if let Some(trouble) = self.history.trouble() {
                    BnError::git(trouble)
                } else {
                    BnError::io(format!(
                        "{} cannot be written to: {e}",
                        self.home.display()
                    ))
                }
            })?;

        let deadline = Instant::now() + Duration::from_secs(PATIENCE_SECS);
        let contended_raw = fs2::lock_contended_error().raw_os_error();

        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(LockGuard(file)),
                Err(e)
                    if e.kind() == ErrorKind::WouldBlock
                        || (contended_raw.is_some() && e.raw_os_error() == contended_raw) =>
                {
                    if Instant::now() >= deadline {
                        return Err(BnError::conflict(format!(
                            "another program has been changing this notebook for {PATIENCE_SECS} seconds; \
                             try again, or see whether one is stuck"
                        )));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(BnError::io(format!(
                        "could not lock {}: {e}",
                        lock_path.display()
                    )));
                }
            }
        }
    }

    /// Commit hand-edited files split cleanly by plane (`tasks`, `kb`, `other`).
    fn commit_by_hand(&self, files: BTreeMap<String, FileContent>) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let mut tasks_files = BTreeMap::new();
        let mut kb_files = BTreeMap::new();
        let mut other_files = BTreeMap::new();

        for (path, content) in files {
            if is_kb_path(&path) {
                kb_files.insert(path, content);
            } else if is_tasks_own(&path) {
                tasks_files.insert(path, content);
            } else {
                other_files.insert(path, content);
            }
        }

        let actor = person();
        if !tasks_files.is_empty() {
            self.history
                .commit("Edited by hand", &actor, "hand", "tasks", None, &tasks_files)?;
        }
        if !kb_files.is_empty() {
            self.history
                .commit("Edited by hand", &actor, "hand", "kb", None, &kb_files)?;
        }
        if !other_files.is_empty() {
            self.history
                .commit("Edited by hand", &actor, "hand", "other", None, &other_files)?;
        }
        Ok(())
    }

    fn note_down(&self, relative: &str, content: Option<&[u8]>, before: Option<&[u8]>) -> Result<()> {
        let jpath = self.journal_path();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&jpath)
            .map_err(|e| BnError::io(format!("could not open crash journal: {e}")))?;
        let len = file
            .metadata()
            .map_err(|e| BnError::io(format!("could not stat crash journal: {e}")))?
            .len();

        if len == 0 {
            let head = self.history.head()?;
            let head_line = serde_json::to_string(&head)
                .map_err(|e| BnError::io(format!("could not encode journal header: {e}")))?;
            writeln!(file, "{head_line}")
                .map_err(|e| BnError::io(format!("could not write journal header: {e}")))?;
        }

        let entry = (
            relative,
            content.map(sha256_hex),
            before.map(blob_of),
        );
        let entry_line = serde_json::to_string(&entry)
            .map_err(|e| BnError::io(format!("could not encode journal entry: {e}")))?;
        writeln!(file, "{entry_line}")
            .map_err(|e| BnError::io(format!("could not write journal entry: {e}")))?;
        file.flush()
            .map_err(|e| BnError::io(format!("could not flush journal: {e}")))?;
        Ok(())
    }

    fn recover(&self) -> Result<()> {
        let jpath = self.journal_path();
        if !jpath.exists() {
            return Ok(());
        }

        let text = fs::read_to_string(&jpath).map_err(|e| {
            BnError::io(format!(
                "an earlier change is half saved, and could not be taken back yet: {e}"
            ))
        })?;
        let mut lines_iter = text.lines();

        if let Some(first_line) = lines_iter.next() {
            if let Ok(head) = serde_json::from_str::<Option<String>>(first_line) {
                if !self.was_committed(head.as_deref())? {
                    let mut planned: BTreeMap<String, BTreeSet<Option<String>>> = BTreeMap::new();
                    let mut was: BTreeMap<String, Option<String>> = BTreeMap::new();

                    for line in lines_iter {
                        if let Ok((relative, digest, before)) =
                            serde_json::from_str::<(String, Option<String>, Option<String>)>(line)
                        {
                            planned.entry(relative.clone()).or_default().insert(digest);
                            was.entry(relative).or_insert(before);
                        }
                    }

                    let needed_shas: Vec<String> = was
                        .values()
                        .filter_map(|opt| opt.clone())
                        .collect();
                    let blobs = self.history.blobs(&needed_shas)?;

                    for (relative, digests) in planned {
                        if !is_safe_relative(&relative) {
                            continue;
                        }
                        let path = self.home.join(&relative);
                        let before = was.get(&relative).and_then(|b| b.as_ref());
                        if let Some(sha) = before {
                            if !blobs.contains_key(sha) {
                                // Git lost the prior blob; leaving disk untouched is safer.
                                continue;
                            }
                        }

                        let current_bytes = if path.is_file() {
                            Some(fs::read(&path).map_err(|e| {
                                BnError::io(format!(
                                    "an earlier change is half saved, and could not be taken back yet: {e}"
                                ))
                            })?)
                        } else {
                            None
                        };
                        let current_digest = current_bytes.as_deref().map(sha256_hex);

                        if digests.contains(&current_digest) {
                            let restore = before.and_then(|sha| blobs.get(sha).map(Vec::as_slice));
                            put_file(&self.home, &path, restore, Expected::Any)?;
                        }
                    }
                }
            }
        }

        // Clean up any leftover temp files from `.git/bn-new-*`
        if let Ok(entries) = fs::read_dir(self.home.join(".git")) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with("bn-new-") {
                    let p = entry.path();
                    if p.is_dir() {
                        let _ = fs::remove_dir_all(&p);
                    } else {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }

        let _ = fs::remove_file(&jpath);
        Ok(())
    }

    fn was_committed(&self, head: Option<&str>) -> Result<bool> {
        let current = self.history.head()?;
        if head == current.as_deref() {
            return Ok(false);
        }
        let commits = match head {
            Some(h) => match self.history.log(None, Some(h), None, None) {
                Ok(c) => c,
                Err(BnError::NotFound(_)) => return Ok(true),
                Err(e) => return Err(e),
            },
            None => self.history.log(None, None, None, None)?,
        };
        Ok(commits.iter().any(|c| c.op != "hand"))
    }
}

struct StepSnapshot {
    summary: Option<String>,
    op: String,
    plane: String,
    undoes: Option<String>,
    parts: Vec<String>,
    content: BTreeMap<String, Option<Vec<u8>>>,
    written: BTreeMap<String, Option<FileSig>>,
    aside: BTreeMap<String, Option<Vec<u8>>>,
    unseen: BTreeMap<String, Option<Vec<u8>>>,
    items: Option<BTreeMap<String, Item>>,
}

/// Active transactional context passed to the closure in [`Store::run_change`].
pub struct ChangeTx<'a> {
    store: &'a mut Store,
    summary: Option<String>,
    op: String,
    plane: String,
    undoes: Option<String>,
    parts: Vec<String>,
    /// Files to include in the git commit (`None` = deleted).
    content: BTreeMap<String, Option<Vec<u8>>>,
    /// Last signature written to disk by this transaction (`None` = deleted).
    written: BTreeMap<String, Option<FileSig>>,
    /// Sidecar files written atomically with rollback support, excluded from the git commit.
    aside: BTreeMap<String, Option<Vec<u8>>>,
    /// Pre-tx disk contents not yet present in git `HEAD` (committed as `"hand"` before main commit).
    unseen: BTreeMap<String, Option<Vec<u8>>>,
    /// Cached `HEAD` tree once needed.
    tree: Option<BTreeMap<String, String>>,
    /// Transaction-local view of items (includes uncommitted writes).
    items: Option<BTreeMap<String, Item>>,
    /// Signatures of item files at the moment `items` was first scanned in this tx.
    seen: BTreeMap<String, FileSig>,
    /// Per-step map of `relative -> bytes on disk before the step first touched it`.
    steps: Vec<BTreeMap<String, Option<Vec<u8>>>>,
    /// True if an IO failure prevented restoring a file during rollback.
    stuck: bool,
}

impl<'a> ChangeTx<'a> {
    fn new(store: &'a mut Store, summary: Option<&str>, op: &str, plane: &str) -> Self {
        Self {
            store,
            summary: summary.map(str::to_string),
            op: op.to_string(),
            plane: plane.to_string(),
            undoes: None,
            parts: Vec::new(),
            content: BTreeMap::new(),
            written: BTreeMap::new(),
            aside: BTreeMap::new(),
            unseen: BTreeMap::new(),
            tree: None,
            items: None,
            seen: BTreeMap::new(),
            steps: Vec::new(),
            stuck: false,
        }
    }

    pub fn store(&self) -> &Store {
        self.store
    }

    /// Return the current item map, including uncommitted writes made in this transaction.
    pub fn items(&mut self) -> Result<&BTreeMap<String, Item>> {
        self.ensure_items()?;
        self.items
            .as_ref()
            .ok_or_else(|| BnError::io("transaction items cache was not initialized"))
    }

    /// Append a human-readable step description used if no explicit summary is set.
    pub fn add_part(&mut self, msg: impl Into<String>) {
        self.parts.push(msg.into());
    }

    /// Override the commit summary for this transaction.
    pub fn set_summary(&mut self, msg: impl Into<String>) {
        self.summary = Some(msg.into());
    }

    /// Mark this transaction as undoing `rev` (`Bn-Undoes:` trailer).
    pub fn set_undoes(&mut self, rev: impl Into<String>) {
        self.undoes = Some(rev.into());
    }

    /// Override the `Bn-Plane:` trailer for this transaction (e.g. `"kb"` when reverting a KB-only commit).
    pub fn set_plane(&mut self, plane: impl Into<String>) {
        self.plane = plane.into();
    }

    /// Compute the cleaned single-line commit summary.
    pub fn describe(&self) -> String {
        let raw = if let Some(ref s) = self.summary {
            s.clone()
        } else if self.parts.len() == 1 {
            self.parts[0].clone()
        } else if !self.parts.is_empty() {
            format!("{} (and {} more)", self.parts[0], self.parts.len() - 1)
        } else {
            "change".to_string()
        };
        let cleaned = clean_line(&raw);
        if cleaned.is_empty() {
            "change".to_string()
        } else {
            cleaned
        }
    }

    /// Run a nested transactional step.
    ///
    /// On error, rolls back all disk writes made by the step AND restores every piece of
    /// transaction state (`parts`, `summary`, `op`, `plane`, `undoes`, `content`, `written`,
    /// `aside`, `unseen`, `items`) so a caught inner failure leaks nothing.
    pub fn step<F, T>(&mut self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        let snapshot = StepSnapshot {
            summary: self.summary.clone(),
            op: self.op.clone(),
            plane: self.plane.clone(),
            undoes: self.undoes.clone(),
            parts: self.parts.clone(),
            content: self.content.clone(),
            written: self.written.clone(),
            aside: self.aside.clone(),
            unseen: self.unseen.clone(),
            items: self.items.clone(),
        };

        self.steps.push(BTreeMap::new());
        match f(self) {
            Ok(val) => {
                if let Some(before) = self.steps.pop() {
                    if let Some(parent_step) = self.steps.last_mut() {
                        for (k, v) in before {
                            parent_step.entry(k).or_insert(v);
                        }
                    }
                }
                Ok(val)
            }
            Err(err) => {
                let before = self.steps.pop().unwrap_or_default();
                let mut restored_sigs: BTreeMap<String, Option<FileSig>> = BTreeMap::new();

                for (relative, prev_bytes) in &before {
                    if let Some(expected_sig) = self.written.get(relative).copied() {
                        let full = self.store.home.join(relative);
                        match put_file(
                            &self.store.home,
                            &full,
                            prev_bytes.as_deref(),
                            Expected::Exact(expected_sig),
                        ) {
                            Ok(()) => {
                                restored_sigs.insert(relative.clone(), signature_of(&full));
                            }
                            Err(BnError::Conflict(_)) => {
                                // Do not overwrite a concurrent hand edit made after our write.
                            }
                            Err(_) => {
                                self.stuck = true;
                            }
                        }
                    }
                }

                // Restore ALL transaction state cleanly from snapshot.
                self.summary = snapshot.summary;
                self.op = snapshot.op;
                self.plane = snapshot.plane;
                self.undoes = snapshot.undoes;
                self.parts = snapshot.parts;
                self.content = snapshot.content;
                self.written = snapshot.written;
                self.aside = snapshot.aside;
                self.unseen = snapshot.unseen;
                self.items = snapshot.items;

                // Keep on-disk signatures in sync after atomic rename restored prior bytes.
                for (relative, new_sig) in restored_sigs {
                    if self.written.contains_key(&relative) {
                        self.written.insert(relative, new_sig);
                    } else if let Some(id) = item_id_from_relative(&relative) {
                        match new_sig {
                            Some(sig) => {
                                self.seen.insert(id.to_string(), sig);
                            }
                            None => {
                                self.seen.remove(id);
                            }
                        }
                    }
                }

                Err(err)
            }
        }
    }

    /// Serialize `item`, verify lossless round-trip via [`parse_item`], and write `items/<id>.yaml`.
    pub fn write_item(&mut self, item: &Item) -> Result<()> {
        if !is_valid_id(&item.id) {
            return Err(BnError::invalid(format!(
                "item id “{}” is not valid",
                item.id
            )));
        }
        let text = dump_item(item)?;
        let reparsed = parse_item(&text, &item.id)?;
        if reparsed != *item {
            return Err(BnError::invalid(format!(
                "“{}” holds something that cannot be saved exactly",
                item.title
            )));
        }
        self.write_bytes(&format!("items/{}.yaml", item.id), Some(text.as_bytes()), false)
    }

    /// Atomically write or delete a file at `relative` inside the notebook.
    ///
    /// When `aside` is `false`, the write is journaled and included in the git commit.
    /// When `aside` is `true`, the file is written atomically and rolled back on failure,
    /// but excluded from git history (e.g. gitignored caches or companion binary files).
    pub fn write_bytes(&mut self, relative: &str, content: Option<&[u8]>, aside: bool) -> Result<()> {
        if !is_safe_relative(relative) {
            return Err(BnError::invalid(format!(
                "unsafe notebook path: “{relative}”"
            )));
        }

        self.ensure_items()?;
        let full = self.store.home.join(relative);
        let item_id = item_id_from_relative(relative);

        let expected = if let Some(&sig) = self.written.get(relative) {
            sig
        } else if let Some(id) = item_id {
            self.seen.get(id).copied()
        } else {
            signature_of(&full)
        };

        let now = if full.is_file() {
            Some(
                fs::read(&full)
                    .map_err(|e| BnError::io(format!("could not read {relative}: {e}")))?,
            )
        } else {
            None
        };

        if !aside && !self.content.contains_key(relative) {
            if self.tree.is_none() {
                self.tree = Some(self.store.history.tree(None)?);
            }
            let head_blob = self
                .tree
                .as_ref()
                .and_then(|t| t.get(relative))
                .map(String::as_str);
            let now_blob = now.as_deref().map(blob_of);
            if head_blob != now_blob.as_deref() {
                let fc = match &now {
                    Some(b) => FileContent::Bytes(b.clone()),
                    None => FileContent::Deleted,
                };
                self.store.history.keep(&[&fc])?;
                self.unseen.insert(relative.to_string(), now.clone());
            }
        }

        if let Some(step) = self.steps.last_mut() {
            step.entry(relative.to_string()).or_insert_with(|| now.clone());
        }

        if !aside {
            self.store.note_down(relative, content, now.as_deref())?;
        }

        put_file(&self.store.home, &full, content, Expected::Exact(expected))?;

        self.written
            .insert(relative.to_string(), signature_of(&full));
        if aside {
            self.aside
                .insert(relative.to_string(), content.map(|b| b.to_vec()));
            self.content.remove(relative);
        } else {
            self.content
                .insert(relative.to_string(), content.map(|b| b.to_vec()));
            self.aside.remove(relative);
        }

        if let Some(id) = item_id {
            if let Some(ref mut map) = self.items {
                map.remove(id);
                if let Some(bytes) = content {
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        if let Ok(parsed) = parse_item(text, id) {
                            map.insert(id.to_string(), parsed);
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Delete `files/<id>/`, refusing if any untracked/gitignored file exists inside it
    /// so that deletion is always safely undoable.
    pub fn remove_files(&mut self, id: &str) -> Result<()> {
        if !is_valid_id(id) {
            return Err(BnError::invalid(format!("item id “{id}” is not valid")));
        }
        let folder = self.store.home.join("files").join(id);
        if !folder.is_dir() {
            return Ok(());
        }

        let prefix = format!("files/{id}/");
        let tree = self.store.history.tree(None)?;

        let mut kept: BTreeMap<FileIdentity, String> = BTreeMap::new();
        for relative in tree.keys().chain(self.written.keys()) {
            if relative.starts_with(&prefix) {
                if let Some(fid) = regular_file_id(&self.store.home.join(relative)) {
                    kept.insert(fid, relative.clone());
                }
            }
        }

        for entry in WalkDir::new(&folder).min_depth(1) {
            let entry = entry.map_err(|e| BnError::io(e.to_string()))?;
            if entry.file_name() == OsStr::new(".DS_Store") {
                continue;
            }
            let ft = entry.file_type();
            if ft.is_symlink() || !ft.is_dir() {
                let is_kept = regular_file_id(entry.path())
                    .map(|fid| kept.contains_key(&fid))
                    .unwrap_or(false);
                if !is_kept {
                    let rel = entry
                        .path()
                        .strip_prefix(&self.store.home)
                        .unwrap_or(entry.path())
                        .display();
                    return Err(BnError::conflict(format!(
                        "{rel} is not in the history, so deleting it could not be undone; \
                         move or delete it yourself first"
                    )));
                }
            }
        }

        let to_remove: Vec<String> = kept.into_values().collect();
        for relative in to_remove {
            self.write_bytes(&relative, None, false)?;
        }

        for entry in WalkDir::new(&folder).contents_first(true) {
            if let Ok(entry) = entry {
                let path = entry.path();
                if entry.file_name() == OsStr::new(".DS_Store") {
                    let _ = fs::remove_file(path);
                } else if entry.file_type().is_dir() {
                    let _ = fs::remove_dir(path);
                }
            }
        }

        Ok(())
    }

    fn ensure_items(&mut self) -> Result<()> {
        if self.items.is_none() {
            self.store.scan()?;
            self.items = Some(self.store.items.clone());
            self.seen = self.store.seen.clone();
        }
        Ok(())
    }
}

// --- Atomic file replacement (respecting process umask) ---

fn put_file(home: &Path, path: &Path, content: Option<&[u8]>, expected: Expected) -> Result<()> {
    let check = || -> Result<()> {
        if let Expected::Exact(exp) = expected {
            if signature_of(path) != exp {
                let rel = path.strip_prefix(home).unwrap_or(path).display();
                return Err(BnError::conflict(format!(
                    "{rel} was changed by hand at the same moment; nothing was saved, so try again"
                )));
            }
        }
        Ok(())
    };

    check()?;

    let Some(bytes) = content else {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                let rel = path.strip_prefix(home).unwrap_or(path).display();
                return Err(BnError::io(format!("could not remove {rel}: {e}")));
            }
        }
        if let Some(parent) = path.parent() {
            if parent.parent() == Some(home.join("files").as_path()) {
                let _ = fs::remove_dir(parent);
            }
        }
        return Ok(());
    };

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            let rel = path.strip_prefix(home).unwrap_or(path).display();
            BnError::io(format!("could not create directory for {rel}: {e}"))
        })?;
    }

    let git_dir = home.join(".git");
    let (temp_path, mut file) = create_temp_file(&git_dir)?;

    let write_res: Result<()> = (|| {
        // Preserve existing permissions if replacing an existing file;
        // for a new file, `OpenOptions::create_new` uses mode 0o666 masked by process umask.
        #[cfg(unix)]
        if let Ok(existing_meta) = fs::metadata(path) {
            use std::os::unix::fs::PermissionsExt;
            let mode = existing_meta.permissions().mode() & 0o7777;
            let _ = fs::set_permissions(&temp_path, fs::Permissions::from_mode(mode));
        }

        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| {
                let rel = path.strip_prefix(home).unwrap_or(path).display();
                BnError::io(format!("could not write {rel}: {e}"))
            })?;
        drop(file);

        check()?;
        fs::rename(&temp_path, path).map_err(|e| {
            let rel = path.strip_prefix(home).unwrap_or(path).display();
            BnError::io(format!("could not replace {rel}: {e}"))
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_res
}

fn create_temp_file(dir: &Path) -> Result<(PathBuf, File)> {
    let mut rng = rand::thread_rng();
    for _ in 0..32 {
        let suffix = rng.next_u64();
        let candidate = dir.join(format!("bn-new-{suffix:016x}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(BnError::io(format!(
                    "could not create temporary file in {}: {e}",
                    dir.display()
                )));
            }
        }
    }
    Err(BnError::io(format!(
        "could not allocate a unique temporary file in {}",
        dir.display()
    )))
}

// --- Duplicate-key-rejecting YAML loader ---

struct NoDupYaml(serde_yaml::Value);

impl<'de> serde::Deserialize<'de> for NoDupYaml {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = NoDupYaml;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a YAML value without duplicate mapping keys")
            }

            fn visit_bool<E>(self, v: bool) -> std::result::Result<Self::Value, E> {
                Ok(NoDupYaml(serde_yaml::Value::Bool(v)))
            }

            fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(NoDupYaml(serde_yaml::Value::Number(v.into())))
            }

            fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(NoDupYaml(serde_yaml::Value::Number(v.into())))
            }

            fn visit_f64<E>(self, v: f64) -> std::result::Result<Self::Value, E> {
                Ok(NoDupYaml(serde_yaml::Value::Number(v.into())))
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(NoDupYaml(serde_yaml::Value::String(v.to_string())))
            }

            fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(NoDupYaml(serde_yaml::Value::String(v)))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(NoDupYaml(serde_yaml::Value::Null))
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(NoDupYaml(serde_yaml::Value::Null))
            }

            fn visit_some<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                NoDupYaml::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut vec = Vec::new();
                while let Some(NoDupYaml(elem)) = seq.next_element()? {
                    vec.push(elem);
                }
                Ok(NoDupYaml(serde_yaml::Value::Sequence(vec)))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut mapping = serde_yaml::Mapping::new();
                while let Some((NoDupYaml(k), NoDupYaml(v))) = map.next_entry()? {
                    if mapping.contains_key(&k) {
                        let label = k
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("{k:?}"));
                        return Err(serde::de::Error::custom(format!(
                            "duplicate key `{label}`"
                        )));
                    }
                    mapping.insert(k, v);
                }
                Ok(NoDupYaml(serde_yaml::Value::Mapping(mapping)))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

// --- Private utility helpers ---

fn is_kb_path(path: &str) -> bool {
    path == "kb" || path.starts_with("kb/")
}

fn is_tasks_own(path: &str) -> bool {
    path.starts_with("items/")
        || path.starts_with("files/")
        || path.starts_with("templates/")
        || path == "config.yaml"
        || path == ".gitignore"
}

fn is_plain_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && Path::new(name).file_name() == Some(OsStr::new(name))
}

fn is_safe_relative(relative: &str) -> bool {
    if relative.is_empty() || relative.contains('\\') || relative.contains('\0') {
        return false;
    }
    let mut has_normal = false;
    for comp in Path::new(relative).components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

fn item_id_from_relative(relative: &str) -> Option<&str> {
    let rest = relative.strip_prefix("items/")?;
    if rest.contains('/') {
        return None;
    }
    rest.strip_suffix(".yaml")
}

fn bytes_map_to_file_contents(
    map: &BTreeMap<String, Option<Vec<u8>>>,
) -> BTreeMap<String, FileContent> {
    map.iter()
        .map(|(k, v)| {
            let fc = match v {
                Some(bytes) => FileContent::Bytes(bytes.clone()),
                None => FileContent::Deleted,
            };
            (k.clone(), fc)
        })
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn expand_tilde(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        return dirs::home_dir().unwrap_or(path);
    }
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    path
}

fn resolve_path(path: PathBuf) -> PathBuf {
    let expanded = expand_tilde(path);
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&expanded))
            .unwrap_or(expanded)
    };
    if let Ok(canon) = fs::canonicalize(&abs) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut rebuilt = canon_parent;
            for part in tail.into_iter().rev() {
                rebuilt.push(part);
            }
            return rebuilt;
        }
        cur = parent;
    }
    abs
}

#[cfg(unix)]
fn signature_from_meta(meta: &fs::Metadata) -> FileSig {
    use std::os::unix::fs::MetadataExt;
    FileSig {
        mtime_ns: (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128),
        size: meta.size(),
        ino: meta.ino(),
        mode: meta.mode(),
    }
}

#[cfg(not(unix))]
fn signature_from_meta(meta: &fs::Metadata) -> FileSig {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    FileSig {
        mtime_ns,
        size: meta.len(),
        ino: 0,
        mode: 0,
    }
}

fn signature_of(path: &Path) -> Option<FileSig> {
    fs::metadata(path).ok().map(|m| signature_from_meta(&m))
}

#[cfg(unix)]
type FileIdentity = (u64, u64);

#[cfg(not(unix))]
type FileIdentity = PathBuf;

#[cfg(unix)]
fn regular_file_id(path: &Path) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_file() {
        Some((meta.dev(), meta.ino()))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn regular_file_id(path: &Path) -> Option<FileIdentity> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_file() {
        fs::canonicalize(path).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::model::Priority;
    use tempfile::TempDir;

    fn sample_item(id: &str, title: &str) -> Item {
        Item {
            id: id.into(),
            item_type: "task".into(),
            title: title.into(),
            status: "todo".into(),
            parent: None,
            priority: Priority::Normal,
            focus: false,
            due: None,
            start: None,
            end: None,
            repeat: None,
            tags: vec!["alpha".into()],
            color: None,
            kb_ref: Some("scify/legibility".into()),
            blocked_by: vec![],
            order: 0.0,
            created: "2026-01-01T10:00:00+00:00".into(),
            created_by: "tester".into(),
            updated: "2026-01-01T10:00:00+00:00".into(),
            updated_by: "tester".into(),
            closed: None,
            extra: BTreeMap::new(),
            body: "Details here".into(),
            notes: vec![],
            attachments: vec![],
        }
    }

    fn init_store() -> (TempDir, Store) {
        let dir = TempDir::new().unwrap();
        let mut store = Store::new(dir.path().to_path_buf());
        store.create("tester").unwrap();
        (dir, store)
    }

    #[test]
    fn create_initializes_layout_and_initial_commit() {
        let (_dir, mut store) = init_store();
        assert!(store.exists());
        assert!(store.home().join("items").is_dir());
        assert!(store.home().join("files").is_dir());
        assert!(store.home().join("templates").is_dir());
        assert!(store.home().join("kb/sources/files").is_dir());
        assert!(store.home().join(".cache/text").is_dir());

        let cfg = store.config().unwrap();
        assert_eq!(cfg.default_type, "task");
        assert_eq!(store.template_names(), vec!["opportunity"]);
        assert!(store.template("opportunity").unwrap().is_mapping());

        let commits = store.history().log(None, None, None, None).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].summary, "Started this notebook");
        assert_eq!(commits[0].op, "init");
        assert_eq!(commits[0].plane, "tasks");
    }

    #[test]
    fn parse_item_rejects_duplicate_keys_and_round_trips() {
        let item = sample_item("ab12", "Ship v2");
        let yaml = dump_item(&item).unwrap();
        assert_eq!(parse_item(&yaml, "ab12").unwrap(), item);

        let dup = "id: ab12\ntitle: First\ntitle: Second\n";
        assert!(parse_item(dup, "ab12").is_err());
    }

    #[test]
    fn atomic_rollback_on_error_leaves_disk_and_history_clean() {
        let (_dir, mut store) = init_store();
        let head_before = store.history().head().unwrap();

        let err = store.run_change("tester", Some("Should fail"), "create", "tasks", |tx| {
            let item = sample_item("ab12", "Ephemeral");
            tx.write_item(&item)?;
            assert!(tx.items()?.contains_key("ab12"));
            tx.write_bytes(".cache/tmp.txt", Some(b"cached"), true)?;
            Err::<(), _>(BnError::invalid("boom"))
        });
        assert!(err.is_err());

        assert!(!store.home().join("items/ab12.yaml").exists());
        assert!(!store.home().join(".cache/tmp.txt").exists());
        assert_eq!(store.history().head().unwrap(), head_before);
        assert!(store.items().unwrap().is_empty());
        assert!(!store.home().join(".git/bn-journal").exists());
    }

    #[test]
    fn nested_step_rollback_leaks_no_state_and_allows_outer_commit() {
        let (_dir, mut store) = init_store();

        let (_, res) = store
            .run_change("tester", None, "create", "tasks", |tx| {
                let outer = sample_item("aa11", "Outer task");
                tx.write_item(&outer)?;
                tx.add_part("Added outer");

                let inner_res: Result<()> = tx.step(|tx| {
                    let mut modified = outer.clone();
                    modified.title = "Corrupted title".into();
                    tx.write_item(&modified)?;
                    let inner_only = sample_item("bb22", "Inner task");
                    tx.write_item(&inner_only)?;
                    tx.write_bytes(".cache/inner.bin", Some(b"sidecar"), true)?;
                    tx.add_part("Leaked part");
                    tx.set_summary("Leaked summary");
                    tx.set_undoes("deadbeef");
                    Err(BnError::invalid("inner failed"))
                });
                assert!(inner_res.is_err());

                // Verify outer tx state is 100% clean after inner failure
                assert_eq!(tx.items()?.len(), 1);
                assert_eq!(tx.items()?.get("aa11").unwrap().title, "Outer task");
                assert!(!tx.items()?.contains_key("bb22"));
                assert!(!tx.store().home().join("items/bb22.yaml").exists());
                assert!(!tx.store().home().join(".cache/inner.bin").exists());

                // Outer can still update aa11 without hitting a false Conflict
                let mut outer2 = outer.clone();
                outer2.title = "Outer updated".into();
                tx.write_item(&outer2)?;
                Ok(())
            })
            .unwrap();

        assert_eq!(res.summary, "Added outer");
        let rev = res.rev.expect("outer commit should succeed");
        let log = store.history().log(None, None, None, Some(1)).unwrap();
        assert_eq!(log[0].rev, rev);
        assert_eq!(log[0].undoes, None);
        assert!(log[0].paths.contains_key("items/aa11.yaml"));
        assert!(!log[0].paths.contains_key("items/bb22.yaml"));

        let items = store.items().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items["aa11"].title, "Outer updated");
    }

    #[test]
    fn crash_journal_recovers_uncommitted_writes() {
        let (_dir, mut store) = init_store();

        // Commit a baseline item first
        let orig = sample_item("cc33", "Original title");
        store
            .run_change("tester", Some("Create cc33"), "create", "tasks", |tx| {
                tx.write_item(&orig)
            })
            .unwrap();
        let head = store.history().head().unwrap();
        let orig_bytes = fs::read(store.home().join("items/cc33.yaml")).unwrap();

        // Simulate a mid-transaction crash: overwrite cc33 and create dd44, leaving bn-journal behind
        let half_written = b"id: cc33\ntitle: Half written\n";
        let orphan_new = b"id: dd44\ntitle: Orphan\n";
        fs::write(store.home().join("items/cc33.yaml"), half_written).unwrap();
        fs::write(store.home().join("items/dd44.yaml"), orphan_new).unwrap();

        let journal_content = format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(&head).unwrap(),
            serde_json::to_string(&(
                "items/cc33.yaml",
                Some(sha256_hex(half_written)),
                Some(blob_of(&orig_bytes)),
            ))
            .unwrap(),
            serde_json::to_string(&(
                "items/dd44.yaml",
                Some(sha256_hex(orphan_new)),
                Option::<String>::None,
            ))
            .unwrap(),
        );
        fs::write(store.home().join(".git/bn-journal"), journal_content).unwrap();

        // Next settle/run_change recovers automatically
        store.settle().unwrap();
        assert!(!store.home().join(".git/bn-journal").exists());
        assert!(!store.home().join("items/dd44.yaml").exists());
        assert_eq!(
            fs::read(store.home().join("items/cc33.yaml")).unwrap(),
            orig_bytes
        );
        assert_eq!(store.items().unwrap()["cc33"].title, "Original title");
    }

    #[test]
    fn bad_yaml_resilience_records_problem_without_hiding_valid_items() {
        let (_dir, mut store) = init_store();
        let good = sample_item("ok01", "Healthy item");
        store
            .run_change("tester", Some("Add ok01"), "create", "tasks", |tx| {
                tx.write_item(&good)
            })
            .unwrap();

        fs::write(
            store.home().join("items/bad1.yaml"),
            "title: [unterminated\n",
        )
        .unwrap();

        let items = store.items().unwrap();
        assert_eq!(items.len(), 1);
        assert!(items.contains_key("ok01"));
        assert!(store.problems().contains_key("bad1"));
    }

    #[test]
    fn settle_splits_pending_hand_edits_by_plane() {
        let (_dir, mut store) = init_store();
        let good = sample_item("hand1", "Hand-edited task");
        fs::write(
            store.home().join("items/hand1.yaml"),
            dump_item(&good).unwrap(),
        )
        .unwrap();
        fs::create_dir_all(store.home().join("kb/notes")).unwrap();
        fs::write(store.home().join("kb/notes/idea.md"), "# Idea\n").unwrap();

        store.settle().unwrap();

        let log = store.history().log(None, None, None, None).unwrap();
        assert_eq!(log.len(), 3); // init + tasks hand + kb hand
        let planes: BTreeSet<&str> = log
            .iter()
            .filter(|c| c.op == "hand")
            .map(|c| c.plane.as_str())
            .collect();
        assert_eq!(planes, BTreeSet::from(["tasks", "kb"]));
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_respects_umask_and_preserves_existing_mode() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, mut store) = init_store();

        // Reference file created directly via OpenOptions (uses kernel 0o666 & !umask)
        let ref_path = store.home().join(".cache/umask-ref");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&ref_path)
            .unwrap();
        let expected_new_mode = fs::metadata(&ref_path).unwrap().permissions().mode() & 0o777;

        store
            .run_change("tester", Some("Write file"), "edit", "tasks", |tx| {
                tx.write_bytes("files/ab12/new.txt", Some(b"hello"), false)
            })
            .unwrap();

        let new_file = store.home().join("files/ab12/new.txt");
        let actual_new_mode = fs::metadata(&new_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(actual_new_mode, expected_new_mode);

        // Existing custom mode (0o600) must be preserved across atomic replacement
        fs::set_permissions(&new_file, fs::Permissions::from_mode(0o600)).unwrap();
        store
            .run_change("tester", Some("Update file"), "edit", "tasks", |tx| {
                tx.write_bytes("files/ab12/new.txt", Some(b"updated"), false)
            })
            .unwrap();
        let preserved_mode = fs::metadata(&new_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(preserved_mode, 0o600);
    }

    #[test]
    fn file_path_blocks_traversal_and_remove_files_protects_untracked() {
        let (_dir, mut store) = init_store();
        store
            .run_change("tester", Some("Attach"), "edit", "tasks", |tx| {
                tx.write_bytes("files/ab12/doc.txt", Some(b"data"), false)
            })
            .unwrap();

        assert!(store.file_path("ab12", "doc.txt").is_ok());
        assert!(store.file_path("ab12", "../config.yaml").is_err());
        assert!(store.file_path("../etc", "passwd").is_err());

        // Put a gitignored file (`.DS_Store` is allowed, `secret.swp` is gitignored & untracked!)
        fs::write(store.home().join("files/ab12/secret.swp"), b"untracked").unwrap();
        let res = store.run_change("tester", Some("Delete"), "delete", "tasks", |tx| {
            tx.remove_files("ab12")
        });
        assert!(res.is_err());

        // Remove the untracked swap file; now remove_files succeeds cleanly
        fs::remove_file(store.home().join("files/ab12/secret.swp")).unwrap();
        store
            .run_change("tester", Some("Delete"), "delete", "tasks", |tx| {
                tx.remove_files("ab12")
            })
            .unwrap();
        assert!(!store.home().join("files/ab12").exists());
    }
}
