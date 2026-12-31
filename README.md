# `bn` v2 — Tasks + Knowledge Base in Plain Text

`bn` v2 is a fast, local-first **hierarchical task manager** and **plain-text research knowledge base** built in Rust (`ratatui` + `clap` + SQLite FTS5 + git).

It follows a **Two-Plane + Thin Bridge** design:
- **Plane 1 (Tasks — `items/*.yaml`):** Pure execution state — areas, projects, milestones, events, tasks, focus, dates, repeats, dependencies (`blocked_by`), logs, and optional `ref:` pointers into the KB.
- **Plane 2 (Knowledge Base — `kb/**/*.md`):** Plain Markdown notes, active work documents (`planned` / `active` / `pending` / `done` / `parked`), and first-class external **Sources** (arXiv papers, DOIs, PDFs, web articles, tweets, local files) indexed with SQLite FTS5, wikilinks (`[[...]]`), backlinks, and cached full-text extraction.
- **Thin Bridge:** Live bidirectional linking without duplicating state — spawn Plane 1 tasks from any KB doc/source with automatic nearest-scope parent placement, see live open tasks right inside KB previews, keep links in sync on `bn kb mv`, and assemble full Markdown/JSON context briefings (`bn kb context`) for humans and coding agents.

---

## Quick Start

### 1. Build & Install

Requires Rust (`cargo` 1.85+ / edition 2024) and `git`.

```bash
cd bn-v2
cargo build --release
# Binary is at ./target/release/bn
# Optional: install onto your PATH
cargo install --path .
```

### 2. Try the Demo Notebook (Safe Sandbox)

Use `BN_HOME` (or `--home`) to explore a full sample Two-Plane notebook without touching `~/.bn2`:

```bash
export BN_HOME=/tmp/bn-demo
bn demo
bn                     # Focus + upcoming agenda
bn tree                # Unified hierarchical outline
bn cal                 # Terminal month calendar + schedule
bn kb ls               # Knowledge base docs & sources
bn kb context scify/legibility   # Agent-ready briefing
bn tui                 # Launch the interactive TUI
```

### 3. Start Your Own Notebook

Default location is `~/.bn2` (override anytime with `BN_HOME` or `--home PATH`).

```bash
bn init
bn add "Research /area"
bn add "Scify @Research /project ref:scify"
bn add "Focus on legibility thread @Scify fri !high * [[scify/legibility]]"
bn tui
```

---

## Mental Model

| Plane | Lives in | Git history | What goes here |
|---|---|---|---|
| **Plane 1: Tasks** | `items/<id>.yaml`, `config.yaml` | Auto-committed (`Bn-Plane: tasks`) | Everything you need to track, schedule, focus on, or follow up on. |
| **Plane 2: Knowledge Base** | `kb/<scope>/*.md`, `kb/sources/<slug>.md` | Auto-committed (`Bn-Plane: kb`) | Research threads, experimental plans/results, synthesis notes, papers, web clips, tweets. |
| **Rebuildable Cache & Raw Files** | `.cache/kb.sqlite`, `.cache/text/`, `kb/sources/files/` | Gitignored | FTS5 search index, extracted PDF/HTML text, downloaded PDFs. |

Because Plane 1 and Plane 2 commits carry separate `Bn-Plane` trailers, **`bn undo` undoes only Plane 1 task changes** and never reverts your KB writing.

---

## CLI Cheatsheet

Every command accepts global flags `--home <PATH>`, `--as <ACTOR>`, `--ids` (show item IDs in human views), and `--json` (machine-readable stdout; on error emits `{"error": "...", "candidates": [...]}` with exit code `1`).

### Plane 1 — Tasks

```bash
# Views
bn                                     # Default: Focus + Overdue/Today/This week/Later
bn tree [PLACE] [--all] [--depth N]    # Unified outline with guides, marks, KB badges
bn ls [PLACE] [--type T] [--status S] [--tag TAG] [--focus] [--blocked] [--ref KB]
bn board [PLACE]                       # Multi-column Kanban board
bn cal [--month YYYY-MM]               # Interactive-style terminal month grid + schedule
bn show <REF>                          # Full item details, blockers, KB link, log

# Capture & Edit
bn add "Run 50-seed ablation @Scify tomorrow 2pm-3pm #ml !high * [[scify/legibility/greedy-experiment]]"
bn add "Weekly cashflow check @Ops every fri"
bn add "Kickoff call /event Thu 2pm-3pm @Harbor"
bn set <REF> due+=3d status=doing tags+=urgent focus=true
bn set <REF> due= ref=                 # Empty right-hand side clears the field
bn done <REF> -m "Verified 50 seeds" [--on yesterday] [--drop]
bn start <REF>                         # Mark doing + focus
bn focus <REF> [--off | --toggle]
bn skip <REF>                          # Advance repeating item without completing
bn mv <REF> <DEST>                     # Move under DEST (or "/" for top-level)
bn edit <REF> [--record]               # Edit description (or YAML record) in $EDITOR
bn rm <REF> [-r]                       # Exact-match delete (-r for containers with children)

# Logs, Attachments, Links & Safety
bn note <REF> "Lazy CELF gives 4.2x speedup"
bn log <REF>                           # Strictly read-only! Pass TEXT or "-" to append
bn attach <REF> ./report.pdf           # Attach local file or https:// URL
bn open <REF>                          # Open linked KB entry or attachment natively
bn history [REF] [-n 0]                # Audit log (-n 0 shows all commits)
bn undo [REV]                          # Undo latest Plane 1 commit (skips KB commits)
bn restore <ID>                        # Recover a deleted item from git history
bn types                               # Configured types, roles, marks, statuses, templates
bn legend                              # Single-page reference of all states, types, glyphs & colors (Tasks + KB)
bn doctor                              # Cross-plane integrity check (Plane 1 + KB + refs)
```

**Quick-capture tokens:** `@place` · `#tag` · `!high` / `!low` / `!` · `*` (focus) · `/type` or `/template` or `/did` · `[[kb-ref]]` or `ref:<path>` · `due:` / `start:` / `end:` / `repeat:` · trailing natural dates (`fri`, `tomorrow 2pm-3pm`, `jan 12-14`, `every weekday`).

### Plane 2 — Knowledge Base (`bn kb`)

```bash
# Sources (papers, web articles, tweets, local PDFs/files)
bn kb add https://arxiv.org/abs/2503.14159 -t scify/legibility --tag key-paper
bn kb add 10.1145/3531146.3533088 -t scify
bn kb add ~/Downloads/paper.pdf -t ml/submodular [--link]
bn kb add https://x.com/user/status/123456 --no-fetch --title "Fast greedy notes"

# Notes & Active Work Docs
bn kb note "Greedy Experiment" -s scify/legibility --status active --kind experiment --repo ~/code/scify
bn kb note scify/legibility/ideas.md --edit
bn kb status <REF> active              # Docs: planned|active|pending|done|parked|none
bn kb status <REF> reading             # Sources: inbox|unread|reading|read|archived
bn kb tag <REF> +scify/legibility -old #ml -#draft

# Read, Search, Organize & Bridge
bn kb ls [SCOPE] [--active] [--sources] [--notes] [--unfiled] [--scopes]
bn kb search "submodular contiguity" [--scope scify] [--mine]   # FTS5 incl. extracted PDF text!
bn kb show <REF> [--extracted]         # Metadata, backlinks, live Plane 1 tasks, body
bn kb open <REF>                       # Open PDF/URL/file natively (marks unread -> reading)
bn kb edit <REF>                       # Edit in $EDITOR and auto-commit (Bn-Plane: kb)
bn kb mv <FROM> <TO>                   # Moves file + rewrites KB [[wikilinks]] + Plane 1 refs!
bn kb rm <REF>                         # Removes .md (keeps raw PDF in kb/sources/files/)
bn kb index [--rebuild] [--re-extract] # Sync/rebuild SQLite FTS5 & PDF text cache

# Thin Bridge & Agent Context
bn kb todo scify/legibility "Draft eval rubric fri *"   # Spawns linked Plane 1 task under nearest parent
bn kb context scify/legibility                          # Full Markdown briefing (or --json)
```

---

## Redesigned Interactive TUI (`bn tui`)

Launch with `bn tui`. Press `?` anytime for the full live keybinding overlay and type legend, or `~` to toggle Dark / Light theme.

### Workspaces & Views
- **`Tab`** switches seamlessly between **Tasks** and **KB**, preserving your view, selection, scroll, and zoom in both.
- **Tasks mode (no duplicate LHS tree gutter, no popup editor modals!):**
  - `1` **Tree** — Unified outline with guides, area colors, marks, focus `★`, blocked `⊘`, KB link `≡`, progress, and dates. Zoom into any branch with `z` / `Enter` (`Backspace` / `Z` / `0` to unwind) with a conditional breadcrumb bar.
  - `2` **Now** — Focus + Overdue / Today / This week / Next week / Later + foldable No date.
  - `3` **Calendar** — Interactive Mon–Sun month grid (`hjkl` days, `[` / `]` months, `t` today, `Enter` day agenda, `n` pre-dated to the selected day).
  - `4` **Board** — 4-column Kanban (`h`/`l` columns, `<`/`>` move card across columns).
  - `5` **History** — Unified git timeline (`tasks` / `kb` pills) with syntax-colored diffs and `u`/`r` undo/restore.
- **Zero-Modal Inline Inspector (`e`):** Edit any Task field (title, status, type, priority, focus, live-parsed `When` & `Repeat`, parent, tags, KB ref, blockers, color) or KB header metadata directly inside the right-hand pane — `Enter` saves field, `Ctrl-S` saves & exits, `Esc` cancels field.
- **KB 3-Pane Workspace (`Tab`):**
  - **Scopes & Lenses (`1` All · `2` Active · `3` Sources · `4` Unread)** | **Entries / Live FTS5 Search (`/`)** | **Rendered Markdown Preview + Backlinks + Live Linked Plane 1 Tasks**.
  - `o` opens PDF/URL natively (`unread` → `reading`); `v` toggles extracted PDF full text; `T` spawns a linked Plane 1 task; `A` fetches a new source asynchronously in the background; `g` → `Enter` jumps directly from a linked task or backlink.

### In-TUI Markdown Editor & Light Tiled Split Panes (KB Mode)
Write connected Markdown right inside the TUI without leaving your sources behind:

| Key | Action |
|---|---|
| `i` | Open the **in-TUI Markdown editor** right inside the Preview pane (`E` still opens external `$EDITOR` / vim) |
| `[[` | Trigger live cursor-anchored **source & note autocomplete** (current scope ranked first `★`; `Tab`/`Enter` inserts `[[slug]]`, `Alt-Enter` inserts `[[slug\|Title]]`) |
| `Ctrl-S` | Save Markdown losslessly (preserves YAML frontmatter byte-for-byte, updates FTS5 & backlinks, commits `Bn-Plane: kb`) |
| `\|` | Cycle **pinned split pane** alongside your editor (`Sources list` → `Plane 1 Tasks` → `Off`) |
| `P` | **Pin the currently selected KB entry** (e.g. a paper's extracted PDF text via `v` + `P`) on the left while editing a note on the right |
| `Ctrl-w s` / `t` / `p` | Pin **Sources** / **Plane 1 Tasks** / **current entry** (works even while typing in the editor!) |
| `Ctrl-w w` / `h` / `l` | Hop focus between the **Pinned Reference Pane** and the **Markdown Editor** |
| `y` (in Pinned pane) / `Ctrl-]` (in Editor) | **Cite directly:** insert `[[slug]]` of the highlighted pinned source/entry right at your editor cursor |
| `Ctrl-w z` (or `F`) | **Zen / Maximize** toggle (100% editor width, toggle back to your split anytime) |
| `Ctrl-w q` | Close pinned split |

### Core Keybindings Quick Reference

| Key | Action |
|---|---|
| `j`/`k`, `h`/`l` | Navigate rows / fold-unfold / switch panes |
| `n` / `N` | New task (sibling / child) or KB note (plain / active doc) via bottom capture bar |
| `e` / `i` / `E` | Inline Inspector edit / In-TUI Markdown editor (KB) / External `$EDITOR` |
| `x` · `*` · `s` · `p` | Done · Focus `★` · Cycle status · Cycle priority |
| `L` · `m` · `D` | Append log note · Move/reparent · Delete (with bottom confirmation bar) |
| `a` · `f` · `/` · `:` | Show done · Focus/type filter · Live search (FTS5 in KB) · Command bar (`:doctor`, `:theme`, `:index`) |
| `u` / `U` | Plane-aware Undo / Redo |
| `~` · `?` · `q` | Toggle dark/light theme · Help overlay · Quit |

---

## Agent & Scripting Workflow

`bn` v2 is built so coding agents (like Claude Code) can read and organize your notebook cleanly:
- **Context briefing:** `bn kb context scify/legibility` outputs the scope overview, repo path, active docs, linked sources (with paths to `.cache/text/<slug>.md` extracted PDF text), backlinks, and live Plane 1 tasks in one command (`--json` for structured output).
- **Actor attribution:** Set `BN_ACTOR=claude` (or automatic `"claude"` when `CLAUDECODE` is set) or pass `--as agent-name` so every git commit clearly credits human vs. agent edits.
- **Safe concurrency:** Both Plane 1 and Plane 2 coordinate on `.git/bn.lock` with atomic writes and `HEAD`-clean git commits. Pass `--expect <REV>` on `bn set` for optimistic concurrency control.

---

## Directory Layout

```text
~/.bn2/
  .git/                  # Full audit history (Bn-Plane: tasks | kb)
  .gitignore             # Ignores .cache/ and kb/sources/files/**
  config.yaml            # Plane 1 types, roles, marks, statuses
  templates/             # Optional YAML templates (e.g. opportunity.yaml)
  items/<id>.yaml        # Plane 1 items (one readable YAML file per item)
  files/                 # Plane 1 local attachments
  kb/
    sources/<slug>.md    # Source metadata + your Markdown notes (git-tracked)
    sources/files/       # Raw PDFs / snapshots / copied files (gitignored)
    <scope>/<name>.md    # Notes and active work docs (git-tracked)
  .cache/
    kb.sqlite            # Rebuildable SQLite FTS5 + wikilink + topic index
    text/<slug>.md       # Rebuildable extracted full text of PDFs/articles
```

---

## Development & Tests

```bash
cargo test --offline
cargo clippy --all-targets --offline
cargo build --release --offline
```

All unit, integration, CLI, and headless `TestBackend` TUI tests run in isolated `tempfile::TempDir` sandboxes and never touch `~/.bn` or `~/.bn2`.
