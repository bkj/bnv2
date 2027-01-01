//! Command-line interface for `bn` v2: Plane 1 (Tasks) + Plane 2 (`bn kb`) + TUI (`bn tui`).

pub mod kb_cmd;
pub mod render;
pub mod tasks_cmd;

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::cli::tasks_cmd::Ctx;
use crate::error::{BnError, Result};
use crate::tasks::store::default_home;

const TOP_AFTER_HELP: &str = "\
Quick start:
  bn                                  Focus & upcoming agenda (default)
  bn init                             Initialize a new notebook
  bn demo --home /tmp/bn-demo         Create a realistic demo notebook
  bn add \"Draft proposal fri @acme #writing !high *\"
  bn tree                             Hierarchical outline of areas, projects, tasks
  bn board                            Multi-column Kanban board
  bn cal                              Terminal calendar grid + schedule
  bn done <ref> -m \"Sent to Dana\"     Complete item (or advance repeating item)
  bn set <ref> due+=3d tags+=urgent   Update or clear fields (e.g. due=)
  bn kb add https://arxiv.org/abs/2503.14159 -t scify/legibility
  bn kb context scify/legibility      Full Markdown/JSON briefing for humans & agents
  bn legend                           Single-page reference of all states, types, glyphs, and colors
  bn tui                              Launch interactive full-screen TUI

Agents & scripts:
  Pass --json on any command for machine-readable output. On error, --json emits
  {\"error\": \"...\", \"candidates\": [...]} with exit code 1 (2 for CLI usage errors).
  Set BN_HOME to target a notebook directory, or BN_ACTOR to sign git commits.";

#[derive(Parser, Debug)]
#[command(
    name = "bn",
    version,
    about = "Hierarchical task manager and plain-text knowledge base — CLI-first, agent-ready, A+++ TUI.",
    after_help = TOP_AFTER_HELP,
    propagate_version = true
)]
pub struct Cli {
    /// Notebook directory (default: $BN_HOME or ~/.bn2)
    #[arg(long, global = true, value_name = "PATH")]
    pub home: Option<PathBuf>,

    /// Actor name recorded in git commits (default: $BN_ACTOR, "claude" under CLAUDECODE, else OS user)
    #[arg(long = "as", global = true, value_name = "NAME")]
    pub actor: Option<String>,

    /// Machine-readable JSON output for agents and scripts
    #[arg(long, global = true)]
    pub json: bool,

    /// Show item IDs in human-readable CLI views (always included in --json)
    #[arg(long, global = true)]
    pub ids: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    // --- Plane 1: Tasks ---
    /// Initialize a new notebook (optionally with --demo data)
    Init(tasks_cmd::InitArgs),
    /// Create a realistic two-plane demo notebook
    Demo(tasks_cmd::DemoArgs),
    /// Show focus items and upcoming agenda (default when run with no subcommand)
    Now(tasks_cmd::NowArgs),
    /// Display hierarchical outline tree with box-drawing guides
    Tree(tasks_cmd::TreeArgs),
    /// Flat filtered list of items
    Ls(tasks_cmd::LsArgs),
    /// Multi-column terminal Kanban board
    Board(tasks_cmd::BoardArgs),
    /// Terminal calendar grid and chronological schedule
    Cal(tasks_cmd::CalArgs),
    /// Full item details including KB link, blockers, attachments, and log
    Show(tasks_cmd::ShowArgs),
    /// Quick-capture a new item (supports @place, #tag, !high, *, /type, [[kb-ref]], dates)
    Add(tasks_cmd::AddArgs),
    /// Set, shift, append, or clear fields on an item (key=val, key+=val, key-=val)
    Set(tasks_cmd::SetArgs),
    /// Mark an item done (or archived with --drop / --archive), advancing repeating items
    Done(tasks_cmd::DoneArgs),
    /// Mark an item active and focused
    Start(tasks_cmd::StartArgs),
    /// Star/focus an item (--off to unstar, --toggle to flip)
    Focus(tasks_cmd::FocusArgs),
    /// Skip the current occurrence of a repeating item
    Skip(tasks_cmd::SkipArgs),
    /// Move an item under a new parent (or "/", "root", "none" for top-level)
    Mv(tasks_cmd::MvArgs),
    /// Append a timestamped log note to an item
    Note(tasks_cmd::NoteArgs),
    /// Show an item's log (read-only if no TEXT), or append TEXT (pass "-" for stdin)
    Log(tasks_cmd::LogArgs),
    /// Attach a local file or HTTP(S) link to an item
    Attach(tasks_cmd::AttachArgs),
    /// Remove an attachment by id, title, target, or 1-based index
    Detach(tasks_cmd::DetachArgs),
    /// Open an item's linked KB entry or first attachment natively
    Open(tasks_cmd::OpenArgs),
    /// Edit an item's description (or full YAML with --record) in $VISUAL/$EDITOR
    Edit(tasks_cmd::EditArgs),
    /// Delete an item (exact match required; pass -r for containers with children)
    Rm(tasks_cmd::RmArgs),
    /// Show git audit log across Plane 1 and Plane 2 (-n 0 for all commits)
    History(tasks_cmd::HistoryArgs),
    /// Undo the latest Plane 1 commit (skips KB commits unless explicit REV is given)
    Undo(tasks_cmd::UndoArgs),
    /// Restore a deleted or historical item from git history
    Restore(tasks_cmd::RestoreArgs),
    /// List configured item types, statuses, marks, and templates
    Types,
    /// Single-page reference of all states, types, glyphs, and colors across Tasks & KB (from config)
    Legend,
    /// Run health checks across Plane 1, Plane 2, and cross-plane links
    Doctor,

    // --- TUI ---
    /// Launch the interactive terminal user interface
    Tui,

    // --- Plane 2: Knowledge Base ---
    /// Knowledge Base commands (sources, Markdown notes, FTS5 search, context briefings)
    Kb(kb_cmd::KbArgs),
}

/// Entry point invoked by `main.rs` using `std::env::args_os()`.
pub fn run() -> i32 {
    run_with_args(std::env::args_os())
}

/// Parse CLI arguments, hoisting global flags (`--json`, `--home`, `--as`) ahead of subcommands
/// so hyphenated positional tokens (e.g. `bn kb tag ortiz -scify --json`) never swallow them.
pub fn parse_cli<I, T>(args: I) -> std::result::Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let raw: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if raw.is_empty() {
        return Cli::try_parse_from(&raw);
    }
    let mut hoisted: Vec<OsString> = Vec::with_capacity(raw.len());
    let mut rest: Vec<OsString> = Vec::with_capacity(raw.len());
    hoisted.push(raw[0].clone());

    let mut i = 1;
    let mut after_double_dash = false;
    while i < raw.len() {
        let arg = &raw[i];
        if after_double_dash {
            rest.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            rest.push(arg.clone());
            i += 1;
            continue;
        }
        let s = arg.to_string_lossy();
        if s == "--json" || s == "--ids" {
            hoisted.push(arg.clone());
            i += 1;
        } else if s.starts_with("--home=") || s.starts_with("--as=") {
            hoisted.push(arg.clone());
            i += 1;
        } else if (s == "--home" || s == "--as") && i + 1 < raw.len() {
            hoisted.push(arg.clone());
            hoisted.push(raw[i + 1].clone());
            i += 2;
        } else {
            rest.push(arg.clone());
            i += 1;
        }
    }
    hoisted.extend(rest);
    Cli::try_parse_from(&hoisted)
}

/// Parse `args`, execute the requested command, and return the process exit code.
pub fn run_with_args<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let raw_args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let wants_json = raw_args.iter().any(|a| a == "--json");

    let cli = match parse_cli(&raw_args) {
        Ok(c) => c,
        Err(err) => {
            if !err.use_stderr() {
                let _ = err.print();
                return 0;
            }
            if wants_json {
                let bn_err = BnError::invalid(err.to_string().trim().to_string());
                println!("{}", render::format_error_json(&bn_err));
            } else {
                let _ = err.print();
            }
            return err.exit_code();
        }
    };

    let json = cli.json;
    match execute(cli) {
        Ok(code) => code,
        Err(err) => {
            render::print_error(&err, json);
            1
        }
    }
}

/// Execute a parsed [`Cli`] command and return the exit code (`0` on success, `1` for non-clean `doctor`).
pub fn execute(cli: Cli) -> Result<i32> {
    let env_home_set = std::env::var_os("BN_HOME").is_some_and(|v| !v.is_empty());
    let home_from_cli = cli.home.is_some();
    let explicit_home = home_from_cli || env_home_set;
    let home = match cli.home {
        Some(p) => expand_tilde_path(p),
        None => default_home(),
    };

    let ctx = Ctx {
        home,
        explicit_home,
        home_from_cli,
        actor: cli.actor,
        json: cli.json,
        show_ids: cli.ids,
    };

    match cli.command {
        None => tasks_cmd::cmd_now(&ctx, &tasks_cmd::NowArgs::default()),
        Some(Command::Init(a)) => tasks_cmd::cmd_init(&ctx, &a),
        Some(Command::Demo(a)) => tasks_cmd::cmd_demo(&ctx, &a),
        Some(Command::Now(a)) => tasks_cmd::cmd_now(&ctx, &a),
        Some(Command::Tree(a)) => tasks_cmd::cmd_tree(&ctx, &a),
        Some(Command::Ls(a)) => tasks_cmd::cmd_ls(&ctx, &a),
        Some(Command::Board(a)) => tasks_cmd::cmd_board(&ctx, &a),
        Some(Command::Cal(a)) => tasks_cmd::cmd_cal(&ctx, &a),
        Some(Command::Show(a)) => tasks_cmd::cmd_show(&ctx, &a),
        Some(Command::Add(a)) => tasks_cmd::cmd_add(&ctx, &a),
        Some(Command::Set(a)) => tasks_cmd::cmd_set(&ctx, &a),
        Some(Command::Done(a)) => tasks_cmd::cmd_done(&ctx, &a),
        Some(Command::Start(a)) => tasks_cmd::cmd_start(&ctx, &a),
        Some(Command::Focus(a)) => tasks_cmd::cmd_focus(&ctx, &a),
        Some(Command::Skip(a)) => tasks_cmd::cmd_skip(&ctx, &a),
        Some(Command::Mv(a)) => tasks_cmd::cmd_mv(&ctx, &a),
        Some(Command::Note(a)) => tasks_cmd::cmd_note(&ctx, &a),
        Some(Command::Log(a)) => tasks_cmd::cmd_log(&ctx, &a),
        Some(Command::Attach(a)) => tasks_cmd::cmd_attach(&ctx, &a),
        Some(Command::Detach(a)) => tasks_cmd::cmd_detach(&ctx, &a),
        Some(Command::Open(a)) => tasks_cmd::cmd_open(&ctx, &a),
        Some(Command::Edit(a)) => tasks_cmd::cmd_edit(&ctx, &a),
        Some(Command::Rm(a)) => tasks_cmd::cmd_rm(&ctx, &a),
        Some(Command::History(a)) => tasks_cmd::cmd_history(&ctx, &a),
        Some(Command::Undo(a)) => tasks_cmd::cmd_undo(&ctx, &a),
        Some(Command::Restore(a)) => tasks_cmd::cmd_restore(&ctx, &a),
        Some(Command::Types) => tasks_cmd::cmd_types(&ctx),
        Some(Command::Legend) => tasks_cmd::cmd_legend(&ctx),
        Some(Command::Doctor) => tasks_cmd::cmd_doctor(&ctx),
        Some(Command::Tui) => {
            if ctx.json {
                return Err(BnError::invalid(
                    "`bn tui` is interactive and cannot be run with --json",
                ));
            }
            crate::tui::run_tui(ctx.home, ctx.actor)?;
            Ok(0)
        }
        Some(Command::Kb(a)) => kb_cmd::run(&ctx, &a),
    }
}

fn expand_tilde_path(path: PathBuf) -> PathBuf {
    if let Some(s) = path.to_str() {
        if s == "~" {
            return dirs::home_dir().unwrap_or(path);
        }
        if let Some(rest) = s.strip_prefix("~/") {
            if let Some(home) = dirs::home_dir() {
                return home.join(rest);
            }
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn global_flags_work_before_and_after_subcommand() {
        let c1 = Cli::try_parse_from(["bn", "--json", "--as", "bot", "ls", "--focus"]).unwrap();
        assert!(c1.json);
        assert_eq!(c1.actor.as_deref(), Some("bot"));
        assert!(matches!(c1.command, Some(Command::Ls(_))));

        let c2 = Cli::try_parse_from(["bn", "kb", "ls", "--active", "--json", "--home", "/tmp/x"])
            .unwrap();
        assert!(c2.json);
        assert_eq!(c2.home, Some(PathBuf::from("/tmp/x")));
        assert!(matches!(c2.command, Some(Command::Kb(_))));
    }

    #[test]
    fn no_subcommand_parses_to_none_for_default_now() {
        let cli = Cli::try_parse_from(["bn", "--json"]).unwrap();
        assert!(cli.json);
        assert!(cli.command.is_none());
    }

    #[test]
    fn kb_tag_accepts_hyphenated_removal_tokens_and_json() {
        let cli = parse_cli([
            "bn",
            "kb",
            "tag",
            "ortiz",
            "+ml/submodular",
            "-scify",
            "-#old",
            "--json",
        ])
        .unwrap();
        assert!(cli.json);
        match cli.command {
            Some(Command::Kb(kb_args)) => match kb_args.command {
                kb_cmd::KbCommand::Tag(t) => {
                    assert_eq!(t.reference, "ortiz");
                    assert_eq!(t.tokens, vec!["+ml/submodular", "-scify", "-#old"]);
                }
                other => panic!("expected Tag, got {other:?}"),
            },
            other => panic!("expected Kb, got {other:?}"),
        }
    }

    #[test]
    fn run_with_args_full_lifecycle_in_tempdir() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().to_str().unwrap();

        assert_eq!(run_with_args(["bn", "--home", home, "demo", "--json"]), 0);
        assert_eq!(run_with_args(["bn", "--home", home, "--json"]), 0);
        assert_eq!(run_with_args(["bn", "--home", home, "tree", "--json"]), 0);
        assert_eq!(run_with_args(["bn", "--home", home, "board", "--json"]), 0);
        assert_eq!(run_with_args(["bn", "--home", home, "cal", "--json"]), 0);
        assert_eq!(run_with_args(["bn", "--home", home, "types", "--json"]), 0);
        assert_eq!(run_with_args(["bn", "--home", home, "doctor", "--json"]), 0);
        assert_eq!(
            run_with_args(["bn", "--home", home, "kb", "ls", "--scopes", "--json"]),
            0
        );
        assert_eq!(
            run_with_args([
                "bn",
                "--home",
                home,
                "kb",
                "context",
                "scify/legibility",
                "--json"
            ]),
            0
        );

        // Missing item returns exit code 1 cleanly
        assert_eq!(
            run_with_args(["bn", "--home", home, "show", "nonexistent-xyz", "--json"]),
            1
        );
    }
}
