//! Thin isolated wrapper over the `git` CLI for notebook history.
//!
//! One change is one commit. Global git config, signing, excludesFile, attributesFile,
//! and outer-repo `GIT_DIR` are strictly isolated so user settings never leak in.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;

use crate::error::{BnError, Result};

/// Files larger than this (in MiB) are ignored when scanning pending hand edits.
pub const MAX_FILE_MB: u64 = 50;

const FORMAT: &str = "%H%x00%aI%x00%an%x00%B%x00";
const GITLINK_MODE: &str = "160000";
const ZERO_SHA: &str = "0000000000000000000000000000000000000000";

const UNFINISHED: [(&str, &str); 5] = [
    ("MERGE_HEAD", "merge"),
    ("rebase-merge", "rebase"),
    ("rebase-apply", "rebase"),
    ("CHERRY_PICK_HEAD", "cherry-pick"),
    ("REVERT_HEAD", "revert"),
];

static TRAILER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^Bn-(\w+): (.+)$").unwrap());

/// A parsed git commit from the notebook history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub rev: String,
    pub at: String,
    pub actor: String,
    pub summary: String,
    /// From `Bn-Op:` trailer, default `"git"`.
    pub op: String,
    /// From `Bn-Plane:` trailer, default `"tasks"`. KB commits use `"kb"`.
    pub plane: String,
    /// From `Bn-Undoes:` trailer.
    pub undoes: Option<String>,
    /// `path -> (before_blob, after_blob)` where `None` means the file did not exist.
    pub paths: BTreeMap<String, (Option<String>, Option<String>)>,
}

/// Content supplied to [`History::keep`] or [`History::commit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileContent {
    Bytes(Vec<u8>),
    Path(PathBuf),
    Deleted,
}

enum GitStdin<'a> {
    None,
    Bytes(&'a [u8]),
    File(&'a mut File),
}

/// Isolated handle to a notebook's `.git` repository.
#[derive(Debug, Clone)]
pub struct History {
    root: PathBuf,
    folder: PathBuf,
}

impl History {
    pub fn new(root: PathBuf) -> Self {
        let folder = root.join(".git");
        Self { root, folder }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Run `git` with strict environment & config isolation, retrying up to 3s on `index.lock`.
    pub fn git(&self, args: &[&str], input: Option<&[u8]>, ok_codes: &[i32]) -> Result<Vec<u8>> {
        let stdin = match input {
            Some(bytes) => GitStdin::Bytes(bytes),
            None => GitStdin::None,
        };
        self.run_git(args, stdin, ok_codes)
    }

    fn run_git(
        &self,
        args: &[&str],
        mut stdin: GitStdin<'_>,
        ok_codes: &[i32],
    ) -> Result<Vec<u8>> {
        let dev_null = dev_null_path();
        let excludes_arg = format!("core.excludesFile={dev_null}");
        let attrs_arg = format!("core.attributesFile={dev_null}");

        let deadline = Instant::now() + Duration::from_secs(3);

        loop {
            let mut cmd = Command::new("git");
            cmd.env_clear();
            for (k, v) in std::env::vars_os() {
                if !k.to_string_lossy().starts_with("GIT_") {
                    cmd.env(k, v);
                }
            }
            cmd.env("GIT_CONFIG_GLOBAL", dev_null);
            cmd.env("GIT_CONFIG_NOSYSTEM", "1");
            cmd.env("LC_ALL", "C");
            if let Some(parent) = self.root.parent() {
                cmd.env("GIT_CEILING_DIRECTORIES", parent);
            }

            cmd.arg("-c")
                .arg(&excludes_arg)
                .arg("-c")
                .arg(&attrs_arg)
                .args(args)
                .current_dir(&self.root)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let output = match &mut stdin {
                GitStdin::None => {
                    cmd.stdin(Stdio::null());
                    cmd.output().map_err(map_spawn_error)?
                }
                GitStdin::File(file) => {
                    file.seek(SeekFrom::Start(0))
                        .map_err(|e| BnError::git(format!("failed to rewind git input: {e}")))?;
                    let cloned = file
                        .try_clone()
                        .map_err(|e| BnError::git(format!("failed to duplicate git input: {e}")))?;
                    cmd.stdin(Stdio::from(cloned));
                    cmd.output().map_err(map_spawn_error)?
                }
                GitStdin::Bytes(bytes) => {
                    cmd.stdin(Stdio::piped());
                    let mut child = cmd.spawn().map_err(map_spawn_error)?;
                    let child_stdin = child.stdin.take();
                    let data = *bytes;
                    thread::scope(|s| {
                        s.spawn(move || {
                            if let Some(mut handle) = child_stdin {
                                let _ = handle.write_all(data);
                            }
                        });
                        child.wait_with_output()
                    })
                    .map_err(|e| BnError::git(format!("failed waiting for git: {e}")))?
                }
            };

            let code = output.status.code().unwrap_or(-1);
            if ok_codes.contains(&code) {
                return Ok(output.stdout);
            }

            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if stderr.contains("index.lock") {
                if Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return Err(BnError::git(format!(
                    "another git command is busy in {}, or was interrupted there; \
                     if none is running, delete {}/index.lock",
                    self.root.display(),
                    self.folder.display()
                )));
            }

            let reason = if stderr.is_empty() {
                "it gave no reason"
            } else {
                &stderr
            };
            return Err(BnError::git(format!("git could not finish ({reason})")));
        }
    }

    /// Initialize a new git repository on branch `main`.
    pub fn init(&self) -> Result<()> {
        self.git(&["init", "-q", "-b", "main"], None, &[0])?;
        Ok(())
    }

    /// Describe why committing is currently unsafe (missing `.git`, unfinished merge/rebase, detached HEAD).
    pub fn trouble(&self) -> Option<String> {
        if !self.folder.is_dir() {
            return Some(format!(
                "the history of {} is missing (it has no .git folder)",
                self.root.display()
            ));
        }
        for (marker, what) in UNFINISHED {
            if self.folder.join(marker).exists() {
                return Some(format!(
                    "a git {what} is unfinished in {}; finish or abort it there first",
                    self.root.display()
                ));
            }
        }
        match fs::read_to_string(self.folder.join("HEAD")) {
            Ok(head) if head.starts_with("ref:") => None,
            _ => Some(format!(
                "git is not on a branch in {}; check one out first",
                self.root.display()
            )),
        }
    }

    /// Scan files changed on disk outside `bn` that belong in history.
    ///
    /// Ignores symlinks, directories, unreadable files, and files larger than [`MAX_FILE_MB`].
    pub fn pending(&self) -> Result<BTreeMap<String, FileContent>> {
        let mut found = BTreeMap::new();
        let status = self.git(
            &[
                "status",
                "--porcelain",
                "-z",
                "--no-renames",
                "--untracked-files=all",
            ],
            None,
            &[0],
        )?;
        let max_bytes = MAX_FILE_MB * 1024 * 1024;
        for entry in status.split(|&b| b == 0) {
            if entry.len() <= 3 {
                continue;
            }
            let xy = &entry[..2];
            let Ok(path) = std::str::from_utf8(&entry[3..]) else {
                continue;
            };
            if path.is_empty() || path.ends_with('/') {
                continue;
            }
            if xy.contains(&b'D') {
                found.insert(path.to_string(), FileContent::Deleted);
                continue;
            }
            let full = self.root.join(path);
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            if !meta.file_type().is_file() || meta.len() > max_bytes {
                continue;
            }
            if File::open(&full).is_ok() {
                found.insert(path.to_string(), FileContent::Path(full));
            }
        }
        Ok(found)
    }

    /// Write blobs directly to git object storage via `git fast-import --quiet` without committing.
    ///
    /// Returns the 40-char git blob SHA-1 for each item (or `None` for deleted / vanished files).
    pub fn keep(&self, contents: &[&FileContent]) -> Result<Vec<Option<String>>> {
        let mut found = Vec::with_capacity(contents.len());
        let file = tempfile::tempfile_in(&self.folder).map_err(|e| {
            BnError::git(format!(
                "could not write to the history in {}: {e}",
                self.folder.display()
            ))
        })?;
        let mut writer = BufWriter::new(file);
        let mut wrote_any = false;

        for content in contents {
            let bytes_opt: Option<std::borrow::Cow<'_, [u8]>> = match content {
                FileContent::Deleted => None,
                FileContent::Bytes(b) => Some(std::borrow::Cow::Borrowed(b.as_slice())),
                FileContent::Path(p) => match fs::read(p) {
                    Ok(b) => Some(std::borrow::Cow::Owned(b)),
                    Err(_) => None,
                },
            };

            match bytes_opt {
                None => found.push(None),
                Some(bytes) => {
                    found.push(Some(blob_of(&bytes)));
                    let header = format!("blob\ndata {}\n", bytes.len());
                    writer
                        .write_all(header.as_bytes())
                        .and_then(|_| writer.write_all(&bytes))
                        .and_then(|_| writer.write_all(b"\n"))
                        .map_err(|e| {
                            BnError::git(format!(
                                "could not write to the history in {}: {e}",
                                self.folder.display()
                            ))
                        })?;
                    wrote_any = true;
                }
            }
        }

        let mut file = writer.into_inner().map_err(|e| {
            BnError::git(format!(
                "could not flush history stream in {}: {}",
                self.folder.display(),
                e.error()
            ))
        })?;

        if wrote_any {
            self.run_git(&["fast-import", "--quiet"], GitStdin::File(&mut file), &[0])?;
        }

        Ok(found)
    }

    /// Commit exact `files` contents with `Bn-Op`, `Bn-Plane`, and optional `Bn-Undoes` trailers.
    ///
    /// Returns `Ok(None)` if `undoes.is_none()` and the staged diff is empty.
    pub fn commit(
        &self,
        summary: &str,
        actor: &str,
        op: &str,
        plane: &str,
        undoes: Option<&str>,
        files: &BTreeMap<String, FileContent>,
    ) -> Result<Option<String>> {
        // Always start from HEAD's tree so pre-staged changes from another plane never leak in.
        if self.head()?.is_some() {
            self.git(&["read-tree", "HEAD"], None, &[0])?;
        } else {
            self.git(&["rm", "-rf", "--cached", "--ignore-unmatch", "."], None, &[0])?;
        }

        if !files.is_empty() {
            let content_refs: Vec<&FileContent> = files.values().collect();
            let shas = self.keep(&content_refs)?;
            let mut entries: Vec<(bool, String)> = Vec::with_capacity(files.len());

            for ((path, _), sha) in files.iter().zip(shas.into_iter()) {
                let (is_delete, mode, oid) = match sha {
                    Some(oid) => {
                        let mode = if is_executable(&self.root.join(path)) {
                            "100755"
                        } else {
                            "100644"
                        };
                        (false, mode, oid)
                    }
                    None => (true, "0", ZERO_SHA.to_string()),
                };
                entries.push((is_delete, format!("{mode} {oid}\t{path}\0")));
            }

            // Deletes first in case a file gave way to a directory of the same name.
            entries.sort_by_key(|(is_delete, _)| !*is_delete);
            let mut index_input = Vec::new();
            for (_, line) in entries {
                index_input.extend_from_slice(line.as_bytes());
            }
            self.git(
                &["update-index", "-z", "--index-info"],
                Some(&index_input),
                &[0],
            )?;
        }

        if undoes.is_none() {
            let diff = self.git(&["diff", "--cached", "--name-only"], None, &[0])?;
            if diff.is_empty() {
                return Ok(None);
            }
        }

        let mut message = format!("{summary}\n\nBn-Op: {op}\nBn-Plane: {plane}\n");
        if let Some(u) = undoes {
            message.push_str(&format!("Bn-Undoes: {u}\n"));
        }

        let name = clean_actor(actor);
        let email = format!("{}@bn.invalid", name.replace(' ', "."));
        let user_name_arg = format!("user.name={name}");
        let user_email_arg = format!("user.email={email}");

        self.git(
            &[
                "-c",
                &user_name_arg,
                "-c",
                &user_email_arg,
                "commit",
                "-q",
                "--allow-empty",
                "--cleanup=verbatim",
                "-F",
                "-",
            ],
            Some(message.as_bytes()),
            &[0],
        )?;

        self.head()
    }

    /// Return the current `HEAD` commit hash, or `None` if no commits exist yet.
    pub fn head(&self) -> Result<Option<String>> {
        let out = self.git(&["rev-parse", "-q", "--verify", "HEAD"], None, &[0, 1])?;
        let s = String::from_utf8_lossy(&out).trim().to_string();
        Ok(if s.is_empty() { None } else { Some(s) })
    }

    /// Resolve a 4..=40 hex revision prefix to a full commit hash.
    pub fn resolve(&self, rev: &str) -> Result<String> {
        if (4..=40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit()) {
            let spec = format!("{rev}^{{commit}}");
            let out = self.git(&["rev-parse", "-q", "--verify", &spec], None, &[0, 1, 128])?;
            let found = String::from_utf8_lossy(&out).trim().to_string();
            if !found.is_empty() {
                return Ok(found);
            }
        }
        Err(BnError::not_found(format!("there is no revision “{rev}”")))
    }

    /// Read commits newest-first, parsing trailers and changed file blob hashes.
    pub fn log(
        &self,
        paths: Option<&[String]>,
        since: Option<&str>,
        rev: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<Commit>> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        if rev.is_none() && since.is_none() && self.head()?.is_none() {
            return Ok(Vec::new());
        }

        let mut args: Vec<String> = vec![
            "log".into(),
            "-z".into(),
            "--raw".into(),
            "--no-abbrev".into(),
            "--no-renames".into(),
            "--root".into(),
            "--topo-order".into(),
            format!("--format={FORMAT}"),
        ];
        if let Some(n) = limit {
            args.push(format!("-n{n}"));
        }
        if let Some(r) = rev {
            args.push(self.resolve(r)?);
        } else if let Some(s) = since {
            if let Ok(sha) = self.resolve(s) {
                args.push(format!("{sha}..HEAD"));
            } else {
                args.push(format!("--since={s}"));
            }
        }
        if let Some(ps) = paths {
            if !ps.is_empty() {
                args.push("--".into());
                for p in ps {
                    args.push(p.clone());
                }
            }
        }

        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let raw = self.git(&arg_refs, None, &[0])?;
        let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();

        let mut commits = Vec::new();
        let mut at = 0usize;

        while at < parts.len() {
            let trimmed = trim_leading_newlines(parts[at]);
            if trimmed.is_empty() {
                at += 1;
                continue;
            }
            if at + 3 >= parts.len() {
                break;
            }

            let rev_str = String::from_utf8_lossy(trimmed).into_owned();
            let at_str = String::from_utf8_lossy(parts[at + 1]).into_owned();
            let actor_str = String::from_utf8_lossy(parts[at + 2]).into_owned();
            let message = String::from_utf8_lossy(parts[at + 3]).into_owned();
            at += 4;

            let mut changed = BTreeMap::new();
            while at < parts.len() {
                let entry = trim_leading_newlines(parts[at]);
                if entry.is_empty() {
                    at += 1;
                    continue;
                }
                if !entry.starts_with(b":") {
                    break;
                }
                if at + 1 >= parts.len() {
                    break;
                }
                let header = String::from_utf8_lossy(&entry[1..]);
                let mut toks = header.split_whitespace();
                if let (Some(before_mode), Some(after_mode), Some(before), Some(after)) =
                    (toks.next(), toks.next(), toks.next(), toks.next())
                {
                    if before_mode != GITLINK_MODE && after_mode != GITLINK_MODE && before != after
                    {
                        let path = String::from_utf8_lossy(parts[at + 1]).into_owned();
                        changed.insert(path, (normalize_blob(before), normalize_blob(after)));
                    }
                }
                at += 2;
            }

            let mut trailers = BTreeMap::new();
            for cap in TRAILER_RE.captures_iter(&message) {
                if let (Some(k), Some(v)) = (cap.get(1), cap.get(2)) {
                    trailers.insert(k.as_str().to_string(), v.as_str().trim().to_string());
                }
            }

            let summary = message.split('\n').next().unwrap_or("").to_string();
            let op = trailers
                .get("Op")
                .cloned()
                .unwrap_or_else(|| "git".to_string());
            let plane = trailers
                .get("Plane")
                .cloned()
                .unwrap_or_else(|| "tasks".to_string());
            let undoes = trailers.get("Undoes").cloned();

            commits.push(Commit {
                rev: rev_str,
                at: at_str,
                actor: actor_str,
                summary,
                op,
                plane,
                undoes,
                paths: changed,
            });
        }

        Ok(commits)
    }

    /// Fetch multiple blob objects in a single `git cat-file --batch` call.
    ///
    /// Missing or ambiguous objects are skipped gracefully instead of failing.
    pub fn blobs(&self, shas: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut unique = Vec::new();
        let mut seen = HashSet::new();
        for sha in shas {
            if !sha.is_empty() && seen.insert(sha.as_str()) {
                unique.push(sha.as_str());
            }
        }
        if unique.is_empty() {
            return Ok(BTreeMap::new());
        }

        let mut input = String::new();
        for sha in &unique {
            input.push_str(sha);
            input.push('\n');
        }

        let out = self.git(&["cat-file", "--batch"], Some(input.as_bytes()), &[0])?;
        let mut found = BTreeMap::new();
        let mut at = 0usize;

        for sha in unique {
            if at >= out.len() {
                break;
            }
            let Some(rel_end) = out[at..].iter().position(|&b| b == b'\n') else {
                break;
            };
            let line_end = at + rel_end;
            let header = &out[at..line_end];

            if header.ends_with(b" missing") || header.ends_with(b" ambiguous") {
                at = line_end + 1;
                continue;
            }

            let header_str = std::str::from_utf8(header)
                .map_err(|_| BnError::git("unexpected non-utf8 header from git cat-file"))?;
            let size: usize = header_str
                .split_whitespace()
                .last()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| {
                    BnError::git(format!("unexpected git cat-file header: {header_str}"))
                })?;

            let data_start = line_end + 1;
            let data_end = data_start
                .checked_add(size)
                .ok_or_else(|| BnError::git("blob size overflow from git cat-file"))?;
            if data_end > out.len() {
                return Err(BnError::git("truncated output from git cat-file"));
            }

            found.insert(sha.to_string(), out[data_start..data_end].to_vec());
            at = (data_end + 1).min(out.len());
        }

        Ok(found)
    }

    /// Return `path -> blob_sha` for all files in the tree at `rev` (defaults to `HEAD`), skipping gitlinks.
    pub fn tree(&self, rev: Option<&str>) -> Result<BTreeMap<String, String>> {
        if rev.is_none() && self.head()?.is_none() {
            return Ok(BTreeMap::new());
        }
        let target = rev.unwrap_or("HEAD");
        let out = self.git(&["ls-tree", "-r", "-z", target], None, &[0])?;
        let mut map = BTreeMap::new();
        for entry in out.split(|&b| b == 0) {
            if entry.is_empty() {
                continue;
            }
            let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let meta = String::from_utf8_lossy(&entry[..tab]);
            if meta.starts_with(GITLINK_MODE) {
                continue;
            }
            if let Some(sha) = meta.split_whitespace().nth(2) {
                let path = String::from_utf8_lossy(&entry[tab + 1..]).into_owned();
                map.insert(path, sha.to_string());
            }
        }
        Ok(map)
    }
}

/// Find the most recent undoable commit on `plane` from a newest-first commit slice.
///
/// Properly handles multi-step Undo / Redo chains:
/// - An active Undo commit (odd undo depth) cancels its target and is not itself
///   returned for plain undo (undoing an Undo is a Redo).
/// - An active Redo commit (even undo depth > 0) IS a forward state change and IS
///   returned as the latest undoable action on its plane.
/// - An already-undone commit of any depth is skipped without cancelling its own
///   earlier `undoes` target.
pub fn find_last_undoable_commit<'a>(commits: &'a [Commit], plane: &str) -> Option<&'a Commit> {
    let by_rev: HashMap<&str, &Commit> = commits.iter().map(|c| (c.rev.as_str(), c)).collect();
    let mut depth_cache: HashMap<&str, usize> = HashMap::new();

    fn undo_depth<'a>(
        rev: &'a str,
        by_rev: &HashMap<&'a str, &'a Commit>,
        cache: &mut HashMap<&'a str, usize>,
        visiting: &mut HashSet<&'a str>,
    ) -> usize {
        if let Some(&d) = cache.get(rev) {
            return d;
        }
        let Some(c) = by_rev.get(rev) else {
            return 0;
        };
        let Some(ref target) = c.undoes else {
            cache.insert(rev, 0);
            return 0;
        };
        if !visiting.insert(rev) {
            return 1;
        }
        let d = if by_rev.contains_key(target.as_str()) {
            undo_depth(target.as_str(), by_rev, cache, visiting) + 1
        } else if c.summary.starts_with("Redid: ") {
            2
        } else {
            1
        };
        visiting.remove(rev);
        cache.insert(rev, d);
        d
    }

    let mut undone: HashSet<&str> = HashSet::new();

    for commit in commits {
        if undone.contains(commit.rev.as_str()) {
            continue;
        }
        let mut visiting = HashSet::new();
        let depth = undo_depth(&commit.rev, &by_rev, &mut depth_cache, &mut visiting);
        let is_undo = depth % 2 == 1;

        if is_undo {
            if let Some(ref u) = commit.undoes {
                undone.insert(u.as_str());
            }
            continue;
        }

        if commit.op == "init" || commit.paths.is_empty() {
            continue;
        }

        let matches_plane = match plane {
            "tasks" => {
                commit.plane != "kb"
                    && commit.paths.keys().any(|p| is_tasks_history_path(p))
            }
            "kb" => commit.plane == "kb" && commit.paths.keys().any(|p| p.starts_with("kb/")),
            other => commit.plane == other,
        };

        if matches_plane {
            return Some(commit);
        }

        // An active Redo on another plane still cancels its target undo commit.
        if depth > 0 {
            if let Some(ref u) = commit.undoes {
                undone.insert(u.as_str());
            }
        }
    }

    None
}

fn is_tasks_history_path(path: &str) -> bool {
    path == "config.yaml"
        || path.starts_with("items/")
        || path.starts_with("files/")
        || path.starts_with("templates/")
}

/// Pure-Rust git blob SHA-1: `sha1("blob <len>\0" || content)`.
pub fn blob_of(content: &[u8]) -> String {
    let mut hasher = Sha1::new();
    let header = format!("blob {}\0", content.len());
    hasher.update(header.as_bytes());
    hasher.update(content);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(40);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

// --- Pure-Rust FIPS 180-4 SHA-1 (zero external dependency, zero subprocesses) ---

struct Sha1 {
    h: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            h: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
            data = &data[need..];
        }

        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.h, &block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(h: &mut [u32; 5], block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = *h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
        }

        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.h, &block);

        let mut out = [0u8; 20];
        for (i, word) in self.h.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

// --- Private helpers ---

fn dev_null_path() -> &'static str {
    #[cfg(windows)]
    {
        "NUL"
    }
    #[cfg(not(windows))]
    {
        "/dev/null"
    }
}

fn map_spawn_error(err: std::io::Error) -> BnError {
    if err.kind() == std::io::ErrorKind::NotFound {
        BnError::git("bn keeps its history in git, and git is not installed")
    } else {
        BnError::git(format!("could not run git: {err}"))
    }
}

fn normalize_blob(sha: &str) -> Option<String> {
    if sha.is_empty() || sha.bytes().all(|b| b == b'0') {
        None
    } else {
        Some(sha.to_string())
    }
}

fn trim_leading_newlines(mut s: &[u8]) -> &[u8] {
    while let Some((&b'\n', rest)) = s.split_first() {
        s = rest;
    }
    s
}

fn clean_actor(actor: &str) -> String {
    let cleaned: String = actor
        .chars()
        .filter(|&c| c.is_alphanumeric() || matches!(c, '_' | ' ' | '.' | '-'))
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == ' ' || c == '.');
    if trimmed.is_empty() {
        "someone".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn blob_of_matches_known_git_vectors() {
        assert_eq!(blob_of(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(
            blob_of(b"hello world\n"),
            "3b18e512dba79e4c8300dd08aeb37f8e728b8dad"
        );

        // Multi-block content verified directly against `git hash-object`.
        let dir = TempDir::new().unwrap();
        let hist = History::new(dir.path().to_path_buf());
        hist.init().unwrap();
        let big = b"0123456789abcdef".repeat(20);
        let out = hist
            .git(&["hash-object", "-t", "blob", "--stdin"], Some(&big), &[0])
            .unwrap();
        let git_sha = String::from_utf8(out).unwrap().trim().to_string();
        assert_eq!(blob_of(&big), git_sha);
    }

    #[test]
    fn commit_log_tree_and_trailers_round_trip() {
        let dir = TempDir::new().unwrap();
        let hist = History::new(dir.path().to_path_buf());
        assert!(hist.trouble().is_some());

        hist.init().unwrap();
        assert!(hist.trouble().is_none());
        assert!(hist.head().unwrap().is_none());
        assert!(hist.tree(None).unwrap().is_empty());
        assert!(hist.log(None, None, None, None).unwrap().is_empty());

        let mut files = BTreeMap::new();
        files.insert("a.txt".into(), FileContent::Bytes(b"alpha\n".to_vec()));
        let rev1 = hist
            .commit("Add a", "Alice", "create", "tasks", None, &files)
            .unwrap()
            .expect("first commit should exist");

        // Identical commit without `undoes` returns None.
        let noop = hist
            .commit("Noop", "Alice", "edit", "tasks", None, &files)
            .unwrap();
        assert!(noop.is_none());

        // Second commit on KB plane with deletion and addition.
        let mut files2 = BTreeMap::new();
        files2.insert("a.txt".into(), FileContent::Deleted);
        files2.insert(
            "kb/note.md".into(),
            FileContent::Bytes(b"# Note\n".to_vec()),
        );
        let rev2 = hist
            .commit("Move to kb", "Bob", "edit", "kb", Some(&rev1), &files2)
            .unwrap()
            .expect("second commit should exist");

        // Resolve prefix
        assert_eq!(hist.resolve(&rev2[..7]).unwrap(), rev2);
        assert!(hist.resolve("deadbeef").is_err());

        // Limit == Some(0) returns empty immediately
        assert!(hist.log(None, None, None, Some(0)).unwrap().is_empty());

        // Full log
        let commits = hist.log(None, None, None, None).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].rev, rev2);
        assert_eq!(commits[0].op, "edit");
        assert_eq!(commits[0].plane, "kb");
        assert_eq!(commits[0].undoes.as_deref(), Some(rev1.as_str()));
        assert_eq!(commits[0].actor, "Bob");
        assert_eq!(commits[0].paths["a.txt"], (Some(blob_of(b"alpha\n")), None));
        assert_eq!(
            commits[0].paths["kb/note.md"],
            (None, Some(blob_of(b"# Note\n")))
        );

        assert_eq!(commits[1].rev, rev1);
        assert_eq!(commits[1].op, "create");
        assert_eq!(commits[1].plane, "tasks");
        assert_eq!(commits[1].undoes, None);

        // Tree reflects latest revision
        let tree = hist.tree(None).unwrap();
        assert!(!tree.contains_key("a.txt"));
        assert_eq!(tree.get("kb/note.md"), Some(&blob_of(b"# Note\n")));
    }

    #[test]
    fn blobs_skips_missing_objects_gracefully() {
        let dir = TempDir::new().unwrap();
        let hist = History::new(dir.path().to_path_buf());
        hist.init().unwrap();

        let content = FileContent::Bytes(b"present payload".to_vec());
        let shas = hist.keep(&[&content]).unwrap();
        let valid_sha = shas[0].clone().unwrap();
        let missing_sha = "1111111111111111111111111111111111111111".to_string();

        let fetched = hist
            .blobs(&[missing_sha.clone(), valid_sha.clone(), missing_sha])
            .unwrap();
        assert_eq!(fetched.len(), 1);
        assert_eq!(fetched.get(&valid_sha).unwrap(), b"present payload");
    }

    #[test]
    fn pending_ignores_symlinks_and_detects_deletes() {
        let dir = TempDir::new().unwrap();
        let hist = History::new(dir.path().to_path_buf());
        hist.init().unwrap();

        fs::write(dir.path().join("tracked.txt"), b"v1").unwrap();
        let mut init_files = BTreeMap::new();
        init_files.insert(
            "tracked.txt".into(),
            FileContent::Path(dir.path().join("tracked.txt")),
        );
        hist.commit("Init", "tester", "init", "tasks", None, &init_files)
            .unwrap();

        // Delete tracked file and create a new file + symlink
        fs::remove_file(dir.path().join("tracked.txt")).unwrap();
        fs::write(dir.path().join("added.txt"), b"v2").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("added.txt"), dir.path().join("link.txt"))
            .unwrap();

        let pending = hist.pending().unwrap();
        assert_eq!(pending.get("tracked.txt"), Some(&FileContent::Deleted));
        assert!(matches!(pending.get("added.txt"), Some(FileContent::Path(_))));
        assert!(!pending.contains_key("link.txt"));
    }

    #[test]
    fn trouble_detects_unfinished_merge() {
        let dir = TempDir::new().unwrap();
        let hist = History::new(dir.path().to_path_buf());
        hist.init().unwrap();
        fs::write(dir.path().join(".git/MERGE_HEAD"), b"abc\n").unwrap();
        let msg = hist.trouble().expect("should report unfinished merge");
        assert!(msg.contains("merge"));
    }

    #[test]
    fn find_last_undoable_commit_handles_undo_edit_redo_undo_chains() {
        let mk = |rev: &str, plane: &str, op: &str, summary: &str, undoes: Option<&str>, path: &str| {
            let mut paths = BTreeMap::new();
            paths.insert(path.to_string(), (None, Some("abc".to_string())));
            Commit {
                rev: rev.into(),
                at: "2026-12-31T10:00:00+00:00".into(),
                actor: "alice".into(),
                summary: summary.into(),
                op: op.into(),
                plane: plane.into(),
                undoes: undoes.map(str::to_string),
                paths,
            }
        };

        let c1 = mk("c1", "tasks", "add", "Added task: Task ONE", None, "items/a1.yaml");
        let u1 = mk("u1", "tasks", "undo", "Undid: Added task: Task ONE", Some("c1"), "items/a1.yaml");
        let c2 = mk("c2", "tasks", "add", "Added task: Task TWO", None, "items/a2.yaml");
        let r1 = mk("r1", "tasks", "undo", "Redid: Added task: Task ONE", Some("u1"), "items/a1.yaml");
        let k1 = mk("k1", "kb", "kb-edit", "Added note", None, "kb/note.md");

        // Newest-first: [k1, r1, c2, u1, c1]
        // Tasks undo must pick `r1` (the Redo), NOT skip it to delete Task TWO (`c2`)!
        let log1 = vec![k1.clone(), r1.clone(), c2.clone(), u1.clone(), c1.clone()];
        assert_eq!(
            find_last_undoable_commit(&log1, "tasks").map(|c| c.rev.as_str()),
            Some("r1")
        );
        assert_eq!(
            find_last_undoable_commit(&log1, "kb").map(|c| c.rev.as_str()),
            Some("k1")
        );

        // After undoing `r1` with `u2`, next tasks undo must pick `c2` (Task TWO).
        let u2 = mk("u2", "tasks", "undo", "Undid: Added task: Task ONE", Some("r1"), "items/a1.yaml");
        let log2 = vec![u2.clone(), k1.clone(), r1.clone(), c2.clone(), u1.clone(), c1.clone()];
        assert_eq!(
            find_last_undoable_commit(&log2, "tasks").map(|c| c.rev.as_str()),
            Some("c2")
        );

        // After undoing `c2` with `u3`, nothing left on tasks (`u1` already undid `c1`).
        let u3 = mk("u3", "tasks", "undo", "Undid: Added task: Task TWO", Some("c2"), "items/a2.yaml");
        let log3 = vec![u3, u2, k1, r1, c2, u1, c1];
        assert_eq!(find_last_undoable_commit(&log3, "tasks"), None);
    }
}
