//! Plane 2 Knowledge Base `Vault` engine.
//!
//! Manages the centralized Markdown knowledge base under `<home>/kb/`:
//! - `kb/sources/<slug>.md` — source notes (YAML frontmatter + user Markdown, git-tracked)
//! - `kb/sources/files/<slug>.<ext>` — raw downloaded PDFs / snapshots / copied files (gitignored)
//! - `kb/<scope>/<name>.md` — plain notes and active work documents (git-tracked)
//! - `.cache/kb.sqlite` — rebuildable SQLite FTS5 + link/topic graph index (gitignored)
//! - `.cache/text/<slug>.md` — extracted searchable full text for sources (gitignored)
//!
//! All write operations acquire `.git/bn.lock` (shared with Plane 1), perform atomic file writes,
//! and auto-commit ONLY touched `kb/...` Markdown files with `Bn-Op: kb` and `Bn-Plane: kb`.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::{DateTime, Local};
use fs2::FileExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_yaml::Value as YamlValue;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use url::Url;
use walkdir::WalkDir;

use crate::error::{BnError, Candidate, Result};
use crate::kb::extract;
use crate::kb::fetch::{self, FetchedSource, HttpClient, Identified, MAX_FETCH_BYTES};
use crate::kb::frontmatter;
use crate::kb::index::{IndexedEntry, KbIndex};
use crate::kb::model::{
    Doc, DocStatus, KbEntry, ReadingStatus, ScopeSummary, SearchHit, Source, normalize_topic,
    topic_matches_scope,
};
use crate::tasks::history::{FileContent, History};
use crate::tasks::model::{clean_line, clean_tags_iter, dedup_strings, fold, slugify, stamp};

/// Maximum seconds to wait for another process holding `.git/bn.lock`.
const LOCK_PATIENCE_SECS: u64 = 30;

const DEFAULT_GITIGNORE: &str =
    ".DS_Store\n*~\n*.swp\n*.swo\n.#*\n#*#\n.cache/\nkb/sources/files/**\n";

static ARXIV_VER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)v\d+$").unwrap());

/// Filter options for listing KB entries.
#[derive(Debug, Clone, Default)]
pub struct KbFilter {
    /// Hierarchical scope match: `"scify"` matches `scify/...` paths and topics matching `scify` or `scify/...`.
    pub scope: Option<String>,
    pub sources_only: bool,
    pub notes_only: bool,
    /// Docs with `status` in `{Planned, Active, Pending}`.
    pub active_only: bool,
    pub doc_status: Option<DocStatus>,
    pub reading_status: Option<ReadingStatus>,
    pub kind: Option<String>,
    pub tag: Option<String>,
    /// Sources with empty `topics`.
    pub unfiled: bool,
}

/// Patch of frontmatter metadata for a [`Source`].
#[derive(Debug, Clone, Default)]
pub struct SourceMetaPatch {
    pub title: Option<String>,
    pub reading_status: Option<ReadingStatus>,
    pub topics: Option<Vec<String>>,
    pub add_topics: Vec<String>,
    pub remove_topics: Vec<String>,
    pub tags: Option<Vec<String>>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
    pub authors: Option<Vec<String>>,
    pub year: Option<Option<i32>>,
    pub venue: Option<Option<String>>,
    pub url: Option<Option<String>>,
}

/// Patch of frontmatter metadata for a [`Doc`].
#[derive(Debug, Clone, Default)]
pub struct DocMetaPatch {
    pub title: Option<String>,
    pub status: Option<Option<DocStatus>>,
    pub kind: Option<Option<String>>,
    pub repo: Option<Option<String>>,
    pub topics: Option<Vec<String>>,
    pub add_topics: Vec<String>,
    pub remove_topics: Vec<String>,
    pub tags: Option<Vec<String>>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
}

/// Resolved target for opening a KB entry natively.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpenTarget {
    /// Absolute path to a local PDF/HTML/file or external linked file.
    File(PathBuf),
    /// Remote URL when no local artifact exists.
    Url(String),
    /// Absolute path to the `.md` document itself.
    Markdown(PathBuf),
}

/// Report returned by [`Vault::move_entry`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveReport {
    pub entry: KbEntry,
    /// Previous kb-relative path, e.g. `"scify/old.md"`.
    pub old_path: String,
    /// New kb-relative path, e.g. `"scify/legibility/new.md"`.
    pub new_path: String,
    /// Kb-relative paths of files whose `[[wikilinks]]` were rewritten.
    pub updated_files: Vec<String>,
}

/// Diagnostic finding returned by [`Vault::doctor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KbProblem {
    pub path: Option<String>,
    pub message: String,
}

/// Outcome of adding a source to the vault.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddSourceOutcome {
    pub source: Source,
    pub deduplicated: bool,
    pub warning: Option<String>,
}

struct LockGuard(File);

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// High-level Plane 2 Knowledge Base engine.
pub struct Vault {
    home: PathBuf,
    actor: String,
    history: History,
    index: KbIndex,
}

impl Vault {
    /// Open (or initialize) a Knowledge Base vault inside `home`.
    ///
    /// Ensures `kb/`, `kb/sources/`, `kb/sources/files/`, and `.cache/text/` exist,
    /// initializes git with `.gitignore` if `.git/` is absent, opens `.cache/kb.sqlite`,
    /// and runs an incremental [`Vault::sync_index`] so external editor changes are visible.
    pub fn open(home: impl AsRef<Path>, actor: impl Into<String>) -> Result<Self> {
        let home = resolve_home_path(home.as_ref());
        let actor = actor.into();

        for sub in ["kb", "kb/sources", "kb/sources/files", ".cache/text"] {
            fs::create_dir_all(home.join(sub))?;
        }

        let history = History::new(home.clone());
        let git_was_missing = !home.join(".git").is_dir();
        if git_was_missing {
            history.init()?;
        }

        let gitignore_changed = ensure_gitignore(&home)?;
        if git_was_missing && gitignore_changed {
            let mut init_files = BTreeMap::new();
            init_files.insert(
                ".gitignore".to_string(),
                FileContent::Path(home.join(".gitignore")),
            );
            history.commit("Initialized KB repository", &actor, "init", "kb", None, &init_files)?;
        }

        let db_path = home.join(".cache").join("kb.sqlite");
        let index = KbIndex::open(&db_path)?;

        let mut vault = Self {
            home,
            actor,
            history,
            index,
        };
        vault.sync_index()?;
        Ok(vault)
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

    pub fn kb_dir(&self) -> PathBuf {
        self.home.join("kb")
    }

    pub fn sources_dir(&self) -> PathBuf {
        self.home.join("kb").join("sources")
    }

    pub fn files_dir(&self) -> PathBuf {
        self.home.join("kb").join("sources").join("files")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.home.join(".cache")
    }

    pub fn text_cache_dir(&self) -> PathBuf {
        self.home.join(".cache").join("text")
    }

    pub fn db_path(&self) -> PathBuf {
        self.home.join(".cache").join("kb.sqlite")
    }

    /// Resolve a `kb/`-relative path (e.g. `"sources/smith-2025.md"` or `"scify/legibility/index.md"`)
    /// to an absolute path on disk, rejecting path traversal (`..`, absolute paths, null bytes).
    pub fn abs_path(&self, kb_rel_path: &str) -> Result<PathBuf> {
        let clean = validate_kb_rel_path(kb_rel_path)?;
        Ok(self.kb_dir().join(clean))
    }

    /// Incrementally synchronize `.cache/kb.sqlite` with all Markdown files under `kb/`.
    ///
    /// Returns the number of added, updated, or deleted index entries.
    pub fn sync_index(&mut self) -> Result<usize> {
        let disk_files = self.walk_kb_markdown_files()?;
        let disk_set: HashSet<&str> = disk_files.iter().map(|(p, _)| p.as_str()).collect();
        let indexed_paths = self.index.all_paths()?;

        // Fast bulk rebuild path when the index is completely empty and disk has entries.
        if indexed_paths.is_empty() && !disk_files.is_empty() {
            let owned = self.load_owned_index_rows(&disk_files);
            let refs: Vec<IndexedEntry<'_>> = owned.iter().map(OwnedIndexRow::as_ref).collect();
            self.index.rebuild(&refs)?;
            return Ok(owned.len());
        }

        let mut changed = 0usize;

        for old_path in &indexed_paths {
            if !disk_set.contains(old_path.as_str()) {
                self.index.remove(old_path)?;
                changed += 1;
            }
        }

        for (rel_path, abs_path) in &disk_files {
            let Ok(meta) = fs::metadata(abs_path) else {
                continue;
            };
            let (mtime_ns, file_size) = self.effective_stat(rel_path, &meta);
            if let Some((cached_mtime, cached_size)) = self.index.cached_stat(rel_path)? {
                if cached_mtime == mtime_ns && cached_size == file_size {
                    continue;
                }
            }

            let Ok(entry) = self.parse_entry_from_disk(rel_path) else {
                // Remove stale index rows if a previously indexed file became unparseable;
                // `doctor()` will report the parse error cleanly.
                let _ = self.index.remove(rel_path);
                changed += 1;
                continue;
            };
            let links = frontmatter::extract_links(entry.body());
            let extracted = match &entry {
                KbEntry::Source(s) => self.extracted_text(&s.slug).unwrap_or_default(),
                KbEntry::Doc(_) => String::new(),
            };
            let item = IndexedEntry {
                entry: &entry,
                links: &links,
                extracted_text: &extracted,
                mtime_ns,
                file_size,
            };
            self.index.upsert(&item)?;
            changed += 1;
        }

        Ok(changed)
    }

    /// Fully rebuild `.cache/kb.sqlite`, optionally re-running text extraction for local source files.
    pub fn rebuild_index(&mut self, re_extract: bool) -> Result<usize> {
        let disk_files = self.walk_kb_markdown_files()?;

        if re_extract {
            fs::create_dir_all(self.text_cache_dir())?;
            for (rel_path, _) in &disk_files {
                if !is_source_rel_path(rel_path) {
                    continue;
                }
                let Ok(KbEntry::Source(source)) = self.parse_entry_from_disk(rel_path) else {
                    continue;
                };
                if let Some(artifact) = self.resolve_source_file_path(&source) {
                    if artifact.is_file() {
                        if let Ok(Some(text)) = extract::extract_local_file(&artifact) {
                            if !text.trim().is_empty() {
                                let cache_path =
                                    self.text_cache_dir().join(format!("{}.md", source.slug));
                                let _ = atomic_write(&cache_path, text.as_bytes());
                            }
                        }
                    }
                }
            }
        }

        let owned = self.load_owned_index_rows(&disk_files);
        let refs: Vec<IndexedEntry<'_>> = owned.iter().map(OwnedIndexRow::as_ref).collect();
        self.index.rebuild(&refs)?;
        Ok(owned.len())
    }

    /// List KB entries matching `filter`, sorted with scope index and active work docs first.
    pub fn list_entries(&mut self, filter: &KbFilter) -> Result<Vec<KbEntry>> {
        self.sync_index()?;
        let entries = self.load_all_entries()?;

        let norm_scope = filter
            .scope
            .as_deref()
            .map(normalize_topic)
            .filter(|s| !s.is_empty());
        let norm_kind = filter
            .kind
            .as_deref()
            .map(|k| k.trim().to_ascii_lowercase())
            .filter(|k| !k.is_empty());
        let norm_tag = filter
            .tag
            .as_deref()
            .map(|t| t.trim().trim_start_matches('#').to_ascii_lowercase())
            .filter(|t| !t.is_empty());

        let mut matched: Vec<KbEntry> = entries
            .into_iter()
            .filter(|entry| {
                if filter.sources_only && !entry.is_source() {
                    return false;
                }
                if filter.notes_only && entry.is_source() {
                    return false;
                }
                if filter.active_only {
                    match entry {
                        KbEntry::Doc(d) if d.status.is_some_and(DocStatus::is_live) => {}
                        _ => return false,
                    }
                }
                if let Some(want_ds) = filter.doc_status {
                    match entry {
                        KbEntry::Doc(d) if d.status == Some(want_ds) => {}
                        _ => return false,
                    }
                }
                if let Some(want_rs) = filter.reading_status {
                    match entry {
                        KbEntry::Source(s) if s.status == want_rs => {}
                        _ => return false,
                    }
                }
                if filter.unfiled {
                    match entry {
                        KbEntry::Source(s) if s.topics.is_empty() => {}
                        _ => return false,
                    }
                }
                if let Some(ref sc) = norm_scope {
                    let in_topics = entry.topics().iter().any(|t| topic_matches_scope(t, sc));
                    let in_doc_scope = match entry {
                        KbEntry::Doc(d) => {
                            !d.scope.is_empty() && topic_matches_scope(&d.scope, sc)
                        }
                        KbEntry::Source(_) => false,
                    };
                    if !in_topics && !in_doc_scope {
                        return false;
                    }
                }
                if let Some(ref want_k) = norm_kind {
                    let entry_kind = match entry {
                        KbEntry::Source(s) => Some(s.kind.as_str().to_string()),
                        KbEntry::Doc(d) => d.kind.as_deref().map(|k| k.to_ascii_lowercase()),
                    };
                    if entry_kind.as_deref() != Some(want_k.as_str()) {
                        return false;
                    }
                }
                if let Some(ref want_t) = norm_tag {
                    let tags = match entry {
                        KbEntry::Source(s) => &s.tags,
                        KbEntry::Doc(d) => &d.tags,
                    };
                    if !tags.iter().any(|t| t.eq_ignore_ascii_case(want_t)) {
                        return false;
                    }
                }
                true
            })
            .collect();

        matched.sort_by(|a, b| {
            entry_sort_group(a)
                .cmp(&entry_sort_group(b))
                .then_with(|| b.updated().cmp(a.updated()))
                .then_with(|| fold(a.title()).cmp(&fold(b.title())))
                .then_with(|| a.path().cmp(b.path()))
        });

        Ok(matched)
    }

    /// Read and parse a single KB entry directly from disk by its `kb/`-relative path.
    pub fn get_entry(&mut self, kb_rel_path: &str) -> Result<KbEntry> {
        let clean = validate_kb_rel_path(kb_rel_path)?;
        self.parse_entry_from_disk(&clean)
    }

    /// Resolve a flexible user reference (`path`, `path-without-.md`, `scope`, `source-slug`,
    /// unique stem/suffix, or title) into a [`KbEntry`].
    pub fn resolve(&mut self, ref_str: &str) -> Result<KbEntry> {
        self.sync_index()?;
        let cleaned = clean_user_ref(ref_str);
        if cleaned.is_empty() {
            return Err(BnError::not_found("empty KB reference"));
        }

        let folded_ref = fold(&cleaned);
        let folded_no_ext = folded_ref
            .strip_suffix(".md")
            .unwrap_or(&folded_ref)
            .to_string();

        let entries = self.load_all_entries()?;

        // 1. Exact kb_rel_path
        let exact: Vec<&KbEntry> = entries
            .iter()
            .filter(|e| fold(e.path()) == folded_ref)
            .collect();
        if let Some(res) = pick_unique(ref_str, exact)? {
            return Ok(res);
        }

        // 2. Exact kb_rel_path with `.md` appended
        let with_md = format!("{folded_no_ext}.md");
        let md_matches: Vec<&KbEntry> = entries
            .iter()
            .filter(|e| fold(e.path()) == with_md)
            .collect();
        if let Some(res) = pick_unique(ref_str, md_matches)? {
            return Ok(res);
        }

        // 3. `<ref>/index.md`
        let scope_index = format!("{folded_no_ext}/index.md");
        let idx_matches: Vec<&KbEntry> = entries
            .iter()
            .filter(|e| fold(e.path()) == scope_index)
            .collect();
        if let Some(res) = pick_unique(ref_str, idx_matches)? {
            return Ok(res);
        }

        // 4. `sources/<ref>.md`
        let source_path = format!("sources/{folded_no_ext}.md");
        let src_matches: Vec<&KbEntry> = entries
            .iter()
            .filter(|e| fold(e.path()) == source_path)
            .collect();
        if let Some(res) = pick_unique(ref_str, src_matches)? {
            return Ok(res);
        }

        // 5. Folded stem or path suffix match
        let suffix_with_md = format!("/{folded_no_ext}.md");
        let stem_matches: Vec<&KbEntry> = entries
            .iter()
            .filter(|e| {
                let fp = fold(e.path());
                fold(e.slug()) == folded_no_ext || fp.ends_with(&suffix_with_md)
            })
            .collect();
        if let Some(res) = pick_unique(ref_str, stem_matches)? {
            return Ok(res);
        }

        // 5b. Folded slug prefix match (e.g. `ortiz` -> `ortiz-2025-legible-sensor-placement`)
        if !folded_no_ext.is_empty() && !folded_no_ext.contains('/') {
            let slug_prefix_matches: Vec<&KbEntry> = entries
                .iter()
                .filter(|e| fold(e.slug()).starts_with(&folded_no_ext))
                .collect();
            if let Some(res) = pick_unique(ref_str, slug_prefix_matches)? {
                return Ok(res);
            }
        }

        // 6. Exact folded title match
        let title_exact: Vec<&KbEntry> = entries
            .iter()
            .filter(|e| fold(e.title()) == folded_ref)
            .collect();
        if let Some(res) = pick_unique(ref_str, title_exact)? {
            return Ok(res);
        }

        // 7a. Title prefix match
        let title_prefix: Vec<&KbEntry> = entries
            .iter()
            .filter(|e| fold(e.title()).starts_with(&folded_ref))
            .collect();
        if let Some(res) = pick_unique(ref_str, title_prefix)? {
            return Ok(res);
        }

        // 7b. Title substring match
        let title_sub: Vec<&KbEntry> = entries
            .iter()
            .filter(|e| fold(e.title()).contains(&folded_ref))
            .collect();
        if let Some(res) = pick_unique(ref_str, title_sub)? {
            return Ok(res);
        }

        Err(BnError::not_found(format!(
            "no KB entry matching “{ref_str}”"
        )))
    }

    /// Return hierarchical scope summaries across the vault.
    pub fn scopes(&mut self) -> Result<Vec<ScopeSummary>> {
        self.sync_index()?;
        self.index.scopes()
    }

    /// Persist a [`FetchedSource`] into `kb/sources/`, deduplicating by arXiv ID, DOI, URL, or file hash.
    pub fn add_source_from_fetched(
        &mut self,
        fetched: FetchedSource,
        topics: &[String],
        tags: &[String],
        title_override: Option<&str>,
        link_local_only: bool,
    ) -> Result<AddSourceOutcome> {
        let new_topics = dedup_strings(topics.iter().map(|t| normalize_topic(t)));
        let new_tags = clean_tags_iter(tags.iter().map(String::as_str));
        let warning = if fetched.trouble.is_empty() {
            None
        } else {
            Some(fetched.trouble.join("; "))
        };

        // Resolve local file bytes / hash before taking the lock.
        let mut local_bytes_opt: Option<Vec<u8>> = None;
        let incoming_hash: Option<String> = if let Some(ref bytes) = fetched.raw_bytes {
            Some(sha256_hex(bytes))
        } else if let Some(ref lp) = fetched.local_path {
            if !lp.is_file() {
                return Err(BnError::not_found(format!(
                    "local file not found: {}",
                    lp.display()
                )));
            }
            let meta = fs::metadata(lp)?;
            if meta.len() <= MAX_FETCH_BYTES as u64 {
                let bytes = fs::read(lp)?;
                let h = sha256_hex(&bytes);
                if !link_local_only {
                    local_bytes_opt = Some(bytes);
                }
                Some(h)
            } else if !link_local_only {
                return Err(BnError::invalid(format!(
                    "local file {} ({} bytes) exceeds {} byte limit; pass --link to reference it in place",
                    lp.display(),
                    meta.len(),
                    MAX_FETCH_BYTES
                )));
            } else {
                None
            }
        } else {
            None
        };

        let _lock = self.acquire_lock()?;

        // Check existing sources for deduplication.
        if let Some(existing) = self.find_duplicate_source(&fetched, incoming_hash.as_deref())? {
            let mut merged_topics = existing.topics.clone();
            for t in &new_topics {
                if !merged_topics.contains(t) {
                    merged_topics.push(t.clone());
                }
            }
            let mut merged_tags = existing.tags.clone();
            for t in &new_tags {
                if !merged_tags.contains(t) {
                    merged_tags.push(t.clone());
                }
            }

            let abs = self.abs_path(&existing.path)?;
            let mut changed = false;
            if merged_topics != existing.topics || merged_tags != existing.tags {
                let raw = fs::read_to_string(&abs)?;
                let mut updates: BTreeMap<String, Option<YamlValue>> = BTreeMap::new();
                if merged_topics != existing.topics {
                    updates.insert("topics".to_string(), yaml_opt_string_seq(&merged_topics));
                }
                if merged_tags != existing.tags {
                    updates.insert("tags".to_string(), yaml_opt_string_seq(&merged_tags));
                }
                let updated_text = frontmatter::update_frontmatter_keys(&raw, &updates)?;
                if updated_text != raw {
                    atomic_write(&abs, updated_text.as_bytes())?;
                    changed = true;
                }
            }

            // Populate extracted text cache if previously missing.
            if self.extracted_text_path(&existing.slug).is_none() {
                if let Some(ref text) = fetched.extracted_text {
                    if !text.trim().is_empty() {
                        let cache_path =
                            self.text_cache_dir().join(format!("{}.md", existing.slug));
                        atomic_write(&cache_path, text.as_bytes())?;
                    }
                }
            }

            if changed {
                let mut commit_files = BTreeMap::new();
                commit_files.insert(format!("kb/{}", existing.path), FileContent::Path(abs));
                self.commit_kb_changes(
                    &commit_files,
                    &format!("Updated source topics: {}", existing.title),
                )?;
            }

            drop(_lock);
            self.sync_index()?;
            let refreshed = match self.get_entry(&existing.path)? {
                KbEntry::Source(s) => s,
                KbEntry::Doc(_) => existing,
            };
            return Ok(AddSourceOutcome {
                source: refreshed,
                deduplicated: true,
                warning,
            });
        }

        // Brand-new source.
        let effective_title = title_override
            .map(clean_line)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let t = clean_line(&fetched.title);
                if t.is_empty() { None } else { Some(t) }
            })
            .unwrap_or_else(|| "Untitled Source".to_string());

        let base_slug = build_source_slug(&fetched, &effective_title);
        let slug = self.allocate_unique_source_slug(&base_slug)?;
        let rel_path = format!("sources/{slug}.md");

        // Store or link raw artifact.
        let ext = fetched
            .raw_ext
            .as_deref()
            .or_else(|| {
                fetched
                    .local_path
                    .as_deref()
                    .and_then(|p| p.extension())
                    .and_then(|e| e.to_str())
            })
            .map(clean_ext)
            .filter(|e| !e.is_empty());

        let mut file_field: Option<String> = None;
        let mut artifact_abs: Option<PathBuf> = None;

        if link_local_only {
            if let Some(ref lp) = fetched.local_path {
                file_field = Some(lp.to_string_lossy().into_owned());
                artifact_abs = Some(lp.clone());
            }
        } else if let Some(ref bytes) = fetched.raw_bytes {
            let file_ext = ext.as_deref().unwrap_or("bin");
            let filename = format!("{slug}.{file_ext}");
            let dest = self.files_dir().join(&filename);
            atomic_write(&dest, bytes)?;
            file_field = Some(format!("sources/files/{filename}"));
            artifact_abs = Some(dest);
        } else if let Some(ref lp) = fetched.local_path {
            if let Ok(rel_in_files) = lp.strip_prefix(self.files_dir()) {
                let rel_str = path_to_slash(rel_in_files);
                file_field = Some(format!("sources/files/{rel_str}"));
                artifact_abs = Some(lp.clone());
            } else {
                let file_ext = ext.as_deref().unwrap_or("bin");
                let filename = format!("{slug}.{file_ext}");
                let dest = self.files_dir().join(&filename);
                if let Some(ref bytes) = local_bytes_opt {
                    atomic_write(&dest, bytes)?;
                } else {
                    fs::create_dir_all(self.files_dir())?;
                    fs::copy(lp, &dest)?;
                }
                file_field = Some(format!("sources/files/{filename}"));
                artifact_abs = Some(dest);
            }
        }

        // Write extracted searchable full text to `.cache/text/<slug>.md`,
        // falling back to fetched abstract_text when full PDF/HTML extraction was unavailable.
        let extracted_opt = match fetched.extracted_text {
            Some(ref t) if !t.trim().is_empty() => Some(t.clone()),
            _ => artifact_abs
                .as_deref()
                .and_then(|p| extract::extract_local_file(p).ok().flatten())
                .filter(|t| !t.trim().is_empty())
                .or_else(|| {
                    fetched
                        .abstract_text
                        .as_ref()
                        .filter(|a| !a.trim().is_empty())
                        .cloned()
                }),
        };
        if let Some(ref text) = extracted_opt {
            let cache_path = self.text_cache_dir().join(format!("{slug}.md"));
            atomic_write(&cache_path, text.as_bytes())?;
        }

        let now = Local::now();
        let mut extra = BTreeMap::new();
        extra.insert(
            "added".to_string(),
            serde_json::Value::String(now.format("%Y-%m-%d").to_string()),
        );

        let source = Source {
            path: rel_path.clone(),
            slug: slug.clone(),
            title: effective_title.clone(),
            kind: fetched.kind,
            status: ReadingStatus::Unread,
            authors: fetched.authors,
            year: fetched.year,
            venue: fetched.venue,
            url: fetched.url,
            doi: fetched.doi,
            arxiv: fetched.arxiv,
            file: file_field,
            hash: incoming_hash,
            topics: new_topics,
            tags: new_tags,
            updated: stamp(now),
            extra,
            body: String::new(),
        };

        let rendered = frontmatter::render_source(&source, None);
        let md_abs = self.abs_path(&rel_path)?;
        atomic_write(&md_abs, rendered.as_bytes())?;

        let mut commit_files = BTreeMap::new();
        commit_files.insert(format!("kb/{rel_path}"), FileContent::Bytes(rendered.into_bytes()));
        self.commit_kb_changes(&commit_files, &format!("Added source: {effective_title}"))?;

        drop(_lock);
        self.sync_index()?;
        let parsed = match self.get_entry(&rel_path)? {
            KbEntry::Source(s) => s,
            KbEntry::Doc(_) => source,
        };

        Ok(AddSourceOutcome {
            source: parsed,
            deduplicated: false,
            warning,
        })
    }

    /// Fetch and add a source from a raw user input (URL, arXiv ID, DOI, tweet URL, or local file).
    ///
    /// If `no_fetch` is `false` and fetching a remote URL/arXiv/DOI fails due to network/HTTP error,
    /// gracefully falls back to saving an unfetched stub with `warning: Some(...)`. Missing local
    /// files and invalid/blocked URLs always return an error.
    #[allow(clippy::too_many_arguments)]
    pub fn add_source_input(
        &mut self,
        input: &str,
        client: &dyn HttpClient,
        topics: &[String],
        tags: &[String],
        title_override: Option<&str>,
        link_local_only: bool,
        no_fetch: bool,
    ) -> Result<AddSourceOutcome> {
        let identified = fetch::identify(input)?;
        if let Identified::LocalFile(ref path) = identified {
            if !path.is_file() {
                return Err(BnError::not_found(format!(
                    "local file not found: {}",
                    path.display()
                )));
            }
        }

        let fetched = if no_fetch {
            fetch::unfetched(input, None)?
        } else {
            match fetch::fetch_with(input, None, client) {
                Ok(f) => f,
                Err(err) => {
                    if matches!(identified, Identified::LocalFile(_))
                        || matches!(err, BnError::Invalid(_) | BnError::NotFound(_))
                    {
                        return Err(err);
                    }
                    let mut stub = fetch::unfetched(input, None)?;
                    stub.trouble.push(err.to_string());
                    stub
                }
            }
        };

        self.add_source_from_fetched(fetched, topics, tags, title_override, link_local_only)
    }

    /// Create a new Markdown note or active work document in `kb/`.
    ///
    /// Returns [`BnError::Conflict`] if a file already exists at the resolved target path.
    #[allow(clippy::too_many_arguments)]
    pub fn create_note(
        &mut self,
        path_or_title: &str,
        scope: Option<&str>,
        status: Option<DocStatus>,
        kind: Option<&str>,
        repo: Option<&str>,
        topics: &[String],
        tags: &[String],
        body: Option<&str>,
    ) -> Result<Doc> {
        let (doc, created) = self.create_note_inner(
            path_or_title,
            scope,
            status,
            kind,
            repo,
            topics,
            tags,
            body,
            false,
        )?;
        debug_assert!(created);
        Ok(doc)
    }

    /// Open an existing note at `path_or_title` or create it if absent.
    ///
    /// Returns `(doc, created)`.
    #[allow(clippy::too_many_arguments)]
    pub fn open_or_create_note(
        &mut self,
        path_or_title: &str,
        scope: Option<&str>,
        status: Option<DocStatus>,
        kind: Option<&str>,
        repo: Option<&str>,
        topics: &[String],
        tags: &[String],
        body: Option<&str>,
    ) -> Result<(Doc, bool)> {
        self.create_note_inner(
            path_or_title,
            scope,
            status,
            kind,
            repo,
            topics,
            tags,
            body,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_note_inner(
        &mut self,
        path_or_title: &str,
        scope: Option<&str>,
        status: Option<DocStatus>,
        kind: Option<&str>,
        repo: Option<&str>,
        topics: &[String],
        tags: &[String],
        body: Option<&str>,
        allow_existing: bool,
    ) -> Result<(Doc, bool)> {
        let (rel_path, derived_title) = resolve_note_target(path_or_title, scope, body)?;
        if is_source_rel_path(&rel_path) || is_source_files_path(&rel_path) {
            return Err(BnError::invalid(format!(
                "cannot create a note inside sources/ ({rel_path}); use add_source instead"
            )));
        }

        let abs = self.abs_path(&rel_path)?;
        let _lock = self.acquire_lock()?;

        if abs.exists() {
            if allow_existing {
                drop(_lock);
                self.sync_index()?;
                let existing = match self.get_entry(&rel_path)? {
                    KbEntry::Doc(d) => d,
                    KbEntry::Source(_) => {
                        return Err(BnError::conflict(format!(
                            "path already exists as a source: {rel_path}"
                        )));
                    }
                };
                return Ok((existing, false));
            }
            return Err(BnError::conflict(format!(
                "note already exists: {rel_path}"
            )));
        }

        let slug = slug_from_rel_path(&rel_path);
        let doc_scope = scope_from_rel_path(&rel_path);
        let mut all_topics = Vec::new();
        if !doc_scope.is_empty() {
            all_topics.push(doc_scope.clone());
        }
        all_topics.extend(topics.iter().map(|t| normalize_topic(t)));
        let clean_topics = dedup_strings(all_topics);
        let clean_tags = clean_tags_iter(tags.iter().map(String::as_str));

        let body_text = match body {
            Some(b) => b.to_string(),
            None => format!("# {derived_title}\n"),
        };

        let doc = Doc {
            path: rel_path.clone(),
            slug,
            title: derived_title.clone(),
            scope: doc_scope,
            topics: clean_topics,
            kind: kind.map(clean_line).filter(|s| !s.is_empty()),
            status,
            repo: repo.map(clean_line).filter(|s| !s.is_empty()),
            tags: clean_tags,
            updated: stamp(Local::now()),
            extra: BTreeMap::new(),
            body: body_text,
        };

        let rendered = frontmatter::render_doc(&doc, None);
        atomic_write(&abs, rendered.as_bytes())?;

        let mut commit_files = BTreeMap::new();
        commit_files.insert(format!("kb/{rel_path}"), FileContent::Bytes(rendered.into_bytes()));
        self.commit_kb_changes(&commit_files, &format!("Created note: {derived_title}"))?;

        drop(_lock);
        self.sync_index()?;
        let parsed = match self.get_entry(&rel_path)? {
            KbEntry::Doc(d) => d,
            KbEntry::Source(_) => doc,
        };
        Ok((parsed, true))
    }

    /// Losslessly update frontmatter metadata on a [`Source`], preserving user prose byte-for-byte.
    pub fn update_source_meta(
        &mut self,
        ref_str: &str,
        patch: SourceMetaPatch,
    ) -> Result<Source> {
        let entry = self.resolve(ref_str)?;
        let path = match entry {
            KbEntry::Source(s) => s.path,
            KbEntry::Doc(d) => {
                return Err(BnError::invalid(format!(
                    "“{}” is a document, not a source",
                    d.path
                )));
            }
        };

        let _lock = self.acquire_lock()?;
        let abs = self.abs_path(&path)?;
        let raw = fs::read_to_string(&abs)?;
        let meta = fs::metadata(&abs)?;
        let current = frontmatter::parse_source(&raw, &path, &updated_from_meta(&meta))?;

        let mut updates: BTreeMap<String, Option<YamlValue>> = BTreeMap::new();

        if let Some(title) = patch.title {
            let cleaned = clean_line(&title);
            if cleaned.is_empty() {
                return Err(BnError::invalid("source title cannot be empty"));
            }
            updates.insert("title".to_string(), Some(YamlValue::String(cleaned)));
        }

        if let Some(status) = patch.reading_status {
            updates.insert(
                "status".to_string(),
                Some(YamlValue::String(status.as_str().to_string())),
            );
        }

        if patch.topics.is_some()
            || !patch.add_topics.is_empty()
            || !patch.remove_topics.is_empty()
        {
            let next_topics = apply_list_patch(
                patch.topics.unwrap_or(current.topics.clone()),
                &patch.add_topics,
                &patch.remove_topics,
                normalize_topic,
            );
            updates.insert("topics".to_string(), yaml_opt_string_seq(&next_topics));
        }

        if patch.tags.is_some() || !patch.add_tags.is_empty() || !patch.remove_tags.is_empty() {
            let base = patch.tags.unwrap_or(current.tags.clone());
            let next_tags = apply_tag_patch(base, &patch.add_tags, &patch.remove_tags);
            updates.insert("tags".to_string(), yaml_opt_string_seq(&next_tags));
        }

        if let Some(authors) = patch.authors {
            let cleaned = dedup_strings(authors.into_iter().map(|a| clean_line(&a)));
            updates.insert("authors".to_string(), yaml_opt_string_seq(&cleaned));
        }

        if let Some(year_opt) = patch.year {
            updates.insert(
                "year".to_string(),
                year_opt.map(|y| YamlValue::Number(i64::from(y).into())),
            );
        }

        if let Some(venue_opt) = patch.venue {
            let val = venue_opt
                .map(|v| clean_line(&v))
                .filter(|s| !s.is_empty())
                .map(YamlValue::String);
            updates.insert("venue".to_string(), val);
        }

        if let Some(url_opt) = patch.url {
            let val = url_opt
                .map(|u| clean_line(&u))
                .filter(|s| !s.is_empty())
                .map(YamlValue::String);
            updates.insert("url".to_string(), val);
        }

        let updated_text = frontmatter::update_frontmatter_keys(&raw, &updates)?;
        if updated_text != raw {
            atomic_write(&abs, updated_text.as_bytes())?;
            let mut commit_files = BTreeMap::new();
            commit_files.insert(
                format!("kb/{path}"),
                FileContent::Bytes(updated_text.into_bytes()),
            );
            self.commit_kb_changes(
                &commit_files,
                &format!("Updated source metadata: {}", current.title),
            )?;
        }

        drop(_lock);
        self.sync_index()?;
        match self.get_entry(&path)? {
            KbEntry::Source(s) => Ok(s),
            KbEntry::Doc(_) => Err(BnError::kb(format!("unexpected entry type at {path}"))),
        }
    }

    /// Losslessly update frontmatter metadata on a [`Doc`], preserving user prose byte-for-byte.
    pub fn update_doc_meta(&mut self, ref_str: &str, patch: DocMetaPatch) -> Result<Doc> {
        let entry = self.resolve(ref_str)?;
        let path = match entry {
            KbEntry::Doc(d) => d.path,
            KbEntry::Source(s) => {
                return Err(BnError::invalid(format!(
                    "“{}” is a source, not a document",
                    s.path
                )));
            }
        };

        let _lock = self.acquire_lock()?;
        let abs = self.abs_path(&path)?;
        let raw = fs::read_to_string(&abs)?;
        let meta = fs::metadata(&abs)?;
        let current = frontmatter::parse_doc(&raw, &path, &updated_from_meta(&meta))?;

        let mut updates: BTreeMap<String, Option<YamlValue>> = BTreeMap::new();

        if let Some(title) = patch.title {
            let cleaned = clean_line(&title);
            if cleaned.is_empty() {
                return Err(BnError::invalid("document title cannot be empty"));
            }
            updates.insert("title".to_string(), Some(YamlValue::String(cleaned)));
        }

        if let Some(status_opt) = patch.status {
            updates.insert(
                "status".to_string(),
                status_opt.map(|s| YamlValue::String(s.as_str().to_string())),
            );
        }

        if let Some(kind_opt) = patch.kind {
            let val = kind_opt
                .map(|k| clean_line(&k))
                .filter(|s| !s.is_empty())
                .map(YamlValue::String);
            updates.insert("kind".to_string(), val);
        }

        if let Some(repo_opt) = patch.repo {
            let val = repo_opt
                .map(|r| clean_line(&r))
                .filter(|s| !s.is_empty())
                .map(YamlValue::String);
            updates.insert("repo".to_string(), val);
        }

        if patch.topics.is_some()
            || !patch.add_topics.is_empty()
            || !patch.remove_topics.is_empty()
        {
            let norm_scope = normalize_topic(&current.scope);
            let existing_extra: Vec<String> = current
                .topics
                .iter()
                .filter(|t| **t != norm_scope)
                .cloned()
                .collect();
            let base = patch.topics.unwrap_or(existing_extra);
            let next_extra: Vec<String> =
                apply_list_patch(base, &patch.add_topics, &patch.remove_topics, normalize_topic)
                    .into_iter()
                    .filter(|t| *t != norm_scope)
                    .collect();
            updates.insert("topics".to_string(), yaml_opt_string_seq(&next_extra));
        }

        if patch.tags.is_some() || !patch.add_tags.is_empty() || !patch.remove_tags.is_empty() {
            let base = patch.tags.unwrap_or(current.tags.clone());
            let next_tags = apply_tag_patch(base, &patch.add_tags, &patch.remove_tags);
            updates.insert("tags".to_string(), yaml_opt_string_seq(&next_tags));
        }

        let updated_text = frontmatter::update_frontmatter_keys(&raw, &updates)?;
        if updated_text != raw {
            atomic_write(&abs, updated_text.as_bytes())?;
            let mut commit_files = BTreeMap::new();
            commit_files.insert(
                format!("kb/{path}"),
                FileContent::Bytes(updated_text.into_bytes()),
            );
            self.commit_kb_changes(
                &commit_files,
                &format!("Updated document metadata: {}", current.title),
            )?;
        }

        drop(_lock);
        self.sync_index()?;
        match self.get_entry(&path)? {
            KbEntry::Doc(d) => Ok(d),
            KbEntry::Source(_) => Err(BnError::kb(format!("unexpected entry type at {path}"))),
        }
    }

    /// Losslessly update the Markdown body of an existing KB entry while preserving its
    /// YAML frontmatter byte-for-byte.
    ///
    /// Writes atomically under `.git/bn.lock`, auto-commits `kb/<path>` with `Bn-Plane: kb`,
    /// synchronizes `.cache/kb.sqlite`, and returns the refreshed [`KbEntry`].
    pub fn update_entry_body(&mut self, kb_rel_path: &str, new_body: &str) -> Result<KbEntry> {
        let clean = validate_kb_rel_path(kb_rel_path)?;
        if is_source_files_path(&clean) {
            return Err(BnError::invalid(
                "cannot edit binary files inside kb/sources/files/",
            ));
        }

        let _lock = self.acquire_lock()?;
        let abs = self.abs_path(&clean)?;
        if !abs.is_file() {
            return Err(BnError::not_found(format!("KB entry not found: {clean}")));
        }

        let raw = fs::read_to_string(&abs)?;
        let (top, _old_body) = frontmatter::split(&raw);

        let mut normalized_body = new_body.replace("\r\n", "\n").replace('\r', "\n");
        if !normalized_body.is_empty() && !normalized_body.ends_with('\n') {
            normalized_body.push('\n');
        }

        let mut combined = String::with_capacity(top.len() + normalized_body.len() + 2);
        combined.push_str(top);
        if !top.is_empty() && !normalized_body.is_empty() && !normalized_body.starts_with('\n') {
            if !top.ends_with('\n') {
                combined.push('\n');
            }
            combined.push('\n');
        }
        combined.push_str(&normalized_body);

        let meta = fs::metadata(&abs)?;
        let updated_ts = updated_from_meta(&meta);
        let title = if is_source_rel_path(&clean) {
            frontmatter::parse_source(&combined, &clean, &updated_ts)
                .map(|s| s.title)
                .unwrap_or_else(|_| slug_from_rel_path(&clean))
        } else {
            frontmatter::parse_doc(&combined, &clean, &updated_ts)
                .map(|d| d.title)
                .unwrap_or_else(|_| slug_from_rel_path(&clean))
        };

        if combined != raw {
            atomic_write(&abs, combined.as_bytes())?;
            let mut commit_files = BTreeMap::new();
            commit_files.insert(
                format!("kb/{clean}"),
                FileContent::Bytes(combined.into_bytes()),
            );
            self.commit_kb_changes(&commit_files, &format!("Edited {title}"))?;
        }

        drop(_lock);
        self.sync_index()?;
        self.get_entry(&clean)
    }

    /// Commit an externally-edited KB Markdown file under `.git/bn.lock` and sync the index.
    pub fn commit_external_edit(
        &mut self,
        kb_rel_path: &str,
        title: &str,
    ) -> Result<Option<String>> {
        let clean = validate_kb_rel_path(kb_rel_path)?;
        let _lock = self.acquire_lock()?;
        let abs = self.abs_path(&clean)?;
        let bytes = fs::read(&abs)?;
        let mut files = BTreeMap::new();
        files.insert(format!("kb/{clean}"), FileContent::Bytes(bytes));
        let rev = self.commit_kb_changes(&files, &format!("Edited KB entry: {title}"))?;
        drop(_lock);
        self.sync_index()?;
        Ok(rev)
    }

    /// Update reading status on a [`Source`] or work status on a [`Doc`] (`"none"`/`"clear"`/`""` clears a doc's status).
    pub fn set_status(&mut self, ref_str: &str, status_str: &str) -> Result<KbEntry> {
        let entry = self.resolve(ref_str)?;
        match entry {
            KbEntry::Source(s) => {
                let status = ReadingStatus::parse(status_str)?;
                let updated = self.update_source_meta(
                    &s.path,
                    SourceMetaPatch {
                        reading_status: Some(status),
                        ..SourceMetaPatch::default()
                    },
                )?;
                Ok(KbEntry::Source(updated))
            }
            KbEntry::Doc(d) => {
                let lowered = status_str.trim().to_ascii_lowercase();
                let new_status = match lowered.as_str() {
                    "" | "none" | "clear" | "null" => None,
                    _ => Some(DocStatus::parse(status_str)?),
                };
                let updated = self.update_doc_meta(
                    &d.path,
                    DocMetaPatch {
                        status: Some(new_status),
                        ..DocMetaPatch::default()
                    },
                )?;
                Ok(KbEntry::Doc(updated))
            }
        }
    }

    /// Adjust `topics` and/or `tags` on either a [`Source`] or a [`Doc`].
    pub fn tag(
        &mut self,
        ref_str: &str,
        add_topics: &[String],
        remove_topics: &[String],
        add_tags: &[String],
        remove_tags: &[String],
    ) -> Result<KbEntry> {
        let entry = self.resolve(ref_str)?;
        match entry {
            KbEntry::Source(s) => {
                let updated = self.update_source_meta(
                    &s.path,
                    SourceMetaPatch {
                        add_topics: add_topics.to_vec(),
                        remove_topics: remove_topics.to_vec(),
                        add_tags: add_tags.to_vec(),
                        remove_tags: remove_tags.to_vec(),
                        ..SourceMetaPatch::default()
                    },
                )?;
                Ok(KbEntry::Source(updated))
            }
            KbEntry::Doc(d) => {
                let updated = self.update_doc_meta(
                    &d.path,
                    DocMetaPatch {
                        add_topics: add_topics.to_vec(),
                        remove_topics: remove_topics.to_vec(),
                        add_tags: add_tags.to_vec(),
                        remove_tags: remove_tags.to_vec(),
                        ..DocMetaPatch::default()
                    },
                )?;
                Ok(KbEntry::Doc(updated))
            }
        }
    }

    /// Move or rename a KB entry, rewriting `[[wikilinks]]` across all other KB notes in one git commit.
    pub fn move_entry(&mut self, from_ref: &str, to_path: &str) -> Result<MoveReport> {
        let resolved = self.resolve(from_ref)?;
        let old_path = resolved.path().to_string();
        let old_filename = old_path.rsplit('/').next().unwrap_or(&old_path);

        let raw_to = to_path.trim().replace('\\', "/");
        let stripped_to = raw_to
            .strip_prefix("kb/")
            .unwrap_or(&raw_to)
            .trim_start_matches('/');
        if stripped_to.is_empty() {
            return Err(BnError::invalid("destination path cannot be empty"));
        }

        let candidate_to = if stripped_to.ends_with('/') {
            format!("{stripped_to}{old_filename}")
        } else {
            let prelim = validate_kb_rel_path(stripped_to)?;
            if self.kb_dir().join(&prelim).is_dir() {
                format!("{prelim}/{old_filename}")
            } else if prelim.ends_with(".md") || prelim.ends_with(".MD") {
                prelim
            } else {
                format!("{prelim}.md")
            }
        };

        let new_path = validate_kb_rel_path(&candidate_to)?;
        if is_source_files_path(&new_path) {
            return Err(BnError::invalid(
                "cannot move a Markdown entry into kb/sources/files/",
            ));
        }
        if is_source_rel_path(&old_path) != is_source_rel_path(&new_path) {
            return Err(BnError::invalid(
                "cannot move between sources/ and notes scopes (use `bn kb tag` to assign topics to a source)",
            ));
        }
        if is_source_rel_path(&new_path)
            && new_path
                .split('/')
                .count()
                > 2
        {
            return Err(BnError::invalid(
                "source files must live directly under sources/<slug>.md",
            ));
        }

        if old_path == new_path {
            return Ok(MoveReport {
                entry: resolved,
                old_path,
                new_path,
                updated_files: Vec::new(),
            });
        }

        let old_abs = self.abs_path(&old_path)?;
        let new_abs = self.abs_path(&new_path)?;

        let _lock = self.acquire_lock()?;

        if new_abs.exists() && fold(&old_path) != fold(&new_path) {
            return Err(BnError::conflict(format!(
                "destination already exists: {new_path}"
            )));
        }

        // Count stem occurrences before moving so we only rewrite bare-stem links when unambiguous.
        let all_before = self.walk_kb_markdown_files()?;
        let old_no_ext = strip_md_ext(&old_path);
        let new_no_ext = strip_md_ext(&new_path);
        let old_stem = slug_from_rel_path(&old_path);
        let new_stem = slug_from_rel_path(&new_path);

        let old_stem_folded = fold(&old_stem);
        let stem_count = all_before
            .iter()
            .filter(|(p, _)| fold(&slug_from_rel_path(p)) == old_stem_folded)
            .count();

        let mut replacements: BTreeMap<String, String> = BTreeMap::new();
        replacements.insert(old_no_ext.to_string(), new_no_ext.to_string());
        replacements.insert(old_path.clone(), new_no_ext.to_string());
        if stem_count == 1 && fold(&old_stem) != fold(&new_stem) {
            let bare_target = if is_source_rel_path(&new_path) {
                new_stem.clone()
            } else {
                new_no_ext.to_string()
            };
            replacements.insert(old_stem.clone(), bare_target);
        }

        // Move file on disk.
        if let Some(parent) = new_abs.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::rename(&old_abs, &new_abs).is_err() {
            let bytes = fs::read(&old_abs)?;
            atomic_write(&new_abs, &bytes)?;
            fs::remove_file(&old_abs)?;
        }

        // Move cached extracted text if a source slug changed.
        if is_source_rel_path(&old_path) && old_stem != new_stem {
            let old_text = self.text_cache_dir().join(format!("{old_stem}.md"));
            let new_text = self.text_cache_dir().join(format!("{new_stem}.md"));
            if old_text.is_file() {
                let _ = fs::rename(&old_text, &new_text);
            }
        }

        self.prune_empty_parents(&old_abs);

        // Rewrite `[[wikilinks]]` across all Markdown files in `kb/`.
        let mut commit_files: BTreeMap<String, FileContent> = BTreeMap::new();
        commit_files.insert(format!("kb/{old_path}"), FileContent::Deleted);
        commit_files.insert(format!("kb/{new_path}"), FileContent::Path(new_abs.clone()));

        let mut updated_files = Vec::new();
        for (rel_path, abs_path) in self.walk_kb_markdown_files()? {
            let Ok(text) = fs::read_to_string(&abs_path) else {
                continue;
            };
            let rewritten = frontmatter::relink(&text, &replacements);
            if rewritten != text {
                atomic_write(&abs_path, rewritten.as_bytes())?;
                updated_files.push(rel_path.clone());
                commit_files.insert(
                    format!("kb/{rel_path}"),
                    FileContent::Bytes(rewritten.into_bytes()),
                );
            }
        }
        updated_files.sort();

        self.commit_kb_changes(
            &commit_files,
            &format!("Moved {old_path} to {new_path}"),
        )?;

        drop(_lock);
        self.sync_index()?;
        let entry = self.get_entry(&new_path)?;
        Ok(MoveReport {
            entry,
            old_path,
            new_path,
            updated_files,
        })
    }

    /// Delete a KB Markdown entry from `kb/` (preserving any raw file in `kb/sources/files/`).
    pub fn delete_entry(&mut self, ref_str: &str) -> Result<KbEntry> {
        let entry = self.resolve(ref_str)?;
        let path = entry.path().to_string();
        let abs = self.abs_path(&path)?;

        let _lock = self.acquire_lock()?;
        if !abs.is_file() {
            return Err(BnError::not_found(format!("KB entry not found: {path}")));
        }

        fs::remove_file(&abs)?;
        if let KbEntry::Source(ref s) = entry {
            let cache_path = self.text_cache_dir().join(format!("{}.md", s.slug));
            let _ = fs::remove_file(cache_path);
        }
        self.prune_empty_parents(&abs);

        let mut commit_files = BTreeMap::new();
        commit_files.insert(format!("kb/{path}"), FileContent::Deleted);
        self.commit_kb_changes(&commit_files, &format!("Deleted KB entry: {}", entry.title()))?;

        drop(_lock);
        self.index.remove(&path)?;
        Ok(entry)
    }

    /// Full-text search across notes, source metadata, and optionally extracted full source text.
    pub fn search(
        &mut self,
        query: &str,
        scope: Option<&str>,
        entry_type: Option<&str>,
        include_full_text: bool,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        self.sync_index()?;
        self.index
            .search(query, scope, entry_type, include_full_text, limit)
    }

    /// Return all KB entries containing a `[[wikilink]]` that resolves to `kb_rel_path`.
    pub fn backlinks(&mut self, kb_rel_path: &str) -> Result<Vec<KbEntry>> {
        self.sync_index()?;
        let clean = validate_kb_rel_path(kb_rel_path)?;
        let rows = self.index.backlinks(&clean)?;
        let mut out = Vec::with_capacity(rows.len());
        for (from_path, _) in rows {
            if let Ok(entry) = self.parse_entry_from_disk(&from_path) {
                out.push(entry);
            }
        }
        Ok(out)
    }

    /// Return all outgoing `[[wikilinks]]` from `kb_rel_path` paired with their resolved entry (if any).
    pub fn outgoing_links(&mut self, kb_rel_path: &str) -> Result<Vec<(String, Option<KbEntry>)>> {
        self.sync_index()?;
        let clean = validate_kb_rel_path(kb_rel_path)?;
        let rows = self.index.outgoing_links(&clean)?;
        let mut out = Vec::with_capacity(rows.len());
        for (target, resolved_path) in rows {
            let entry = resolved_path
                .as_deref()
                .and_then(|p| self.parse_entry_from_disk(p).ok());
            out.push((target, entry));
        }
        Ok(out)
    }

    /// Return the path to `.cache/text/<slug>.md` if extracted full text exists for `slug`.
    pub fn extracted_text_path(&self, slug: &str) -> Option<PathBuf> {
        let clean = slug.trim();
        if clean.is_empty()
            || clean.contains('/')
            || clean.contains('\\')
            || clean.contains("..")
            || clean.contains('\0')
        {
            return None;
        }
        let path = self.text_cache_dir().join(format!("{clean}.md"));
        if path.is_file() { Some(path) } else { None }
    }

    /// Read extracted full text from `.cache/text/<slug>.md` if present.
    pub fn extracted_text(&self, slug: &str) -> Option<String> {
        let path = self.extracted_text_path(slug)?;
        fs::read_to_string(path).ok()
    }

    /// Determine how to open a KB entry natively (local PDF/file, remote URL, or Markdown note).
    ///
    /// When `mark_reading` is `true` and a [`Source`] is currently [`ReadingStatus::Unread`],
    /// transitions its reading status to [`ReadingStatus::Reading`].
    pub fn open_target(&mut self, ref_str: &str, mark_reading: bool) -> Result<OpenTarget> {
        let entry = self.resolve(ref_str)?;
        match entry {
            KbEntry::Source(s) => {
                if mark_reading && s.status == ReadingStatus::Unread {
                    let _ = self.update_source_meta(
                        &s.path,
                        SourceMetaPatch {
                            reading_status: Some(ReadingStatus::Reading),
                            ..SourceMetaPatch::default()
                        },
                    )?;
                }
                if let Some(artifact) = self.resolve_source_file_path(&s) {
                    if artifact.exists() {
                        return Ok(OpenTarget::File(artifact));
                    }
                }
                if let Some(url) = s.url {
                    return Ok(OpenTarget::Url(url));
                }
                Ok(OpenTarget::Markdown(self.abs_path(&s.path)?))
            }
            KbEntry::Doc(d) => Ok(OpenTarget::Markdown(self.abs_path(&d.path)?)),
        }
    }

    /// Check vault health: unparseable Markdown files, broken `[[wikilinks]]`, missing source
    /// artifacts, and orphan files in `kb/sources/files/`.
    pub fn doctor(&mut self) -> Result<Vec<KbProblem>> {
        self.sync_index()?;
        let mut problems = Vec::new();
        let mut referenced_files: HashSet<String> = HashSet::new();
        let files_dir = self.files_dir();

        for (rel_path, _) in self.walk_kb_markdown_files()? {
            match self.parse_entry_from_disk(&rel_path) {
                Err(err) => {
                    problems.push(KbProblem {
                        path: Some(rel_path),
                        message: format!("unparseable markdown: {err}"),
                    });
                }
                Ok(KbEntry::Source(s)) => {
                    if let Some(ref raw_file) = s.file {
                        match self.resolve_source_file_path(&s) {
                            Some(abs_file) => {
                                if !abs_file.exists() {
                                    problems.push(KbProblem {
                                        path: Some(s.path.clone()),
                                        message: format!("missing source file “{raw_file}”"),
                                    });
                                }
                                if let Ok(rel_from_files) = abs_file.strip_prefix(&files_dir) {
                                    let rel_f = path_to_slash(rel_from_files);
                                    referenced_files.insert(fold(&rel_f));
                                    referenced_files
                                        .insert(fold(&format!("sources/files/{rel_f}")));
                                }
                            }
                            None => {
                                problems.push(KbProblem {
                                    path: Some(s.path.clone()),
                                    message: format!("invalid source file path “{raw_file}”"),
                                });
                            }
                        }
                    }
                }
                Ok(KbEntry::Doc(_)) => {}
            }
        }

        for (from_path, target) in self.index.broken_links()? {
            problems.push(KbProblem {
                path: Some(from_path),
                message: format!("broken wikilink [[{target}]]"),
            });
        }

        if files_dir.is_dir() {
            for entry in WalkDir::new(&files_dir)
                .into_iter()
                .filter_entry(|e| {
                    e.depth() == 0
                        || !e.file_name().to_string_lossy().starts_with('.')
                })
                .flatten()
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                if let Ok(rel_from_files) = entry.path().strip_prefix(&files_dir) {
                    let rel_f = path_to_slash(rel_from_files);
                    let rel_kb = format!("sources/files/{rel_f}");
                    if !referenced_files.contains(&fold(&rel_f))
                        && !referenced_files.contains(&fold(&rel_kb))
                    {
                        problems.push(KbProblem {
                            path: Some(rel_kb),
                            message: "orphan file in kb/sources/files/ not referenced by any source"
                                .to_string(),
                        });
                    }
                }
            }
        }

        problems.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.message.cmp(&b.message)));
        Ok(problems)
    }

    // --- Internal helpers ---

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
                        "{} cannot be locked: {e}",
                        self.home.display()
                    ))
                }
            })?;

        let deadline = Instant::now() + Duration::from_secs(LOCK_PATIENCE_SECS);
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
                            "another program has been changing this notebook for {LOCK_PATIENCE_SECS} seconds"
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

    fn commit_kb_changes(
        &self,
        changes: &BTreeMap<String, FileContent>,
        summary: &str,
    ) -> Result<Option<String>> {
        if let Some(trouble) = self.history.trouble() {
            return Err(BnError::git(trouble));
        }

        // Defensively ensure only tracked `kb/...` paths (never `.cache/` or `kb/sources/files/`) are committed.
        let filtered: BTreeMap<String, FileContent> = changes
            .iter()
            .filter(|(p, _)| {
                let low = p.to_ascii_lowercase();
                low.starts_with("kb/")
                    && !low.starts_with("kb/sources/files/")
                    && !low.starts_with(".cache/")
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        if filtered.is_empty() {
            return Ok(None);
        }

        self.history
            .commit(summary, &self.actor, "kb", "kb", None, &filtered)
    }

    fn walk_kb_markdown_files(&self) -> Result<Vec<(String, PathBuf)>> {
        let kb_dir = self.kb_dir();
        if !kb_dir.is_dir() {
            return Ok(Vec::new());
        }
        let files_dir = self.files_dir();

        let mut found = Vec::new();
        for entry in WalkDir::new(&kb_dir)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                let name = e.file_name().to_string_lossy();
                if name.starts_with('.') {
                    return false;
                }
                e.path() != files_dir
            })
        {
            let entry = entry.map_err(|e| BnError::io(format!("failed walking kb/: {e}")))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let is_md = entry
                .path()
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"));
            if !is_md {
                continue;
            }
            if let Ok(rel) = entry.path().strip_prefix(&kb_dir) {
                let rel_str = path_to_slash(rel);
                if !is_source_files_path(&rel_str) {
                    found.push((rel_str, entry.into_path()));
                }
            }
        }

        found.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(found)
    }

    fn parse_entry_from_disk(&self, kb_rel_path: &str) -> Result<KbEntry> {
        let abs = self.abs_path(kb_rel_path)?;
        let meta = fs::metadata(&abs).map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                BnError::not_found(format!("KB entry not found: {kb_rel_path}"))
            } else {
                BnError::io(format!("could not read {kb_rel_path}: {e}"))
            }
        })?;
        let text = fs::read_to_string(&abs)?;
        let updated = updated_from_meta(&meta);

        if is_source_rel_path(kb_rel_path) {
            frontmatter::parse_source(&text, kb_rel_path, &updated).map(KbEntry::Source)
        } else {
            frontmatter::parse_doc(&text, kb_rel_path, &updated).map(KbEntry::Doc)
        }
    }

    fn load_all_entries(&self) -> Result<Vec<KbEntry>> {
        let files = self.walk_kb_markdown_files()?;
        let mut out = Vec::with_capacity(files.len());
        for (rel_path, _) in files {
            if let Ok(entry) = self.parse_entry_from_disk(&rel_path) {
                out.push(entry);
            }
        }
        Ok(out)
    }

    fn load_owned_index_rows(&self, files: &[(String, PathBuf)]) -> Vec<OwnedIndexRow> {
        let mut out = Vec::with_capacity(files.len());
        for (rel_path, abs_path) in files {
            let Ok(meta) = fs::metadata(abs_path) else {
                continue;
            };
            let Ok(entry) = self.parse_entry_from_disk(rel_path) else {
                continue;
            };
            let links = frontmatter::extract_links(entry.body());
            let extracted = match &entry {
                KbEntry::Source(s) => self.extracted_text(&s.slug).unwrap_or_default(),
                KbEntry::Doc(_) => String::new(),
            };
            let (mtime_ns, file_size) = self.effective_stat(rel_path, &meta);
            out.push(OwnedIndexRow {
                entry,
                links,
                extracted,
                mtime_ns,
                file_size,
            });
        }
        out
    }

    fn effective_stat(&self, rel_path: &str, md_meta: &fs::Metadata) -> (i64, u64) {
        let (mut mtime_ns, mut file_size) = meta_stat(md_meta);
        if is_source_rel_path(rel_path) {
            let slug = slug_from_rel_path(rel_path);
            let cache_path = self.text_cache_dir().join(format!("{slug}.md"));
            if let Ok(tmeta) = fs::metadata(&cache_path) {
                let (tm, ts) = meta_stat(&tmeta);
                mtime_ns = mtime_ns.max(tm);
                file_size = file_size.saturating_add(ts);
            }
        }
        (mtime_ns, file_size)
    }

    fn find_duplicate_source(
        &self,
        fetched: &FetchedSource,
        incoming_hash: Option<&str>,
    ) -> Result<Option<Source>> {
        let want_arxiv = fetched.arxiv.as_deref().map(normalize_arxiv_id);
        let want_doi = fetched.doi.as_deref().map(normalize_doi);
        let want_url = fetched.url.as_deref().map(normalize_url);
        let want_hash = incoming_hash.map(|h| h.to_ascii_lowercase());

        if want_arxiv.is_none() && want_doi.is_none() && want_url.is_none() && want_hash.is_none() {
            return Ok(None);
        }

        for (rel_path, _) in self.walk_kb_markdown_files()? {
            if !is_source_rel_path(&rel_path) {
                continue;
            }
            let Ok(KbEntry::Source(existing)) = self.parse_entry_from_disk(&rel_path) else {
                continue;
            };

            if let (Some(wa), Some(ea)) = (
                want_arxiv.as_deref(),
                existing.arxiv.as_deref().map(normalize_arxiv_id),
            ) {
                if !wa.is_empty() && wa == ea {
                    return Ok(Some(existing));
                }
            }
            if let (Some(wd), Some(ed)) = (
                want_doi.as_deref(),
                existing.doi.as_deref().map(normalize_doi),
            ) {
                if !wd.is_empty() && wd == ed {
                    return Ok(Some(existing));
                }
            }
            if let (Some(wu), Some(eu)) = (
                want_url.as_deref(),
                existing.url.as_deref().map(normalize_url),
            ) {
                if !wu.is_empty() && wu == eu {
                    return Ok(Some(existing));
                }
            }
            if let (Some(wh), Some(eh)) = (
                want_hash.as_deref(),
                existing.hash.as_deref().map(|h| h.to_ascii_lowercase()),
            ) {
                if !wh.is_empty() && wh == eh {
                    return Ok(Some(existing));
                }
            }
        }

        Ok(None)
    }

    fn allocate_unique_source_slug(&self, base: &str) -> Result<String> {
        let mut taken: HashSet<String> = HashSet::new();
        if self.sources_dir().is_dir() {
            for entry in fs::read_dir(self.sources_dir())? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(stem) = name
                    .strip_suffix(".md")
                    .or_else(|| name.strip_suffix(".MD"))
                {
                    taken.insert(fold(stem));
                }
            }
        }

        let seed = if base.is_empty() { "source" } else { base };
        if !taken.contains(&fold(seed)) {
            return Ok(seed.to_string());
        }
        for n in 2..10_000 {
            let candidate = format!("{seed}-{n}");
            if !taken.contains(&fold(&candidate)) {
                return Ok(candidate);
            }
        }
        Err(BnError::conflict(format!(
            "could not allocate unique slug for “{seed}”"
        )))
    }

    fn resolve_source_file_path(&self, source: &Source) -> Option<PathBuf> {
        let raw = source.file.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        let expanded = expand_tilde_path(raw);
        if expanded.is_absolute() {
            return Some(expanded);
        }

        let stripped = raw.replace('\\', "/");
        let no_kb = stripped.strip_prefix("kb/").unwrap_or(&stripped);
        let clean = validate_kb_rel_path(no_kb).ok()?;

        if is_source_files_path(&clean) {
            return Some(self.kb_dir().join(&clean));
        }

        let in_files = self.files_dir().join(&clean);
        if in_files.exists() {
            return Some(in_files);
        }
        let in_kb = self.kb_dir().join(&clean);
        if in_kb.exists() {
            return Some(in_kb);
        }
        Some(in_files)
    }

    fn prune_empty_parents(&self, removed_file: &Path) {
        let kb_dir = self.kb_dir();
        let sources_dir = self.sources_dir();
        let files_dir = self.files_dir();

        let mut cur = removed_file.parent();
        while let Some(dir) = cur {
            if dir == kb_dir || dir == sources_dir || dir == files_dir || !dir.starts_with(&kb_dir)
            {
                break;
            }
            let is_empty = fs::read_dir(dir)
                .ok()
                .map(|mut it| it.next().is_none())
                .unwrap_or(false);
            if is_empty {
                if fs::remove_dir(dir).is_err() {
                    break;
                }
                cur = dir.parent();
            } else {
                break;
            }
        }
    }
}

struct OwnedIndexRow {
    entry: KbEntry,
    links: Vec<String>,
    extracted: String,
    mtime_ns: i64,
    file_size: u64,
}

impl OwnedIndexRow {
    fn as_ref(&self) -> IndexedEntry<'_> {
        IndexedEntry {
            entry: &self.entry,
            links: &self.links,
            extracted_text: &self.extracted,
            mtime_ns: self.mtime_ns,
            file_size: self.file_size,
        }
    }
}

// --- Pure helpers ---

fn ensure_gitignore(home: &Path) -> Result<bool> {
    let path = home.join(".gitignore");
    if !path.exists() {
        atomic_write(&path, DEFAULT_GITIGNORE.as_bytes())?;
        return Ok(true);
    }
    let existing = fs::read_to_string(&path)?;
    let mut additions = Vec::new();
    let lines: HashSet<&str> = existing.lines().map(str::trim).collect();
    if !lines.contains(".cache/") && !lines.contains(".cache") {
        additions.push(".cache/");
    }
    if !lines.contains("kb/sources/files/**")
        && !lines.contains("kb/sources/files/")
        && !lines.contains("kb/sources/files")
    {
        additions.push("kb/sources/files/**");
    }
    if additions.is_empty() {
        return Ok(false);
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    for line in additions {
        next.push_str(line);
        next.push('\n');
    }
    atomic_write(&path, next.as_bytes())?;
    Ok(true)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| BnError::io(format!("path {} has no parent directory", path.display())))?;
    fs::create_dir_all(parent)?;

    let existing_perms = fs::metadata(path).ok().map(|m| m.permissions());

    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    if let Some(perms) = existing_perms {
        let _ = tmp.as_file().set_permissions(perms);
    }
    tmp.persist(path)
        .map_err(|e| BnError::io(format!("failed writing {}: {}", path.display(), e.error)))?;
    Ok(())
}

fn resolve_home_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let expanded = if raw == "~" {
        dirs::home_dir().unwrap_or_else(|| path.to_path_buf())
    } else if let Some(rest) = raw.strip_prefix("~/") {
        dirs::home_dir()
            .map(|h| h.join(rest))
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&expanded))
            .unwrap_or(expanded)
    };
    fs::canonicalize(&abs).unwrap_or(abs)
}

fn validate_kb_rel_path(raw: &str) -> Result<String> {
    if raw.contains('\0') {
        return Err(BnError::invalid("KB path contains null byte"));
    }
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty() || normalized.starts_with('/') {
        return Err(BnError::invalid(format!("invalid KB path “{raw}”")));
    }

    let mut parts: Vec<String> = Vec::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(os) => {
                let s = os
                    .to_str()
                    .ok_or_else(|| BnError::invalid(format!("invalid UTF-8 in path “{raw}”")))?;
                if s.is_empty() {
                    continue;
                }
                parts.push(s.to_string());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(BnError::invalid(format!(
                    "path traversal is not allowed in KB path “{raw}”"
                )));
            }
        }
    }

    if parts.is_empty() {
        return Err(BnError::invalid(format!("invalid KB path “{raw}”")));
    }
    Ok(parts.join("/"))
}

fn is_source_rel_path(kb_rel_path: &str) -> bool {
    let low = kb_rel_path.to_ascii_lowercase();
    low.starts_with("sources/") && !is_source_files_path(kb_rel_path)
}

fn is_source_files_path(kb_rel_path: &str) -> bool {
    let low = kb_rel_path.to_ascii_lowercase();
    low == "sources/files" || low.starts_with("sources/files/")
}

fn strip_md_ext(path: &str) -> &str {
    path.strip_suffix(".md")
        .or_else(|| path.strip_suffix(".MD"))
        .unwrap_or(path)
}

fn slug_from_rel_path(path: &str) -> String {
    let leaf = path.rsplit('/').next().unwrap_or(path);
    strip_md_ext(leaf).to_string()
}

fn scope_from_rel_path(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, _)) => normalize_topic(parent),
        None => String::new(),
    }
}

fn path_to_slash(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn meta_stat(meta: &fs::Metadata) -> (i64, u64) {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    (mtime_ns, meta.len())
}

fn updated_from_meta(meta: &fs::Metadata) -> String {
    match meta.modified() {
        Ok(sys) => {
            let dt: DateTime<Local> = sys.into();
            stamp(dt)
        }
        Err(_) => stamp(Local::now()),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn clean_user_ref(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    if let Some(inner) = s.strip_prefix("[[").and_then(|x| x.strip_suffix("]]")) {
        s = inner.trim().to_string();
    }
    if let Some(after_pipe) = s.split('|').next() {
        s = after_pipe.trim().to_string();
    }
    if let Some(before_anchor) = s.split('#').next() {
        s = before_anchor.trim().to_string();
    }
    if let Some(rest) = s.strip_prefix("kb:") {
        s = rest.trim().to_string();
    }
    if let Some(rest) = s.strip_prefix("kb/") {
        s = rest.to_string();
    }
    s.trim_matches('/').to_string()
}

fn pick_unique(ref_str: &str, matches: Vec<&KbEntry>) -> Result<Option<KbEntry>> {
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches[0].clone())),
        _ => {
            let candidates: Vec<Candidate> = matches.into_iter().map(entry_to_candidate).collect();
            Err(BnError::ambiguous(
                format!(
                    "“{ref_str}” matches {} KB entries; be more specific",
                    candidates.len()
                ),
                candidates,
            ))
        }
    }
}

fn entry_to_candidate(entry: &KbEntry) -> Candidate {
    match entry {
        KbEntry::Source(s) => Candidate {
            id: s.path.clone(),
            item_type: format!("source:{}", s.kind.as_str()),
            title: s.title.clone(),
            status: s.status.as_str().to_string(),
            path: s.topics.clone(),
            mention: format!("[[{}]]", s.slug),
        },
        KbEntry::Doc(d) => Candidate {
            id: d.path.clone(),
            item_type: d.kind.clone().unwrap_or_else(|| "note".to_string()),
            title: d.title.clone(),
            status: d
                .status
                .map(|st| st.as_str().to_string())
                .unwrap_or_default(),
            path: if d.scope.is_empty() {
                Vec::new()
            } else {
                d.scope.split('/').map(String::from).collect()
            },
            mention: format!("[[{}]]", strip_md_ext(&d.path)),
        },
    }
}

fn entry_sort_group(entry: &KbEntry) -> u8 {
    match entry {
        KbEntry::Doc(d) => {
            let is_scope_index = d.slug == "index"
                || (!d.scope.is_empty()
                    && d.scope
                        .rsplit('/')
                        .next()
                        .is_some_and(|seg| seg == d.slug));
            if is_scope_index {
                0
            } else if d.status.is_some_and(DocStatus::is_live) {
                1
            } else {
                2
            }
        }
        KbEntry::Source(_) => 3,
    }
}

fn resolve_note_target(
    path_or_title: &str,
    scope: Option<&str>,
    body: Option<&str>,
) -> Result<(String, String)> {
    let raw = path_or_title.trim();
    if raw.is_empty() {
        return Err(BnError::invalid("note path or title cannot be empty"));
    }

    let is_explicit_path = raw.contains('/')
        || raw.contains('\\')
        || raw.ends_with(".md")
        || raw.ends_with(".MD");

    let norm_scope = scope.map(normalize_topic).filter(|s| !s.is_empty());

    if is_explicit_path {
        let mut clean = validate_kb_rel_path(raw)?;
        if !clean.contains('/') {
            if let Some(sc) = norm_scope {
                clean = format!("{sc}/{clean}");
            }
        }
        if !clean.ends_with(".md") && !clean.ends_with(".MD") {
            clean.push_str(".md");
        }
        let slug = slug_from_rel_path(&clean);
        let title = frontmatter::title_from(body.unwrap_or(""), &slug);
        Ok((clean, title))
    } else {
        let title = clean_line(raw);
        let slug = slugify(&title);
        if slug.is_empty() {
            return Err(BnError::invalid(format!(
                "cannot derive filename from title “{raw}”"
            )));
        }
        let rel_path = match norm_scope {
            Some(sc) => format!("{sc}/{slug}.md"),
            None => format!("{slug}.md"),
        };
        Ok((rel_path, title))
    }
}

fn build_source_slug(fetched: &FetchedSource, title: &str) -> String {
    let mut parts: Vec<String> = Vec::new();

    if let Some(first_author) = fetched.authors.first() {
        let surname = if first_author.contains(',') {
            first_author.split(',').next().unwrap_or("")
        } else {
            first_author.split_whitespace().last().unwrap_or("")
        };
        let s = slugify(surname.trim_start_matches('@'));
        if !s.is_empty() {
            parts.push(s);
        }
    }

    if let Some(year) = fetched.year {
        parts.push(year.to_string());
    }

    let title_slug = slugify(title);
    let title_words: Vec<&str> = title_slug
        .split('-')
        .filter(|w| !w.is_empty())
        .take(5)
        .collect();
    if !title_words.is_empty() {
        parts.push(title_words.join("-"));
    }

    let joined = parts.join("-");
    if joined.len() <= 64 {
        joined
    } else {
        joined
            .chars()
            .take(64)
            .collect::<String>()
            .trim_end_matches('-')
            .to_string()
    }
}

fn clean_ext(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn normalize_arxiv_id(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .strip_prefix("arxiv:")
        .or_else(|| raw.trim().strip_prefix("arXiv:"))
        .unwrap_or(raw.trim())
        .trim();
    ARXIV_VER_RE
        .replace(trimmed, "")
        .to_ascii_lowercase()
}

fn normalize_doi(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let stripped = lower
        .strip_prefix("https://doi.org/")
        .or_else(|| lower.strip_prefix("http://doi.org/"))
        .or_else(|| lower.strip_prefix("https://dx.doi.org/"))
        .or_else(|| lower.strip_prefix("doi:"))
        .unwrap_or(&lower);
    stripped.trim_matches('/').to_string()
}

fn normalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    match Url::parse(trimmed) {
        Ok(mut parsed) => {
            parsed.set_fragment(None);
            let mut s = parsed.to_string();
            if s.ends_with('/') && parsed.path() != "/" {
                s.pop();
            } else if parsed.path() == "/" && parsed.query().is_none() {
                s.pop();
            }
            s
        }
        Err(_) => trimmed.trim_end_matches('/').to_ascii_lowercase(),
    }
}

fn expand_tilde_path(raw: &str) -> PathBuf {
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

fn yaml_opt_string_seq(items: &[String]) -> Option<YamlValue> {
    if items.is_empty() {
        None
    } else {
        Some(YamlValue::Sequence(
            items
                .iter()
                .map(|s| YamlValue::String(s.clone()))
                .collect(),
        ))
    }
}

fn apply_list_patch<F>(
    base: Vec<String>,
    add: &[String],
    remove: &[String],
    normalize: F,
) -> Vec<String>
where
    F: Fn(&str) -> String,
{
    let remove_set: HashSet<String> = remove
        .iter()
        .map(|r| normalize(r))
        .filter(|r| !r.is_empty())
        .collect();

    let mut combined: Vec<String> = base
        .into_iter()
        .map(|v| normalize(&v))
        .filter(|v| !v.is_empty() && !remove_set.contains(v))
        .collect();

    for item in add {
        let norm = normalize(item);
        if !norm.is_empty() && !remove_set.contains(&norm) {
            combined.push(norm);
        }
    }

    dedup_strings(combined)
}

fn apply_tag_patch(base: Vec<String>, add: &[String], remove: &[String]) -> Vec<String> {
    let remove_set: HashSet<String> = clean_tags_iter(remove.iter().map(String::as_str))
        .into_iter()
        .collect();
    let mut combined = clean_tags_iter(base.iter().map(String::as_str));
    combined.retain(|t| !remove_set.contains(t));
    for tag in clean_tags_iter(add.iter().map(String::as_str)) {
        if !remove_set.contains(&tag) && !combined.contains(&tag) {
            combined.push(tag);
        }
    }
    combined
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::kb::fetch::HttpReply;
    use crate::kb::model::SourceKind;
    use tempfile::TempDir;

    struct MockHttpClient {
        routes: HashMap<String, std::result::Result<HttpReply, String>>,
    }

    impl MockHttpClient {
        fn new() -> Self {
            Self {
                routes: HashMap::new(),
            }
        }

        fn insert(&mut self, url: &str, reply: std::result::Result<HttpReply, String>) {
            self.routes.insert(url.to_string(), reply);
        }
    }

    impl HttpClient for MockHttpClient {
        fn get(&self, url: &str, _accept: &str) -> std::result::Result<HttpReply, String> {
            self.routes
                .get(url)
                .cloned()
                .unwrap_or_else(|| Err(format!("offline mock: no route for {url}")))
        }
    }

    fn open_test_vault() -> (TempDir, Vault) {
        let tmp = TempDir::new().unwrap();
        let vault = Vault::open(tmp.path(), "alice").unwrap();
        (tmp, vault)
    }

    #[test]
    fn create_notes_scopes_active_docs_and_status_transitions() {
        let (_tmp, mut vault) = open_test_vault();

        // Plain note by title + scope -> no frontmatter needed
        let plain = vault
            .create_note(
                "Eval design",
                Some("scify/legibility"),
                None,
                None,
                None,
                &[],
                &[],
                None,
            )
            .unwrap();
        assert_eq!(plain.path, "scify/legibility/eval-design.md");
        assert_eq!(plain.scope, "scify/legibility");
        assert_eq!(plain.status, None);
        let raw_plain = fs::read_to_string(vault.abs_path(&plain.path).unwrap()).unwrap();
        assert!(!raw_plain.starts_with("---"));

        // Duplicate create_note fails with Conflict; open_or_create_note returns existing
        assert!(matches!(
            vault.create_note(
                "Eval design",
                Some("scify/legibility"),
                None,
                None,
                None,
                &[],
                &[],
                None
            ),
            Err(BnError::Conflict(_))
        ));
        let (reopened, created) = vault
            .open_or_create_note(
                "Eval design",
                Some("scify/legibility"),
                None,
                None,
                None,
                &[],
                &[],
                None,
            )
            .unwrap();
        assert!(!created);
        assert_eq!(reopened.path, plain.path);

        // Active work doc by explicit path
        let exp = vault
            .create_note(
                "scify/legibility/greedy-exp.md",
                None,
                Some(DocStatus::Active),
                Some("experiment"),
                Some("~/projects/scify"),
                &["ml/submodular".into()],
                &["winter".into()],
                Some("# Greedy Experiment\n\nBaseline runs on winter data.\n"),
            )
            .unwrap();
        assert_eq!(exp.status, Some(DocStatus::Active));
        assert_eq!(exp.kind.as_deref(), Some("experiment"));
        assert_eq!(exp.repo.as_deref(), Some("~/projects/scify"));
        assert!(exp.topics.contains(&"scify/legibility".to_string()));
        assert!(exp.topics.contains(&"ml/submodular".to_string()));

        // Active filter returns only live work docs
        let active = vault
            .list_entries(&KbFilter {
                scope: Some("scify".into()),
                active_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].path(), "scify/legibility/greedy-exp.md");

        // Scope rollup check
        let scopes = vault.scopes().unwrap();
        let scify = scopes.iter().find(|s| s.scope == "scify").unwrap();
        assert_eq!(scify.doc_count, 2);
        assert_eq!(scify.active_count, 1);

        // Transition status active -> pending -> cleared back to plain note (preserving body!)
        let pending = vault.set_status("greedy-exp", "pending").unwrap();
        match pending {
            KbEntry::Doc(d) => assert_eq!(d.status, Some(DocStatus::Pending)),
            _ => panic!("expected doc"),
        }

        let cleared = vault.set_status("greedy-exp", "none").unwrap();
        match cleared {
            KbEntry::Doc(d) => {
                assert_eq!(d.status, None);
                assert!(d.body.contains("Baseline runs on winter data."));
            }
            _ => panic!("expected doc"),
        }

        // Clearing status removes it from active_only list
        let active_after = vault
            .list_entries(&KbFilter {
                active_only: true,
                ..Default::default()
            })
            .unwrap();
        assert!(active_after.is_empty());
    }

    #[test]
    fn add_sources_deduplicates_by_arxiv_doi_url_and_hash_and_merges_topics() {
        let (_tmp, mut vault) = open_test_vault();

        // 1. Add paper with PDF bytes + extracted text
        let pdf_bytes = b"%PDF-1.4\nfake-pdf-payload-for-hash-dedup\n".to_vec();
        let paper = FetchedSource {
            kind: SourceKind::Paper,
            source: "2501.01234".into(),
            title: "Sensor Placement as Submodular Search".into(),
            authors: vec!["Maria Ortiz".into(), "Wei Lin".into()],
            year: Some(2025),
            venue: Some("ICML".into()),
            url: Some("https://arxiv.org/abs/2501.01234".into()),
            doi: Some("10.1234/submod.2025".into()),
            arxiv: Some("2501.01234v1".into()),
            raw_bytes: Some(pdf_bytes.clone()),
            raw_ext: Some("pdf".into()),
            extracted_text: Some(
                "Theorem 3: greedy sensor placement achieves a tight spectral bound.".into(),
            ),
            ..Default::default()
        };

        let out1 = vault
            .add_source_from_fetched(
                paper,
                &["scify/legibility".into()],
                &["priority".into()],
                None,
                false,
            )
            .unwrap();
        assert!(!out1.deduplicated);
        assert_eq!(out1.source.status, ReadingStatus::Unread);
        assert_eq!(out1.source.topics, vec!["scify/legibility"]);
        assert!(out1.source.file.as_deref().unwrap().starts_with("sources/files/"));
        assert!(vault.extracted_text(&out1.source.slug).unwrap().contains("spectral bound"));

        // 2. Dedup by arXiv ID (v2 vs v1) merges new topics/tags without duplicating
        let dup_arxiv = FetchedSource {
            kind: SourceKind::Paper,
            title: "Sensor Placement v2".into(),
            arxiv: Some("2501.01234v2".into()),
            ..Default::default()
        };
        let out2 = vault
            .add_source_from_fetched(
                dup_arxiv,
                &["ml/submodular".into()],
                &["favorite".into()],
                None,
                false,
            )
            .unwrap();
        assert!(out2.deduplicated);
        assert_eq!(out2.source.path, out1.source.path);
        assert_eq!(out2.source.topics, vec!["scify/legibility", "ml/submodular"]);
        assert_eq!(out2.source.tags, vec!["priority", "favorite"]);

        // 3. Dedup by DOI
        let dup_doi = FetchedSource {
            kind: SourceKind::Paper,
            title: "Same paper via DOI".into(),
            doi: Some("HTTPS://DOI.ORG/10.1234/SUBMOD.2025".into()),
            ..Default::default()
        };
        let out3 = vault
            .add_source_from_fetched(dup_doi, &["robotics".into()], &[], None, false)
            .unwrap();
        assert!(out3.deduplicated);
        assert_eq!(out3.source.path, out1.source.path);
        assert!(out3.source.topics.contains(&"robotics".to_string()));

        // 4. Dedup by normalized URL
        let dup_url = FetchedSource {
            kind: SourceKind::Web,
            title: "Same paper via URL".into(),
            url: Some("https://arxiv.org/abs/2501.01234/#abstract".into()),
            ..Default::default()
        };
        let out4 = vault
            .add_source_from_fetched(dup_url, &[], &[], None, false)
            .unwrap();
        assert!(out4.deduplicated);
        assert_eq!(out4.source.path, out1.source.path);

        // 5. Dedup by raw file SHA-256 hash
        let dup_hash = FetchedSource {
            kind: SourceKind::File,
            title: "Downloaded Copy".into(),
            raw_bytes: Some(pdf_bytes),
            raw_ext: Some("pdf".into()),
            ..Default::default()
        };
        let out5 = vault
            .add_source_from_fetched(dup_hash, &["archive".into()], &[], None, false)
            .unwrap();
        assert!(out5.deduplicated);
        assert_eq!(out5.source.path, out1.source.path);
        assert!(out5.source.topics.contains(&"archive".to_string()));

        // 6. Offline fallback via add_source_input returns warning instead of crashing
        let mock = MockHttpClient::new();
        let offline = vault
            .add_source_input(
                "https://example.org/blog/offline-post",
                &mock,
                &[],
                &[],
                Some("Offline Post"),
                false,
                false,
            )
            .unwrap();
        assert!(!offline.deduplicated);
        assert_eq!(offline.source.title, "Offline Post");
        assert!(offline.warning.is_some());

        // Unfiled filter catches the offline post (no topics)
        let unfiled = vault
            .list_entries(&KbFilter {
                unfiled: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(unfiled.len(), 1);
        assert_eq!(unfiled[0].path(), offline.source.path);

        // Missing local file returns NotFound error
        let missing = vault.add_source_input(
            "/nonexistent/path/to/paper.pdf",
            &mock,
            &[],
            &[],
            None,
            false,
            false,
        );
        assert!(matches!(missing, Err(BnError::NotFound(_))));
    }

    #[test]
    fn search_across_notes_and_extracted_source_text() {
        let (_tmp, mut vault) = open_test_vault();

        vault
            .create_note(
                "scify/legibility/notes.md",
                None,
                None,
                None,
                None,
                &[],
                &[],
                Some("# Legibility Notes\n\nWe measure river telemetry drift.\n"),
            )
            .unwrap();

        let paper = FetchedSource {
            kind: SourceKind::Paper,
            title: "Submodular Sensing".into(),
            authors: vec!["Ada Lovelace".into()],
            year: Some(2024),
            url: Some("https://example.org/paper".into()),
            extracted_text: Some(
                "The hyperboloid relaxation theorem guarantees fast convergence.".into(),
            ),
            ..Default::default()
        };
        let added = vault
            .add_source_from_fetched(paper, &["scify/legibility".into()], &[], None, false)
            .unwrap();

        // Term only in extracted PDF text: excluded when include_full_text = false
        let no_ft = vault
            .search("hyperboloid", Some("scify"), None, false, 10)
            .unwrap();
        assert!(no_ft.is_empty());

        // Included and flagged when include_full_text = true
        let with_ft = vault
            .search("hyperboloid", Some("scify"), None, true, 10)
            .unwrap();
        assert_eq!(with_ft.len(), 1);
        assert_eq!(with_ft[0].path, added.source.path);
        assert!(with_ft[0].matched_full_text);

        // Term in note body matches even with include_full_text = false
        let note_hits = vault
            .search("telemetry", Some("scify"), Some("doc"), false, 10)
            .unwrap();
        assert_eq!(note_hits.len(), 1);
        assert_eq!(note_hits[0].path, "scify/legibility/notes.md");
        assert!(!note_hits[0].matched_full_text);
    }

    #[test]
    fn move_entry_rewrites_wikilinks_and_ignores_code_blocks() {
        let (_tmp, mut vault) = open_test_vault();

        vault
            .create_note(
                "scify/old-plan.md",
                None,
                Some(DocStatus::Active),
                None,
                None,
                &[],
                &[],
                Some("# Old Plan\n\nDetails here.\n"),
            )
            .unwrap();

        vault
            .create_note(
                "scify/overview.md",
                None,
                None,
                None,
                None,
                &[],
                &[],
                Some(
                    "# Overview\n\nSee [[scify/old-plan|the plan]] and [[old-plan#sec]].\n\n\
                     Inline code `[[scify/old-plan]]` stays untouched.\n\n\
                     ```md\n[[scify/old-plan]]\n```\n",
                ),
            )
            .unwrap();

        let report = vault
            .move_entry("scify/old-plan", "scify/legibility/new-plan")
            .unwrap();
        assert_eq!(report.old_path, "scify/old-plan.md");
        assert_eq!(report.new_path, "scify/legibility/new-plan.md");
        assert_eq!(report.updated_files, vec!["scify/overview.md"]);

        let overview_text =
            fs::read_to_string(vault.abs_path("scify/overview.md").unwrap()).unwrap();
        assert!(overview_text.contains("[[scify/legibility/new-plan|the plan]]"));
        assert!(overview_text.contains("[[scify/legibility/new-plan#sec]]"));
        assert!(overview_text.contains("`[[scify/old-plan]]`"));
        assert!(overview_text.contains("```md\n[[scify/old-plan]]\n```"));

        // Backlinks now resolve to the moved note
        let bl = vault.backlinks("scify/legibility/new-plan.md").unwrap();
        assert_eq!(bl.len(), 1);
        assert_eq!(bl[0].path(), "scify/overview.md");
    }

    #[test]
    fn open_target_transitions_unread_to_reading() {
        let (_tmp, mut vault) = open_test_vault();

        let pdf_source = FetchedSource {
            kind: SourceKind::Paper,
            title: "Readable Paper".into(),
            url: Some("https://example.org/readable".into()),
            raw_bytes: Some(b"%PDF-1.4\nhello".to_vec()),
            raw_ext: Some("pdf".into()),
            ..Default::default()
        };
        let added = vault
            .add_source_from_fetched(pdf_source, &[], &[], None, false)
            .unwrap();
        assert_eq!(added.source.status, ReadingStatus::Unread);

        let target = vault.open_target(&added.source.slug, true).unwrap();
        match target {
            OpenTarget::File(p) => assert!(p.is_file()),
            other => panic!("expected OpenTarget::File, got {other:?}"),
        }

        let refreshed = vault.get_entry(&added.source.path).unwrap();
        match refreshed {
            KbEntry::Source(s) => assert_eq!(s.status, ReadingStatus::Reading),
            _ => panic!("expected source"),
        }

        // URL-only source returns OpenTarget::Url
        let web_source = FetchedSource {
            kind: SourceKind::Web,
            title: "Web Essay".into(),
            url: Some("https://example.org/essay".into()),
            ..Default::default()
        };
        let web = vault
            .add_source_from_fetched(web_source, &[], &[], None, false)
            .unwrap();
        let web_target = vault.open_target(&web.source.slug, false).unwrap();
        assert_eq!(
            web_target,
            OpenTarget::Url("https://example.org/essay".into())
        );
    }

    #[test]
    fn sync_index_picks_up_external_disk_edits() {
        let (_tmp, mut vault) = open_test_vault();

        let doc = vault
            .create_note(
                "scify/live.md",
                None,
                None,
                None,
                None,
                &[],
                &[],
                Some("# Live\n\nInitial content.\n"),
            )
            .unwrap();

        // Simulate editing in vim directly on disk
        let abs = vault.abs_path(&doc.path).unwrap();
        fs::write(&abs, "# Live\n\nUpdated externally with xylophone token.\n").unwrap();

        let hits = vault
            .search("xylophone", None, None, false, 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "scify/live.md");

        // Simulate adding a brand-new file externally
        let extra = vault.kb_dir().join("ml/vim-note.md");
        fs::create_dir_all(extra.parent().unwrap()).unwrap();
        fs::write(&extra, "# Vim Note\n\nContains quasicrystal.\n").unwrap();

        let hits2 = vault
            .search("quasicrystal", Some("ml"), None, false, 10)
            .unwrap();
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].path, "ml/vim-note.md");
    }

    #[test]
    fn git_commits_use_kb_plane_and_never_commit_cache_or_source_files() {
        let (_tmp, mut vault) = open_test_vault();

        let paper = FetchedSource {
            kind: SourceKind::Paper,
            title: "Git Isolation Paper".into(),
            raw_bytes: Some(b"%PDF-1.4\nbinary-content".to_vec()),
            raw_ext: Some("pdf".into()),
            extracted_text: Some("extracted searchable text".into()),
            ..Default::default()
        };
        let added = vault
            .add_source_from_fetched(paper, &["scify".into()], &[], None, false)
            .unwrap();

        vault
            .create_note("Design Memo", Some("scify"), None, None, None, &[], &[], None)
            .unwrap();

        let commits = vault.history().log(None, None, None, None).unwrap();
        assert!(!commits.is_empty());
        assert_eq!(commits[0].plane, "kb");
        assert_eq!(commits[0].op, "kb");

        // Inspect full git tree at HEAD: must contain kb Markdown files and NEVER .cache/ or kb/sources/files/
        let tree = vault.history().tree(None).unwrap();
        assert!(tree.contains_key(&format!("kb/{}", added.source.path)));
        assert!(tree.contains_key("kb/scify/design-memo.md"));
        for path in tree.keys() {
            assert!(
                !path.starts_with(".cache/"),
                "unexpected .cache path committed: {path}"
            );
            assert!(
                !path.starts_with("kb/sources/files/"),
                "unexpected raw source file committed: {path}"
            );
        }

        // Also check git status is completely clean (ignored files stay untracked/ignored)
        let pending = vault.history().pending().unwrap();
        assert!(
            pending.is_empty(),
            "expected clean working tree, found: {:?}",
            pending.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn doctor_reports_broken_wikilinks_missing_source_files_orphan_files_and_bad_yaml() {
        let (_tmp, mut vault) = open_test_vault();

        // 1. Broken wikilink
        vault
            .create_note(
                "scify/broken.md",
                None,
                None,
                None,
                None,
                &[],
                &[],
                Some("# Broken\n\nPoints to [[nonexistent-target]].\n"),
            )
            .unwrap();

        // 2. Source with missing file
        let src = FetchedSource {
            kind: SourceKind::Paper,
            title: "Missing File Paper".into(),
            raw_bytes: Some(b"%PDF-1.4\ntemp".to_vec()),
            raw_ext: Some("pdf".into()),
            ..Default::default()
        };
        let added = vault
            .add_source_from_fetched(src, &[], &[], None, false)
            .unwrap();
        let artifact = vault.kb_dir().join(added.source.file.as_ref().unwrap());
        fs::remove_file(&artifact).unwrap();

        // 3. Orphan file in kb/sources/files/
        fs::write(vault.files_dir().join("orphan-deck.pdf"), b"orphan").unwrap();

        // 4. Unparseable Markdown file (invalid reading status in source)
        fs::write(
            vault.sources_dir().join("corrupt.md"),
            "---\ntitle: Bad\nstatus: not_a_real_status\n---\nBody\n",
        )
        .unwrap();

        let problems = vault.doctor().unwrap();
        assert!(
            problems
                .iter()
                .any(|p| p.path.as_deref() == Some("scify/broken.md")
                    && p.message.contains("nonexistent-target")),
            "expected broken wikilink problem, got: {problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.path.as_deref() == Some(added.source.path.as_str())
                    && p.message.contains("missing source file")),
            "expected missing source file problem, got: {problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.path.as_deref() == Some("sources/files/orphan-deck.pdf")
                    && p.message.contains("orphan file")),
            "expected orphan file problem, got: {problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.path.as_deref() == Some("sources/corrupt.md")
                    && p.message.contains("unparseable markdown")),
            "expected unparseable markdown problem, got: {problems:?}"
        );
    }

    #[test]
    fn delete_entry_removes_markdown_and_text_cache_but_keeps_raw_pdf() {
        let (_tmp, mut vault) = open_test_vault();

        let src = FetchedSource {
            kind: SourceKind::Paper,
            title: "Keep My PDF".into(),
            raw_bytes: Some(b"%PDF-1.4\nprecious".to_vec()),
            raw_ext: Some("pdf".into()),
            extracted_text: Some("searchable text".into()),
            ..Default::default()
        };
        let added = vault
            .add_source_from_fetched(src, &["scify".into()], &[], None, false)
            .unwrap();
        let pdf_abs = vault.kb_dir().join(added.source.file.as_ref().unwrap());
        assert!(pdf_abs.is_file());
        assert!(vault.extracted_text_path(&added.source.slug).is_some());

        let deleted = vault.delete_entry(&added.source.slug).unwrap();
        assert_eq!(deleted.path(), added.source.path);
        assert!(!vault.abs_path(&added.source.path).unwrap().exists());
        assert!(vault.extracted_text_path(&added.source.slug).is_none());
        // Raw PDF is preserved!
        assert!(pdf_abs.is_file());
    }

    #[test]
    fn add_source_input_uses_mock_http_client() {
        let (_tmp, mut vault) = open_test_vault();
        let mut client = MockHttpClient::new();
        client.insert(
            "https://example.org/article",
            Ok(HttpReply {
                url: "https://example.org/article".into(),
                content_type: "text/html; charset=utf-8".into(),
                body: b"<html><head><title>River Telemetry</title></head><body><article><h1>River Telemetry</h1><p>Measuring dissolved oxygen across gauges.</p></article></body></html>".to_vec(),
            }),
        );

        let outcome = vault
            .add_source_input(
                "https://example.org/article",
                &client,
                &["scify/sensors".into()],
                &["web".into()],
                None,
                false,
                false,
            )
            .unwrap();
        assert!(!outcome.deduplicated);
        assert_eq!(outcome.source.title, "River Telemetry");
        assert!(
            vault
                .extracted_text(&outcome.source.slug)
                .unwrap()
                .contains("dissolved oxygen")
        );
    }

    #[test]
    fn path_traversal_is_rejected() {
        let (_tmp, mut vault) = open_test_vault();
        assert!(matches!(
            vault.abs_path("../config.yaml"),
            Err(BnError::Invalid(_))
        ));
        assert!(matches!(
            vault.create_note("../escape.md", None, None, None, None, &[], &[], None),
            Err(BnError::Invalid(_))
        ));
    }

    #[test]
    fn resolve_supports_scope_index_wikilinks_slug_and_reports_ambiguity() {
        let (_tmp, mut vault) = open_test_vault();

        vault
            .create_note(
                "scify/legibility/index.md",
                None,
                Some(DocStatus::Active),
                Some("thread"),
                None,
                &[],
                &[],
                Some("# Legibility Overview\n"),
            )
            .unwrap();
        vault
            .create_note("scify/notes.md", None, None, None, None, &[], &[], Some("# A\n"))
            .unwrap();
        vault
            .create_note("ml/notes.md", None, None, None, None, &[], &[], Some("# B\n"))
            .unwrap();

        // Scope resolves to `<scope>/index.md`
        let idx = vault.resolve("[[scify/legibility]]").unwrap();
        assert_eq!(idx.path(), "scify/legibility/index.md");

        // Ambiguous stem returns BnError::Ambiguous with 2 candidates
        let err = vault.resolve("notes").unwrap_err();
        assert!(matches!(err, BnError::Ambiguous { .. }));
        assert_eq!(err.candidates().len(), 2);

        // Tag helper updates topics and tags losslessly
        let tagged = vault
            .tag(
                "scify/legibility",
                &["ml/eval".into()],
                &[],
                &["core".into()],
                &[],
            )
            .unwrap();
        assert!(tagged.topics().contains(&"ml/eval".to_string()));
    }

    #[test]
    fn rebuild_index_re_extracts_local_source_files() {
        let (_tmp, mut vault) = open_test_vault();

        let src = FetchedSource {
            kind: SourceKind::File,
            title: "Local Markdown Source".into(),
            raw_bytes: Some(b"# Spec\n\nContains zirconium calibration details.\n".to_vec()),
            raw_ext: Some("md".into()),
            ..Default::default()
        };
        let added = vault
            .add_source_from_fetched(src, &["scify".into()], &[], None, false)
            .unwrap();

        // Delete cached text and verify rebuild_index(true) regenerates and indexes it
        let cache_file = vault.text_cache_dir().join(format!("{}.md", added.source.slug));
        if cache_file.exists() {
            fs::remove_file(&cache_file).unwrap();
        }
        assert!(vault.extracted_text(&added.source.slug).is_none());

        let count = vault.rebuild_index(true).unwrap();
        assert_eq!(count, 1);
        assert!(
            vault
                .extracted_text(&added.source.slug)
                .unwrap()
                .contains("zirconium")
        );

        let hits = vault
            .search("zirconium", Some("scify"), None, true, 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].matched_full_text);
    }

    #[test]
    fn update_entry_body_preserves_frontmatter_losslessly_and_updates_links_and_git() {
        let (_tmp, mut vault) = open_test_vault();

        let src = FetchedSource {
            kind: SourceKind::Paper,
            title: "Regularized Submodular Sensor Placement".into(),
            authors: vec!["Ortiz, Maya".into()],
            year: Some(2025),
            arxiv: Some("2503.14159".into()),
            ..Default::default()
        };
        let added_src = vault
            .add_source_from_fetched(src, &["scify/legibility".into()], &[], None, false)
            .unwrap();

        let doc_rel = "scify/legibility/notes.md";
        let abs = vault.abs_path(doc_rel).unwrap();
        fs::create_dir_all(abs.parent().unwrap()).unwrap();
        let raw_with_custom_yaml = "---\n\
            # Keep this YAML comment intact!\n\
            title: Spatial Priors Note\n\
            status: active\n\
            custom_key: [1, 2, 3]\n\
            ---\n\n\
            # Spatial Priors Note\n\n\
            Initial draft.\n";
        fs::write(&abs, raw_with_custom_yaml).unwrap();
        vault.sync_index().unwrap();

        let new_body = format!(
            "# Spatial Priors Note\n\nUpdated synthesis citing [[{}]].\n",
            added_src.source.slug
        );
        let updated = vault.update_entry_body(doc_rel, &new_body).unwrap();
        assert_eq!(updated.title(), "Spatial Priors Note");
        assert!(updated.body().contains(&added_src.source.slug));

        // Verify YAML frontmatter (including comments and custom keys) was preserved byte-for-byte.
        let disk_after = fs::read_to_string(&abs).unwrap();
        let (top_before, _) = frontmatter::split(raw_with_custom_yaml);
        let (top_after, body_after) = frontmatter::split(&disk_after);
        assert_eq!(top_after, top_before);
        assert!(body_after.starts_with("\n# Spatial Priors Note"));

        // Verify SQLite backlinks and FTS5 index were synced.
        let backlinks = vault.backlinks(&added_src.source.path).unwrap();
        assert_eq!(backlinks.len(), 1);
        assert_eq!(backlinks[0].path(), doc_rel);

        // Verify git commit recorded on Bn-Plane: kb.
        let commits = vault.history().log(None, None, None, Some(5)).unwrap();
        assert_eq!(commits[0].plane, "kb");
        assert!(commits[0].summary.contains("Edited Spatial Priors Note"));
    }
}
