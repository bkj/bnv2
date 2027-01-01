//! Plane 1 (`bn ...`) CLI command definitions and execution handlers.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{Datelike, NaiveDate, TimeDelta};
use clap::Args;
use regex::Regex;
use serde::Serialize;

use crate::bridge::{Bridge, KbTarget};
use crate::cli::render::{self, Style};
use crate::demo;
use crate::error::{BnError, Result};
use crate::kb::model::{DocStatus, PLAIN_NOTE_MARK, ReadingStatus, SourceKind};
use crate::kb::vault::{OpenTarget, Vault};
use crate::tasks::config::{Config, DEFAULT_CONFIG, parse_config};
use crate::tasks::dates;
use crate::tasks::history::Commit;
use crate::tasks::model::{
    AttachmentKind, COLORS, Item, Priority, State, clean_flag, clean_tags_str,
};
use crate::tasks::notebook::{AddParams, Notebook, PatchField, UpdatePatch, default_actor};
use crate::tasks::snapshot::{Agenda, CalendarEntry, Filter, ItemView, Snapshot};

static SHIFT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([+-]?)\s*(\d{1,4})\s*(d|w|m|y|days?|weeks?|months?|years?)$").unwrap());
static MONTH_ARG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{4})-(\d{1,2})$").unwrap());

const SET_AFTER_HELP: &str = "\
Supported assignments (combine freely in one command):
  title=TEXT              Rename item
  status=STATUS           Set type-specific status (status= resets to default)
  state=STATE             Set lifecycle state: open, active, waiting, done, dropped
  priority=PRIORITY       Set priority: high, normal, low
  focus=BOOL              Star/unstar: yes, no, true, false, 1, 0
  type=TYPE               Change item type (defined in config.yaml)
  when=DATE|SPAN          Set governing date or range (when= clears)
  when+=OFFSET / when-=   Shift governing date atomically (e.g. 3d, 1w, 2m, 1y)
  due=DATE / due=         Set or clear due date
  due+=OFFSET / due-=     Shift due date atomically under lock
  start=DATE / start=     Set or clear start date/time
  start+=OFFSET / start-= Shift start date/time (preserves end duration unless end= set)
  end=DATE / end=         Set or clear end date/time
  end+=OFFSET / end-=     Shift end date/time atomically
  repeat=RULE / repeat=   Set or clear recurrence rule (e.g. \"every week\")
  parent=PLACE            Move under place (also under=; /, root, none, or empty for root)
  ref=KB_REF / kb_ref=    Link or clear Plane 2 KB scope/doc/source reference
  tags=a,b                Replace tags (tags+=a,b appends; tags-=a,b removes)
  blocked_by=REF,...      Replace blockers (blocked_by+=REF appends; blocked_by-=REF removes)
  body=TEXT               Set or clear description (also description=)
  color=COLOR             Set or clear accent color (blue, amber, green, rose, violet, teal, slate)
  order=NUMBER            Set or reset sibling sort order
  x.<key>=VALUE           Set or remove (x.<key>=) custom extra metadata field

Examples:
  bn set Ticket due+=3d tags+=urgent priority=high
  bn set Ticket status=active focus=yes --expect abc1234
  bn set Meeting start+=1w end=15:30";

/// Shared execution context passed from top-level CLI into handlers.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub home: PathBuf,
    pub explicit_home: bool,
    pub home_from_cli: bool,
    pub actor: Option<String>,
    pub json: bool,
    pub show_ids: bool,
}

// ============================================================================
// Clap Argument Structs
// ============================================================================

#[derive(Args, Debug, Clone)]
pub struct InitArgs {
    /// Populate the new notebook with realistic demo tasks and KB entries
    #[arg(long)]
    pub demo: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DemoArgs {
    /// Overwrite an existing demo directory (requires explicit --home and an existing .bn-demo marker)
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct NowArgs {
    /// Restrict agenda to items under a place (area, project, or milestone)
    #[arg(long, short = 'u', value_name = "PLACE")]
    pub under: Option<String>,
    /// Also show undated tasks
    #[arg(long, short = 'a')]
    pub all: bool,
}

#[derive(Args, Debug, Clone)]
pub struct TreeArgs {
    /// Optional root place to render beneath
    pub place: Option<String>,
    /// Include completed and dropped items
    #[arg(long, short = 'a')]
    pub all: bool,
    /// Maximum nesting depth to display (0 = top level only)
    #[arg(long, short = 'd', value_name = "N")]
    pub depth: Option<usize>,
}

#[derive(Args, Debug, Clone)]
pub struct LsArgs {
    /// Restrict to items under this place
    pub place: Option<String>,
    /// Filter by item type (repeatable)
    #[arg(long = "type", short = 't', value_name = "TYPE")]
    pub types: Vec<String>,
    /// Filter by status name (repeatable)
    #[arg(long = "status", short = 's', value_name = "STATUS")]
    pub statuses: Vec<String>,
    /// Filter by workflow state: open, active, waiting, done, dropped (repeatable)
    #[arg(long = "state", value_name = "STATE")]
    pub states: Vec<String>,
    /// Filter by tag (repeatable)
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Match text in title, description, tags, KB ref, or notes
    #[arg(long = "text", short = 'q', value_name = "QUERY")]
    pub text: Option<String>,
    /// Only items dated on or before DATE
    #[arg(long, value_name = "DATE")]
    pub before: Option<String>,
    /// Only items dated on or after DATE
    #[arg(long, value_name = "DATE")]
    pub after: Option<String>,
    /// Only items pointing to a KB scope/doc ref
    #[arg(long = "ref", value_name = "KB_REF")]
    pub kb_ref: Option<String>,
    /// Only focused items
    #[arg(long)]
    pub focus: bool,
    /// Only items currently blocked by an unfinished item
    #[arg(long)]
    pub blocked: bool,
    /// Include completed and dropped items
    #[arg(long, short = 'a')]
    pub all: bool,
}

#[derive(Args, Debug, Clone)]
pub struct BoardArgs {
    /// Restrict board to items under this place
    pub place: Option<String>,
    /// Restrict board to a specific item type (uses that type's status columns)
    #[arg(long = "type", short = 't', value_name = "TYPE")]
    pub item_type: Option<String>,
    /// Include older completed/dropped items beyond the 14-day recent window
    #[arg(long, short = 'a')]
    pub all: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CalArgs {
    /// Month to display in YYYY-MM format (default: current month)
    #[arg(long, short = 'm', value_name = "YYYY-MM", conflicts_with = "weeks")]
    pub month: Option<String>,
    /// Show N weeks starting from Sunday of the current week
    #[arg(long, short = 'w', value_name = "N", conflicts_with = "month")]
    pub weeks: Option<u32>,
}

#[derive(Args, Debug, Clone)]
pub struct ShowArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
}

#[derive(Args, Debug, Clone)]
pub struct AddArgs {
    /// Quick-capture words (supports @place, #tag, !high, *, /type, [[kb-ref]], dates & repeats)
    #[arg(required = true)]
    pub words: Vec<String>,
    /// Parent place (area, project, milestone)
    #[arg(long, short = 'u', value_name = "PLACE")]
    pub under: Option<String>,
    /// Item type (e.g. area, project, milestone, task, event)
    #[arg(long = "type", short = 't', value_name = "TYPE")]
    pub item_type: Option<String>,
    /// Due date (e.g. fri, 2027-01-15, +3d)
    #[arg(long, value_name = "DATE")]
    pub due: Option<String>,
    /// Start date/time
    #[arg(long, value_name = "DATE")]
    pub start: Option<String>,
    /// End date/time
    #[arg(long, value_name = "DATE")]
    pub end: Option<String>,
    /// Recurrence rule (e.g. "every week", "every mon,thu")
    #[arg(long, value_name = "RULE")]
    pub repeat: Option<String>,
    /// Initial status
    #[arg(long, value_name = "STATUS")]
    pub status: Option<String>,
    /// Priority: high, normal, or low
    #[arg(long, value_name = "PRIORITY")]
    pub priority: Option<String>,
    /// Star / focus this item immediately
    #[arg(long, short = 'f')]
    pub focus: bool,
    /// Tag to attach (repeatable)
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// Link to a Plane 2 KB scope, doc, or source
    #[arg(long = "ref", value_name = "KB_REF")]
    pub kb_ref: Option<String>,
    /// Item blocking this item (repeatable)
    #[arg(long = "blocked-by", value_name = "REF")]
    pub blocked_by: Vec<String>,
    /// Apply a named template from templates/
    #[arg(long, value_name = "TPL")]
    pub template: Option<String>,
    /// Skip the type's default template
    #[arg(long = "no-template")]
    pub no_template: bool,
    /// Description body text
    #[arg(long, value_name = "TEXT")]
    pub body: Option<String>,
}

#[derive(Args, Debug, Clone)]
#[command(after_help = SET_AFTER_HELP)]
pub struct SetArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
    /// Assignments like status=active, due+=3d, tags+=ml, ref=scify/legibility, due=
    #[arg(required = true)]
    pub assignments: Vec<String>,
    /// Require notebook HEAD revision (full or unique short SHA) to match before applying changes
    #[arg(long, value_name = "REV")]
    pub expect: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct DoneArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
    /// Optional completion remark added to the item's log
    #[arg(short = 'm', long = "note", value_name = "REMARK")]
    pub note: Option<String>,
    /// Record completion on a past date (e.g. yesterday, 2026-12-28)
    #[arg(long, value_name = "DATE")]
    pub on: Option<String>,
    /// Archive / cancel the item instead of completing it
    #[arg(long = "drop", alias = "archive", alias = "cancel")]
    pub drop: bool,
}

#[derive(Args, Debug, Clone)]
pub struct StartArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
}

#[derive(Args, Debug, Clone)]
pub struct FocusArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
    /// Turn focus off
    #[arg(long, conflicts_with = "toggle")]
    pub off: bool,
    /// Toggle focus state
    #[arg(long, conflicts_with = "off")]
    pub toggle: bool,
}

#[derive(Args, Debug, Clone)]
pub struct SkipArgs {
    /// Repeating item to advance to its next occurrence
    pub reference: String,
}

#[derive(Args, Debug, Clone)]
pub struct MvArgs {
    /// Item to move
    pub reference: String,
    /// Destination place, or "/", "root", "none" for top-level
    pub dest: String,
}

#[derive(Args, Debug, Clone)]
pub struct NoteArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
    /// Note text (pass "-" to read from stdin)
    #[arg(required = true)]
    pub text: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct LogArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
    /// Optional text to append (omit to read log without touching stdin; pass "-" for stdin)
    pub text: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct AttachArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
    /// Local file path or HTTP(S) URL
    pub target: String,
    /// Optional display name for the attachment
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct DetachArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
    /// Attachment id, title, target, or 1-based index
    pub target: String,
}

#[derive(Args, Debug, Clone)]
pub struct OpenArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
    /// Do not transition an unread linked KB source to 'reading'
    #[arg(long = "no-mark")]
    pub no_mark: bool,
}

#[derive(Args, Debug, Clone)]
pub struct EditArgs {
    /// Item id, title, path, or fuzzy match
    pub reference: String,
    /// Edit the full YAML item record instead of just the description
    #[arg(long)]
    pub record: bool,
}

#[derive(Args, Debug, Clone)]
pub struct RmArgs {
    /// Exact item id or title (fuzzy matching disabled for safety)
    pub reference: String,
    /// Recursively delete child items as well
    #[arg(short = 'r', long)]
    pub recursive: bool,
}

#[derive(Args, Debug, Clone)]
pub struct HistoryArgs {
    /// Optional item to filter history to
    pub reference: Option<String>,
    /// Maximum commits to show (0 = all commits)
    #[arg(short = 'n', long, default_value_t = 20, value_name = "N")]
    pub limit: usize,
    /// Show commits since a date/time (passed to git log --since)
    #[arg(long, value_name = "DATE")]
    pub since: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct UndoArgs {
    /// Optional specific commit revision to undo (or redo)
    pub rev: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct RestoreArgs {
    /// ID (or exact name) of item to restore from git history
    pub id: String,
    /// Optional git revision to restore from
    #[arg(long, value_name = "REV")]
    pub rev: Option<String>,
}

// ============================================================================
// JSON DTOs
// ============================================================================

#[derive(Serialize)]
struct ItemChangeJson {
    item: ItemView,
    rev: String,
}

#[derive(Serialize)]
struct TreeNodeJson {
    #[serde(flatten)]
    item: ItemView,
    depth: usize,
    children: Vec<TreeNodeJson>,
}

#[derive(Serialize)]
struct BoardColumnJson {
    status: String,
    items: Vec<ItemView>,
}

#[derive(Serialize)]
struct CalItemJson {
    #[serde(flatten)]
    entry: CalendarEntry,
    item: ItemView,
}

#[derive(Serialize)]
struct ShowItemJson {
    #[serde(flatten)]
    item: ItemView,
    #[serde(skip_serializing_if = "Option::is_none")]
    kb_target: Option<KbTarget>,
}

#[derive(Serialize)]
struct CommitJson {
    rev: String,
    short_rev: String,
    at: String,
    actor: String,
    summary: String,
    op: String,
    plane: String,
    undoes: Option<String>,
    paths: Vec<String>,
}

impl From<&Commit> for CommitJson {
    fn from(c: &Commit) -> Self {
        Self {
            short_rev: c.rev[..7.min(c.rev.len())].to_string(),
            rev: c.rev.clone(),
            at: c.at.clone(),
            actor: c.actor.clone(),
            summary: c.summary.clone(),
            op: c.op.clone(),
            plane: c.plane.clone(),
            undoes: c.undoes.clone(),
            paths: c.paths.keys().cloned().collect(),
        }
    }
}

// ============================================================================
// Command Handlers
// ============================================================================

pub fn cmd_init(ctx: &Ctx, args: &InitArgs) -> Result<i32> {
    if args.demo {
        return run_demo(ctx, false, true);
    }
    let bridge = Bridge::create(&ctx.home, ctx.actor.clone())?;
    let rev = bridge.notebook().version()?;
    if ctx.json {
        render::print_json(&serde_json::json!({
            "home": bridge.notebook().home(),
            "demo": false,
            "rev": rev,
        }))?;
    } else {
        let st = Style::stdout();
        println!(
            "{} Initialized notebook at {}",
            st.green("✓"),
            bridge.notebook().home().display()
        );
    }
    Ok(0)
}

pub fn cmd_demo(ctx: &Ctx, args: &DemoArgs) -> Result<i32> {
    run_demo(ctx, args.force, false)
}

fn run_demo(ctx: &Ctx, force: bool, allow_fresh_default_home: bool) -> Result<i32> {
    // Protect ~/.bn and ~/.bn2 on `bn demo` unless the user explicitly targeted them.
    // `bn init --demo` is allowed on a fresh uninitialized default home (no config.yaml yet).
    let already_has_config = ctx.home.join("config.yaml").is_file();
    if !ctx.explicit_home
        && is_protected_default_home(&ctx.home)
        && !(allow_fresh_default_home && !already_has_config)
    {
        return Err(BnError::invalid(format!(
            "refusing to populate demo inside default notebook {}; pass `--home <DIR>` (e.g. `bn demo --home /tmp/bn-demo`)",
            ctx.home.display()
        )));
    }

    let non_empty = dir_is_non_empty(&ctx.home)?;
    if non_empty {
        if !force {
            return Err(BnError::conflict(format!(
                "{} is not empty; choose a new directory or pass `--force --home <DIR>` on an existing demo notebook",
                ctx.home.display()
            )));
        }
        if !ctx.home_from_cli {
            return Err(BnError::invalid(format!(
                "refusing to overwrite non-empty directory {} with `--force` without an explicit `--home <DIR>` flag (inherited BN_HOME is not sufficient)",
                ctx.home.display()
            )));
        }
        ensure_safe_to_clear(&ctx.home)?;
        clear_dir_contents(&ctx.home)?;
    }

    let mut bridge = demo::create_demo(&ctx.home, ctx.actor.clone())?;
    let item_count = bridge.notebook().snapshot()?.items().len();
    let scope_count = bridge.vault_mut().scopes()?.len();
    let rev = bridge.notebook().version()?;

    if ctx.json {
        render::print_json(&serde_json::json!({
            "home": bridge.notebook().home(),
            "demo": true,
            "items": item_count,
            "scopes": scope_count,
            "rev": rev,
        }))?;
    } else {
        let st = Style::stdout();
        let home_disp = bridge.notebook().home().display();
        println!(
            "{} Created demo notebook at {} ({item_count} items, {scope_count} KB scopes)",
            st.green("✓"),
            home_disp
        );
        let flag = if ctx.explicit_home {
            format!(" --home {}", quote_shell_arg(&home_disp.to_string()))
        } else {
            String::new()
        };
        println!("\n{}", st.bold("Try next:"));
        println!("  bn{flag}             # Focus & upcoming agenda");
        println!("  bn{flag} tree        # Hierarchical outline");
        println!("  bn{flag} cal         # Terminal calendar grid");
        println!("  bn{flag} kb ls       # Knowledge Base docs & sources");
        println!("  bn{flag} tui         # Full interactive TUI");
    }
    Ok(0)
}

pub fn cmd_now(ctx: &Ctx, args: &NowArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let snap = nb.snapshot()?;
    let mut agenda = snap.agenda();

    if let Some(ref under) = args.under {
        let place = snap.place(under)?;
        let allowed: HashSet<String> = snap
            .descendants(&place.id)
            .into_iter()
            .map(|i| i.id.clone())
            .collect();
        filter_agenda_ids(&mut agenda, &allowed);
    }

    if ctx.json {
        let describe_ids = |ids: &[String]| -> Vec<ItemView> {
            ids.iter()
                .filter_map(|id| snap.get(id))
                .map(|i| snap.describe(i))
                .collect()
        };
        let undated_total = agenda.undated.len();
        let undated = if args.all {
            describe_ids(&agenda.undated)
        } else {
            Vec::new()
        };
        render::print_json(&serde_json::json!({
            "focus": describe_ids(&agenda.focus),
            "overdue": describe_ids(&agenda.overdue),
            "today": describe_ids(&agenda.today),
            "this_week": describe_ids(&agenda.this_week),
            "next_week": describe_ids(&agenda.next_week),
            "later": describe_ids(&agenda.later),
            "undated": undated,
            "undated_count": undated_total,
        }))?;
    } else {
        let st = Style::stdout();
        print!(
            "{}",
            render::render_agenda(&snap, &agenda, args.all, ctx.show_ids, &st)
        );
    }
    Ok(0)
}

pub fn cmd_tree(ctx: &Ctx, args: &TreeArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let snap = nb.snapshot()?;
    let root_id = match args.place.as_deref() {
        Some(p) => Some(snap.place(p)?.id.clone()),
        None => None,
    };

    if ctx.json {
        let nodes = if let Some(ref rid) = root_id {
            if let Some(root_item) = snap.get(rid) {
                let children = if args.depth.is_none_or(|limit| limit > 0) {
                    build_tree_json(&snap, Some(rid), args.all, args.depth, 1)
                } else {
                    Vec::new()
                };
                vec![TreeNodeJson {
                    item: snap.describe(root_item),
                    depth: 0,
                    children,
                }]
            } else {
                Vec::new()
            }
        } else {
            build_tree_json(&snap, None, args.all, args.depth, 0)
        };
        render::print_json(&nodes)?;
    } else {
        let st = Style::stdout();
        print!(
            "{}",
            render::render_tree(
                &snap,
                root_id.as_deref(),
                args.all,
                args.depth,
                ctx.show_ids,
                &st
            )
        );
    }
    Ok(0)
}

pub fn cmd_ls(ctx: &Ctx, args: &LsArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let snap = nb.snapshot()?;
    let now_naive = snap.now().naive_local();

    let under = match args.place.as_deref() {
        Some(p) => Some(snap.place(p)?.id.clone()),
        None => None,
    };

    let mut validated_types = Vec::with_capacity(args.types.len());
    for raw_t in &args.types {
        validated_types.push(validate_type_name(snap.config(), raw_t)?);
    }

    let mut states = Vec::new();
    for raw_st in &args.states {
        let parsed = State::parse(raw_st).ok_or_else(|| {
            BnError::invalid(format!(
                "unknown state “{raw_st}”; use open, active, waiting, done, or dropped"
            ))
        })?;
        states.push(parsed);
    }

    let before = match args.before.as_deref() {
        Some(raw) => Some(dates::day(&dates::parse(raw, now_naive)?)?),
        None => None,
    };
    let after = match args.after.as_deref() {
        Some(raw) => Some(dates::day(&dates::parse(raw, now_naive)?)?),
        None => None,
    };

    let filter = Filter {
        under,
        types: validated_types,
        states,
        statuses: args.statuses.clone(),
        tags: args.tags.clone(),
        text: args.text.clone(),
        before,
        after,
        closed: args.all,
        kb_ref: args.kb_ref.clone(),
        focus_only: args.focus,
        blocked_only: args.blocked,
    };

    let items = snap.select(&filter);
    if ctx.json {
        let views: Vec<ItemView> = items.iter().map(|i| snap.describe(i)).collect();
        render::print_json(&views)?;
    } else {
        let st = Style::stdout();
        print!("{}", render::render_list(&snap, &items, ctx.show_ids, &st));
    }
    Ok(0)
}

pub fn cmd_board(ctx: &Ctx, args: &BoardArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let snap = nb.snapshot()?;
    let under_id = match args.place.as_deref() {
        Some(p) => Some(snap.place(p)?.id.clone()),
        None => None,
    };
    let item_type = match args.item_type.as_deref() {
        Some(t) => Some(validate_type_name(snap.config(), t)?),
        None => None,
    };

    let cols = snap.board_for_all(under_id.as_deref(), item_type.as_deref(), args.all);

    if ctx.json {
        let payload: Vec<BoardColumnJson> = cols
            .into_iter()
            .map(|(status, items)| BoardColumnJson {
                status,
                items: items.into_iter().map(|i| snap.describe(i)).collect(),
            })
            .collect();
        render::print_json(&payload)?;
    } else {
        let st = Style::stdout();
        print!("{}", render::render_board(&snap, &cols, ctx.show_ids, &st));
    }
    Ok(0)
}

pub fn cmd_cal(ctx: &Ctx, args: &CalArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let snap = nb.snapshot()?;
    let today = snap.today();

    let (start, end, is_month, entries) = if let Some(weeks) = args.weeks {
        if weeks == 0 || weeks > 52 {
            return Err(BnError::invalid("`--weeks` must be between 1 and 52"));
        }
        let lead = i64::from(today.weekday().num_days_from_sunday());
        let start = today - TimeDelta::days(lead);
        let end = start + TimeDelta::days(i64::from(weeks) * 7 - 1);
        let entries = snap.calendar_range(start, end);
        (start, end, false, entries)
    } else {
        let (year, month) = match args.month.as_deref() {
            Some(raw) => parse_year_month(raw, today.year())?,
            None => (today.year(), today.month()),
        };
        let first = NaiveDate::from_ymd_opt(year, month, 1)
            .ok_or_else(|| BnError::invalid(format!("invalid month {year:04}-{month:02}")))?;
        let last = dates::add_months(first, 1) - TimeDelta::days(1);
        let entries = snap.calendar_month(year, month);
        (first, last, true, entries)
    };

    if ctx.json {
        let mut days: BTreeMap<String, Vec<CalItemJson>> = BTreeMap::new();
        for (date, list) in &entries {
            let key = date.format("%Y-%m-%d").to_string();
            let row: Vec<CalItemJson> = list
                .iter()
                .filter_map(|e| {
                    snap.get(&e.id).map(|item| CalItemJson {
                        entry: e.clone(),
                        item: snap.describe(item),
                    })
                })
                .collect();
            days.insert(key, row);
        }
        render::print_json(&serde_json::json!({
            "start": start.format("%Y-%m-%d").to_string(),
            "end": end.format("%Y-%m-%d").to_string(),
            "days": days,
        }))?;
    } else {
        let st = Style::stdout();
        print!(
            "{}",
            render::render_calendar(&snap, start, end, &entries, is_month, ctx.show_ids, &st)
        );
    }
    Ok(0)
}

pub fn cmd_show(ctx: &Ctx, args: &ShowArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let snap = nb.snapshot()?;
    let item = snap.resolve(&args.reference, true)?;

    let resolved_kb: Option<KbTarget> = if item.kb_ref.is_some() {
        Bridge::open(&ctx.home, ctx.actor.clone())
            .ok()
            .and_then(|mut b| b.resolve_task_ref(item).ok().flatten())
    } else {
        None
    };

    if ctx.json {
        let payload = ShowItemJson {
            item: snap.describe(item),
            kb_target: resolved_kb,
        };
        render::print_json(&payload)?;
    } else {
        let st = Style::stdout();
        print!(
            "{}",
            render::render_item_detail(&snap, item, resolved_kb.as_ref(), &st)
        );
    }
    Ok(0)
}

pub fn cmd_add(ctx: &Ctx, args: &AddArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let line = args.words.join(" ");

    let priority = match args.priority.as_deref() {
        Some(p) => Some(Priority::parse(p)?),
        None => None,
    };

    let overrides = AddParams {
        title: String::new(),
        item_type: args.item_type.clone(),
        parent: args.under.clone(),
        template: args.template.clone(),
        no_template: args.no_template,
        state: None,
        status: args.status.clone(),
        priority,
        focus: if args.focus { Some(true) } else { None },
        due: args.due.clone(),
        start: args.start.clone(),
        end: args.end.clone(),
        repeat: args.repeat.clone(),
        tags: args.tags.clone(),
        color: None,
        kb_ref: args.kb_ref.clone(),
        blocked_by: args.blocked_by.clone(),
        description: args.body.clone(),
        links: Vec::new(),
        order: None,
        extra: BTreeMap::new(),
    };

    let created = nb.capture(&line, Some(overrides))?;
    emit_item_change(&nb, &created, "Added", ctx.json)
}

pub fn cmd_set(ctx: &Ctx, args: &SetArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let mut patch = parse_set_assignments(&args.assignments)?;
    patch.expect_version = args.expect.clone();

    let updated = nb.update(&args.reference, patch)?;
    emit_item_change(&nb, &updated, "Updated", ctx.json)
}

pub fn cmd_done(ctx: &Ctx, args: &DoneArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let updated = nb.finish(
        &args.reference,
        args.note.as_deref(),
        args.on.as_deref(),
        args.drop,
    )?;
    let snap = nb.snapshot()?;
    let verb = if args.drop {
        "Dropped"
    } else if updated.repeat.is_some() && snap.is_live(&updated) {
        "Completed (advanced)"
    } else {
        "Done"
    };
    emit_item_change(&nb, &updated, verb, ctx.json)
}

pub fn cmd_start(ctx: &Ctx, args: &StartArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let updated = nb.start(&args.reference)?;
    emit_item_change(&nb, &updated, "Started", ctx.json)
}

pub fn cmd_focus(ctx: &Ctx, args: &FocusArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let target = if args.off {
        Some(false)
    } else if args.toggle {
        None
    } else {
        Some(true)
    };
    let updated = nb.focus(&args.reference, target)?;
    let verb = if updated.focus {
        "Focused"
    } else {
        "Unfocused"
    };
    emit_item_change(&nb, &updated, verb, ctx.json)
}

pub fn cmd_skip(ctx: &Ctx, args: &SkipArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let updated = nb.skip(&args.reference)?;
    emit_item_change(&nb, &updated, "Skipped", ctx.json)
}

pub fn cmd_mv(ctx: &Ctx, args: &MvArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let updated = nb.mv(&args.reference, Some(&args.dest))?;
    emit_item_change(&nb, &updated, "Moved", ctx.json)
}

pub fn cmd_note(ctx: &Ctx, args: &NoteArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let text = resolve_text_or_stdin(&args.text)?;
    let updated = nb.add_note(&args.reference, &text)?;
    emit_item_change(&nb, &updated, "Logged note on", ctx.json)
}

pub fn cmd_log(ctx: &Ctx, args: &LogArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;

    // Strictly read-only when called with no TEXT (never blocks on piped/non-TTY stdin).
    if args.text.is_empty() {
        let item = nb.get(&args.reference)?;
        if ctx.json {
            render::print_json(&serde_json::json!({
                "id": item.id,
                "title": item.title,
                "notes": item.notes,
            }))?;
        } else {
            let st = Style::stdout();
            if item.notes.is_empty() {
                println!(
                    "{}",
                    st.dim(&format!("No log entries on “{}” [{}].", item.title, item.id))
                );
            } else {
                println!("{}  {}", st.bold(&item.title), st.dim(&format!("[{}]", item.id)));
                for note in &item.notes {
                    let who = if note.by.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", note.by)
                    };
                    let ts = if note.at.get(..16).is_some_and(str::is_ascii)
                        && note.at.as_bytes().get(10) == Some(&b'T')
                    {
                        format!("{} {}", &note.at[..10], &note.at[11..16])
                    } else {
                        note.at.clone()
                    };
                    println!("  {}  {}", st.dim(&format!("{ts}{who}")), note.text);
                }
            }
        }
        return Ok(0);
    }

    let text = resolve_text_or_stdin(&args.text)?;
    let updated = nb.add_note(&args.reference, &text)?;
    emit_item_change(&nb, &updated, "Logged note on", ctx.json)
}

pub fn cmd_attach(ctx: &Ctx, args: &AttachArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let target = args.target.trim();
    let expanded = expand_tilde_path(target);

    let is_local = looks_like_local_path(target)
        || expanded.is_file()
        || !looks_like_url(target);

    let updated = if is_local {
        nb.attach_file(&args.reference, &expanded, args.name.as_deref())?
    } else {
        nb.attach_link(&args.reference, target, args.name.as_deref())?
    };

    emit_item_change(&nb, &updated, "Attached to", ctx.json)
}

pub fn cmd_detach(ctx: &Ctx, args: &DetachArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let updated = nb.detach(&args.reference, &args.target)?;
    emit_item_change(&nb, &updated, "Detached from", ctx.json)
}

pub fn cmd_open(ctx: &Ctx, args: &OpenArgs) -> Result<i32> {
    let mut bridge = Bridge::open(&ctx.home, ctx.actor.clone())?;
    let item = bridge.notebook().get(&args.reference)?;

    let mut kb_entry_path: Option<String> = None;
    let (kind, target_str) = if item.kb_ref.is_some() {
        match bridge.resolve_task_ref(&item)? {
            Some(KbTarget::Entry(entry)) => {
                let path = entry.path().to_string();
                let target = bridge.vault_mut().open_target(&path, false)?;
                kb_entry_path = Some(path);
                match target {
                    OpenTarget::File(p) => ("file", p.display().to_string()),
                    OpenTarget::Url(u) => ("url", u),
                    OpenTarget::Markdown(p) => ("markdown", p.display().to_string()),
                }
            }
            Some(KbTarget::Scope {
                overview: Some(doc),
                ..
            }) => (
                "markdown",
                bridge.vault().abs_path(&doc.path)?.display().to_string(),
            ),
            Some(KbTarget::Scope {
                scope,
                overview: None,
            }) => (
                "dir",
                bridge.vault().kb_dir().join(scope).display().to_string(),
            ),
            None => {
                return Err(BnError::not_found(format!(
                    "“{}” has no resolvable KB entry",
                    item.title
                )));
            }
        }
    } else if let Some(att) = item.attachments.first() {
        match att.kind {
            AttachmentKind::Link => ("url", att.target.clone()),
            AttachmentKind::File => {
                let store = bridge
                    .notebook()
                    .store()
                    .lock()
                    .map_err(|_| BnError::io("notebook store lock was poisoned"))?;
                let p = store.file_path(&item.id, &att.target)?;
                ("file", p.display().to_string())
            }
        }
    } else {
        return Err(BnError::not_found(format!(
            "“{}” has no linked KB entry or attachment to open",
            item.title
        )));
    };

    if ctx.json {
        render::print_json(&serde_json::json!({
            "id": item.id,
            "kind": kind,
            "target": target_str,
        }))?;
    } else {
        render::validate_open_target(&target_str)?;
        let mark_reading = !args.no_mark && !ctx.json;
        if mark_reading {
            if let Some(ref entry_path) = kb_entry_path {
                let _ = bridge.vault_mut().open_target(entry_path, true)?;
            }
        }
        render::open_natively(&target_str)?;
        println!("Opened {target_str}");
    }
    Ok(0)
}

pub fn cmd_edit(ctx: &Ctx, args: &EditArgs) -> Result<i32> {
    if ctx.json {
        return Err(BnError::invalid(
            "`bn edit` launches an interactive editor and cannot be used with --json; use `bn set` instead",
        ));
    }
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let item = nb.get(&args.reference)?;
    let original = nb.as_text(&item.id, args.record)?;

    let suffix = if args.record { ".yaml" } else { ".md" };
    let mut tmp = tempfile::Builder::new()
        .prefix("bn-edit-")
        .suffix(suffix)
        .tempfile()?;
    tmp.write_all(original.as_bytes())?;
    tmp.flush()?;
    let tmp_path = tmp.path().to_path_buf();

    render::spawn_editor(&tmp_path)?;
    let edited = match fs::read_to_string(&tmp_path) {
        Ok(s) => s,
        Err(err) => return Err(render::with_preserved_draft(err.into(), tmp)),
    };
    let updated = match nb.replace_text(&item.id, &original, &edited, args.record) {
        Ok(u) => u,
        Err(err) => return Err(render::with_preserved_draft(err, tmp)),
    };
    emit_item_change(&nb, &updated, "Edited", ctx.json)
}

pub fn cmd_rm(ctx: &Ctx, args: &RmArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let deleted = nb.delete(&args.reference, args.recursive)?;
    let rev = nb.version()?;

    if ctx.json {
        render::print_json(&serde_json::json!({
            "deleted": deleted,
            "count": deleted.len(),
            "rev": rev,
        }))?;
    } else {
        let st = Style::stdout();
        if let Some(first) = deleted.first() {
            let extra = if deleted.len() > 1 {
                format!(" and {} descendant(s)", deleted.len() - 1)
            } else {
                String::new()
            };
            println!(
                "{} Deleted {}: {} [{}]{extra}",
                st.green("✓"),
                first.item_type,
                first.title,
                first.id
            );
        }
    }
    Ok(0)
}

pub fn cmd_history(ctx: &Ctx, args: &HistoryArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    // `-n 0` means ALL commits (`limit: None`).
    let limit = if args.limit == 0 {
        None
    } else {
        Some(args.limit)
    };
    let commits = nb.log_history(args.since.as_deref(), limit, args.reference.as_deref())?;

    if ctx.json {
        let dto: Vec<CommitJson> = commits.iter().map(CommitJson::from).collect();
        render::print_json(&dto)?;
    } else {
        let st = Style::stdout();
        print!("{}", render::render_history(&commits, ctx.show_ids, &st));
    }
    Ok(0)
}

pub fn cmd_undo(ctx: &Ctx, args: &UndoArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let commit = nb.undo(args.rev.as_deref())?;

    let touched_kb = commit.plane == "kb"
        || commit
            .paths
            .keys()
            .any(|p| p == "kb" || p.starts_with("kb/"));
    if touched_kb {
        let actor = ctx.actor.clone().unwrap_or_else(default_actor);
        let mut vault = Vault::open(&ctx.home, actor)?;
        vault.sync_index()?;
    }

    if ctx.json {
        render::print_json(&CommitJson::from(&commit))?;
    } else {
        let st = Style::stdout();
        let short = &commit.rev[..7.min(commit.rev.len())];
        println!("{} {} {}", st.green("✓"), commit.summary, st.dim(short));
    }
    Ok(0)
}

pub fn cmd_restore(ctx: &Ctx, args: &RestoreArgs) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let item = nb.restore(&args.id, args.rev.as_deref())?;
    emit_item_change(&nb, &item, "Restored", ctx.json)
}

pub fn cmd_types(ctx: &Ctx) -> Result<i32> {
    let nb = Notebook::open(&ctx.home, ctx.actor.clone())?;
    let config = nb.config()?;
    let templates = nb.template_names()?;

    if ctx.json {
        render::print_json(&serde_json::json!({
            "default_type": config.default_type,
            "types": config.types,
            "templates": templates,
        }))?;
    } else {
        let st = Style::stdout();
        print!("{}", render::render_types(&config, &templates, &st));
    }
    Ok(0)
}

pub fn cmd_legend(ctx: &Ctx) -> Result<i32> {
    // Load live config, templates, and KB scopes if a notebook exists; otherwise fall back
    // cleanly to DEFAULT_CONFIG so `bn legend` works anywhere.
    let (config, templates, scopes, using_default) = match Bridge::open(&ctx.home, ctx.actor.clone())
    {
        Ok(mut bridge) => {
            let cfg = bridge.notebook().config()?;
            let tpls = bridge.notebook().template_names()?;
            let sc = bridge.vault_mut().scopes().unwrap_or_default();
            (cfg, tpls, sc, false)
        }
        Err(_) => (
            parse_config(DEFAULT_CONFIG)?,
            vec!["opportunity".to_string()],
            Vec::new(),
            true,
        ),
    };

    if ctx.json {
        let states: Vec<_> = State::ALL
            .iter()
            .map(|s| serde_json::json!({ "name": s.as_str(), "mark": s.mark(), "closed": s.is_closed() }))
            .collect();
        let priorities: Vec<_> = Priority::ALL
            .iter()
            .map(|p| serde_json::json!({ "name": p.as_str() }))
            .collect();
        let doc_statuses: Vec<_> = DocStatus::ALL
            .iter()
            .map(|s| serde_json::json!({ "name": s.as_str(), "mark": s.mark(), "live": s.is_live() }))
            .collect();
        let reading_statuses: Vec<_> = ReadingStatus::ALL
            .iter()
            .map(|s| serde_json::json!({ "name": s.as_str(), "mark": s.mark() }))
            .collect();
        let source_kinds: Vec<&str> = SourceKind::ALL.iter().map(|k| k.as_str()).collect();
        render::print_json(&serde_json::json!({
            "using_default_config": using_default,
            "default_type": config.default_type,
            "types": config.types,
            "templates": templates,
            "states": states,
            "priorities": priorities,
            "colors": COLORS,
            "kb": {
                "plain_note_mark": PLAIN_NOTE_MARK,
                "doc_statuses": doc_statuses,
                "reading_statuses": reading_statuses,
                "source_kinds": source_kinds,
                "scopes": scopes,
            },
        }))?;
    } else {
        let st = Style::stdout();
        print!(
            "{}",
            render::render_legend(&config, &templates, &scopes, using_default, &st)
        );
    }
    Ok(0)
}

pub fn cmd_doctor(ctx: &Ctx) -> Result<i32> {
    let mut bridge = Bridge::open(&ctx.home, ctx.actor.clone())?;
    let report = bridge.doctor()?;
    let exit_code = if report.is_clean() { 0 } else { 1 };

    if ctx.json {
        render::print_json(&report)?;
    } else {
        let st = Style::stdout();
        print!("{}", render::render_doctor(&report, &st));
    }
    Ok(exit_code)
}

// ============================================================================
// Helpers
// ============================================================================

fn emit_item_change(nb: &Notebook, item: &Item, verb: &str, json: bool) -> Result<i32> {
    let snap = nb.snapshot()?;
    let rev = nb.version()?;
    if json {
        render::print_json(&ItemChangeJson {
            item: snap.describe(item),
            rev,
        })?;
    } else {
        let st = Style::stdout();
        let when = snap
            .when(item)
            .map(|w| format!("  {}", st.dim(&w)))
            .unwrap_or_default();
        println!(
            "{} {verb} {}: {}{when}  {}",
            st.green("✓"),
            item.item_type,
            st.bold(&item.title),
            st.dim(&format!("[{}]", item.id))
        );
    }
    Ok(0)
}

fn filter_agenda_ids(agenda: &mut Agenda, allowed: &HashSet<String>) {
    agenda.focus.retain(|id| allowed.contains(id));
    agenda.overdue.retain(|id| allowed.contains(id));
    agenda.today.retain(|id| allowed.contains(id));
    agenda.this_week.retain(|id| allowed.contains(id));
    agenda.next_week.retain(|id| allowed.contains(id));
    agenda.later.retain(|id| allowed.contains(id));
    agenda.undated.retain(|id| allowed.contains(id));
}

fn build_tree_json(
    snap: &Snapshot,
    parent: Option<&str>,
    include_closed: bool,
    max_depth: Option<usize>,
    depth: usize,
) -> Vec<TreeNodeJson> {
    let mut out = Vec::new();
    for item in snap.children(parent) {
        if !include_closed && !snap.is_live(item) {
            continue;
        }
        let children = if max_depth.is_none_or(|limit| depth < limit) {
            build_tree_json(snap, Some(&item.id), include_closed, max_depth, depth + 1)
        } else {
            Vec::new()
        };
        out.push(TreeNodeJson {
            item: snap.describe(item),
            depth,
            children,
        });
    }
    out
}

fn validate_type_name(config: &Config, raw: &str) -> Result<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if config.get_type(&lower).is_none() {
        return Err(BnError::invalid(format!(
            "there is no type “{raw}”; use one of {}",
            config.type_names().join(", ")
        )));
    }
    Ok(lower)
}

fn parse_year_month(raw: &str, default_year: i32) -> Result<(i32, u32)> {
    let trimmed = raw.trim();
    if let Some(caps) = MONTH_ARG_RE.captures(trimmed) {
        let y: i32 = caps[1]
            .parse()
            .map_err(|_| BnError::invalid(format!("invalid month “{raw}”; use YYYY-MM")))?;
        let m: u32 = caps[2]
            .parse()
            .map_err(|_| BnError::invalid(format!("invalid month “{raw}”; use YYYY-MM")))?;
        if (1900..=2999).contains(&y) && (1..=12).contains(&m) {
            return Ok((y, m));
        }
    }
    if let Some(m) = dates::month(trimmed) {
        return Ok((default_year, m));
    }
    Err(BnError::invalid(format!(
        "“{raw}” is not a valid month; use YYYY-MM (e.g. 2027-01)"
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssignOp {
    Set,
    Add,
    Sub,
}

fn split_assignment(token: &str) -> Result<(&str, AssignOp, &str)> {
    if let Some(idx) = token.find("+=") {
        let key = token[..idx].trim();
        let val = &token[idx + 2..];
        if !key.is_empty() && !key.contains('=') {
            return Ok((key, AssignOp::Add, val));
        }
    }
    if let Some(idx) = token.find("-=") {
        let key = token[..idx].trim();
        let val = &token[idx + 2..];
        if !key.is_empty() && !key.contains('=') {
            return Ok((key, AssignOp::Sub, val));
        }
    }
    if let Some(idx) = token.find('=') {
        let key = token[..idx].trim();
        let val = &token[idx + 1..];
        if !key.is_empty() {
            return Ok((key, AssignOp::Set, val));
        }
    }
    Err(BnError::invalid(format!(
        "“{token}” should be key=value, key+=value, or key-=value"
    )))
}

/// Parse `bn set` assignments into an [`UpdatePatch`], wiring relative date shifts
/// (`due+=3d`, `start-=1w`, `end+=2d`, `when+=1d`) so they evaluate atomically under lock.
pub fn parse_set_assignments(assignments: &[String]) -> Result<UpdatePatch> {
    let mut patch = UpdatePatch::default();

    for raw in assignments {
        let (key_raw, op, val_raw) = split_assignment(raw)?;
        let val = val_raw.trim();

        // Extra fields: `x.<key>=<val>` / `x.<key>=`
        if let Some(extra_key) = key_raw
            .strip_prefix("x.")
            .or_else(|| key_raw.strip_prefix("X."))
        {
            if op != AssignOp::Set {
                return Err(BnError::invalid(format!(
                    "`{key_raw}` only supports `=`"
                )));
            }
            let ek = extra_key.trim();
            if ek.is_empty() {
                return Err(BnError::invalid("extra field name after `x.` cannot be empty"));
            }
            if val.is_empty() {
                patch.extra_remove.push(ek.to_string());
            } else {
                patch
                    .extra_set
                    .insert(ek.to_string(), parse_extra_value(val));
            }
            continue;
        }

        let key = key_raw.to_ascii_lowercase();
        match (key.as_str(), op) {
            ("title", AssignOp::Set) => {
                patch.title = Some(val.to_string());
            }
            ("type", AssignOp::Set) => {
                patch.item_type = Some(val.to_string());
            }
            ("parent" | "under", AssignOp::Set) => {
                if val.is_empty()
                    || val == "/"
                    || val.eq_ignore_ascii_case("root")
                    || val.eq_ignore_ascii_case("none")
                {
                    patch.parent = PatchField::Clear;
                } else {
                    patch.parent = PatchField::Set(val.to_string());
                }
            }
            ("status", AssignOp::Set) => {
                patch.status = if val.is_empty() {
                    PatchField::Clear
                } else {
                    PatchField::Set(val.to_string())
                };
            }
            ("state", AssignOp::Set) => {
                let st = State::parse(val).ok_or_else(|| {
                    BnError::invalid(format!(
                        "unknown state “{val}”; use open, active, waiting, done, or dropped"
                    ))
                })?;
                patch.state = Some(st);
            }
            ("priority", AssignOp::Set) => {
                patch.priority = Some(Priority::parse(val)?);
            }
            ("focus", AssignOp::Set) => {
                patch.focus = Some(clean_flag(val)?);
            }
            ("when", AssignOp::Set) => {
                patch.when = Some(val.to_string());
                patch.when_shift = None;
            }
            ("when", AssignOp::Add | AssignOp::Sub) => {
                let delta = normalize_shift_delta(val, op)?;
                patch.when_shift = Some(combine_shift_deltas(patch.when_shift.as_deref(), &delta)?);
            }
            ("due", AssignOp::Set) => {
                patch.due = if val.is_empty() {
                    PatchField::Clear
                } else {
                    PatchField::Set(val.to_string())
                };
                patch.due_shift = None;
            }
            ("due", AssignOp::Add | AssignOp::Sub) => {
                let delta = normalize_shift_delta(val, op)?;
                patch.due_shift = Some(combine_shift_deltas(patch.due_shift.as_deref(), &delta)?);
            }
            ("start", AssignOp::Set) => {
                patch.start = if val.is_empty() {
                    PatchField::Clear
                } else {
                    PatchField::Set(val.to_string())
                };
                patch.start_shift = None;
            }
            ("start", AssignOp::Add | AssignOp::Sub) => {
                let delta = normalize_shift_delta(val, op)?;
                patch.start_shift =
                    Some(combine_shift_deltas(patch.start_shift.as_deref(), &delta)?);
            }
            ("end", AssignOp::Set) => {
                patch.end = if val.is_empty() {
                    PatchField::Clear
                } else {
                    PatchField::Set(val.to_string())
                };
                patch.end_shift = None;
            }
            ("end", AssignOp::Add | AssignOp::Sub) => {
                let delta = normalize_shift_delta(val, op)?;
                patch.end_shift = Some(combine_shift_deltas(patch.end_shift.as_deref(), &delta)?);
            }
            ("repeat", AssignOp::Set) => {
                patch.repeat = if val.is_empty() {
                    PatchField::Clear
                } else {
                    PatchField::Set(val.to_string())
                };
            }
            ("color" | "colour", AssignOp::Set) => {
                patch.color = if val.is_empty() {
                    PatchField::Clear
                } else {
                    PatchField::Set(val.to_string())
                };
            }
            ("ref" | "kb_ref", AssignOp::Set) => {
                patch.kb_ref = if val.is_empty() {
                    PatchField::Clear
                } else {
                    PatchField::Set(val.to_string())
                };
            }
            ("body" | "description", AssignOp::Set) => {
                patch.description = if val.is_empty() {
                    PatchField::Clear
                } else {
                    PatchField::Set(val_raw.to_string())
                };
            }
            ("order", AssignOp::Set) => {
                if val.is_empty() {
                    patch.order = PatchField::Clear;
                } else {
                    let num: f64 = val.parse().map_err(|_| {
                        BnError::invalid(format!("order “{val}” must be a number"))
                    })?;
                    patch.order = PatchField::Set(num);
                }
            }
            ("tags" | "tag", AssignOp::Set) => {
                patch.tags = Some(clean_tags_str(val));
            }
            ("tags" | "tag", AssignOp::Add) => {
                patch.add_tags.extend(clean_tags_str(val));
            }
            ("tags" | "tag", AssignOp::Sub) => {
                patch.remove_tags.extend(clean_tags_str(val));
            }
            ("blocked_by", AssignOp::Set) => {
                let list: Vec<String> = val
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                patch.blocked_by = Some(list);
            }
            ("blocked_by", AssignOp::Add) => {
                for tok in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    patch.add_blocked_by.push(tok.to_string());
                }
            }
            ("blocked_by", AssignOp::Sub) => {
                for tok in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    patch.remove_blocked_by.push(tok.to_string());
                }
            }
            (other, _) => {
                return Err(BnError::invalid(format!(
                    "unsupported assignment `{other}` (use title, type, parent, status, state, priority, focus, when, due, start, end, repeat, color, ref, body, order, tags, blocked_by, or x.<key>)"
                )));
            }
        }
    }

    Ok(patch)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShiftUnitKind {
    Days,
    Months,
}

fn parse_shift_parts(offset_str: &str, op_sign: i32) -> Result<(i32, ShiftUnitKind, &'static str)> {
    let caps = SHIFT_RE.captures(offset_str.trim()).ok_or_else(|| {
        BnError::invalid(format!(
            "date shift “{offset_str}” should look like 3d, 1w, 2m, or 1y"
        ))
    })?;
    let explicit_sign = if &caps[1] == "-" { -1 } else { 1 };
    let amount: i32 = caps[2]
        .parse()
        .map_err(|_| BnError::invalid(format!("invalid shift amount in “{offset_str}”")))?;
    let unit = caps[3].to_ascii_lowercase();
    let signed = op_sign * explicit_sign * amount;
    match unit.as_str() {
        "d" | "day" | "days" => Ok((signed, ShiftUnitKind::Days, "d")),
        "w" | "week" | "weeks" => Ok((signed, ShiftUnitKind::Days, "w")),
        "m" | "month" | "months" => Ok((signed, ShiftUnitKind::Months, "m")),
        "y" | "year" | "years" => Ok((signed, ShiftUnitKind::Months, "y")),
        _ => Err(BnError::invalid(format!(
            "unknown shift unit in “{offset_str}”"
        ))),
    }
}

fn normalize_shift_delta(offset_str: &str, op: AssignOp) -> Result<String> {
    let op_sign = if op == AssignOp::Sub { -1 } else { 1 };
    let (signed, _, canon_unit) = parse_shift_parts(offset_str, op_sign)?;
    let prefix = if signed < 0 { "-" } else { "+" };
    Ok(format!("{prefix}{}{canon_unit}", signed.unsigned_abs()))
}

fn combine_shift_deltas(existing: Option<&str>, next: &str) -> Result<String> {
    let Some(prev) = existing else {
        return Ok(next.to_string());
    };
    let (p_val, p_kind, p_unit) = parse_shift_parts(prev, 1)?;
    let (n_val, n_kind, n_unit) = parse_shift_parts(next, 1)?;
    if p_kind != n_kind {
        return Err(BnError::invalid(format!(
            "cannot combine shifts “{prev}” and “{next}” with different unit families in one command"
        )));
    }
    match p_kind {
        ShiftUnitKind::Days => {
            let p_days = if p_unit == "w" { p_val * 7 } else { p_val };
            let n_days = if n_unit == "w" { n_val * 7 } else { n_val };
            let total = p_days + n_days;
            let prefix = if total < 0 { "-" } else { "+" };
            Ok(format!("{prefix}{}d", total.unsigned_abs()))
        }
        ShiftUnitKind::Months => {
            let p_months = if p_unit == "y" { p_val * 12 } else { p_val };
            let n_months = if n_unit == "y" { n_val * 12 } else { n_val };
            let total = p_months + n_months;
            let prefix = if total < 0 { "-" } else { "+" };
            Ok(format!("{prefix}{}m", total.unsigned_abs()))
        }
    }
}

/// Shift an existing stored date (or `today` if unset) by an offset like `3d`, `1w`, `2m`, `1y`.
pub fn shift_date(
    current: Option<&str>,
    offset_str: &str,
    sign: i32,
    today: NaiveDate,
) -> Result<String> {
    let op = if sign < 0 { AssignOp::Sub } else { AssignOp::Add };
    let delta = normalize_shift_delta(offset_str, op)?;
    dates::shift(current, &delta, today)
}

fn parse_extra_value(val: &str) -> serde_json::Value {
    match val {
        "true" => serde_json::Value::Bool(true),
        "false" => serde_json::Value::Bool(false),
        _ => {
            if let Ok(i) = val.parse::<i64>() {
                serde_json::Value::Number(i.into())
            } else if let Ok(f) = val.parse::<f64>() {
                if let Some(n) = serde_json::Number::from_f64(f) {
                    return serde_json::Value::Number(n);
                }
                serde_json::Value::String(val.to_string())
            } else {
                serde_json::Value::String(val.to_string())
            }
        }
    }
}

fn resolve_text_or_stdin(words: &[String]) -> Result<String> {
    if words.len() == 1 && words[0] == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| BnError::io(format!("failed reading stdin: {e}")))?;
        Ok(buf)
    } else {
        Ok(words.join(" "))
    }
}

fn looks_like_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.contains("://") {
        return true;
    }
    if s.contains('\\') || s.chars().any(char::is_whitespace) {
        return false;
    }
    let (host_port, has_slash) = match s.split_once('/') {
        Some((h, _)) => (h, true),
        None => (s, false),
    };
    let host = match host_port.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host_port,
    };
    if host.is_empty() || !host.contains('.') || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2
        || !labels.iter().all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
    {
        return false;
    }
    let tld = labels.last().unwrap().to_ascii_lowercase();
    const WEB_TLDS: &[&str] = &[
        "com", "org", "net", "edu", "gov", "mil", "int", "io", "dev", "app", "ai", "co", "me",
        "us", "uk", "ca", "de", "fr", "jp", "au", "nl", "ch", "se", "no", "fi", "dk", "es", "it",
        "eu", "info", "biz", "xyz", "tech", "cloud", "site", "online", "page", "link", "news",
        "blog", "wiki", "gg", "fm", "tv", "so", "vc", "ac", "science", "research",
    ];
    if WEB_TLDS.contains(&tld.as_str()) {
        return true;
    }
    if has_slash && tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return true;
    }
    false
}

fn dir_is_non_empty(path: &Path) -> Result<bool> {
    if !path.is_dir() {
        return Ok(false);
    }
    Ok(fs::read_dir(path)?.next().is_some())
}

fn looks_like_local_path(s: &str) -> bool {
    s.starts_with('/') || s.starts_with("~/") || s.starts_with("./") || s.starts_with("../")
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

fn is_protected_default_home(path: &Path) -> bool {
    let Some(user_home) = dirs::home_dir() else {
        return false;
    };
    path == user_home.join(".bn") || path == user_home.join(".bn2")
}

fn ensure_safe_to_clear(path: &Path) -> Result<()> {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });
    if canonical == Path::new("/") {
        return Err(BnError::invalid("refusing to clear filesystem root"));
    }
    if let Some(user_home) = dirs::home_dir() {
        let canon_home = fs::canonicalize(&user_home).unwrap_or(user_home);
        if canonical == canon_home {
            return Err(BnError::invalid("refusing to clear user home directory"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let canon_cwd = fs::canonicalize(&cwd).unwrap_or(cwd);
        if canonical == canon_cwd {
            return Err(BnError::invalid(
                "refusing to clear the current working directory with --force",
            ));
        }
    }
    if canonical.is_dir() {
        let has_entries = fs::read_dir(&canonical)?.next().is_some();
        let is_demo = canonical.join(demo::DEMO_MARKER).is_file();
        if has_entries && !is_demo {
            return Err(BnError::invalid(format!(
                "refusing to clear non-empty directory {} with `--force`: missing `{}` marker (only existing demo notebooks may be overwritten)",
                canonical.display(),
                demo::DEMO_MARKER
            )));
        }
    }
    Ok(())
}

fn clear_dir_contents(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&p)?;
        } else {
            fs::remove_file(&p)?;
        }
    }
    Ok(())
}

fn quote_shell_arg(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.' | '~'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_ctx(dir: &Path) -> Ctx {
        Ctx {
            home: dir.to_path_buf(),
            explicit_home: true,
            home_from_cli: true,
            actor: Some("tester".into()),
            json: false,
            show_ids: false,
        }
    }

    #[test]
    fn shift_date_handles_days_weeks_months_and_times() {
        let today = NaiveDate::from_ymd_opt(2026, 6, 10).unwrap();
        assert_eq!(shift_date(None, "3d", 1, today).unwrap(), "2026-06-13");
        assert_eq!(
            shift_date(Some("2026-06-15"), "1w", -1, today).unwrap(),
            "2026-06-08"
        );
        assert_eq!(
            shift_date(Some("2026-06-15T14:30"), "2d", 1, today).unwrap(),
            "2026-06-17T14:30"
        );
        assert_eq!(
            shift_date(Some("2026-01-31"), "1m", 1, today).unwrap(),
            "2026-02-28"
        );
    }

    #[test]
    fn parse_set_assignments_supports_clear_shift_tags_and_extra() {
        let patch = parse_set_assignments(&[
            "due+=3d".into(),
            "start-=1w".into(),
            "end+=2d".into(),
            "tags+=review".into(),
            "tags-=draft".into(),
            "focus=yes".into(),
            "ref=scify/legibility".into(),
            "x.estimate=4".into(),
            "repeat=".into(),
        ])
        .unwrap();

        assert_eq!(patch.due, PatchField::Keep);
        assert_eq!(patch.due_shift.as_deref(), Some("+3d"));
        assert_eq!(patch.start_shift.as_deref(), Some("-1w"));
        assert_eq!(patch.end_shift.as_deref(), Some("+2d"));
        assert_eq!(patch.add_tags, vec!["review"]);
        assert_eq!(patch.remove_tags, vec!["draft"]);
        assert_eq!(patch.focus, Some(true));
        assert_eq!(patch.kb_ref, PatchField::Set("scify/legibility".into()));
        assert_eq!(patch.repeat, PatchField::Clear);
        assert_eq!(
            patch.extra_set.get("estimate"),
            Some(&serde_json::json!(4))
        );

        // Explicit date followed by shift preserves both so apply_update_patch applies in order.
        let combo = parse_set_assignments(&["due=2027-01-10".into(), "due+=3d".into()]).unwrap();
        assert_eq!(combo.due, PatchField::Set("2027-01-10".into()));
        assert_eq!(combo.due_shift.as_deref(), Some("+3d"));

        // Shift followed by explicit date clears the earlier shift so explicit wins.
        let override_patch =
            parse_set_assignments(&["due+=3d".into(), "due=2027-01-10".into()]).unwrap();
        assert_eq!(override_patch.due, PatchField::Set("2027-01-10".into()));
        assert_eq!(override_patch.due_shift, None);

        // Multiple shifts on the same field combine cleanly.
        let stacked = parse_set_assignments(&["due+=1w".into(), "due-=2d".into()]).unwrap();
        assert_eq!(stacked.due_shift.as_deref(), Some("+5d"));
    }

    #[test]
    fn looks_like_url_distinguishes_urls_from_relative_paths() {
        assert!(looks_like_url("https://example.com/a.pdf"));
        assert!(looks_like_url("http://localhost:8080/doc"));
        assert!(looks_like_url("example.com"));
        assert!(looks_like_url("arxiv.org/abs/2503.14159"));
        assert!(looks_like_url("docs.rs/clap"));

        assert!(!looks_like_url("docs/typo.pdf"));
        assert!(!looks_like_url("subdir/nested/file.txt"));
        assert!(!looks_like_url("typo.pdf"));
        assert!(!looks_like_url("notes.md"));
        assert!(!looks_like_url("./example.com"));
    }

    #[test]
    fn plane1_commands_end_to_end_in_tempdir() {
        let tmp = TempDir::new().unwrap();
        let ctx = make_ctx(tmp.path());

        assert_eq!(cmd_init(&ctx, &InitArgs { demo: false }).unwrap(), 0);
        assert_eq!(
            cmd_add(
                &ctx,
                &AddArgs {
                    words: vec!["Ship".into(), "release".into(), "tomorrow".into(), "#ops".into()],
                    under: None,
                    item_type: None,
                    due: None,
                    start: None,
                    end: None,
                    repeat: None,
                    status: None,
                    priority: Some("high".into()),
                    focus: true,
                    tags: vec![],
                    kb_ref: None,
                    blocked_by: vec![],
                    template: None,
                    no_template: false,
                    body: Some("Check changelog".into()),
                }
            )
            .unwrap(),
            0
        );

        let nb = Notebook::open(tmp.path(), Some("tester".into())).unwrap();
        let item = nb.get("Ship release").unwrap();
        assert!(item.focus);
        assert_eq!(item.priority, Priority::High);

        // Read-only log works cleanly without touching stdin
        assert_eq!(
            cmd_log(
                &ctx,
                &LogArgs {
                    reference: item.id.clone(),
                    text: vec![],
                }
            )
            .unwrap(),
            0
        );
        // Append note via log
        assert_eq!(
            cmd_log(
                &ctx,
                &LogArgs {
                    reference: item.id.clone(),
                    text: vec!["Build".into(), "green".into()],
                }
            )
            .unwrap(),
            0
        );
        assert_eq!(nb.get(&item.id).unwrap().notes.len(), 1);

        // History with limit 0 returns all commits
        assert_eq!(
            cmd_history(
                &ctx,
                &HistoryArgs {
                    reference: None,
                    limit: 0,
                    since: None,
                }
            )
            .unwrap(),
            0
        );

        // Doctor returns 0 when clean
        assert_eq!(cmd_doctor(&ctx).unwrap(), 0);
    }
}
