# `bn` v2 — Tasks + Knowledge Base in Plain Text

`bn` v2 is a fast, local-first **hierarchical task manager** and **plain-text research knowledge base** built in Rust (`ratatui` + `clap` + SQLite FTS5 + git).

It follows a **Two-Plane + Thin Bridge** design:
- **Plane 1 (Tasks — `items/*.yaml`):** Pure execution state — areas, projects, milestones, events, tasks, focus, dates, repeats, dependencies (`blocked_by`), logs, and optional `ref:` pointers into the KB.
- **Plane 2 (Knowledge Base — `kb/**/*.md`):** Plain Markdown notes, active work documents (`todo` / `active` / `waiting` / `done` / `archived`), and first-class external **Sources** (arXiv papers, DOIs, PDFs, web articles, tweets, local files; reading states `unread` / `reading` / `read` / `archived`) indexed with SQLite FTS5, wikilinks (`[[...]]`), backlinks, and cached full-text extraction.
- **Thin Bridge:** Live bidirectional linking without duplicating state — spawn Plane 1 tasks from any KB doc/source with automatic nearest-scope parent placement, see live open tasks right inside KB previews, keep links in sync on `bn kb mv`, and assemble full Markdown/JSON context briefings (`bn kb context`) for humans and coding agents.

---

## Quick Start

### 1. Build & Install

Requires Rust (`rustc` / `cargo` **1.88+**, edition 2024) and `git`.

```bash
cd bn-v2
cargo build --release --locked
# Binary is at ./target/release/bn
# Optional: install onto your PATH
cargo install --locked --path .
```

### 2. Try the Demo Notebook (Safe Isolated Subshell)

Run the demo in a subshell with a fresh temporary `BN_HOME` so it never touches `~/.bn2` or leaks into your current shell:

```bash
(
  export BN_HOME="$(mktemp -d /tmp/bn-demo.XXXXXX)"
  bn demo
  bn                              # Focus + upcoming agenda
  bn tree                         # Unified hierarchical outline
  bn cal                          # Terminal calendar grid + schedule
  bn kb ls                        # Knowledge base docs & sources
  bn kb context scify/legibility  # Agent-ready briefing
  bn tui                          # Launch the interactive TUI
)
```

> Tip: To reset an existing demo directory, pass an explicit `--home` flag: `bn demo --home /tmp/bn-demo --force` (only directories created by `bn demo` with a `.bn-demo` marker can be wiped with `--force`).

### 3. Start Your Own Notebook

Default location is `~/.bn2` (override anytime with `BN_HOME` or `--home PATH`, or run `bn init --demo` on a fresh uninitialized directory):

```bash
bn init
bn kb note scify/index.md --status active --kind project
bn kb note scify/legibility/index.md --status active --kind thread
bn add "Research /area"
bn add "Scify @Research /project ref:scify"
bn add "Focus on legibility thread @Scify fri !high * [[scify/legibility]]"
bn doctor
bn tui
```

---

## Mental Model & Recovery

| Plane | Lives in | Git history | What goes here |
|---|---|---|---|
| **Plane 1: Tasks** | `items/<id>.yaml`, `config.yaml` | Auto-committed (`Bn-Plane: tasks`) | Everything you need to track, schedule, focus on, or follow up on. |
| **Plane 2: Knowledge Base** | `kb/<scope>/*.md`, `kb/sources/<slug>.md` | Auto-committed (`Bn-Plane: kb`) | Research threads, experimental plans/results, synthesis notes, papers, web clips, tweets. |
| **Rebuildable Index** | `.cache/kb.sqlite` | Gitignored | Rebuildable SQLite FTS5, wikilink, and topic index (`bn kb index --rebuild`). |
| **Raw Files & Extracted Text** | `kb/sources/files/`, `.cache/text/` | Gitignored | Copied PDFs/artifacts and extracted text cache. **Back these up separately** — `bn kb index --rebuild --re-extract` can only re-extract from local files present on disk; scraped web-only HTML text stored solely in `.cache/text/` is not stored in git. |

**Undo semantics:**
- Default **`bn undo`** (no revision argument) undoes only the latest Plane 1 (`tasks`) commit and never touches KB writing.
- Targeted **`bn undo <REV>`** can undo any specific commit, including a KB commit (recording the inverse with `Bn-Plane: kb` and resyncing `.cache/kb.sqlite`).
- Inside `bn tui`, `u` / `U` are plane-aware (Tasks workspace undoes `tasks`; KB workspace undoes `kb`).

---

## CLI Cheatsheet

Every command accepts global flags `--home <PATH>`, `--as <ACTOR>`, `--ids` (show item IDs / SHAs in human views), and `--json` (machine-readable stdout).
- **Exit codes in `--json` mode:** `0` on success, `1` on runtime/not-found/ambiguous errors (`{"error": "...", "candidates": [...]}`) or when `bn doctor --json` finds problems (emitting the full `DoctorReport` JSON), and `2` on CLI argument/usage errors.

### Plane 1 — Tasks

```bash
# Views
bn                                     # Default: Focus + Overdue/Today/This week/Later (--all for undated)
bn tree [PLACE] [--all] [--depth N]    # Unified outline with guides, marks, KB badges
bn ls [PLACE] [--type T] [--status S] [--tag TAG] [--focus] [--blocked] [--ref KB]
bn board [PLACE] [--all]               # Multi-column Kanban board
bn cal [--month YYYY-MM | --weeks N]   # Sun–Sat terminal calendar grid + chronological schedule
bn show <REF>                          # Full item details, blockers, KB link, log

# Capture & Edit
bn add "Run 50-seed ablation @Scify tomorrow 2pm-3pm #ml !high * [[scify/legibility/greedy-experiment]]"
bn add "Weekly cashflow check @Ops every fri"
bn add "Kickoff call /event Thu 2pm-3pm @Harbor"
bn set <REF> due+=3d status=active tags+=urgent focus=true
bn set <REF> due= ref=                 # Empty right-hand side clears the field
bn set <REF> body="Updated notes" color=blue order=2 x.owner=alice
bn done <REF> -m "Verified 50 seeds" [--on yesterday] [--drop]
bn start <REF>                         # Mark active + focus
bn focus <REF> [--off | --toggle]
bn skip <REF>                          # Advance repeating item without completing
bn mv <REF> <DEST>                     # Move under DEST (or "/" for top-level)
bn edit <REF> [--record]               # Edit description (or YAML record) in $EDITOR (keeps recovery copy on error)
bn rm <REF> [-r]                       # Exact-match delete (-r for containers with children)

# Logs, Attachments, Links & Safety
bn note <REF> "Lazy CELF gives 4.2x speedup"
bn log <REF>                           # Strictly read-only! Pass TEXT or "-" to append
bn attach <REF> ./report.pdf           # Attach local file or https:// URL
bn detach <REF> <TARGET>               # Remove a local attachment or URL link
bn open <REF> [--no-mark]              # Open linked KB entry or attachment natively
bn history [REF] [-n 0]                # Audit log (-n 0 shows all commits)
bn undo [REV]                          # Undo latest Plane 1 commit (or explicit REV on either plane)
bn restore <ID_OR_TITLE> [--rev REV]   # Recover a deleted or historical item from git history
bn types                               # Configured types, roles, marks, statuses, templates
bn legend                              # Single-page reference of all states, types, glyphs & colors (Tasks + KB)
bn doctor                              # Cross-plane integrity check (Plane 1 + KB + refs)
```

**`bn set` fields & operators:** `title=`, `status=` / `state=` (`todo|active|waiting|done|archived`), `type=`, `priority=` (`low|normal|high`), `focus=` (`true|false`), `when=` / `when+=` / `when-=`, `due=` / `due+=` / `due-=`, `start=` / `start+=` / `start-=`, `end=` / `end+=` / `end-=`, `repeat=`, `parent=`, `kb_ref=` / `ref=`, `tags=` / `tags+=` / `tags-=`, `blocked_by=` / `blocked_by+=` / `blocked_by-=`, `body=` / `description=`, `color=`, `order=`, `x.<key>=` (arbitrary `extra` metadata). Pass `--expect <REV>` (full or short SHA) for optimistic locking.

**Quick-capture tokens:** `@place` (or `@"Multi Word"`) · `#tag` · `!high` / `!low` / `!` · `*` (focus) · `/type` or `/template` or `/did` · `[[kb-ref]]` or `ref:<path>` · `due:` / `start:` / `end:` / `repeat:` · trailing natural dates (`fri`, `tomorrow 2pm-3pm`, `jan 12-14`, `every weekday`).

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
bn kb status <REF> active              # Docs: todo|active|waiting|done|archived|none (aliases planned/pending/parked accepted)
bn kb status <REF> reading             # Sources: unread|reading|read|archived (alias inbox accepted)
bn kb tag <REF> +scify/legibility -old #ml -#draft

# Read, Search, Organize & Bridge
bn kb ls [SCOPE] [--active] [--sources] [--notes] [--unfiled] [--scopes]
bn kb search "submodular contiguity" [--scope scify] [--mine] [-n 0]  # FTS5 incl. extracted PDF text (-n 0 = all)
bn kb show <REF> [--extracted]         # Metadata, backlinks, live Plane 1 tasks, body
bn kb open <REF> [--no-mark]           # Open PDF/URL/file natively (marks unread -> reading unless --no-mark or --json)
bn kb edit <REF>                       # Edit temp copy in $EDITOR, validate frontmatter, merge/commit (Bn-Plane: kb)
bn kb mv <FROM> <TO>                   # Moves file + managed artifact + rewrites KB [[wikilinks]] + Plane 1 refs
bn kb rm <REF> [--keep-file]           # Removes .md and unshared managed artifact (pass --keep-file to preserve raw file)
bn kb index [--rebuild] [--re-extract] # Sync/rebuild SQLite FTS5 & PDF text cache

# Thin Bridge & Agent Context
bn kb todo scify/legibility "Draft eval rubric fri *"   # Spawns linked Plane 1 task under nearest parent
bn kb context scify/legibility                          # Full Markdown briefing (or --json)
```

---

## Interactive TUI (`bn tui`)

Launch with `bn tui`. Press `?` anytime for the scrollable keybinding overlay, `l` / `L` for the live Legend popup, `~` to toggle Dark / Light theme, or `M` (or `:sound`) to toggle tactile click sounds (set `BN_SOUND=0` to disable audio on launch).

### Workspaces & Views
- **`Tab`** switches seamlessly between **Tasks** and **KB**, preserving your view, selection, scroll, and zoom in both.
- **Tasks mode (unified Tree + inline Inspector + spreadsheet Cell-Edit):**
  - `1` **Tree** — Unified outline with guides, area colors, status glyphs (`○` `◐` `◌` `✓` `×`), signals (`★` `!` `⊘`), KB link `≡`, and dates. Zoom into any branch with `z` (`Backspace` / `Z` / `0` to unwind), reorder siblings with `Shift+↑` / `Shift+↓`, edit in the RHS Inspector with `Enter`, or enter LHS spreadsheet **Cell-Edit mode** with `c`.
  - `2` **Now** — Focus + Overdue / Today / This week / Next week / Later + foldable No date.
  - `3` **Calendar** — Continuous Sun–Sat rolling week calendar (`↑↓←→` days, `[` / `]` months, `t` today, `Enter` day agenda, `n` pre-dated to the selected day).
  - `4` **Board** — Multi-column Kanban (`←`/`→` columns, `<`/`>` move card across columns; moving a repeating item into `done` advances to the next occurrence).
  - `5` **History** — Unified git timeline (`tasks` / `kb` filter via `f`) with syntax-colored diffs (`←`/`→` focus diff) and `u`/`r` undo/restore.
- **Inline Inspector (`Enter`) & Built-In Description Editor:**
  - Edit any Task field (title, status, type, priority, focus, live-parsed `When` & `Repeat`, parent, tags, KB ref, blockers, color) with dropdown pickers, live LHS preview, and `Tab` completion directly inside the right-hand pane (`Enter` opens/saves a field, `Esc` reverts/exits).
  - Scroll down inside the RHS Inspector to **Description** (opens the built-in Markdown editor with `[[` wikilink autocomplete and `Ctrl-S` save) or **`+ Add log entry`** (or press `g` directly from the list).
- **KB 3-Pane Workspace (`Tab`):**
  - **Scopes & Lenses (`1` All · `2` Active · `3` Sources · `4` Unread)** | **Entries / Live FTS5 Search (`/`)** | **Rendered Markdown Preview + Backlinks + Live Linked Plane 1 Tasks**.
  - `e` edits KB header metadata inline; `i` opens the in-TUI Markdown editor; `o` opens PDF/URL natively (`unread` → `reading`); `v` toggles extracted PDF full text; `T` spawns a linked Plane 1 task; `A` fetches a new source asynchronously in the background; `g` → `Enter` jumps directly from a linked task or backlink.

### In-TUI Markdown Editor & Light Tiled Split Panes (KB Mode)
Write connected Markdown right inside the TUI without leaving your sources behind (with Bracketed Paste support for clean multi-line pastes):

| Key | Action |
|---|---|
| `i` | Open the **in-TUI Markdown editor** right inside the Preview pane (`E` opens a validated temp copy in `$EDITOR`) |
| `[[` | Trigger live cursor-anchored **source & note autocomplete** (current scope ranked first `★`; `Tab`/`Enter` inserts `[[slug]]`, `Alt-Enter` inserts `[[slug\|Title]]`) |
| `Ctrl-S` | Save Markdown losslessly (preserves YAML frontmatter byte-for-byte, checks for external conflicts, updates FTS5 & backlinks, commits `Bn-Plane: kb`) |
| `\|` | Cycle **pinned split pane** alongside your editor (`Sources list` → `Plane 1 Tasks` → `Off`) |
| `P` | **Pin the currently selected KB entry** (e.g. a paper's extracted PDF text via `v` + `P`) on the left while editing a note on the right |
| `Ctrl-w s` / `t` / `p` | Pin **Sources** / **Plane 1 Tasks** / **current entry** (works even while typing in the editor!) |
| `Ctrl-w w` / `←` / `→` | Hop focus between the **Pinned Reference Pane** and the **Markdown Editor** |
| `y` (in Pinned pane) / `Ctrl-]` (in Editor) | **Cite directly:** insert `[[slug]]` of the highlighted pinned source/entry right at your editor cursor |
| `Ctrl-w z` (or `F`) | **Zen / Maximize** toggle (100% editor width; `Esc` or `F` exits Zen back to your split) |
| `Ctrl-w q` | Close pinned split |

### Core Keybindings Quick Reference

| Key | Action |
|---|---|
| `↑`/`↓`, `←`/`→` | Navigate rows / fold-unfold / switch panes (arrow-only) |
| `Shift+↑` / `Shift+↓` | Reorder sibling items up / down in Tree |
| `Enter` / `c` / `z` | Edit in RHS Inspector · Tree Cell-Edit mode · Zoom into branch (`Backspace`/`Z`/`0` unwind) |
| `n` / `N` | New task (sibling / child) or KB note (plain / active doc) via bottom capture bar |
| `i` / `e` / `E` | Toggle Tasks Inspector or open KB Markdown editor / Edit KB metadata / External `$EDITOR` |
| `x` · `*` · `s` · `p` | Done (or advance repeating) · Focus `★` · Cycle status · Cycle priority |
| `g` · `m` · `D` | Append log note · Move/reparent · Delete (with confirmation bar) |
| `a` · `f` · `/` · `:` | Toggle show done · Focus filter (or History plane filter) · Live search (FTS5 in KB) · Command bar (`:doctor`, `:theme`, `:sound`, `:index`, `:mine`, `:q`) |
| `u` / `U` | Plane-aware Undo / Redo (`Ctrl-r` alias) |
| `l`/`L` · `~` · `M` · `?` · `q` | Legend popup · Dark/light theme · Toggle click sounds (`♪`) · Scrollable Help · Quit |

---

## Agent & Scripting Workflow

`bn` v2 is built so coding agents (like Claude Code) can read and organize your notebook cleanly:
- **Context briefing:** `bn kb context scify/legibility` outputs the scope overview, repo path, active docs, linked sources (with paths to `.cache/text/<slug>.md` extracted PDF text), backlinks, and live Plane 1 tasks in one command (`--json` for structured output).
- **Actor attribution:** Set `BN_ACTOR=claude` (or automatic `"claude"` when `CLAUDECODE` is set) or pass `--as agent-name` so every git commit clearly credits human vs. agent edits.
- **Safe concurrency:** Both Plane 1 and Plane 2 coordinate on `.git/bn.lock` with atomic writes, pre-mutation hand-edit settling, and `HEAD`-clean git commits. Pass `--expect <REV>` on `bn set` for optimistic concurrency control.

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
cargo test --locked
cargo clippy --all-targets --locked
cargo build --release --locked
```

Once dependencies are cached, the entire test suite runs completely offline (`--offline`) in isolated `tempfile::TempDir` sandboxes and never touches `~/.bn` or `~/.bn2`.
