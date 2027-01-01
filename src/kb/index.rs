//! Rebuildable SQLite FTS5 + link/topic/status graph index for Plane 2 (Knowledge Base).
//!
//! Markdown files on disk are the sole source of truth; this SQLite database
//! (`<home>/.cache/kb.sqlite`) is a disposable cache that can be rebuilt incrementally
//! or in full at any time.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::error::{BnError, Result};
use crate::kb::frontmatter::normalize_link_target;
use crate::kb::model::{KbEntry, ScopeSummary, SearchHit, normalize_topic};
use crate::tasks::model::fold;

const SCHEMA_VERSION: i32 = 2;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS entries (
    path TEXT PRIMARY KEY,
    slug TEXT NOT NULL,
    entry_type TEXT NOT NULL,
    title TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT,
    scope TEXT NOT NULL,
    repo TEXT,
    url TEXT,
    doi TEXT,
    arxiv TEXT,
    file_ref TEXT,
    updated TEXT NOT NULL,
    mtime_ns INTEGER NOT NULL,
    file_size INTEGER NOT NULL,
    body TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS topics (
    path TEXT NOT NULL,
    topic TEXT NOT NULL,
    PRIMARY KEY (path, topic)
);
CREATE INDEX IF NOT EXISTS idx_topics_topic ON topics(topic);

CREATE TABLE IF NOT EXISTS tags (
    path TEXT NOT NULL,
    tag TEXT NOT NULL,
    PRIMARY KEY (path, tag)
);
CREATE INDEX IF NOT EXISTS idx_tags_tag ON tags(tag);

CREATE TABLE IF NOT EXISTS links (
    from_path TEXT NOT NULL,
    target TEXT NOT NULL,
    resolved_path TEXT,
    PRIMARY KEY (from_path, target)
);
CREATE INDEX IF NOT EXISTS idx_links_resolved ON links(resolved_path);
CREATE INDEX IF NOT EXISTS idx_links_target ON links(target);

CREATE VIRTUAL TABLE IF NOT EXISTS fts_entries USING fts5(
    path UNINDEXED,
    title,
    body,
    extracted,
    topics,
    authors,
    tokenize='porter unicode61'
);
"#;

/// An entry and its extracted indexing payload passed into [`KbIndex::rebuild`] or [`KbIndex::upsert`].
#[derive(Debug, Clone, Copy)]
pub struct IndexedEntry<'a> {
    pub entry: &'a KbEntry,
    pub links: &'a [String],
    pub extracted_text: &'a str,
    pub mtime_ns: i64,
    pub file_size: u64,
}

/// Lightweight metadata row loaded from SQLite `entries` + `topics` for fast O(1) resolution
/// without re-reading or YAML-parsing every `.md` file on disk.
#[derive(Debug, Clone)]
pub struct IndexEntryMeta {
    pub path: String,
    pub slug: String,
    pub entry_type: String,
    pub title: String,
    pub kind: String,
    pub status: Option<String>,
    pub scope: String,
    pub topics: Vec<String>,
}

/// SQLite-backed FTS5 and graph index for KB entries.
pub struct KbIndex {
    conn: Connection,
}

impl KbIndex {
    /// Open (or create) the SQLite index at `db_path`.
    ///
    /// Configures WAL journal mode and `synchronous = NORMAL`. If the database is genuinely
    /// corrupt or has a mismatched schema version, it is cleanly deleted and recreated.
    /// Lock contention (`SQLITE_BUSY` / `SQLITE_LOCKED`) NEVER deletes the database.
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }

        match try_open_disk(db_path) {
            Ok(idx) => Ok(idx),
            Err(OpenDiskError::CorruptOrMismatch(_)) => {
                remove_db_files(db_path);
                try_open_disk(db_path).map_err(OpenDiskError::into_bn_error)
            }
            Err(OpenDiskError::Fatal(err)) => Err(err),
        }
    }

    /// Open an ephemeral in-memory index (ideal for unit tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        init_schema(&conn)?;
        Ok(Self { conn })
    }

    /// Replace the entire index in a single transaction and resolve all wiki-links.
    pub fn rebuild(&mut self, entries: &[IndexedEntry<'_>]) -> Result<()> {
        let tx = self.conn.transaction().map_err(sql_err)?;
        tx.execute_batch(
            "DELETE FROM entries;
             DELETE FROM topics;
             DELETE FROM tags;
             DELETE FROM links;
             DELETE FROM fts_entries;",
        )
        .map_err(sql_err)?;

        for item in entries {
            insert_entry_tx(&tx, item)?;
        }
        resolve_links_tx(&tx)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    /// Apply a batch of deletions and upserts in a single SQLite transaction, resolving links once.
    pub fn apply_sync_batch(
        &mut self,
        removed: &[String],
        upserts: &[IndexedEntry<'_>],
    ) -> Result<()> {
        if removed.is_empty() && upserts.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(sql_err)?;
        for path in removed {
            delete_entry_tx(&tx, path)?;
        }
        for item in upserts {
            delete_entry_tx(&tx, item.entry.path())?;
            insert_entry_tx(&tx, item)?;
        }
        resolve_links_tx(&tx)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    /// Insert or update a single entry and refresh link resolution.
    pub fn upsert(&mut self, item: &IndexedEntry<'_>) -> Result<()> {
        let tx = self.conn.transaction().map_err(sql_err)?;
        delete_entry_tx(&tx, item.entry.path())?;
        insert_entry_tx(&tx, item)?;
        resolve_links_tx(&tx)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    /// Remove an entry by relative KB path and refresh link resolution.
    pub fn remove(&mut self, path: &str) -> Result<()> {
        let tx = self.conn.transaction().map_err(sql_err)?;
        delete_entry_tx(&tx, path)?;
        resolve_links_tx(&tx)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    /// Re-resolve `links.resolved_path` for every link in the index.
    pub fn resolve_all_links(&mut self) -> Result<()> {
        let tx = self.conn.transaction().map_err(sql_err)?;
        resolve_links_tx(&tx)?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    /// Return cached `(mtime_ns, file_size)` for incremental sync checks.
    pub fn cached_stat(&self, path: &str) -> Result<Option<(i64, u64)>> {
        let row: Option<(i64, i64)> = self
            .conn
            .query_row(
                "SELECT mtime_ns, file_size FROM entries WHERE path = ?1",
                params![path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql_err)?;
        Ok(row.map(|(m, s)| (m, s.max(0) as u64)))
    }

    /// Return all cached `(path -> (mtime_ns, file_size))` in a single query.
    pub fn all_cached_stats(&self) -> Result<HashMap<String, (i64, u64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, mtime_ns, file_size FROM entries")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(sql_err)?;
        let mut out = HashMap::new();
        for row in rows {
            let (p, m, s) = row.map_err(sql_err)?;
            out.insert(p, (m, s.max(0) as u64));
        }
        Ok(out)
    }

    /// Return lightweight metadata for every indexed entry (used for O(1) resolution and bridge lookups).
    pub fn all_entry_metas(&self) -> Result<Vec<IndexEntryMeta>> {
        let mut topics_by_path: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut tstmt = self
                .conn
                .prepare("SELECT path, topic FROM topics ORDER BY path ASC, topic ASC")
                .map_err(sql_err)?;
            let trows = tstmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(sql_err)?;
            for row in trows {
                let (p, t) = row.map_err(sql_err)?;
                topics_by_path.entry(p).or_default().push(t);
            }
        }

        let mut stmt = self
            .conn
            .prepare(
                "SELECT path, slug, entry_type, title, kind, status, scope
                 FROM entries
                 ORDER BY path ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, String>(6)?,
                ))
            })
            .map_err(sql_err)?;

        let mut out = Vec::new();
        for row in rows {
            let (path, slug, entry_type, title, kind, status, scope) = row.map_err(sql_err)?;
            let topics = topics_by_path.remove(&path).unwrap_or_default();
            out.push(IndexEntryMeta {
                path,
                slug,
                entry_type,
                title,
                kind,
                status,
                scope,
                topics,
            });
        }
        Ok(out)
    }

    /// Return a deterministic fingerprint combining SQLite `PRAGMA data_version` and every
    /// indexed entry's `(path, mtime_ns, file_size)` so external writers are detected reliably.
    pub fn content_fingerprint(&self) -> Result<u64> {
        let data_version: i64 = self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(sql_err)?;

        let mut hasher = Sha256::new();
        hasher.update(data_version.to_le_bytes());

        let mut stmt = self
            .conn
            .prepare("SELECT path, mtime_ns, file_size FROM entries ORDER BY path ASC")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(sql_err)?;
        let mut count: u64 = 0;
        for row in rows {
            let (p, m, s) = row.map_err(sql_err)?;
            hasher.update(p.as_bytes());
            hasher.update([0u8]);
            hasher.update(m.to_le_bytes());
            hasher.update(s.to_le_bytes());
            count += 1;
        }
        hasher.update(count.to_le_bytes());
        let digest = hasher.finalize();
        Ok(u64::from_le_bytes(digest[0..8].try_into().unwrap()))
    }

    /// Return all indexed entry paths sorted alphabetically.
    pub fn all_paths(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM entries ORDER BY path ASC")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        Ok(out)
    }

    /// Full-text search across KB entries with BM25 ranking and clean FTS5 snippets.
    ///
    /// - User queries are sanitized into quoted FTS5 prefix tokens so punctuation
    ///   (`-`, `:`, `/`, `*`, quotes, boolean keywords) never triggers FTS5 syntax errors.
    /// - When `include_full_text` is `false`, matches only `{title body topics authors}`.
    /// - When `include_full_text` is `true`, matches all columns including `extracted`
    ///   and sets `matched_full_text` when the hit required `extracted` to match.
    /// - `scope` filters hierarchically (`topic = scope OR topic LIKE scope || '/%'`).
    pub fn search(
        &self,
        query: &str,
        scope: Option<&str>,
        entry_type: Option<&str>,
        include_full_text: bool,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let tokens = tokenize_query(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let direct_fts = build_fts_query(&tokens, false);
        let match_fts = if include_full_text {
            build_fts_query(&tokens, true)
        } else {
            direct_fts.clone()
        };

        let norm_scope = scope
            .map(normalize_topic)
            .filter(|s| !s.is_empty());
        let scope_prefix = norm_scope
            .as_deref()
            .map(|s| format!("{}/%", escape_like(s)));
        let norm_type = entry_type
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let mut topic_stmt = self
            .conn
            .prepare("SELECT topic FROM topics WHERE path = ?1 ORDER BY topic ASC")
            .map_err(sql_err)?;

        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        let raw_hits: Vec<_> = if include_full_text {
            let sql = r#"
                SELECT
                    e.path,
                    e.slug,
                    e.title,
                    e.entry_type,
                    e.kind,
                    e.status,
                    snippet(fts_entries, -1, '[', ']', '...', 18) AS snip,
                    bm25(fts_entries, 0.0, 10.0, 4.0, 1.0, 6.0, 5.0) AS rank,
                    CASE
                        WHEN fts_entries.rowid NOT IN (
                            SELECT rowid FROM fts_entries WHERE fts_entries MATCH ?2
                        ) THEN 1
                        ELSE 0
                    END AS matched_ft
                FROM fts_entries
                JOIN entries e ON e.rowid = fts_entries.rowid
                WHERE fts_entries MATCH ?1
                  AND (?3 IS NULL OR EXISTS (
                      SELECT 1 FROM topics t
                      WHERE t.path = e.path
                        AND (t.topic = ?3 OR t.topic LIKE ?4 ESCAPE '\')
                  ))
                  AND (?5 IS NULL OR e.entry_type = ?5)
                ORDER BY rank ASC, e.updated DESC, e.path ASC
                LIMIT ?6
            "#;
            let mut stmt = self.conn.prepare(sql).map_err(sql_err)?;
            let rows = stmt
                .query_map(
                    params![
                        match_fts,
                        direct_fts,
                        norm_scope,
                        scope_prefix,
                        norm_type,
                        limit_i64
                    ],
                    |row| {
                        let rank: f64 = row.get(7)?;
                        let matched_ft: i64 = row.get(8)?;
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, String>(6)?,
                            rank,
                            matched_ft != 0,
                        ))
                    },
                )
                .map_err(sql_err)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(sql_err)?
        } else {
            let sql = r#"
                SELECT
                    e.path,
                    e.slug,
                    e.title,
                    e.entry_type,
                    e.kind,
                    e.status,
                    snippet(fts_entries, -1, '[', ']', '...', 18) AS snip,
                    bm25(fts_entries, 0.0, 10.0, 4.0, 1.0, 6.0, 5.0) AS rank
                FROM fts_entries
                JOIN entries e ON e.rowid = fts_entries.rowid
                WHERE fts_entries MATCH ?1
                  AND (?2 IS NULL OR EXISTS (
                      SELECT 1 FROM topics t
                      WHERE t.path = e.path
                        AND (t.topic = ?2 OR t.topic LIKE ?3 ESCAPE '\')
                  ))
                  AND (?4 IS NULL OR e.entry_type = ?4)
                ORDER BY rank ASC, e.updated DESC, e.path ASC
                LIMIT ?5
            "#;
            let mut stmt = self.conn.prepare(sql).map_err(sql_err)?;
            let rows = stmt
                .query_map(
                    params![
                        match_fts,
                        norm_scope,
                        scope_prefix,
                        norm_type,
                        limit_i64
                    ],
                    |row| {
                        let rank: f64 = row.get(7)?;
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, String>(6)?,
                            rank,
                            false,
                        ))
                    },
                )
                .map_err(sql_err)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(sql_err)?
        };

        let mut hits = Vec::with_capacity(raw_hits.len());
        for (path, slug, title, etype, kind, status, snippet, rank, matched_full_text) in raw_hits {
            let topics: Vec<String> = topic_stmt
                .query_map(params![&path], |r| r.get::<_, String>(0))
                .map_err(sql_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(sql_err)?;
            let score = if rank == 0.0 { 0.0 } else { -rank };
            hits.push(SearchHit {
                path,
                slug,
                title,
                entry_type: etype,
                kind,
                status,
                topics,
                snippet: clean_snippet(&snippet),
                matched_full_text,
                score,
            });
        }
        Ok(hits)
    }

    /// Return all entries linking to `target_path` as `(from_path, from_title)`.
    pub fn backlinks(&self, target_path: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT DISTINCT l.from_path, e.title
                 FROM links l
                 JOIN entries e ON e.path = l.from_path
                 WHERE l.resolved_path = ?1
                 ORDER BY l.from_path ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![target_path], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        Ok(out)
    }

    /// Return all outgoing links from `from_path` as `(raw_target, resolved_path)`.
    pub fn outgoing_links(&self, from_path: &str) -> Result<Vec<(String, Option<String>)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT target, resolved_path
                 FROM links
                 WHERE from_path = ?1
                 ORDER BY target ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![from_path], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        Ok(out)
    }

    /// Return all unresolved wiki-links as `(from_path, raw_target)`.
    pub fn broken_links(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT from_path, target
                 FROM links
                 WHERE resolved_path IS NULL
                 ORDER BY from_path ASC, target ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        Ok(out)
    }

    /// Compute hierarchical scope summaries rolling up child scopes without double-counting
    /// entries tagged with multiple child topics under the same ancestor scope.
    pub fn scopes(&self) -> Result<Vec<ScopeSummary>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT t.topic, e.path, e.entry_type, e.status
                 FROM topics t
                 JOIN entries e ON e.path = t.path",
            )
            .map_err(sql_err)?;

        #[derive(Default)]
        struct Acc {
            docs: HashSet<String>,
            active: HashSet<String>,
            sources: HashSet<String>,
        }

        let mut by_scope: BTreeMap<String, Acc> = BTreeMap::new();
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(sql_err)?;

        for row in rows {
            let (topic, path, entry_type, status) = row.map_err(sql_err)?;
            let is_live_doc = entry_type == "doc"
                && status
                    .as_deref()
                    .and_then(|s| crate::kb::model::DocStatus::parse(s).ok())
                    .is_some_and(crate::kb::model::DocStatus::is_live);

            for ancestor in scope_ancestors(&topic) {
                let acc = by_scope.entry(ancestor).or_default();
                if entry_type == "source" {
                    acc.sources.insert(path.clone());
                } else {
                    acc.docs.insert(path.clone());
                    if is_live_doc {
                        acc.active.insert(path.clone());
                    }
                }
            }
        }

        Ok(by_scope
            .into_iter()
            .map(|(scope, acc)| ScopeSummary {
                scope,
                doc_count: acc.docs.len(),
                active_count: acc.active.len(),
                source_count: acc.sources.len(),
            })
            .collect())
    }
}

// --- Internal helpers ---

enum OpenDiskError {
    CorruptOrMismatch(String),
    Fatal(BnError),
}

impl OpenDiskError {
    fn into_bn_error(self) -> BnError {
        match self {
            OpenDiskError::CorruptOrMismatch(msg) => BnError::kb(msg),
            OpenDiskError::Fatal(err) => err,
        }
    }
}

fn sql_err(err: rusqlite::Error) -> BnError {
    BnError::kb(format!("kb index sqlite error: {err}"))
}

fn classify_open_err(err: rusqlite::Error) -> OpenDiskError {
    if let rusqlite::Error::SqliteFailure(sqlite_err, _) = &err {
        if matches!(
            sqlite_err.code,
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
        ) {
            return OpenDiskError::CorruptOrMismatch(format!(
                "kb index database corrupt: {err}"
            ));
        }
    }
    OpenDiskError::Fatal(sql_err(err))
}

fn try_open_disk(db_path: &Path) -> std::result::Result<KbIndex, OpenDiskError> {
    let conn = Connection::open(db_path).map_err(classify_open_err)?;
    conn.busy_timeout(Duration::from_millis(5000))
        .map_err(classify_open_err)?;

    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .map_err(classify_open_err)?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        conn.execute_batch("PRAGMA journal_mode = WAL;")
            .map_err(classify_open_err)?;
    }
    conn.execute_batch("PRAGMA synchronous = NORMAL;")
        .map_err(classify_open_err)?;

    let check: String = conn
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .map_err(classify_open_err)?;
    if check != "ok" {
        return Err(OpenDiskError::CorruptOrMismatch(format!(
            "kb index failed integrity check: {check}"
        )));
    }

    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(classify_open_err)?;
    let table_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |r| r.get(0),
        )
        .map_err(classify_open_err)?;

    if version != SCHEMA_VERSION && table_count > 0 {
        return Err(OpenDiskError::CorruptOrMismatch(format!(
            "kb index schema version mismatch (found {version}, expected {SCHEMA_VERSION})"
        )));
    }

    if version == SCHEMA_VERSION {
        let core_tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master
                 WHERE type = 'table'
                   AND name IN ('entries', 'topics', 'tags', 'links', 'fts_entries')",
                [],
                |r| r.get(0),
            )
            .map_err(classify_open_err)?;
        if core_tables == 5 {
            // Schema already current: skip DDL and PRAGMA user_version write so read-only
            // opens never take a SQLite write lock.
            return Ok(KbIndex { conn });
        }
    }

    init_schema(&conn).map_err(OpenDiskError::Fatal)?;
    Ok(KbIndex { conn })
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA_SQL).map_err(sql_err)?;
    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sql_err)?;
    if version != SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
            .map_err(sql_err)?;
    }
    Ok(())
}

fn remove_db_files(db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    let _ = std::fs::remove_file(&wal);
    let mut shm = db_path.as_os_str().to_os_string();
    shm.push("-shm");
    let _ = std::fs::remove_file(&shm);
}

fn delete_entry_tx(tx: &Transaction<'_>, path: &str) -> Result<()> {
    let old_rowid: Option<i64> = tx
        .query_row(
            "SELECT rowid FROM entries WHERE path = ?1",
            params![path],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?;
    if let Some(id) = old_rowid {
        tx.execute("DELETE FROM fts_entries WHERE rowid = ?1", params![id])
            .map_err(sql_err)?;
    }
    tx.execute("DELETE FROM entries WHERE path = ?1", params![path])
        .map_err(sql_err)?;
    tx.execute("DELETE FROM topics WHERE path = ?1", params![path])
        .map_err(sql_err)?;
    tx.execute("DELETE FROM tags WHERE path = ?1", params![path])
        .map_err(sql_err)?;
    tx.execute("DELETE FROM links WHERE from_path = ?1", params![path])
        .map_err(sql_err)?;
    Ok(())
}

fn insert_entry_tx(tx: &Transaction<'_>, item: &IndexedEntry<'_>) -> Result<()> {
    let (
        path,
        slug,
        entry_type,
        title,
        kind,
        status,
        scope,
        repo,
        url,
        doi,
        arxiv,
        file_ref,
        updated,
        body,
        raw_topics,
        raw_tags,
        authors_joined,
    ) = match item.entry {
        KbEntry::Source(s) => (
            s.path.as_str(),
            s.slug.as_str(),
            "source",
            s.title.as_str(),
            s.kind.as_str(),
            Some(s.status.as_str()),
            String::new(),
            None,
            s.url.as_deref(),
            s.doi.as_deref(),
            s.arxiv.as_deref(),
            s.file.as_deref(),
            s.updated.as_str(),
            s.body.as_str(),
            s.topics.clone(),
            s.tags.clone(),
            s.authors.join(" "),
        ),
        KbEntry::Doc(d) => {
            let norm_scope = normalize_topic(&d.scope);
            let mut all_topics = Vec::with_capacity(d.topics.len() + 1);
            if !norm_scope.is_empty() {
                all_topics.push(norm_scope.clone());
            }
            all_topics.extend(d.topics.iter().cloned());
            (
                d.path.as_str(),
                d.slug.as_str(),
                "doc",
                d.title.as_str(),
                d.kind.as_deref().unwrap_or(""),
                d.status.map(|st| st.as_str()),
                norm_scope,
                d.repo.as_deref(),
                None,
                None,
                None,
                None,
                d.updated.as_str(),
                d.body.as_str(),
                all_topics,
                d.tags.clone(),
                String::new(),
            )
        }
    };

    let file_size_i64 = i64::try_from(item.file_size).unwrap_or(i64::MAX);
    // If replacing an existing path inside `rebuild`, ensure its old FTS row is cleared first.
    if let Some(old_rowid) = tx
        .query_row(
            "SELECT rowid FROM entries WHERE path = ?1",
            params![path],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .map_err(sql_err)?
    {
        tx.execute("DELETE FROM fts_entries WHERE rowid = ?1", params![old_rowid])
            .map_err(sql_err)?;
    }

    tx.execute(
        "INSERT OR REPLACE INTO entries (
            path, slug, entry_type, title, kind, status, scope, repo,
            url, doi, arxiv, file_ref, updated, mtime_ns, file_size, body
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
            ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16
         )",
        params![
            path,
            slug,
            entry_type,
            title,
            kind,
            status,
            scope,
            repo,
            url,
            doi,
            arxiv,
            file_ref,
            updated,
            item.mtime_ns,
            file_size_i64,
            body,
        ],
    )
    .map_err(sql_err)?;
    let entry_rowid = tx.last_insert_rowid();

    let mut clean_topics = Vec::new();
    let mut seen_topics = HashSet::new();
    for raw in raw_topics {
        let norm = normalize_topic(&raw);
        if !norm.is_empty() && seen_topics.insert(norm.clone()) {
            tx.execute(
                "INSERT OR IGNORE INTO topics (path, topic) VALUES (?1, ?2)",
                params![path, &norm],
            )
            .map_err(sql_err)?;
            clean_topics.push(norm);
        }
    }

    let mut seen_tags = HashSet::new();
    for raw in raw_tags {
        let tag = raw.trim().trim_start_matches('#').to_lowercase();
        if !tag.is_empty() && seen_tags.insert(tag.clone()) {
            tx.execute(
                "INSERT OR IGNORE INTO tags (path, tag) VALUES (?1, ?2)",
                params![path, &tag],
            )
            .map_err(sql_err)?;
        }
    }

    for link in item.links {
        let trimmed = link.trim();
        if !trimmed.is_empty() {
            tx.execute(
                "INSERT OR IGNORE INTO links (from_path, target, resolved_path) VALUES (?1, ?2, NULL)",
                params![path, trimmed],
            )
            .map_err(sql_err)?;
        }
    }

    let topics_text = clean_topics.join(" ");
    tx.execute(
        "INSERT INTO fts_entries (rowid, path, title, body, extracted, topics, authors)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            entry_rowid,
            path,
            title,
            body,
            item.extracted_text,
            topics_text,
            authors_joined,
        ],
    )
    .map_err(sql_err)?;

    Ok(())
}

fn resolve_links_tx(tx: &Transaction<'_>) -> Result<()> {
    let mut by_path: HashMap<String, String> = HashMap::new();
    let mut by_stem_path: HashMap<String, String> = HashMap::new();
    let mut by_slug: HashMap<String, String> = HashMap::new();
    let mut by_title: HashMap<String, String> = HashMap::new();

    {
        let mut stmt = tx
            .prepare("SELECT path, slug, title FROM entries ORDER BY path ASC")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(sql_err)?;
        for row in rows {
            let (path, slug, title) = row.map_err(sql_err)?;
            let folded_path = fold(&path);
            let stem_path = folded_path
                .strip_suffix(".md")
                .unwrap_or(&folded_path)
                .to_string();
            let norm_path = normalize_link_target(&path);
            by_path.entry(folded_path).or_insert_with(|| path.clone());
            by_stem_path.entry(stem_path).or_insert_with(|| path.clone());
            if !norm_path.is_empty() {
                by_stem_path.entry(norm_path).or_insert_with(|| path.clone());
            }
            let folded_slug = fold(&slug);
            if !folded_slug.is_empty() {
                by_slug.entry(folded_slug).or_insert_with(|| path.clone());
            }
            let norm_slug = normalize_link_target(&slug);
            if !norm_slug.is_empty() {
                by_slug.entry(norm_slug).or_insert_with(|| path.clone());
            }
            let folded_title = fold(&title);
            if !folded_title.is_empty() {
                by_title.entry(folded_title.clone()).or_insert_with(|| path.clone());
                let hyphen_title = folded_title
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join("-");
                if !hyphen_title.is_empty() {
                    by_title.entry(hyphen_title).or_insert_with(|| path.clone());
                }
            }
            let norm_title = normalize_link_target(&title);
            if !norm_title.is_empty() {
                by_title.entry(norm_title).or_insert_with(|| path.clone());
            }
        }
    }

    let links: Vec<(String, String)> = {
        let mut stmt = tx
            .prepare("SELECT from_path, target FROM links")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        out
    };

    let mut update_stmt = tx
        .prepare("UPDATE links SET resolved_path = ?1 WHERE from_path = ?2 AND target = ?3")
        .map_err(sql_err)?;

    for (from_path, target) in links {
        let resolved = resolve_target(&target, &by_path, &by_stem_path, &by_slug, &by_title);
        update_stmt
            .execute(params![resolved, &from_path, &target])
            .map_err(sql_err)?;
    }

    Ok(())
}

fn resolve_target<'a>(
    raw: &str,
    by_path: &'a HashMap<String, String>,
    by_stem_path: &'a HashMap<String, String>,
    by_slug: &'a HashMap<String, String>,
    by_title: &'a HashMap<String, String>,
) -> Option<&'a str> {
    let before_alias = raw.split('|').next().unwrap_or(raw);
    let before_anchor = before_alias.split('#').next().unwrap_or(before_alias).trim();
    let stripped = before_anchor
        .strip_prefix("kb:")
        .or_else(|| before_anchor.strip_prefix("kb/"))
        .unwrap_or(before_anchor)
        .trim_start_matches("./")
        .trim_start_matches('/');
    if stripped.is_empty() {
        return None;
    }

    let key = fold(stripped);
    let key_no_md = key.strip_suffix(".md").unwrap_or(&key);
    let scope_index_key = format!("{key_no_md}/index");
    let norm = normalize_link_target(before_anchor);
    let scope_index_norm = format!("{norm}/index");

    by_path
        .get(&key)
        .or_else(|| by_stem_path.get(&key))
        .or_else(|| by_stem_path.get(key_no_md))
        .or_else(|| by_stem_path.get(&norm))
        .or_else(|| by_stem_path.get(&scope_index_key))
        .or_else(|| by_stem_path.get(&scope_index_norm))
        .or_else(|| by_slug.get(&key))
        .or_else(|| by_slug.get(key_no_md))
        .or_else(|| by_slug.get(&norm))
        .or_else(|| by_title.get(&key))
        .or_else(|| by_title.get(&norm))
        .map(String::as_str)
}

/// Extract safe alphanumeric tokens from a user query for FTS5.
///
/// NFC-normalizes input and keeps Unicode combining marks attached so decomposed macOS
/// diacritics like `"re\u{0301}sume\u{0301}"` stay intact as a single search token.
fn tokenize_query(query: &str) -> Vec<String> {
    let normalized: String = query.nfc().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in normalized.chars() {
        if ch.is_alphanumeric() || (!current.is_empty() && is_combining_mark(ch)) {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Build an FTS5 MATCH expression from pre-sanitized alphanumeric tokens.
fn build_fts_query(tokens: &[String], include_full_text: bool) -> String {
    if include_full_text {
        tokens
            .iter()
            .map(|t| format!("\"{t}\"*"))
            .collect::<Vec<_>>()
            .join(" AND ")
    } else {
        tokens
            .iter()
            .map(|t| format!("{{title body topics authors}} : \"{t}\"*"))
            .collect::<Vec<_>>()
            .join(" AND ")
    }
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn clean_snippet(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn scope_ancestors(topic: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut acc = String::new();
    for seg in topic.split('/').filter(|s| !s.is_empty()) {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        out.push(acc.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::TempDir;

    use super::*;
    use crate::kb::model::{Doc, DocStatus, ReadingStatus, Source, SourceKind};

    fn make_doc(
        path: &str,
        slug: &str,
        title: &str,
        scope: &str,
        topics: &[&str],
        status: Option<DocStatus>,
        body: &str,
    ) -> KbEntry {
        KbEntry::Doc(Doc {
            path: path.into(),
            slug: slug.into(),
            title: title.into(),
            scope: scope.into(),
            topics: topics.iter().map(|s| (*s).to_string()).collect(),
            kind: Some("note".into()),
            status,
            repo: None,
            tags: vec!["research".into()],
            updated: "2026-01-15T10:00:00Z".into(),
            extra: BTreeMap::new(),
            body: body.into(),
        })
    }

    fn make_source(
        path: &str,
        slug: &str,
        title: &str,
        authors: &[&str],
        topics: &[&str],
        body: &str,
    ) -> KbEntry {
        KbEntry::Source(Source {
            path: path.into(),
            slug: slug.into(),
            title: title.into(),
            kind: SourceKind::Paper,
            status: ReadingStatus::Unread,
            authors: authors.iter().map(|s| (*s).to_string()).collect(),
            year: Some(2025),
            venue: Some("ICML".into()),
            url: Some("https://arxiv.org/abs/2501.00001".into()),
            doi: None,
            arxiv: Some("2501.00001".into()),
            file: Some("ortiz-2025.pdf".into()),
            hash: None,
            topics: topics.iter().map(|s| (*s).to_string()).collect(),
            tags: vec!["submodular".into()],
            updated: "2026-01-20T12:00:00Z".into(),
            extra: BTreeMap::new(),
            body: body.into(),
        })
    }

    #[test]
    fn fts_search_metadata_vs_full_text_and_snippets() {
        let mut idx = KbIndex::open_in_memory().unwrap();
        let src = make_source(
            "sources/ortiz-2025.md",
            "ortiz-2025",
            "Submodular Sensor Placement",
            &["Elena Ortiz", "Sam Chen"],
            &["scify/legibility"],
            "Notes on greedy maximization under drift.",
        );
        let doc = make_doc(
            "scify/legibility/experiment.md",
            "experiment",
            "Greedy Drift Experiment",
            "scify/legibility",
            &["scify/legibility"],
            Some(DocStatus::Active),
            "Comparing curvature bounds on river sensor graphs.",
        );

        let src_links = vec!["experiment".into()];
        let doc_links = vec!["ortiz-2025".into()];

        idx.rebuild(&[
            IndexedEntry {
                entry: &src,
                links: &src_links,
                extracted_text: "Full PDF appendix discusses Wasserstein barycenter regularization.",
                mtime_ns: 100,
                file_size: 512,
            },
            IndexedEntry {
                entry: &doc,
                links: &doc_links,
                extracted_text: "",
                mtime_ns: 200,
                file_size: 256,
            },
        ])
        .unwrap();

        // Direct query matches body/title without needing full text.
        let hits = idx.search("drift", None, None, false, 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| !h.matched_full_text));
        assert!(hits.iter().all(|h| !h.snippet.is_empty()));

        // Term only in PDF extracted text does NOT match when include_full_text=false.
        let no_ft = idx.search("wasserstein", None, None, false, 10).unwrap();
        assert!(no_ft.is_empty());

        // Matches when include_full_text=true and sets matched_full_text=true.
        let with_ft = idx.search("wasserstein", None, None, true, 10).unwrap();
        assert_eq!(with_ft.len(), 1);
        assert_eq!(with_ft[0].path, "sources/ortiz-2025.md");
        assert!(with_ft[0].matched_full_text);
        assert!(with_ft[0].snippet.to_lowercase().contains("wasserstein"));

        // Direct match when include_full_text=true keeps matched_full_text=false.
        let direct_with_ft = idx.search("ortiz", None, None, true, 10).unwrap();
        assert_eq!(direct_with_ft.len(), 1);
        assert!(!direct_with_ft[0].matched_full_text);

        // Entry type filter works.
        let only_docs = idx.search("drift", None, Some("doc"), false, 10).unwrap();
        assert_eq!(only_docs.len(), 1);
        assert_eq!(only_docs[0].entry_type, "doc");
    }

    #[test]
    fn query_sanitization_handles_hostile_punctuation_and_fts_operators() {
        let mut idx = KbIndex::open_in_memory().unwrap();
        let doc = make_doc(
            "ml/sub-modular.md",
            "sub-modular",
            "Sub-Modular: Optimization / Part 2",
            "ml",
            &["ml"],
            None,
            "Testing NOT OR AND NEAR terms and doi:10.1145/12345.",
        );
        idx.upsert(&IndexedEntry {
            entry: &doc,
            links: &[],
            extracted_text: "",
            mtime_ns: 1,
            file_size: 100,
        })
        .unwrap();

        for nasty in [
            "sub-modular: optimization/part",
            "\"unclosed quote",
            "NOT OR AND NEAR * ^ () [] {}",
            "doi:10.1145/12345",
            "--- ::: /// ***",
            "   ",
        ] {
            let res = idx.search(nasty, None, None, true, 10);
            assert!(res.is_ok(), "query `{nasty}` should never error: {res:?}");
        }

        let hits = idx.search("sub-modular: opt", None, None, false, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].slug, "sub-modular");

        let doi_hits = idx.search("doi:10.1145/12345", None, None, false, 10).unwrap();
        assert_eq!(doi_hits.len(), 1);
    }

    #[test]
    fn hierarchical_scope_filtering_and_rollup() {
        let mut idx = KbIndex::open_in_memory().unwrap();
        let d1 = make_doc(
            "scify/legibility/a.md",
            "a",
            "Legibility Alpha",
            "scify/legibility",
            &["scify/legibility"],
            Some(DocStatus::Active),
            "Sensor calibration notes.",
        );
        let d2 = make_doc(
            "scify/legibility/b.md",
            "b",
            "Legibility Beta",
            "scify/legibility",
            &["scify/legibility"],
            None,
            "Evergreen sensor notes.",
        );
        let d3 = make_doc(
            "scify/eval/plan.md",
            "plan",
            "Eval Plan",
            "scify/eval",
            &["scify/eval"],
            Some(DocStatus::Todo),
            "Evaluation sensor plan.",
        );
        let d4 = make_doc(
            "scify/done.md",
            "done",
            "Finished Brief",
            "scify",
            &["scify"],
            Some(DocStatus::Done),
            "Old brief.",
        );
        // Source tagged in TWO child scopes of `scify` — must count once for `scify`!
        let s1 = make_source(
            "sources/paper1.md",
            "paper1",
            "Cross-Topic Sensor Paper",
            &["Ada Lovelace"],
            &["scify/legibility", "scify/eval"],
            "Bridges both subscopes.",
        );

        let entries = [d1, d2, d3, d4, s1];
        let items: Vec<_> = entries
            .iter()
            .map(|e| IndexedEntry {
                entry: e,
                links: &[],
                extracted_text: "",
                mtime_ns: 1,
                file_size: 10,
            })
            .collect();
        idx.rebuild(&items).unwrap();

        // Scope filter matches descendant topics hierarchically.
        let scify_hits = idx.search("sensor", Some("scify"), None, false, 20).unwrap();
        assert_eq!(scify_hits.len(), 4);

        let eval_hits = idx.search("sensor", Some("scify/eval"), None, false, 20).unwrap();
        assert_eq!(eval_hits.len(), 2);

        let scopes = idx.scopes().unwrap();
        assert_eq!(
            scopes,
            vec![
                ScopeSummary {
                    scope: "scify".into(),
                    doc_count: 4,
                    active_count: 2,
                    source_count: 1,
                },
                ScopeSummary {
                    scope: "scify/eval".into(),
                    doc_count: 1,
                    active_count: 1,
                    source_count: 1,
                },
                ScopeSummary {
                    scope: "scify/legibility".into(),
                    doc_count: 2,
                    active_count: 1,
                    source_count: 1,
                },
            ]
        );
    }

    #[test]
    fn links_backlinks_broken_links_and_removal() {
        let mut idx = KbIndex::open_in_memory().unwrap();
        let d1 = make_doc(
            "ml/overview.md",
            "overview",
            "ML Overview",
            "ml",
            &["ml"],
            None,
            "Links to papers and notes.",
        );
        let d2 = make_doc(
            "ml/submodular.md",
            "submodular",
            "Submodular Notes",
            "ml",
            &["ml"],
            None,
            "Details.",
        );
        let s1 = make_source(
            "sources/smith-2024.md",
            "smith-2024",
            "Greedy Bounds",
            &["J. Smith"],
            &["ml"],
            "Paper notes.",
        );

        let l1 = vec![
            "ml/submodular.md".into(), // exact path
            "sources/smith-2024".into(), // path without .md
            "missing-note".into(),     // broken link
        ];
        let l2 = vec![
            "smith-2024".into(),       // slug match
            "ML Overview#intro|top".into(), // title + anchor + alias (case-insensitive)
        ];

        idx.rebuild(&[
            IndexedEntry {
                entry: &d1,
                links: &l1,
                extracted_text: "",
                mtime_ns: 1,
                file_size: 10,
            },
            IndexedEntry {
                entry: &d2,
                links: &l2,
                extracted_text: "",
                mtime_ns: 1,
                file_size: 10,
            },
            IndexedEntry {
                entry: &s1,
                links: &[],
                extracted_text: "",
                mtime_ns: 1,
                file_size: 10,
            },
        ])
        .unwrap();

        let back = idx.backlinks("sources/smith-2024.md").unwrap();
        assert_eq!(
            back,
            vec![
                ("ml/overview.md".into(), "ML Overview".into()),
                ("ml/submodular.md".into(), "Submodular Notes".into()),
            ]
        );

        let overview_back = idx.backlinks("ml/overview.md").unwrap();
        assert_eq!(
            overview_back,
            vec![("ml/submodular.md".into(), "Submodular Notes".into())]
        );

        let out = idx.outgoing_links("ml/overview.md").unwrap();
        assert_eq!(
            out,
            vec![
                ("missing-note".into(), None),
                ("ml/submodular.md".into(), Some("ml/submodular.md".into())),
                (
                    "sources/smith-2024".into(),
                    Some("sources/smith-2024.md".into())
                ),
            ]
        );

        assert_eq!(
            idx.broken_links().unwrap(),
            vec![("ml/overview.md".into(), "missing-note".into())]
        );

        // Removing smith-2024 turns links pointing to it into broken links.
        idx.remove("sources/smith-2024.md").unwrap();
        let broken = idx.broken_links().unwrap();
        assert_eq!(broken.len(), 3);
        assert!(broken.contains(&("ml/submodular.md".into(), "smith-2024".into())));
    }

    #[test]
    fn disk_open_recovers_from_corrupt_db_and_schema_mismatch() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join(".cache/kb.sqlite");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

        // Corrupt bytes should be cleanly replaced.
        std::fs::write(&db_path, b"not a valid sqlite database file!!!").unwrap();
        let mut idx = KbIndex::open(&db_path).unwrap();
        let doc = make_doc("a.md", "a", "Alpha", "", &[], None, "Hello world");
        idx.upsert(&IndexedEntry {
            entry: &doc,
            links: &[],
            extracted_text: "",
            mtime_ns: 42,
            file_size: 99,
        })
        .unwrap();
        assert_eq!(idx.cached_stat("a.md").unwrap(), Some((42, 99)));
        drop(idx);

        // Bump user_version to simulate an incompatible schema version -> clean recreation.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("PRAGMA user_version = 999;").unwrap();
        }
        let reopened = KbIndex::open(&db_path).unwrap();
        assert!(reopened.all_paths().unwrap().is_empty());
    }
}
