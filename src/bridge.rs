//! Thin bridge connecting Plane 1 (Tasks / `Notebook`) and Plane 2 (KB / `Vault`).
//!
//! Neither plane depends on the other. All cross-plane operations live here:
//! - Resolving `Item.kb_ref` to a KB entry or scope
//! - Inferring the nearest Plane 1 parent when spawning a task from the KB
//! - Live read-only Plane 1 task queries for any KB scope or document
//! - Keeping Plane 1 `ref` pointers in sync when `bn kb mv` moves a KB file
//! - Assembling `bn kb context <scope|doc>` briefings for agents and humans
//! - Cross-plane `doctor` checks for stale `ref` pointers

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{BnError, Result};
use crate::kb::model::{
    Doc, DocStatus, KbEntry, Source, normalize_topic, topic_matches_scope,
};
use crate::kb::vault::{KbFilter, KbProblem, MoveReport, Vault, VaultLookup};
use crate::tasks::model::{Item, State, clean_kb_ref, fold, slugify, stamp};
use crate::tasks::notebook::{AddParams, Notebook, Problem};
use crate::tasks::snapshot::{ItemView, Snapshot};

/// Resolved Plane 2 target for a Plane 1 `Item.kb_ref`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "target_kind", rename_all = "lowercase")]
pub enum KbTarget {
    Entry(KbEntry),
    Scope {
        scope: String,
        overview: Option<Doc>,
    },
}

/// A source entry bundled into [`ContextBundle`] along with its cached extracted-text path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSource {
    pub source: Source,
    pub extracted_text_path: Option<String>,
}

/// Complete, self-contained briefing for a KB scope or document (designed for `bn kb context`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextBundle {
    pub query: String,
    pub scope: String,
    pub target: Option<KbEntry>,
    pub overview: Option<Doc>,
    pub repo: Option<String>,
    pub active_docs: Vec<Doc>,
    pub notes: Vec<Doc>,
    pub sources: Vec<ContextSource>,
    pub backlinks: Vec<KbEntry>,
    pub tasks: Vec<ItemView>,
}

impl ContextBundle {
    /// Render a clean Markdown briefing ready for humans or coding agents (e.g. Claude Code).
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        let heading = match &self.target {
            Some(entry) => format!("{} (`{}`)", entry.title(), entry.path()),
            None if !self.scope.is_empty() => format!("Scope: `{}`", self.scope),
            None => format!("Context: `{}`", self.query),
        };
        let _ = writeln!(out, "# {heading}\n");

        if !self.scope.is_empty() {
            let _ = writeln!(out, "- **Scope:** `{}`", self.scope);
        }
        if let Some(ref repo) = self.repo {
            let _ = writeln!(out, "- **Repo:** `{repo}`");
        }
        if let Some(KbEntry::Doc(ref d)) = self.target {
            if let Some(st) = d.status {
                let _ = writeln!(out, "- **Status:** `{st}`");
            }
            if let Some(ref kind) = d.kind {
                let _ = writeln!(out, "- **Kind:** `{kind}`");
            }
        } else if let Some(KbEntry::Source(ref s)) = self.target {
            let _ = writeln!(out, "- **Source:** {} ({}, {})", s.byline(), s.kind, s.status);
            if let Some(ref url) = s.url {
                let _ = writeln!(out, "- **URL:** {url}");
            }
            if let Some(ref file) = s.file {
                if file.starts_with('/') || file.starts_with('~') {
                    let _ = writeln!(out, "- **File:** `{file}`");
                } else {
                    let _ = writeln!(out, "- **File:** `kb/{file}`");
                }
            }
        }
        out.push('\n');

        if let Some(ref target) = self.target {
            let body = target.body().trim();
            if !body.is_empty() {
                let _ = writeln!(out, "## Document\n\n{body}\n");
            }
        }

        if let Some(ref overview) = self.overview {
            let body = overview.body.trim();
            if !body.is_empty() {
                let _ = writeln!(out, "## Scope Overview (`{}`)\n\n{body}\n", overview.path);
            }
        }

        if !self.active_docs.is_empty() {
            let _ = writeln!(out, "## Active Work Docs\n");
            for d in &self.active_docs {
                let st = d
                    .status
                    .map(|s| s.as_str())
                    .unwrap_or("note");
                let kind = d
                    .kind
                    .as_deref()
                    .map(|k| format!(" [{k}]"))
                    .unwrap_or_default();
                let _ = writeln!(out, "- **{}** ({st}{kind}) — `{}`", d.title, d.path);
                let excerpt = first_meaningful_line(&d.body);
                if !excerpt.is_empty() {
                    let _ = writeln!(out, "  {excerpt}");
                }
            }
            out.push('\n');
        }

        if !self.tasks.is_empty() {
            let _ = writeln!(out, "## Live Tasks (Plane 1)\n");
            for t in &self.tasks {
                let star = if t.focus { "★ " } else { "" };
                let blocked = if t.is_blocked { " [blocked]" } else { "" };
                let when = t
                    .when
                    .as_deref()
                    .map(|w| format!(" ({w})"))
                    .unwrap_or_default();
                let state = match t.state {
                    State::Active => "active",
                    State::Waiting => "waiting",
                    State::Open => t.status.as_str(),
                    State::Done => "done",
                    State::Dropped => "archived",
                };
                let _ = writeln!(
                    out,
                    "- `{}` {star}**{}** [{state}]{when}{blocked}",
                    t.id, t.title
                );
            }
            out.push('\n');
        }

        if !self.sources.is_empty() {
            let _ = writeln!(out, "## Sources\n");
            for cs in &self.sources {
                let s = &cs.source;
                let _ = writeln!(
                    out,
                    "- **{}** ({}, {}, {}) — `kb/{}`",
                    s.title,
                    s.byline(),
                    s.kind,
                    s.status,
                    s.path
                );
                if let Some(ref url) = s.url {
                    let _ = writeln!(out, "  - URL: {url}");
                }
                if let Some(ref txt) = cs.extracted_text_path {
                    let _ = writeln!(out, "  - Extracted text: `{txt}`");
                }
                let excerpt = first_meaningful_line(&s.body);
                if !excerpt.is_empty() {
                    let _ = writeln!(out, "  - Notes: {excerpt}");
                }
            }
            out.push('\n');
        }

        if !self.notes.is_empty() {
            let _ = writeln!(out, "## Notes\n");
            for n in &self.notes {
                let _ = writeln!(out, "- **{}** — `kb/{}`", n.title, n.path);
            }
            out.push('\n');
        }

        if !self.backlinks.is_empty() {
            let _ = writeln!(out, "## Backlinks\n");
            for b in &self.backlinks {
                let _ = writeln!(out, "- **{}** — `kb/{}`", b.title(), b.path());
            }
            out.push('\n');
        }

        out
    }
}

/// Cross-plane integrity issue (e.g. stale `Item.kb_ref`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeProblem {
    pub task_id: String,
    pub kb_ref: String,
    pub message: String,
}

/// Combined health check across Plane 1, Plane 2, and the Bridge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub task_problems: Vec<Problem>,
    pub kb_problems: Vec<KbProblem>,
    pub bridge_problems: Vec<BridgeProblem>,
}

impl DoctorReport {
    pub fn total_count(&self) -> usize {
        self.task_problems.len() + self.kb_problems.len() + self.bridge_problems.len()
    }

    pub fn is_clean(&self) -> bool {
        self.total_count() == 0
    }
}

/// Coordinator owning both Plane 1 ([`Notebook`]) and Plane 2 ([`Vault`]).
pub struct Bridge {
    notebook: Notebook,
    vault: Vault,
}

impl Bridge {
    /// Open an existing notebook and its KB vault at `home`.
    pub fn open(home: impl AsRef<Path>, actor: Option<String>) -> Result<Self> {
        let notebook = Notebook::open(home.as_ref(), actor)?;
        let vault = Vault::open(notebook.home(), notebook.actor().to_string())?;
        Ok(Self { notebook, vault })
    }

    /// Initialize a new notebook and KB vault at `home`.
    pub fn create(home: impl AsRef<Path>, actor: Option<String>) -> Result<Self> {
        let notebook = Notebook::create(home.as_ref(), actor)?;
        let vault = Vault::open(notebook.home(), notebook.actor().to_string())?;
        Ok(Self { notebook, vault })
    }

    /// Construct a bridge from pre-opened handles.
    pub fn from_parts(notebook: Notebook, vault: Vault) -> Self {
        Self { notebook, vault }
    }

    pub fn notebook(&self) -> &Notebook {
        &self.notebook
    }

    pub fn vault(&self) -> &Vault {
        &self.vault
    }

    pub fn vault_mut(&mut self) -> &mut Vault {
        &mut self.vault
    }

    /// Resolve a Plane 1 item's `kb_ref` into a KB entry or hierarchical scope using strict
    /// exact resolution (never fuzzy prefix or title-substring matching).
    pub fn resolve_task_ref(&mut self, item: &Item) -> Result<Option<KbTarget>> {
        let Some(ref raw_ref) = item.kb_ref else {
            return Ok(None);
        };
        let cleaned = clean_kb_ref(raw_ref);
        if cleaned.is_empty() {
            return Ok(None);
        }

        // 1. Try strict exact entry resolution (paths, <path>.md, <scope>/index.md,
        //    sources/<slug>.md, unique exact stem). Never fuzzily guess stored links!
        match self.vault.resolve_exact(&cleaned) {
            Ok(entry) => return Ok(Some(KbTarget::Entry(entry))),
            Err(err @ BnError::Ambiguous { .. }) => return Err(err),
            Err(BnError::NotFound(_)) => {}
            Err(err) => return Err(err),
        }

        // 2. Check whether it matches an existing KB scope (even without an index.md),
        //    unless the stored ref explicitly named a `.md` file.
        if !cleaned.to_ascii_lowercase().ends_with(".md") {
            let norm_scope = normalize_kb_scope(&cleaned);
            if !norm_scope.is_empty() {
                let scopes = self.vault.scopes()?;
                if scopes
                    .iter()
                    .any(|s| s.scope == norm_scope || topic_matches_scope(&s.scope, &norm_scope))
                {
                    let overview = self
                        .vault
                        .get_entry(&format!("{norm_scope}/index.md"))
                        .ok()
                        .and_then(|e| match e {
                            KbEntry::Doc(d) => Some(d),
                            KbEntry::Source(_) => None,
                        });
                    return Ok(Some(KbTarget::Scope {
                        scope: norm_scope,
                        overview,
                    }));
                }
            }
        }

        Err(BnError::not_found(format!(
            "KB reference “{cleaned}” on task {} does not match any KB document or scope",
            item.id
        )))
    }

    /// Walk up a KB path/scope (`scify/legibility/greedy.md` -> `scify/legibility` -> `scify`)
    /// to find the deepest live Plane 1 **container** claiming that KB reference.
    ///
    /// Never nests new tasks inside sibling leaf tasks (fixes leaf-hijacking). Matches both
    /// bare scope refs (`"scify/legibility"`) and `<scope>/index.md` refs on containers.
    pub fn nearest_parent_for_kb(snap: &Snapshot, kb_ref: &str) -> Option<String> {
        let candidates = kb_ancestor_chain(kb_ref);
        if candidates.is_empty() {
            return None;
        }

        let live_items: Vec<&Item> = snap.items().iter().filter(|i| snap.is_live(i)).collect();

        // Pass 1: exact normalized kb_ref OR scope-index match on live containers, deepest first.
        // When multiple containers match (e.g. a Project and a child Milestone both referencing
        // `scify`), deterministically prefer non-milestone containers that have children and sit
        // higher in the tree.
        for cand in &candidates {
            let cand_folded = fold(cand);
            let cand_scope = fold(&normalize_kb_scope(cand));
            let mut matching: Vec<&Item> = live_items
                .iter()
                .copied()
                .filter(|item| {
                    snap.is_place(item)
                        && item.kb_ref.as_deref().is_some_and(|r| {
                            let norm = fold(&normalize_ref_for_match(r));
                            let norm_no_ext = norm.strip_suffix(".md").unwrap_or(&norm);
                            let scope = fold(&normalize_kb_scope(r));
                            norm == cand_folded
                                || norm_no_ext == cand_folded
                                || (!cand_scope.is_empty()
                                    && scope == cand_scope
                                    && !is_specific_doc_path(&normalize_ref_for_match(r)))
                        })
                })
                .collect();
            if !matching.is_empty() {
                matching.sort_by(|a, b| {
                    let a_is_milestone = a.item_type == "milestone";
                    let b_is_milestone = b.item_type == "milestone";
                    let a_empty = snap.children(Some(&a.id)).is_empty();
                    let b_empty = snap.children(Some(&b.id)).is_empty();
                    let a_depth = snap.ancestors(&a.id).len();
                    let b_depth = snap.ancestors(&b.id).len();
                    a_is_milestone
                        .cmp(&b_is_milestone)
                        .then_with(|| a_empty.cmp(&b_empty))
                        .then_with(|| a_depth.cmp(&b_depth))
                        .then_with(|| a.id.cmp(&b.id))
                });
                return Some(matching[0].id.clone());
            }
        }

        // Pass 2: if a live leaf item already claims this doc/scope and lives inside a live
        // container, adopt that same container as the sibling parent!
        for cand in &candidates {
            let cand_folded = fold(cand);
            for item in &live_items {
                if !snap.is_place(item)
                    && item.kb_ref.as_deref().is_some_and(|r| {
                        let norm = fold(&normalize_ref_for_match(r));
                        let norm_no_ext = norm.strip_suffix(".md").unwrap_or(&norm);
                        norm == cand_folded || norm_no_ext == cand_folded
                    })
                {
                    if let Some(pid) = snap.parent_id(&item.id) {
                        if snap.get(pid).is_some_and(|p| snap.is_live(p) && snap.is_place(p)) {
                            return Some(pid.to_string());
                        }
                    }
                }
            }
        }

        // Pass 3: fallback — unique live container whose slug/title matches a scope segment
        // (deepest first), skipping leaf `.md` filenames & `sources/`, excluding containers
        // claiming a different `kb_ref`, and validating parent scope ancestry when nested.
        let norm_input = normalize_ref_for_match(kb_ref);
        let input_is_specific_file = is_specific_doc_path(&norm_input);
        let input_no_ext = strip_md(&norm_input);
        let mut scope_candidates: Vec<String> = Vec::new();
        if !norm_input.to_ascii_lowercase().starts_with("sources/")
            && !norm_input.eq_ignore_ascii_case("sources")
        {
            let scope_start = if input_is_specific_file {
                input_no_ext.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
            } else {
                input_no_ext.strip_suffix("/index").unwrap_or(input_no_ext)
            };
            let mut cur = scope_start;
            while !cur.is_empty() {
                if !scope_candidates.iter().any(|c| fold(c) == fold(cur)) {
                    scope_candidates.push(cur.to_string());
                }
                match cur.rsplit_once('/') {
                    Some((parent, _)) => cur = parent,
                    None => break,
                }
            }
        }

        for cand in &scope_candidates {
            let (parent_scope, seg) = match cand.rsplit_once('/') {
                Some((p, leaf)) => (Some(p), leaf),
                None => (None, cand.as_str()),
            };
            let seg_slug = slugify(seg);
            if seg_slug.is_empty() {
                continue;
            }
            let cand_norm_scope = normalize_kb_scope(cand);
            let matching_places: Vec<&Item> = live_items
                .iter()
                .copied()
                .filter(|item| {
                    if !snap.is_place(item) || slugify(&item.title) != seg_slug {
                        return false;
                    }
                    // Reject containers that explicitly claim a different KB scope/doc.
                    if let Some(ref existing_ref) = item.kb_ref {
                        let ex_scope = normalize_kb_scope(existing_ref);
                        if !ex_scope.is_empty() && fold(&ex_scope) != fold(&cand_norm_scope) {
                            return false;
                        }
                    }
                    // For nested scopes (e.g. `bizdev/harbor`), require an ancestor container
                    // matching the parent scope (`bizdev`) so unrelated same-named places never hijack.
                    if let Some(parent_sc) = parent_scope {
                        let parent_leaf = parent_sc.rsplit('/').next().unwrap_or(parent_sc);
                        let parent_slug = slugify(parent_leaf);
                        let parent_norm = normalize_kb_scope(parent_sc);
                        let has_matching_ancestor = snap.ancestors(&item.id).iter().any(|anc| {
                            slugify(&anc.title) == parent_slug
                                || anc.kb_ref.as_deref().is_some_and(|r| {
                                    let anc_sc = normalize_kb_scope(r);
                                    !anc_sc.is_empty() && fold(&anc_sc) == fold(&parent_norm)
                                })
                        });
                        if !has_matching_ancestor {
                            return false;
                        }
                    }
                    true
                })
                .collect();
            if matching_places.len() == 1 {
                return Some(matching_places[0].id.clone());
            }
        }

        None
    }

    /// Spawn a Plane 1 task linked to `kb_ref`, inferring its parent from the nearest scope
    /// (including `Source.topics` when spawning from a source!) unless an explicit parent
    /// or `@place` in `line` is supplied.
    pub fn spawn_task(
        &mut self,
        kb_ref: &str,
        line: &str,
        parent_override: Option<String>,
        due: Option<String>,
        focus: Option<bool>,
    ) -> Result<Item> {
        let canonical_ref = self.canonicalize_kb_ref(kb_ref)?;
        let source_topics: Vec<String> = self
            .vault
            .resolve_exact(&canonical_ref)
            .ok()
            .map(|e| match e {
                KbEntry::Source(s) => s.topics,
                KbEntry::Doc(d) => d.topics,
            })
            .unwrap_or_default();

        let snap = self.notebook.snapshot()?;
        let parsed = self.notebook.parse(line)?;

        let chosen_parent = if let Some(explicit) = parent_override {
            Some(explicit)
        } else if parsed.parent_query.is_some() {
            None // Let Notebook::capture resolve @place from the line
        } else {
            Self::nearest_parent_for_kb(&snap, &canonical_ref).or_else(|| {
                source_topics
                    .iter()
                    .find_map(|topic| Self::nearest_parent_for_kb(&snap, topic))
            })
        };

        let overrides = AddParams {
            parent: chosen_parent,
            due,
            focus,
            kb_ref: Some(canonical_ref),
            ..AddParams::default()
        };

        self.notebook.capture(line, Some(overrides))
    }

    /// Query live (or all, if `include_closed`) Plane 1 tasks associated with a KB scope or entry.
    ///
    /// Uses a single SQLite-backed [`VaultLookup`] built once per call (O(T) in-memory lookups,
    /// avoiding O(T × N) full-vault scans) and strict exact resolution for stored task `kb_ref`s.
    pub fn tasks_for_scope(
        &mut self,
        scope_or_path: &str,
        include_closed: bool,
    ) -> Result<Vec<ItemView>> {
        let snap = self.notebook.snapshot()?;
        let lookup = self.vault.build_lookup()?;

        let raw_trimmed = scope_or_path.trim().trim_matches(|c| c == '[' || c == ']');
        let raw_has_md = raw_trimmed.to_ascii_lowercase().ends_with(".md");
        let raw_scope = normalize_kb_scope(raw_trimmed);

        let target_norm = if let Ok(meta) = lookup.resolve_exact_meta(raw_trimmed) {
            if !raw_has_md && meta.path.to_ascii_lowercase().ends_with("/index.md") {
                raw_scope.clone()
            } else {
                meta.path.clone()
            }
        } else if !raw_has_md && lookup.has_scope(&raw_scope) {
            raw_scope.clone()
        } else if let Ok(meta) = lookup.resolve_fuzzy_meta(raw_trimmed) {
            meta.path.clone()
        } else {
            normalize_ref_for_match(raw_trimmed)
        };

        let is_specific_file = is_specific_doc_path(&target_norm);
        let target_stem = strip_md(&target_norm);
        let target_scope = if is_specific_file {
            None
        } else {
            Some(normalize_kb_scope(&target_norm))
        };

        let mut seen = HashSet::new();
        let mut matched: Vec<&Item> = Vec::new();

        for item in snap.items() {
            if !include_closed && !snap.is_live(item) {
                continue;
            }
            let direct_match = item.kb_ref.as_deref().is_some_and(|r| {
                if ref_matches_target(r, &target_norm, target_stem, target_scope.as_deref()) {
                    return true;
                }
                // Strictly resolve bare stems or sources tagged under `target_scope` in memory.
                if let Ok(meta) = lookup.resolve_exact_meta(r) {
                    if fold(&meta.path) == fold(&target_norm) {
                        return true;
                    }
                    if let Some(sc) = target_scope.as_deref() {
                        if !sc.is_empty()
                            && meta
                                .topics
                                .iter()
                                .any(|t| topic_matches_scope(t, sc))
                        {
                            return true;
                        }
                    }
                }
                false
            });

            // Only inherit an ancestor's kb_ref if this child does NOT explicitly point to a
            // different specific document/source (when querying a specific file).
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
                        ref_matches_target(r, &target_norm, target_stem, target_scope.as_deref())
                    })
                })
            };

            if ancestor_match && seen.insert(item.id.clone()) {
                matched.push(item);
            }
        }

        // Sort: live before closed, focus first, active next, then earliest date, then title.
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

        Ok(matched.into_iter().map(|i| snap.describe(i)).collect())
    }

    /// Move a KB entry, rewriting all KB `[[wikilinks]]` AND updating any Plane 1 `Item.kb_ref`
    /// pointers that canonically resolved to the moved entry before the move.
    ///
    /// Pre-validates Plane 1 (config + items) and git state BEFORE mutating the vault, computes
    /// exact pre-move ref matches (never hijacking `budget.md` when moving `sources/budget.md`),
    /// rewrites `<old_scope> -> <new_scope>` when moving an emptying `<old_scope>/index.md`, and
    /// applies all Plane 1 task `kb_ref` updates in a single atomic Plane 1 commit.
    pub fn move_kb_entry(
        &mut self,
        from_ref: &str,
        to_path: &str,
    ) -> Result<(MoveReport, Vec<String>)> {
        // 1. Pre-validate Plane 1 (config.yaml + items) and git state BEFORE mutating the vault.
        let snap = self.notebook.snapshot()?;
        if let Some(trouble) = self.vault.history().trouble() {
            return Err(BnError::git(trouble));
        }

        // 2. Build pre-move KB lookup and resolve exact source + destination paths.
        let pre_lookup = self.vault.build_lookup()?;
        let old_path = pre_lookup.resolve_exact_meta(from_ref)?.path.clone();
        let new_path = self.vault.plan_move_destination(&old_path, to_path)?;

        if old_path == new_path {
            let report = self.vault.move_entry(from_ref, to_path)?;
            return Ok((report, Vec::new()));
        }

        let old_is_scope_index = old_path.to_ascii_lowercase().ends_with("/index.md");
        let old_scope = if old_is_scope_index {
            Some(normalize_kb_scope(&old_path))
        } else {
            None
        };
        let new_scope = if new_path.to_ascii_lowercase().ends_with("/index.md") {
            let sc = normalize_kb_scope(&new_path);
            if sc.is_empty() { None } else { Some(sc) }
        } else {
            None
        };
        let old_scope_emptied = old_scope.as_deref().is_some_and(|sc| {
            !sc.is_empty()
                && !pre_lookup.metas().iter().any(|m| {
                    fold(&m.path) != fold(&old_path)
                        && (topic_matches_scope(&m.scope, sc)
                            || m.topics.iter().any(|t| topic_matches_scope(t, sc)))
                })
        });

        // 3. Determine every Plane 1 item whose canonical pre-move target is `old_path`.
        let mut planned_updates: Vec<(String, String)> = Vec::new();
        for item in snap.items() {
            let Some(ref raw_ref) = item.kb_ref else {
                continue;
            };
            let cleaned = clean_kb_ref(raw_ref);
            if cleaned.is_empty() {
                continue;
            }
            let Ok(resolved_meta) = pre_lookup.resolve_exact_meta(&cleaned) else {
                continue;
            };
            if fold(&resolved_meta.path) != fold(&old_path) {
                continue;
            }

            let item_norm = normalize_ref_for_match(&cleaned);
            let item_has_md = item_norm.to_ascii_lowercase().ends_with(".md");
            let is_scope_alias_ref = old_is_scope_index
                && !item_has_md
                && old_scope
                    .as_deref()
                    .is_some_and(|sc| fold(&normalize_kb_scope(&item_norm)) == fold(sc));

            if is_scope_alias_ref {
                if !old_scope_emptied && snap.is_place(item) {
                    // Scope still has surviving docs/sources — keep container's scope ref intact.
                    continue;
                }
                let next_ref = if old_scope_emptied {
                    new_scope.clone().unwrap_or_else(|| new_path.clone())
                } else {
                    new_path.clone()
                };
                planned_updates.push((item.id.clone(), next_ref));
            } else {
                planned_updates.push((item.id.clone(), new_path.clone()));
            }
        }

        // 4. Perform the vault move (rewrites KB wikilinks, managed source file, git commit).
        let report = self.vault.move_entry(from_ref, to_path)?;

        // 5. Apply all Plane 1 `kb_ref` updates in ONE atomic journaled Plane 1 commit.
        let updated_task_ids = if planned_updates.is_empty() {
            Vec::new()
        } else {
            let now_stamp = stamp(self.notebook.now());
            let actor = self.notebook.actor().to_string();
            let summary = format!(
                "Updated KB refs for moved {} -> {}",
                report.old_path, report.new_path
            );
            let store_arc = self.notebook.store();
            let mut store = store_arc
                .lock()
                .map_err(|_| BnError::io("notebook store lock was poisoned"))?;
            let (ids, _change) =
                store.run_change(&actor, Some(&summary), "set", "tasks", |tx| {
                    let mut ids = Vec::new();
                    for (id, next_ref) in &planned_updates {
                        let Some(mut item) = tx.items()?.get(id).cloned() else {
                            continue;
                        };
                        if item.kb_ref.as_deref() != Some(next_ref.as_str()) {
                            item.kb_ref = Some(next_ref.clone());
                            item.updated = now_stamp.clone();
                            tx.write_item(&item)?;
                            ids.push(id.clone());
                        }
                    }
                    Ok(ids)
                })?;
            ids
        };

        Ok((report, updated_task_ids))
    }

    /// Assemble a full context briefing for a KB scope, document, or source.
    ///
    /// Resolves `scope_or_doc` in strict precedence order:
    /// 1. Exact entry (`resolve_exact`)
    /// 2. Exact existing KB scope (`vault.scopes()`) — never hijacked by unrelated titles/prefixes
    /// 3. Interactive fuzzy fallback (`resolve_fuzzy`)
    ///
    /// Collects outgoing cited sources from both `target` and `overview` (`<scope>/index.md`)
    /// with canonical-path deduplication.
    pub fn context(&mut self, scope_or_doc: &str) -> Result<ContextBundle> {
        let trimmed = scope_or_doc.trim().trim_matches(|c| c == '[' || c == ']');
        if trimmed.is_empty() {
            return Err(BnError::invalid("context requires a scope or document reference"));
        }

        let lookup = self.vault.build_lookup()?;
        let has_md_ext = trimmed.to_ascii_lowercase().ends_with(".md");
        let norm_scope = normalize_kb_scope(trimmed);

        let resolved_entry: Option<KbEntry> = match lookup.resolve_exact_meta(trimmed) {
            Ok(meta) => Some(self.vault.get_entry(&meta.path)?),
            Err(exact_err) => {
                if !has_md_ext && lookup.has_scope(&norm_scope) {
                    None
                } else if matches!(exact_err, BnError::Ambiguous { .. }) {
                    return Err(exact_err);
                } else {
                    match lookup.resolve_fuzzy_meta(trimmed) {
                        Ok(meta) => Some(self.vault.get_entry(&meta.path)?),
                        Err(err @ BnError::Ambiguous { .. }) => return Err(err),
                        Err(_) => {
                            return Err(BnError::not_found(format!(
                                "no KB document or scope matching “{trimmed}”"
                            )));
                        }
                    }
                }
            }
        };

        let (scope, target, mut overview) = match resolved_entry {
            Some(KbEntry::Doc(d)) if d.path.ends_with("/index.md") => {
                let sc = d.scope.clone();
                (sc, None, Some(d))
            }
            Some(KbEntry::Doc(d)) => {
                let sc = d.scope.clone();
                let ov = if !sc.is_empty() {
                    self.vault
                        .get_entry(&format!("{sc}/index.md"))
                        .ok()
                        .and_then(|e| match e {
                            KbEntry::Doc(od) if od.path != d.path => Some(od),
                            _ => None,
                        })
                } else {
                    None
                };
                (sc, Some(KbEntry::Doc(d)), ov)
            }
            Some(KbEntry::Source(s)) => {
                let sc = s.topics.first().cloned().unwrap_or_default();
                (sc, Some(KbEntry::Source(s)), None)
            }
            None => {
                let ov = self
                    .vault
                    .get_entry(&format!("{norm_scope}/index.md"))
                    .ok()
                    .and_then(|e| match e {
                        KbEntry::Doc(od) => Some(od),
                        KbEntry::Source(_) => None,
                    });
                (norm_scope, None, ov)
            }
        };

        let mut active_docs = Vec::new();
        let mut notes = Vec::new();
        let mut sources = Vec::new();

        if !scope.is_empty() {
            let entries = self.vault.list_entries(&KbFilter {
                scope: Some(scope.clone()),
                ..KbFilter::default()
            })?;
            for entry in entries {
                if target.as_ref().is_some_and(|t| t.path() == entry.path()) {
                    continue;
                }
                if overview.as_ref().is_some_and(|o| o.path == entry.path()) {
                    continue;
                }
                match entry {
                    KbEntry::Doc(d) => {
                        if d.status.is_some_and(DocStatus::is_live) {
                            active_docs.push(d);
                        } else {
                            notes.push(d);
                        }
                    }
                    KbEntry::Source(s) => {
                        let txt_path = self
                            .vault
                            .extracted_text_path(&s.slug)
                            .map(|p| p.display().to_string());
                        sources.push(ContextSource {
                            source: s,
                            extracted_text_path: txt_path,
                        });
                    }
                }
            }
        } else if let Some(KbEntry::Source(ref s)) = target {
            let txt_path = self
                .vault
                .extracted_text_path(&s.slug)
                .map(|p| p.display().to_string());
            sources.push(ContextSource {
                source: s.clone(),
                extracted_text_path: txt_path,
            });
        }

        // Gather outgoing linked sources from BOTH `target` and `overview` (`<scope>/index.md`),
        // deduplicating by canonical source path.
        let mut existing_src: HashSet<String> =
            sources.iter().map(|cs| cs.source.path.clone()).collect();
        let citation_sources: Vec<String> = target
            .as_ref()
            .map(|t| t.path().to_string())
            .into_iter()
            .chain(overview.as_ref().map(|o| o.path.clone()))
            .collect();
        for cite_path in citation_sources {
            let outgoing = self.vault.outgoing_links(&cite_path)?;
            for (_, resolved) in outgoing {
                if let Some(KbEntry::Source(s)) = resolved {
                    if existing_src.insert(s.path.clone()) {
                        let txt_path = self
                            .vault
                            .extracted_text_path(&s.slug)
                            .map(|p| p.display().to_string());
                        sources.push(ContextSource {
                            source: s,
                            extracted_text_path: txt_path,
                        });
                    }
                }
            }
        }

        let backlinks = if let Some(ref tgt) = target {
            self.vault.backlinks(tgt.path())?
        } else if let Some(ref ov) = overview {
            self.vault.backlinks(&ov.path)?
        } else {
            Vec::new()
        };

        let task_query = match &target {
            Some(e) => e.path().to_string(),
            None => scope.clone(),
        };
        let tasks = if !task_query.is_empty() {
            self.tasks_for_scope(&task_query, false)?
        } else {
            Vec::new()
        };

        // Pick repo from target -> overview -> first active doc with repo.
        let repo = target
            .as_ref()
            .and_then(|e| match e {
                KbEntry::Doc(d) => d.repo.clone(),
                KbEntry::Source(_) => None,
            })
            .or_else(|| overview.as_ref().and_then(|o| o.repo.clone()))
            .or_else(|| active_docs.iter().find_map(|d| d.repo.clone()));

        // Avoid redundant overview if target is already the index doc.
        if target
            .as_ref()
            .is_some_and(|t| overview.as_ref().is_some_and(|o| o.path == t.path()))
        {
            overview = None;
        }

        Ok(ContextBundle {
            query: trimmed.to_string(),
            scope,
            target,
            overview,
            repo,
            active_docs,
            notes,
            sources,
            backlinks,
            tasks,
        })
    }

    /// Run health checks across Plane 1, Plane 2, and all cross-plane `Item.kb_ref` pointers.
    ///
    /// Uses a single [`VaultLookup`] built once and strict exact resolution (never fuzzy).
    pub fn doctor(&mut self) -> Result<DoctorReport> {
        let task_problems = self.notebook.problems()?;
        let kb_problems = self.vault.doctor()?;
        let mut bridge_problems = Vec::new();

        let snap = self.notebook.snapshot()?;
        let lookup = self.vault.build_lookup()?;
        for item in snap.items() {
            if !snap.is_live(item) {
                continue;
            }
            if let Some(ref kb_ref) = item.kb_ref {
                if !stored_ref_resolves_exact(&lookup, kb_ref) {
                    bridge_problems.push(BridgeProblem {
                        task_id: item.id.clone(),
                        kb_ref: kb_ref.clone(),
                        message: format!(
                            "task “{}” ({}) has stale KB ref “{kb_ref}”",
                            item.title, item.id
                        ),
                    });
                }
            }
        }

        Ok(DoctorReport {
            task_problems,
            kb_problems,
            bridge_problems,
        })
    }

    fn canonicalize_kb_ref(&mut self, kb_ref: &str) -> Result<String> {
        let cleaned = clean_kb_ref(kb_ref);
        if cleaned.is_empty() {
            return Err(BnError::invalid("KB reference cannot be empty"));
        }
        let lookup = self.vault.build_lookup()?;
        let has_md_ext = cleaned.to_ascii_lowercase().ends_with(".md");
        let norm_scope = normalize_kb_scope(&cleaned);

        // 1. Exact entry match
        match lookup.resolve_exact_meta(&cleaned) {
            Ok(meta) => return Ok(meta.path.clone()),
            Err(exact_err) => {
                // 2. Exact existing KB scope match (before fuzzy fallback!)
                if !has_md_ext && lookup.has_scope(&norm_scope) {
                    return Ok(norm_scope);
                }
                if matches!(exact_err, BnError::Ambiguous { .. }) {
                    return Err(exact_err);
                }
            }
        }

        // 3. Interactive fuzzy fallback
        match lookup.resolve_fuzzy_meta(&cleaned) {
            Ok(meta) => Ok(meta.path.clone()),
            Err(err @ BnError::Ambiguous { .. }) => Err(err),
            Err(_) => Err(BnError::not_found(format!(
                "no KB document or scope matching “{cleaned}”"
            ))),
        }
    }
}

fn stored_ref_resolves_exact(lookup: &VaultLookup, raw_ref: &str) -> bool {
    let cleaned = clean_kb_ref(raw_ref);
    if cleaned.is_empty() {
        return true;
    }
    match lookup.resolve_exact_meta(&cleaned) {
        Ok(_) => true,
        Err(BnError::NotFound(_)) => {
            !cleaned.to_ascii_lowercase().ends_with(".md")
                && lookup.has_scope(&normalize_kb_scope(&cleaned))
        }
        Err(_) => false,
    }
}

fn normalize_ref_for_match(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches(|c| c == '[' || c == ']');
    let before_alias = trimmed.split('|').next().unwrap_or(trimmed);
    let before_anchor = before_alias.split('#').next().unwrap_or(before_alias).trim();
    let s = before_anchor.replace('\\', "/");
    let s = s
        .strip_prefix("kb:")
        .or_else(|| s.strip_prefix("kb/"))
        .unwrap_or(&s);
    s.trim_matches('/').to_string()
}

fn normalize_kb_scope(raw: &str) -> String {
    let norm = normalize_ref_for_match(raw);
    let low = norm.to_ascii_lowercase();
    let stripped = if low.ends_with("/index.md") {
        &norm[..norm.len() - "/index.md".len()]
    } else if low.ends_with("/index") {
        &norm[..norm.len() - "/index".len()]
    } else {
        &norm
    };
    normalize_topic(stripped)
}

fn strip_md(path: &str) -> &str {
    path.strip_suffix(".md")
        .or_else(|| path.strip_suffix(".MD"))
        .unwrap_or(path)
}

fn is_specific_doc_path(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    low.ends_with(".md") && !low.ends_with("/index.md")
}

/// Build the ancestor chain from most-specific to least-specific for nearest-parent lookup.
///
/// Example: `"scify/legibility/greedy-exp.md"` ->
/// `["scify/legibility/greedy-exp.md", "scify/legibility/greedy-exp", "scify/legibility", "scify"]`.
fn kb_ancestor_chain(kb_ref: &str) -> Vec<String> {
    let norm = normalize_ref_for_match(kb_ref);
    if norm.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut push_unique = |val: String| {
        if !val.is_empty() && !out.contains(&val) {
            out.push(val);
        }
    };

    push_unique(norm.clone());
    let no_ext = strip_md(&norm).to_string();
    push_unique(no_ext.clone());

    let scope_base = no_ext.strip_suffix("/index").unwrap_or(&no_ext);
    push_unique(scope_base.to_string());

    let mut cur = scope_base;
    while let Some((parent, _)) = cur.rsplit_once('/') {
        push_unique(parent.to_string());
        cur = parent;
    }

    out
}

fn ref_matches_target(
    item_ref: &str,
    target_norm: &str,
    target_stem: &str,
    target_scope: Option<&str>,
) -> bool {
    let item_norm = normalize_ref_for_match(item_ref);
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
    if let Some(scope) = target_scope {
        if !scope.is_empty() {
            let item_scope = normalize_kb_scope(&item_norm);
            if topic_matches_scope(&item_scope, scope) {
                return true;
            }
            // Also check directory prefix for specific doc paths under scope.
            if let Some((dir, _)) = item_norm.rsplit_once('/') {
                if topic_matches_scope(&normalize_topic(dir), scope) {
                    return true;
                }
            }
        }
    }
    false
}

fn first_meaningful_line(body: &str) -> String {
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("---") {
            continue;
        }
        return if t.chars().count() > 140 {
            let clipped: String = t.chars().take(137).collect();
            format!("{clipped}...")
        } else {
            t.to_string()
        };
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kb::fetch::FetchedSource;
    use crate::kb::model::SourceKind;
    use tempfile::TempDir;

    fn setup_bridge() -> (TempDir, Bridge) {
        let tmp = TempDir::new().unwrap();
        let bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();
        (tmp, bridge)
    }

    #[test]
    fn nearest_parent_walks_up_scope_and_spawn_task_links_cleanly() {
        let (_tmp, mut bridge) = setup_bridge();

        let research = bridge
            .notebook()
            .add(AddParams {
                title: "Research".into(),
                item_type: Some("area".into()),
                ..AddParams::default()
            })
            .unwrap();
        let scify = bridge
            .notebook()
            .add(AddParams {
                title: "Scify".into(),
                item_type: Some("project".into()),
                parent: Some(research.id.clone()),
                kb_ref: Some("scify".into()),
                ..AddParams::default()
            })
            .unwrap();

        bridge
            .vault_mut()
            .create_note(
                "scify/legibility/greedy-experiment.md",
                None,
                Some(DocStatus::Active),
                Some("experiment"),
                Some("~/code/scify-legibility"),
                &[],
                &[],
                Some("# Greedy Experiment\n\nTest greedy vs lazy submodular selection.\n"),
            )
            .unwrap();

        let spawned = bridge
            .spawn_task(
                "scify/legibility/greedy-experiment.md",
                "Run 50-seed baseline #ml *",
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(spawned.parent.as_deref(), Some(scify.id.as_str()));
        assert_eq!(
            spawned.kb_ref.as_deref(),
            Some("scify/legibility/greedy-experiment.md")
        );
        assert!(spawned.focus);

        // Live task query on both the specific doc AND the parent scope finds the task.
        let doc_tasks = bridge
            .tasks_for_scope("scify/legibility/greedy-experiment.md", false)
            .unwrap();
        assert_eq!(doc_tasks.len(), 1);
        assert_eq!(doc_tasks[0].id, spawned.id);

        let scope_tasks = bridge.tasks_for_scope("scify", false).unwrap();
        assert!(scope_tasks.iter().any(|t| t.id == spawned.id));
    }

    #[test]
    fn move_kb_entry_updates_wikilinks_and_plane1_refs() {
        let (_tmp, mut bridge) = setup_bridge();

        bridge
            .vault_mut()
            .create_note(
                "scify/old-plan.md",
                None,
                Some(DocStatus::Todo),
                Some("plan"),
                None,
                &[],
                &[],
                Some("# Old Plan\n\nDetails.\n"),
            )
            .unwrap();
        bridge
            .vault_mut()
            .create_note(
                "scify/index.md",
                None,
                None,
                None,
                None,
                &[],
                &[],
                Some("# Scify\n\nSee [[scify/old-plan]].\n"),
            )
            .unwrap();

        let task = bridge
            .spawn_task("scify/old-plan.md", "Implement old plan", None, None, None)
            .unwrap();
        assert_eq!(task.kb_ref.as_deref(), Some("scify/old-plan.md"));

        let (report, updated_tasks) = bridge
            .move_kb_entry("scify/old-plan.md", "scify/legibility/new-plan.md")
            .unwrap();

        assert_eq!(report.new_path, "scify/legibility/new-plan.md");
        assert_eq!(report.updated_files, vec!["scify/index.md".to_string()]);
        assert_eq!(updated_tasks, vec![task.id.clone()]);

        let refreshed = bridge.notebook().get(&task.id).unwrap();
        assert_eq!(
            refreshed.kb_ref.as_deref(),
            Some("scify/legibility/new-plan.md")
        );

        let idx = bridge.vault_mut().get_entry("scify/index.md").unwrap();
        assert!(idx.body().contains("[[scify/legibility/new-plan]]"));
    }

    #[test]
    fn context_bundle_and_doctor_catch_stale_refs() {
        let (_tmp, mut bridge) = setup_bridge();

        bridge
            .vault_mut()
            .create_note(
                "scify/legibility/index.md",
                None,
                Some(DocStatus::Active),
                Some("thread"),
                Some("~/code/scify-legibility"),
                &[],
                &[],
                Some("# Legibility\n\nCore question: can greedy sensor placement stay legible?\n"),
            )
            .unwrap();
        bridge
            .vault_mut()
            .add_source_from_fetched(
                FetchedSource {
                    kind: SourceKind::Paper,
                    source: "2503.09999".into(),
                    title: "Submodular Sensor Placement".into(),
                    authors: vec!["Ortiz, M.".into()],
                    year: Some(2025),
                    arxiv: Some("2503.09999".into()),
                    extracted_text: Some("Theorem 1: greedy achieves 1 - 1/e.".into()),
                    ..FetchedSource::default()
                },
                &["scify/legibility".into()],
                &[],
                None,
                false,
            )
            .unwrap();

        let t = bridge
            .spawn_task(
                "scify/legibility",
                "Focus on legibility thread *",
                None,
                None,
                None,
            )
            .unwrap();

        let bundle = bridge.context("scify/legibility").unwrap();
        assert_eq!(bundle.scope, "scify/legibility");
        assert_eq!(bundle.repo.as_deref(), Some("~/code/scify-legibility"));
        assert_eq!(bundle.sources.len(), 1);
        assert!(bundle.sources[0].extracted_text_path.is_some());
        assert_eq!(bundle.tasks.len(), 1);
        assert_eq!(bundle.tasks[0].id, t.id);

        let md = bundle.to_markdown();
        assert!(md.contains("Submodular Sensor Placement"));
        assert!(md.contains("Focus on legibility thread"));
        assert!(md.contains("~/code/scify-legibility"));

        // Healthy initially.
        let clean = bridge.doctor().unwrap();
        assert!(clean.is_clean(), "expected clean doctor report, got {clean:?}");

        // Add a task with a stale kb_ref and confirm doctor reports it.
        bridge
            .notebook()
            .add(AddParams {
                title: "Orphan ref task".into(),
                kb_ref: Some("nonexistent/doc.md".into()),
                ..AddParams::default()
            })
            .unwrap();

        let dirty = bridge.doctor().unwrap();
        assert_eq!(dirty.bridge_problems.len(), 1);
        assert_eq!(dirty.bridge_problems[0].kb_ref, "nonexistent/doc.md");
    }
}
