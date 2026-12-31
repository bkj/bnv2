//! Plane 2 (`bn kb ...`) Knowledge Base CLI command definitions and execution handlers.

use std::fs;

use clap::{Args, Subcommand};

use crate::bridge::Bridge;
use crate::cli::render::{self, Style};
use crate::cli::tasks_cmd::Ctx;
use crate::error::{BnError, Result};
use crate::kb::fetch::UreqClient;
use crate::kb::model::{
    DocStatus, KbEntry, ReadingStatus, normalize_topic, topic_matches_scope,
};
use crate::kb::vault::{KbFilter, OpenTarget, Vault};
use crate::tasks::notebook::default_actor;

pub const KB_AFTER_HELP: &str = "\
Examples:
  bn kb add https://arxiv.org/abs/2503.14159 -t scify/legibility
  bn kb add ~/Downloads/slides.pdf -t bizdev/harbor --title \"Harbor Deck\"
  bn kb note scify/legibility/eval-plan --status active --kind experiment
  bn kb ls scify --active
  bn kb search \"submodular\" --scope scify
  bn kb show ortiz
  bn kb open ortiz
  bn kb context scify/legibility
  bn kb todo scify/legibility \"Rerun 50-seed ablation fri\"
  bn kb tag ortiz +ml/submodular #key-paper
  bn kb mv scify/old.md scify/legibility/new.md";

#[derive(Args, Debug, Clone)]
#[command(after_help = KB_AFTER_HELP)]
pub struct KbArgs {
    #[command(subcommand)]
    pub command: KbCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum KbCommand {
    /// Fetch and add an external source (arXiv ID, DOI, URL, tweet, or local file)
    Add(KbAddArgs),
    /// Open or create a Markdown note or active work document
    Note(KbNoteArgs),
    /// Open a KB source PDF/file/URL or Markdown note natively
    Open(KbOpenArgs),
    /// Edit a KB entry's Markdown file in $VISUAL/$EDITOR and auto-commit
    Edit(KbEditArgs),
    /// List KB docs, sources, or hierarchical scopes
    Ls(KbLsArgs),
    /// Full-text search across notes, metadata, and extracted source text
    Search(KbSearchArgs),
    /// Show KB entry metadata, links, backlinks, linked tasks, and body
    Show(KbShowArgs),
    /// Assemble a full Markdown/JSON context briefing for humans or AI agents
    Context(KbContextArgs),
    /// Spawn a Plane 1 task linked to a KB scope, doc, or source
    Todo(KbTodoArgs),
    /// Update reading status (source) or work status (doc; use 'none' to clear)
    Status(KbStatusArgs),
    /// Add or remove topics (+topic, -topic) and tags (#tag, -#tag) on a KB entry
    Tag(KbTagArgs),
    /// Move/rename a KB entry, rewriting [[wikilinks]] and Plane 1 task refs atomically
    Mv(KbMvArgs),
    /// Delete a KB Markdown entry (preserves raw files in kb/sources/files/)
    Rm(KbRmArgs),
    /// Sync or rebuild the SQLite FTS5 search & link index
    Index(KbIndexArgs),
}

// ============================================================================
// Subcommand Arg Structs
// ============================================================================

#[derive(Args, Debug, Clone)]
pub struct KbAddArgs {
    /// URL, arXiv ID, DOI, tweet URL, or local file path
    pub input: String,
    /// Assign hierarchical topic/scope (repeatable, e.g. scify/legibility)
    #[arg(short = 't', long = "topic", value_name = "TOPIC")]
    pub topics: Vec<String>,
    /// Attach tag (repeatable)
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Override fetched title
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,
    /// For local files, link in place instead of copying into kb/sources/files/
    #[arg(long)]
    pub link: bool,
    /// Create an offline stub without fetching remote metadata or PDFs
    #[arg(long = "no-fetch")]
    pub no_fetch: bool,
    /// Open the added source natively after saving (ignored in --json mode)
    #[arg(long)]
    pub open: bool,
}

#[derive(Args, Debug, Clone)]
pub struct KbNoteArgs {
    /// Path (e.g. scify/legibility/eval-plan) or title
    pub path_or_title: String,
    /// Target scope folder (e.g. scify/legibility)
    #[arg(short = 's', long, value_name = "SCOPE")]
    pub scope: Option<String>,
    /// Active work document status: planned, active, pending, done, parked
    #[arg(long, value_name = "STATUS")]
    pub status: Option<String>,
    /// Optional document kind (e.g. thread, experiment, plan, brief)
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,
    /// Associated local repository path or URL
    #[arg(long, value_name = "REPO")]
    pub repo: Option<String>,
    /// Additional topics/scopes (repeatable)
    #[arg(short = 't', long = "topic", value_name = "TOPIC")]
    pub topics: Vec<String>,
    /// Attach tag (repeatable)
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Initial Markdown body text
    #[arg(long, value_name = "TEXT")]
    pub body: Option<String>,
    /// Open the document in $VISUAL/$EDITOR immediately (auto-commits edits)
    #[arg(short = 'e', long)]
    pub edit: bool,
}

#[derive(Args, Debug, Clone)]
pub struct KbOpenArgs {
    /// KB path, slug, scope, or title
    pub reference: String,
    /// Do not transition an unread source to 'reading'
    #[arg(long = "no-mark")]
    pub no_mark: bool,
}

#[derive(Args, Debug, Clone)]
pub struct KbEditArgs {
    /// KB path, slug, scope, or title
    pub reference: String,
}

#[derive(Args, Debug, Clone)]
pub struct KbLsArgs {
    /// Optional scope prefix to filter by (e.g. scify)
    pub scope: Option<String>,
    /// Show only external sources
    #[arg(long)]
    pub sources: bool,
    /// Show only Markdown notes/docs (exclude sources)
    #[arg(long)]
    pub notes: bool,
    /// Show only live active work docs (planned, active, pending)
    #[arg(long)]
    pub active: bool,
    /// Filter docs by status: planned, active, pending, done, parked
    #[arg(long, value_name = "STATUS")]
    pub status: Option<String>,
    /// Filter sources by reading status: inbox, unread, reading, read, archived
    #[arg(long, value_name = "READING")]
    pub reading: Option<String>,
    /// Filter by kind (e.g. paper, web, tweet, experiment, brief)
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,
    /// Filter by tag
    #[arg(long, value_name = "TAG")]
    pub tag: Option<String>,
    /// Show only unfiled sources (no topics assigned)
    #[arg(long)]
    pub unfiled: bool,
    /// List hierarchical scopes summary instead of entries
    #[arg(long)]
    pub scopes: bool,
}

#[derive(Args, Debug, Clone)]
pub struct KbSearchArgs {
    /// Search query words
    #[arg(required = true)]
    pub query: Vec<String>,
    /// Restrict search to a hierarchical scope
    #[arg(short = 's', long, value_name = "SCOPE")]
    pub scope: Option<String>,
    /// Restrict entry type: source or doc
    #[arg(long = "type", value_name = "source|doc")]
    pub entry_type: Option<String>,
    /// Search only your notes & metadata (exclude extracted source full text)
    #[arg(long = "mine", alias = "no-full-text")]
    pub mine: bool,
    /// Maximum number of results
    #[arg(short = 'n', long, default_value_t = 20, value_name = "N")]
    pub limit: usize,
}

#[derive(Args, Debug, Clone)]
pub struct KbShowArgs {
    /// KB path, slug, scope, or title
    pub reference: String,
    /// Display cached extracted full text (for sources) instead of user notes
    #[arg(long)]
    pub extracted: bool,
}

#[derive(Args, Debug, Clone)]
pub struct KbContextArgs {
    /// KB scope, document, or source reference
    pub target: String,
}

#[derive(Args, Debug, Clone)]
pub struct KbTodoArgs {
    /// KB scope, document, or source to link the new task to
    pub reference: String,
    /// Quick-capture task line (e.g. "Rerun with winter data fri")
    #[arg(required = true)]
    pub line: Vec<String>,
    /// Explicit Plane 1 parent place (overrides nearest-scope inference)
    #[arg(long, short = 'u', value_name = "PLACE")]
    pub under: Option<String>,
    /// Explicit due date
    #[arg(long, value_name = "DATE")]
    pub due: Option<String>,
    /// Focus the created task immediately
    #[arg(long, short = 'f')]
    pub focus: bool,
}

#[derive(Args, Debug, Clone)]
pub struct KbStatusArgs {
    /// KB path, slug, scope, or title
    pub reference: String,
    /// New status (source: inbox|unread|reading|read|archived; doc: planned|active|pending|done|parked|none)
    pub status: String,
}

#[derive(Args, Debug, Clone)]
pub struct KbTagArgs {
    /// KB path, slug, scope, or title
    pub reference: String,
    /// Positional tokens: +topic, -topic, topic, #tag, -#tag
    #[arg(allow_hyphen_values = true)]
    pub tokens: Vec<String>,
    /// Add topic (repeatable)
    #[arg(long = "add-topic", value_name = "TOPIC")]
    pub add_topic: Vec<String>,
    /// Remove topic (repeatable)
    #[arg(long = "rm-topic", value_name = "TOPIC")]
    pub rm_topic: Vec<String>,
    /// Add tag (repeatable)
    #[arg(long = "add-tag", value_name = "TAG")]
    pub add_tag: Vec<String>,
    /// Remove tag (repeatable)
    #[arg(long = "rm-tag", value_name = "TAG")]
    pub rm_tag: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct KbMvArgs {
    /// Existing KB entry reference
    pub from: String,
    /// Destination kb-relative path or folder
    pub to: String,
}

#[derive(Args, Debug, Clone)]
pub struct KbRmArgs {
    /// KB path, slug, scope, or title to delete
    pub reference: String,
}

#[derive(Args, Debug, Clone)]
pub struct KbIndexArgs {
    /// Force full SQLite FTS5 index rebuild
    #[arg(long)]
    pub rebuild: bool,
    /// Re-extract text from local PDF/HTML source artifacts before rebuilding
    #[arg(long = "re-extract")]
    pub re_extract: bool,
}

// ============================================================================
// Dispatcher
// ============================================================================

pub fn run(ctx: &Ctx, args: &KbArgs) -> Result<i32> {
    match &args.command {
        KbCommand::Add(a) => cmd_kb_add(ctx, a),
        KbCommand::Note(a) => cmd_kb_note(ctx, a),
        KbCommand::Open(a) => cmd_kb_open(ctx, a),
        KbCommand::Edit(a) => cmd_kb_edit(ctx, a),
        KbCommand::Ls(a) => cmd_kb_ls(ctx, a),
        KbCommand::Search(a) => cmd_kb_search(ctx, a),
        KbCommand::Show(a) => cmd_kb_show(ctx, a),
        KbCommand::Context(a) => cmd_kb_context(ctx, a),
        KbCommand::Todo(a) => cmd_kb_todo(ctx, a),
        KbCommand::Status(a) => cmd_kb_status(ctx, a),
        KbCommand::Tag(a) => cmd_kb_tag(ctx, a),
        KbCommand::Mv(a) => cmd_kb_mv(ctx, a),
        KbCommand::Rm(a) => cmd_kb_rm(ctx, a),
        KbCommand::Index(a) => cmd_kb_index(ctx, a),
    }
}

fn open_vault(ctx: &Ctx) -> Result<Vault> {
    let actor = ctx.actor.clone().unwrap_or_else(default_actor);
    Vault::open(&ctx.home, actor)
}

// ============================================================================
// Handlers
// ============================================================================

pub fn cmd_kb_add(ctx: &Ctx, args: &KbAddArgs) -> Result<i32> {
    let mut vault = open_vault(ctx)?;
    let outcome = vault.add_source_input(
        &args.input,
        &UreqClient,
        &args.topics,
        &args.tags,
        args.title.as_deref(),
        args.link,
        args.no_fetch,
    )?;

    if args.open && !ctx.json {
        let target = vault.open_target(&outcome.source.path, true)?;
        let (_, target_str) = open_target_parts(&target);
        render::open_natively(&target_str)?;
    }

    if ctx.json {
        render::print_json(&outcome)?;
    } else {
        let st = Style::stdout();
        let verb = if outcome.deduplicated {
            "Already in KB (updated)"
        } else {
            "Added source"
        };
        println!(
            "{} {verb}: {}  {}",
            st.green("✓"),
            st.bold(&outcome.source.title),
            st.dim(&outcome.source.path)
        );
        if let Some(ref warn) = outcome.warning {
            println!("{} {warn}", st.yellow("warning:"));
        }
    }
    Ok(0)
}

pub fn cmd_kb_note(ctx: &Ctx, args: &KbNoteArgs) -> Result<i32> {
    if args.edit && ctx.json {
        return Err(BnError::invalid(
            "`bn kb note --edit` launches an interactive editor and cannot be used with --json",
        ));
    }
    let mut vault = open_vault(ctx)?;
    let status = match args.status.as_deref() {
        Some(s) => Some(DocStatus::parse(s)?),
        None => None,
    };

    let (mut doc, created) = vault.open_or_create_note(
        &args.path_or_title,
        args.scope.as_deref(),
        status,
        args.kind.as_deref(),
        args.repo.as_deref(),
        &args.topics,
        &args.tags,
        args.body.as_deref(),
    )?;

    if args.edit {
        let abs = vault.abs_path(&doc.path)?;
        let before = fs::read(&abs)?;
        render::spawn_editor(&abs)?;
        let after = fs::read(&abs)?;
        if after != before {
            vault.commit_external_edit(&doc.path, &doc.title)?;
        } else {
            vault.sync_index()?;
        }
        if let KbEntry::Doc(reloaded) = vault.get_entry(&doc.path)? {
            doc = reloaded;
        }
    }

    if ctx.json {
        render::print_json(&serde_json::json!({
            "doc": doc,
            "created": created,
        }))?;
    } else {
        let st = Style::stdout();
        let verb = if created { "Created note" } else { "Opened note" };
        println!(
            "{} {verb}: {}  {}",
            st.green("✓"),
            st.bold(&doc.title),
            st.dim(&doc.path)
        );
    }
    Ok(0)
}

pub fn cmd_kb_open(ctx: &Ctx, args: &KbOpenArgs) -> Result<i32> {
    let mut vault = open_vault(ctx)?;
    let target = vault.open_target(&args.reference, !args.no_mark)?;
    let (kind, target_str) = open_target_parts(&target);

    if ctx.json {
        render::print_json(&serde_json::json!({
            "kind": kind,
            "target": target_str,
        }))?;
    } else {
        render::open_natively(&target_str)?;
        println!("Opened {target_str}");
    }
    Ok(0)
}

pub fn cmd_kb_edit(ctx: &Ctx, args: &KbEditArgs) -> Result<i32> {
    if ctx.json {
        return Err(BnError::invalid(
            "`bn kb edit` launches an interactive editor and cannot be used with --json",
        ));
    }
    let mut vault = open_vault(ctx)?;
    let entry = vault.resolve(&args.reference)?;
    let rel_path = entry.path().to_string();
    let title = entry.title().to_string();
    let abs = vault.abs_path(&rel_path)?;

    let before = fs::read(&abs)?;
    render::spawn_editor(&abs)?;
    let after = fs::read(&abs)?;

    let modified = after != before;
    let rev = if modified {
        vault.commit_external_edit(&rel_path, &title)?
    } else {
        vault.sync_index()?;
        None
    };

    let updated = vault.get_entry(&rel_path)?;
    if ctx.json {
        render::print_json(&serde_json::json!({
            "entry": updated,
            "modified": modified,
            "rev": rev,
        }))?;
    } else {
        let st = Style::stdout();
        let msg = if modified {
            "Saved changes to"
        } else {
            "No changes to"
        };
        println!(
            "{} {msg} {}  {}",
            st.green("✓"),
            st.bold(updated.title()),
            st.dim(updated.path())
        );
    }
    Ok(0)
}

pub fn cmd_kb_ls(ctx: &Ctx, args: &KbLsArgs) -> Result<i32> {
    let mut vault = open_vault(ctx)?;

    if args.scopes {
        let mut scopes = vault.scopes()?;
        if let Some(ref sc) = args.scope {
            let norm = normalize_topic(sc);
            if !norm.is_empty() {
                scopes.retain(|s| topic_matches_scope(&s.scope, &norm));
            }
        }
        if ctx.json {
            render::print_json(&scopes)?;
        } else {
            let st = Style::stdout();
            print!("{}", render::render_kb_scopes(&scopes, &st));
        }
        return Ok(0);
    }

    let doc_status = match args.status.as_deref() {
        Some(s) => Some(DocStatus::parse(s)?),
        None => None,
    };
    let reading_status = match args.reading.as_deref() {
        Some(r) => Some(ReadingStatus::parse(r)?),
        None => None,
    };

    let filter = KbFilter {
        scope: args.scope.clone(),
        sources_only: args.sources,
        notes_only: args.notes,
        active_only: args.active,
        doc_status,
        reading_status,
        kind: args.kind.clone(),
        tag: args.tag.clone(),
        unfiled: args.unfiled,
    };

    let entries = vault.list_entries(&filter)?;
    if ctx.json {
        render::print_json(&entries)?;
    } else {
        let st = Style::stdout();
        print!("{}", render::render_kb_list(&entries, ctx.show_ids, &st));
    }
    Ok(0)
}

pub fn cmd_kb_search(ctx: &Ctx, args: &KbSearchArgs) -> Result<i32> {
    let mut vault = open_vault(ctx)?;
    let query = args.query.join(" ");

    let entry_type = match args.entry_type.as_deref() {
        Some(raw) => {
            let lower = raw.trim().to_ascii_lowercase();
            match lower.as_str() {
                "source" | "sources" => Some("source".to_string()),
                "doc" | "docs" | "note" | "notes" => Some("doc".to_string()),
                other => {
                    return Err(BnError::invalid(format!(
                        "unknown KB entry type “{other}”; use source or doc"
                    )));
                }
            }
        }
        None => None,
    };

    let include_full_text = !args.mine;
    let hits = vault.search(
        &query,
        args.scope.as_deref(),
        entry_type.as_deref(),
        include_full_text,
        args.limit,
    )?;

    if ctx.json {
        render::print_json(&hits)?;
    } else {
        let st = Style::stdout();
        print!("{}", render::render_kb_search(&hits, &st));
    }
    Ok(0)
}

pub fn cmd_kb_show(ctx: &Ctx, args: &KbShowArgs) -> Result<i32> {
    let mut vault = open_vault(ctx)?;
    let entry = vault.resolve(&args.reference)?;
    let outgoing = vault.outgoing_links(entry.path())?;
    let backlinks = vault.backlinks(entry.path())?;

    let tasks = Bridge::open(&ctx.home, ctx.actor.clone())
        .ok()
        .and_then(|mut b| b.tasks_for_scope(entry.path(), false).ok())
        .unwrap_or_default();

    let extracted: Option<String> = if args.extracted {
        match &entry {
            KbEntry::Source(s) => vault.extracted_text(&s.slug),
            KbEntry::Doc(d) => Some(d.body.clone()),
        }
    } else {
        None
    };

    if ctx.json {
        let outgoing_json: Vec<serde_json::Value> = outgoing
            .iter()
            .map(|(raw, resolved)| {
                serde_json::json!({
                    "target": raw,
                    "resolved_path": resolved.as_ref().map(|e| e.path()),
                    "resolved_title": resolved.as_ref().map(|e| e.title()),
                })
            })
            .collect();
        render::print_json(&serde_json::json!({
            "entry": entry,
            "outgoing_links": outgoing_json,
            "backlinks": backlinks,
            "tasks": tasks,
            "extracted_text": extracted,
        }))?;
    } else {
        let st = Style::stdout();
        let extracted_display = if args.extracted {
            Some(
                extracted
                    .as_deref()
                    .unwrap_or("(no extracted text cached for this source)"),
            )
        } else {
            None
        };
        print!(
            "{}",
            render::render_kb_show(
                &entry,
                &outgoing,
                &backlinks,
                &tasks,
                extracted_display,
                &st
            )
        );
    }
    Ok(0)
}

pub fn cmd_kb_context(ctx: &Ctx, args: &KbContextArgs) -> Result<i32> {
    let mut bridge = Bridge::open(&ctx.home, ctx.actor.clone())?;
    let bundle = bridge.context(&args.target)?;

    if ctx.json {
        render::print_json(&bundle)?;
    } else {
        print!("{}", bundle.to_markdown());
    }
    Ok(0)
}

pub fn cmd_kb_todo(ctx: &Ctx, args: &KbTodoArgs) -> Result<i32> {
    let mut bridge = Bridge::open(&ctx.home, ctx.actor.clone())?;
    let line = args.line.join(" ");
    let focus = if args.focus { Some(true) } else { None };
    let created = bridge.spawn_task(
        &args.reference,
        &line,
        args.under.clone(),
        args.due.clone(),
        focus,
    )?;

    let snap = bridge.notebook().snapshot()?;
    let rev = bridge.notebook().version()?;
    if ctx.json {
        render::print_json(&serde_json::json!({
            "item": snap.describe(&created),
            "rev": rev,
        }))?;
    } else {
        let st = Style::stdout();
        let parent_hint = snap
            .parent(&created)
            .map(|p| format!("  {}", st.dim(&format!("@{}", p.title))))
            .unwrap_or_default();
        let ref_hint = created
            .kb_ref
            .as_deref()
            .map(|r| format!("  {}", st.magenta(&format!("≡ {r}"))))
            .unwrap_or_default();
        println!(
            "{} Added task: {}{parent_hint}{ref_hint}  {}",
            st.green("✓"),
            st.bold(&created.title),
            st.dim(&format!("[{}]", created.id))
        );
    }
    Ok(0)
}

pub fn cmd_kb_status(ctx: &Ctx, args: &KbStatusArgs) -> Result<i32> {
    let mut vault = open_vault(ctx)?;
    let updated = vault.set_status(&args.reference, &args.status)?;

    if ctx.json {
        render::print_json(&serde_json::json!({ "entry": updated }))?;
    } else {
        let st = Style::stdout();
        let status_label = match &updated {
            KbEntry::Source(s) => s.status.to_string(),
            KbEntry::Doc(d) => d
                .status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "none".to_string()),
        };
        println!(
            "{} Status of {} → {}  {}",
            st.green("✓"),
            st.bold(updated.title()),
            st.cyan(&status_label),
            st.dim(updated.path())
        );
    }
    Ok(0)
}

pub fn cmd_kb_tag(ctx: &Ctx, args: &KbTagArgs) -> Result<i32> {
    let mut vault = open_vault(ctx)?;
    let (mut add_topics, mut rm_topics, mut add_tags, mut rm_tags) =
        parse_tag_tokens(&args.tokens);

    add_topics.extend(args.add_topic.iter().cloned());
    rm_topics.extend(args.rm_topic.iter().cloned());
    add_tags.extend(args.add_tag.iter().cloned());
    rm_tags.extend(args.rm_tag.iter().cloned());

    if add_topics.is_empty()
        && rm_topics.is_empty()
        && add_tags.is_empty()
        && rm_tags.is_empty()
    {
        return Err(BnError::invalid(
            "specify at least one topic or tag change (e.g. +scify/legibility, -old, #ml, -#oldtag)",
        ));
    }

    let updated = vault.tag(
        &args.reference,
        &add_topics,
        &rm_topics,
        &add_tags,
        &rm_tags,
    )?;

    if ctx.json {
        render::print_json(&serde_json::json!({ "entry": updated }))?;
    } else {
        let st = Style::stdout();
        println!(
            "{} Updated topics/tags on {}  {}",
            st.green("✓"),
            st.bold(updated.title()),
            st.dim(updated.path())
        );
    }
    Ok(0)
}

pub fn cmd_kb_mv(ctx: &Ctx, args: &KbMvArgs) -> Result<i32> {
    let (report, updated_tasks) = if ctx.home.join("config.yaml").is_file() {
        let mut bridge = Bridge::open(&ctx.home, ctx.actor.clone())?;
        bridge.move_kb_entry(&args.from, &args.to)?
    } else {
        let mut vault = open_vault(ctx)?;
        let report = vault.move_entry(&args.from, &args.to)?;
        (report, Vec::new())
    };

    if ctx.json {
        render::print_json(&serde_json::json!({
            "report": report,
            "updated_tasks": updated_tasks,
        }))?;
    } else {
        let st = Style::stdout();
        println!(
            "{} Moved {} → {}",
            st.green("✓"),
            st.dim(&report.old_path),
            st.bold(&report.new_path)
        );
        if !report.updated_files.is_empty() {
            println!(
                "  Rewrote wikilinks in {} KB file(s)",
                report.updated_files.len()
            );
        }
        if !updated_tasks.is_empty() {
            println!(
                "  Updated kb_ref on {} task(s): {}",
                updated_tasks.len(),
                updated_tasks.join(", ")
            );
        }
    }
    Ok(0)
}

pub fn cmd_kb_rm(ctx: &Ctx, args: &KbRmArgs) -> Result<i32> {
    let mut vault = open_vault(ctx)?;
    let deleted = vault.delete_entry(&args.reference)?;

    if ctx.json {
        render::print_json(&serde_json::json!({ "deleted": deleted }))?;
    } else {
        let st = Style::stdout();
        println!(
            "{} Deleted KB entry: {}  {}",
            st.green("✓"),
            st.bold(deleted.title()),
            st.dim(deleted.path())
        );
    }
    Ok(0)
}

pub fn cmd_kb_index(ctx: &Ctx, args: &KbIndexArgs) -> Result<i32> {
    let mut vault = open_vault(ctx)?;
    let (mode, count) = if args.rebuild || args.re_extract {
        let n = vault.rebuild_index(args.re_extract)?;
        ("rebuild", n)
    } else {
        let n = vault.sync_index()?;
        ("sync", n)
    };

    if ctx.json {
        render::print_json(&serde_json::json!({
            "mode": mode,
            "count": count,
        }))?;
    } else {
        let st = Style::stdout();
        let detail = if mode == "rebuild" {
            format!("Rebuilt KB index ({count} entries)")
        } else {
            format!("Synced KB index ({count} updated)")
        };
        println!("{} {detail}", st.green("✓"));
    }
    Ok(0)
}

// ============================================================================
// Helpers
// ============================================================================

/// Parse positional `bn kb tag` tokens into `(add_topics, rm_topics, add_tags, rm_tags)`.
pub fn parse_tag_tokens(
    tokens: &[String],
) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>) {
    let mut add_topics = Vec::new();
    let mut rm_topics = Vec::new();
    let mut add_tags = Vec::new();
    let mut rm_tags = Vec::new();

    for raw in tokens {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(rest) = t.strip_prefix("-#") {
            if !rest.is_empty() {
                rm_tags.push(rest.to_string());
            }
        } else if let Some(rest) = t.strip_prefix("+#") {
            if !rest.is_empty() {
                add_tags.push(rest.to_string());
            }
        } else if let Some(rest) = t.strip_prefix('#') {
            if !rest.is_empty() {
                add_tags.push(rest.to_string());
            }
        } else if let Some(rest) = t.strip_prefix('-') {
            if !rest.is_empty() {
                rm_topics.push(rest.to_string());
            }
        } else if let Some(rest) = t.strip_prefix('+') {
            if !rest.is_empty() {
                add_topics.push(rest.to_string());
            }
        } else {
            add_topics.push(t.to_string());
        }
    }

    (add_topics, rm_topics, add_tags, rm_tags)
}

fn open_target_parts(target: &OpenTarget) -> (&'static str, String) {
    match target {
        OpenTarget::File(p) => ("file", p.display().to_string()),
        OpenTarget::Url(u) => ("url", u.clone()),
        OpenTarget::Markdown(p) => ("markdown", p.display().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::create_demo;
    use tempfile::TempDir;

    fn make_ctx(dir: &std::path::Path) -> Ctx {
        Ctx {
            home: dir.to_path_buf(),
            explicit_home: true,
            actor: Some("tester".into()),
            json: false,
            show_ids: false,
        }
    }

    #[test]
    fn parse_tag_tokens_classifies_topics_and_tags() {
        let tokens = vec![
            "+scify/legibility".into(),
            "-old/topic".into(),
            "bare/topic".into(),
            "#ml".into(),
            "+#evals".into(),
            "-#legacy".into(),
        ];
        let (at, rt, ag, rg) = parse_tag_tokens(&tokens);
        assert_eq!(at, vec!["scify/legibility", "bare/topic"]);
        assert_eq!(rt, vec!["old/topic"]);
        assert_eq!(ag, vec!["ml", "evals"]);
        assert_eq!(rg, vec!["legacy"]);
    }

    #[test]
    fn kb_commands_end_to_end_in_tempdir() {
        let tmp = TempDir::new().unwrap();
        let _bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
        let ctx = make_ctx(tmp.path());

        // Create note (no editor spawned when edit=false)
        assert_eq!(
            cmd_kb_note(
                &ctx,
                &KbNoteArgs {
                    path_or_title: "scify/legibility/ablation-log".into(),
                    scope: None,
                    status: Some("active".into()),
                    kind: Some("experiment".into()),
                    repo: None,
                    topics: vec![],
                    tags: vec!["ml".into()],
                    body: Some("# Ablation Log\n\nRunning 50 seeds.".into()),
                    edit: false,
                }
            )
            .unwrap(),
            0
        );

        // Status change
        assert_eq!(
            cmd_kb_status(
                &ctx,
                &KbStatusArgs {
                    reference: "ablation-log".into(),
                    status: "pending".into(),
                }
            )
            .unwrap(),
            0
        );

        // Tag update
        assert_eq!(
            cmd_kb_tag(
                &ctx,
                &KbTagArgs {
                    reference: "ablation-log".into(),
                    tokens: vec!["+ml/submodular".into(), "#priority".into(), "-#ml".into()],
                    add_topic: vec![],
                    rm_topic: vec![],
                    add_tag: vec![],
                    rm_tag: vec![],
                }
            )
            .unwrap(),
            0
        );

        // Search
        assert_eq!(
            cmd_kb_search(
                &ctx,
                &KbSearchArgs {
                    query: vec!["submodular".into()],
                    scope: Some("scify".into()),
                    entry_type: None,
                    mine: false,
                    limit: 10,
                }
            )
            .unwrap(),
            0
        );

        // Spawn linked task via kb todo
        assert_eq!(
            cmd_kb_todo(
                &ctx,
                &KbTodoArgs {
                    reference: "scify/legibility/ablation-log.md".into(),
                    line: vec!["Verify".into(), "seeds".into(), "tomorrow".into()],
                    under: None,
                    due: None,
                    focus: true,
                }
            )
            .unwrap(),
            0
        );

        // Move KB entry and verify Plane 1 kb_ref updated
        assert_eq!(
            cmd_kb_mv(
                &ctx,
                &KbMvArgs {
                    from: "scify/legibility/ablation-log.md".into(),
                    to: "scify/legibility/ablation-v2.md".into(),
                }
            )
            .unwrap(),
            0
        );

        let bridge = Bridge::open(tmp.path(), Some("tester".into())).unwrap();
        let spawned = bridge.notebook().get("Verify seeds").unwrap();
        assert_eq!(
            spawned.kb_ref.as_deref(),
            Some("scify/legibility/ablation-v2.md")
        );

        // Context briefing
        assert_eq!(
            cmd_kb_context(
                &ctx,
                &KbContextArgs {
                    target: "scify/legibility".into(),
                }
            )
            .unwrap(),
            0
        );

        // Open in JSON mode returns target without launching GUI
        let json_ctx = Ctx {
            json: true,
            ..ctx.clone()
        };
        assert_eq!(
            cmd_kb_open(
                &json_ctx,
                &KbOpenArgs {
                    reference: "ablation-v2".into(),
                    no_mark: false,
                }
            )
            .unwrap(),
            0
        );

        // Index rebuild
        assert_eq!(
            cmd_kb_index(
                &ctx,
                &KbIndexArgs {
                    rebuild: true,
                    re_extract: false,
                }
            )
            .unwrap(),
            0
        );
    }
}
