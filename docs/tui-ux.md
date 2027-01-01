# `bn` v2 TUI UX & Interaction Specification

> **Historical Note:** This document is the original Wave 3 TUI design blueprint (captured before the arrow-only navigation, Tree Cell-Edit `c`, in-TUI Task Description editor, Sun–Sat continuous calendar, legend popup `l`/`L`, and normalized glyph/status refactors). The core layout and mental model still apply, while the current authoritative keybindings and visual vocabulary live in `README.md`, `bn legend`, and the live scrollable `?` Help overlay inside `bn tui`.

> **Status:** Historical Blueprint for Wave 3 (`ratatui 0.29` + `crossterm 0.28`)  
> **Scope:** Complete information architecture, visual design system, view layouts, inline Inspector editing, Plane 2 KB workspace, capture/command bar, responsive breakpoints, mouse model, conflict-free keybinding matrix, and Rust state/module architecture.

---

## 1. Design Principles & Fixes Over v1

`bn` v2 is a single-binary, offline-first personal command center uniting **Plane 1 (Tasks)** and **Plane 2 (Knowledge Base)** via a thin bridge. Every UX decision in this spec addresses concrete v1 pain points cataloged in `docs/review.md` and `docs/kb-design.md`:

1. **Zero popup editor modals.** All item and KB metadata editing happens **inline inside the right-hand Inspector / Preview Header**—preserving spatial context in the list, with live date/repeat parsing previews and instant per-field saves.
2. **One unified Tree, zero duplicate gutters.** Tasks mode eliminates v1's redundant left-hand places tree. View `1` (**Tree**) *is* the single outline of areas, projects, milestones, and tasks. Narrowing scope uses explicit **Zoom / Hoist** (`z` / `Enter` on containers) backed by a visible **Breadcrumb Bar** (`Everything › Research › Scify`).
3. **Zero hidden filters.** Every active zoom hoist, search query, focus-only toggle, or completed-items toggle renders as an explicit pill in a conditional **Breadcrumb & Filter Bar** with a predictable, layered `Esc` unwinding stack.
4. **Two distinct, stateful workspaces (`Tab`).** Switching between **Tasks** and **KB** preserves each workspace's active view/lens, selection (by item ID / KB path, never fragile row index), scroll offset, zoom state, and fold set.
5. **Plane-isolated undo & safe deletion.** `u` undoes only the active plane (`tasks` vs `kb`). Destructive actions (`D` on branches with children or KB entries, `r` restore in History) always prompt in a single-line bottom confirmation bar—never silent one-keystroke recursive deletion.
6. **Non-blocking I/O & live external sync.** Source fetching (`A`) runs on a background thread delivering `BgEvent`s over `std::sync::mpsc` with a status-bar spinner. Polling `Notebook::cache_version()` + incremental `Vault::sync_index()` every ~500 ms keeps external CLI, `$EDITOR`, and coding-agent edits live in the TUI.
7. **Graceful degradation down to `80×24` (and panic-free down to `40×12`).** Every view has explicit Wide (`≥120`), Medium (`90–119`), and Compact (`<90`) layouts.

---

## 2. Global Chrome & Information Architecture

### 2.1 Vertical Shell Budget

Keep chrome tight (2–3 rows in normal mode) so an `80×24` terminal still dedicates **20–21 rows** to live content:

```text
Row 0   [Top Bar — 1 row]         Workspace pills · View tabs · Today / Overdue / Spinner / ?
Row 1   [Breadcrumb & Pills]      (Conditional — 0 rows when unzoomed & unfiltered; 1 row when active)
Middle  [Workspace Body — Min(10)] Active view panes (Tree/Now/Cal/Board/History or KB 3-pane)
Bottom  [Status / Input Bar]      1 row in Navigation; 2 rows in Capture Bar (+ anchored completion popup)
```

#### Top Bar Anatomy (Row 0, background `theme.surface`)
- **Left:** Workspace toggle pills (`Tab`):
  - Tasks active: ` Tasks ` (`theme.tab_active`) ` KB ` (`theme.tab_inactive`)
  - KB active: ` Tasks ` (`theme.tab_inactive`) ` KB ` (`theme.tab_active`)
- **Center-Left (separated by ` │ `):**
  - In **Tasks**: `1 Tree`  `2 Now`  `3 Cal`  `4 Board`  `5 Hist` (active tab underlined + `theme.accent` bold; inactive `theme.fg_muted`).
  - In **KB**: `1 All`  `2 Active`  `3 Sources`  `4 Unread` (lens quick-jump indicators; reflects currently selected lens or dimmed when browsing a specific scope).
- **Right (auto-elided progressively on `<100` cols):**
  - Active background fetch spinner if running: `⠋ Fetching arxiv:2501.01234` (`theme.accent`)
  - Overdue counter badge if `overdue > 0`: `3 late` (`theme.alarm` bold)
  - Today's date: `Thu Dec 31` (`theme.fg_muted`)
  - Help hint: `?` (`theme.fg_dim`)

#### Conditional Breadcrumb & Filter Bar (Row 1, background `theme.panel`)
Rendered **only** when at least one of the following is active:
- **Zoom / Hoist stack** (Tasks mode): `Everything › Research › Scify` (last segment bold `theme.fg`, ancestors `theme.fg_muted`, `›` in `theme.fg_dim`; clickable per segment).
- **Active filter pills** (right side or following `│`):
  - Search: `[/ eval ×]` (`theme.accent`)
  - Focus-only: `[★ focus ×]` (`theme.star`)
  - Completed shown: `[+done ×]` (`theme.fg_muted`)
  - KB sub-filter (when inside a scope): `[type: sources ×]` (`theme.kb_badge`)
  - History plane filter: `[plane: kb ×]` (`theme.kb_badge`)
- Far right hint: `Esc clear` (`theme.fg_dim`).

> **Zoom Scope Carryover Rule:** When zoomed into a subtree (e.g. `Scify`) in Tasks mode, switching to `2 Now`, `3 Cal`, or `4 Board` **keeps the hoist active** and scopes those views to `Scify`'s descendants (`Snapshot::select` / `board_for(Some(zoom_id), None)` / filtered calendar). Because the Breadcrumb Bar stays visible on Row 1, the user always knows why the view is scoped and can zoom out anytime with `Backspace`, `Z`, `0`, or clicking `Everything`. (`5 History` is global across the repo and does not hide commits, though the breadcrumb dims to indicate it.)

#### Bottom Status Bar (normal mode, 1 row, background `theme.surface`)
- **Left:** Contextual compact key hints for the *currently focused pane* (maximum 5–6 high-value hints, dynamically truncated to width), e.g.:
  - Tree: `n new · e edit · x done · * focus · z zoom · / find · ? help`
  - Calendar Grid: `hjkl day · [/] month · t today · Enter agenda · n add on day`
  - Inspector Edit: `j/k field · Enter edit/cycle · Ctrl-S save · Esc done`
  - KB Entries: `Enter read · e meta · E vim · o open · T spawn task · A source`
- **Right:** Ephemeral **Toast** (replaces right-side metrics for 4 seconds or until next action, styled with `theme.ok` `✓`, `theme.warn` `!`, or `theme.alarm` `✗`), else selection/count summary (`14 items · 2 focus`) and sync indicator if a background poll reloaded disk state.

---

## 3. Visual Design System & Semantic Tokens

All styles derive exclusively from `crate::tui::theme::Theme` (`dark` default, `light` via `BN_THEME=light`, live-toggleable anytime via `~` or `:theme`).

### 3.1 Borders & Pane Hierarchy
- **Primary pane frames:** `Block::default().borders(Borders::ALL).border_type(BorderType::Rounded)` (`╭─╮╰─╯`).
- **Focused pane border:** `theme.border_focus` + pane title in `theme.accent` bold.
- **Unfocused pane border:** `theme.border` + pane title in `theme.fg_muted`.
- **Internal section dividers:** Single-line hairlines (`── Section ────────`) in `theme.border` with label in `theme.fg_muted`—never nested boxes inside boxes.
- **Selection row:**
  - Focused pane: `bg: theme.selection`, `fg: theme.fg`, leading `▎` accent bar in `theme.accent`.
  - Unfocused pane: `bg: theme.selection_inactive`, `fg: theme.fg_muted`, leading `▏` in `theme.fg_dim`.
- **Scrollbars:** `Scrollbar::new(ScrollbarOrientation::VerticalRight)` with thumb `"┃"` (`theme.fg_dim`) and track `"│"` (`theme.border`), rendered **only** when `content_len > viewport_height`.

### 3.2 Semantic Glyph & Color Table

| Concept | Glyph | Color / Style | Notes |
|---|---|---|---|
| **Folded / Expanded** | `▸` / `▾` | `theme.fg_dim` | Containers with children; leaf uses 2 spaces |
| **Area (Group)** | `▪` (or config `mark`) | `theme.area_color(color)` bold | Inherited color flows to descendants |
| **Milestone** | `◆` (or config `mark`) | `theme.area_color(color)` bold | From `Config::type_spec` |
| **State: Open / Active / Waiting** | `-` / `=` / `x` | `fg_muted` / `accent` bold / `warn` | From `State::mark()` when no custom `mark` |
| **State: Done / Dropped** | `+` / `·` | `ok` dim / `fg_dim` + strikethrough | Dimmed title when shown via `a` |
| **Focus** | `★` | `theme.star` bold | Always pinned near title |
| **Priority High / Low** | `!` / `↓` | `theme.alarm` bold / `theme.fg_dim` | Normal priority renders no glyph |
| **Blocked** | `⊘` | `theme.alarm` | Shown when `Snapshot::is_blocked(item)` |
| **KB Linked** | `≡` | `theme.kb_badge` | Shown when `item.kb_ref.is_some()` |
| **Repeating** | `↻` | `theme.fg_muted` | Shown when `item.repeat.is_some()` |
| **Progress** | `3/7` (Wide: `██░░░ 3/7`) | `theme.ok` fill / `theme.border` empty | Shown on `Role::Track` / items with `total > 0` |
| **Date: Overdue** | `3d late` / `Dec 28` | `theme.alarm` bold | Only when `end_day < today` (fixes v1 span bug!) |
| **Date: Today** | `today 2pm` | `theme.warn` bold | Includes active multi-day spans |
| **Date: Soon / Later** | `tomorrow` / `Jan 15` | `theme.fg` / `theme.fg_muted` | Right-aligned column |
| **KB Doc Status** | `●` active · `○` planned · `◐` pending · `✓` done · `◌` parked | `ok` · `fg_muted` · `warn` · `fg_dim` · `fg_dim` | Plain notes use `◇` (`theme.fg_dim`) |
| **KB Reading Status** | `●` unread · `◐` reading · `✓` read · `◌` archived | `warn` · `accent` · `ok` · `fg_dim` | `inbox` treated identically to `unread` |
| **KB Source Kind** | `[PDF]` `[arXiv]` `[Web]` `[X]` `[File]` | `theme.kb_badge` | `[arXiv]` when `arxiv.is_some()`, `[PDF]` when PDF artifact |
| **History Plane Pill** | `tasks` / `kb` | `bg: panel, fg: accent` / `fg: kb_badge` | Unified git log disambiguation |

---

## 4. Responsive Breakpoints

Every render pass classifies `area.width` into one of three tiers. Below `40×12`, the app draws a centered `"Terminal too small (min 40×12)"` card and ignores layout splits to guarantee zero ratatui `Rect` panics.

| Tier | Terminal Width | Tasks (`1` Tree / `2` Now) | Tasks (`3` Calendar) | Tasks (`4` Board) | Tasks (`5` History) | KB Mode |
|---|---|---|---|---|---|---|
| **Wide** | `≥ 120` cols | Tree/Now `58%` \| Inspector `42%` | Month Grid `56%` \| Day Agenda + Inspector `44%` | 4 cols equal (`25%×4`); `i`/`e` opens `34%` Inspector on right (cols adapt or show 3+Inspector on `120–139`, 4+Inspector on `≥140`) | Commits `42%` \| Diff `58%` | Scopes `22%` \| Entries `33%` \| Preview `45%` |
| **Medium** | `90–119` cols | Tree/Now `55%` \| Inspector `45%` (elide progress bar → `3/7`) | Month Grid `54%` (compact 2-row cells) \| Day Agenda `46%` | 4 compact cols (`25%×4`); `i`/`e` replaces right 2 cols with `48%` Inspector drawer | Commits `44%` \| Diff `56%` | `100–119`: `20%` \| `34%` \| `46%`<br>`90–99`: **2-pane** Entries `44%` \| Preview `56%` + Scope chip bar (`[` / `h` slides Scopes open) |
| **Compact** | `< 90` cols (`80×24` target) | **Single pane** (100% Tree/Now). `i` or `e` switches to 100% Inspector with `← Esc back` header | **Single pane**: Month Grid (100%) ↔ Day Agenda (100%) via `Enter` / `Esc` | **2-column sliding window** (`50%×2`) with `◀ 1–2 / 4 ▶` indicator; `i`/`e` switches to 100% Inspector | **Single pane**: Commits (100%) ↔ Diff (100%) via `Enter` / `Esc` | **Single pane** (`Scopes` ↔ `Entries` ↔ `Preview`) via `h`/`l` with 1-line path bar (`Scopes › scify › greedy-exp`) |

---

## 5. Plane 1: Tasks Mode (`1`–`5`)

### 5.1 View `1` — Tree (Primary Unified Outline + Inline Inspector)

```text
 Tasks  KB │ 1 Tree  2 Now  3 Cal  4 Board  5 Hist                2 late  Thu Dec 31  ?
 Everything › Research › Scify                                    [★ focus ×]  Esc clear
╭─ Tree (7) ───────────────────────────────╮╭─ Inspector · f2tc9x ──────────────────────╮
│ ▎▾ = Legibility               ≡ 2/5      ││ Legibility                       project  │
│  │ ▾ - Greedy winter eval     ≡ 1/3 Fri  ││ Research › Scify                          │
│  │ │ + Pull 2024 gauge data        Dec 29││ ───────────────────────────────────────── │
│  │ │ = Run submodular sweep ★ !    today ││ Status    [doing ▾]     Priority  [normal]│
│  │ │ ⊘ Write drift section    ⊘     Mon  ││ Focus     [★ On]        Type   [project ▾]│
│  │ └ - Compare vs Ortiz 2025  ≡     Tue  ││ When      (none)        Repeat    (none)  │
│  └ - Send Q1 memo to Dana     !    3d late││ KB Ref    ⟦scify/legibility⟧      (o open)│
│                                          ││ Tags      #ml #sensors                    │
│                                          ││ ── Description (E vim) ────────────────── │
│                                          ││ Evaluate submodular sensor placement on   │
│                                          ││ 2024 winter gauge datasets.               │
│                                          ││ ── Log (L add) ────────────────────────── │
│                                          ││ Dec 30 · Cedar site drifts after 6 weeks  │
╰──────────────────────────────────────────╯╰───────────────────────────────────────────╯
 n new · N child · e edit · x done · * focus · z zoom · a done · f focus · / find  7 items
```

- **No LHS places gutter.** Top-level areas (`▪ Research`, `▪ Operations`) appear directly at depth 0 with subtle left color accents (`theme.area_color`).
- **Tree guides:** Clean thin box-drawing connectors (`│`, `├`, `└`) rendered in `theme.border` so deep outlines scan effortlessly.
- **Row layout (left → right):**
  1. Selection bar (`▎` / ` `) + tree indent + fold chevron (`▸`/`▾`/` `)
  2. Status/type mark (`▪`, `◆`, `-`, `=`, `x`, `+`, `·`)
  3. Title (truncated with `…` cleanly by `unicode_width`, never wrapping or overflowing)
  4. Inline signal cluster (only rendered when set): `★`, `!`, `⊘`, `≡`, `↻`
  5. Right-aligned metadata: progress (`2/5`) + humanized date (`today`, `3d late`, `Jan 15`)
- **Folding & Zooming:**
  - `Space` toggles fold on any branch with children.
  - `h`: collapses branch if expanded; if already collapsed or a leaf, jumps cursor to its parent!
  - `l`: expands branch if collapsed; if already expanded with children, moves to first child; if a leaf and Inspector is visible, moves focus to Inspector.
  - `z` or `Enter` on a container (`is_place`): **Zooms (hoists)** into that subtree and pushes it onto the Breadcrumb Bar.
  - `Enter` on a leaf: focuses the Inspector (opening it if hidden) in View Mode.
  - `Backspace` or `Z`: zooms out one level (restoring cursor onto the container you just exited!). `0` zooms all the way out to `Everything`.
- **Reordering:** `J` / `K` swaps `order` with the next/previous sibling under the same parent and persists via `Notebook::reorder` / `update`.
- **Empty states:**
  - Empty notebook: `"No tasks yet. Press n to capture your first task (e.g. 'Draft memo fri !high @work')."`
  - Empty after filter/search: `"No items match current filters. Press Esc to clear."`
  - Empty hoisted branch: `"Nothing inside <Title> yet. Press N to add a child or Backspace to zoom out."`

### 5.2 View `2` — Now (Time-Sorted Execution Agenda)

Built directly from `Snapshot::agenda()` (filtered by active Zoom hoist and Search/Focus pills):
- **Sticky visual sections (collapsible headers):**
  1. `★ Focus` (`theme.star` bold) — starred items AND in-progress non-group items (fixes v1 bug #4.4: parent tasks with subtasks are NEVER dropped from Focus!).
  2. `! Overdue` (`theme.alarm` bold) — omitted if empty.
  3. `● Today` (`theme.warn` bold) — items due/starting today or active multi-day spans.
  4. `▸ This week` (`theme.fg` bold)
  5. `▸ Next week` (`theme.fg_muted`)
  6. `▸ Later` (`theme.fg_dim`)
  7. `▸ No date (N)` (`theme.fg_dim`) — **folded by default** when `N > 5` (or user-toggled via `Space`/`Enter` on the section header) so undated backlog never buries urgent work.
- **Row layout:** Mark + Title + inline badges (`★ ! ⊘ ≡ ↻`) + muted ancestor path pill (`Research › Scify`) + right-aligned date/clock (`2pm–3pm`, `3d late`).
- **Navigation:** `j`/`k` skips non-selectable headers OR lands on foldable section headers (`No date`) so `Space`/`Enter` folds them smoothly. Right-hand Inspector tracks the selected item live; all task keys (`x`, `*`, `s`, `p`, `e`, `E`, `o`, `w`, `L`, `D`, `n`) work identically to Tree.

### 5.3 View `3` — Calendar (Interactive Month Grid + Day Agenda)

```text
╭─ January 2027 ────────────── [ prev · t today · ] next ──╮╭─ Thu, Jan 15 (3 items) ───╮
│  Mon     Tue     Wed     Thu     Fri     Sat     Sun     ││ ▎10:00 Standup         ↻  │
│ ┌───────┬───────┬───────┬───────┬───────┬───────┬───────┐││  14:00 Review Ortiz    ≡  │
│ │ 12    │ 13    │ 14    │[15]   │ 16    │ 17    │ 18    │││  all-day Submit draft  !  │
│ │▪Draft │       │●Call  │★Stand │▪Ship  │       │       │││ ── Inspector · a8k2p1 ─── │
│ │       │       │       │●Revie │       │       │       │││ Standup             task  │
│ │       │       │       │   +1  │       │       │       │││ Status [todo]  Repeat  ↻  │
│ ├───────┼───────┼───────┼───────┼───────┼───────┼───────┤││ When   today 10am–10:30am │
│ │ 19    │ 20    │ 21    │ 22    │ 23    │ 24    │ 25    │││ Repeat every weekday      │
│ │       │▪Board │       │       │▪Payro │       │       │││ Tags   #ops               │
│ │       │       │       │       │       │       │       │││                           │
│ │       │       │       │       │       │       │       │││ (e edit · x done · n add) │
╰──────────────────────────────────────────────────────────╯╰───────────────────────────╯
```

- **Month Grid (Left Pane):**
  - 7-column Mon–Sun grid (5 or 6 week rows dynamically calculated for the month).
  - **Day cell visual hierarchy:**
    - Header line inside cell: day number (`15`), styled as inverted accent pill (`theme.tab_active`) for **Today**, dimmed (`theme.fg_dim`) for leading/trailing spillover days from adjacent months, and highlighted frame/background (`theme.selection`) for the **Selected Day**.
    - Event/task indicator rows (up to `max(0, cell_height - 1)` lines; on compact 1-row cells, renders colored dots `●●●` + count):
      - Color dot/bar uses the item's effective `Snapshot::color(item)` (or `theme.alarm` if overdue, `theme.star` if focused), followed by truncated title (or clock + title on wide cells).
      - Multi-day spans render `─▸` on start day, `──` on middle days, `◂─` on end day.
      - Overflow: if `items.len() > visible_slots`, the last slot renders `+N more` in `theme.fg_muted` (so a busy day never hides items silently).
  - **Grid Navigation:**
    - `h`/`l` (`←`/`→`): `-1` / `+1` day (seamlessly crosses month/year boundaries!).
    - `k`/`j` (`↑`/`↓`): `-7` / `+7` days.
    - `[` / `]`: previous / next month (preserving day-of-month clamped to month length).
    - `{` / `}`: previous / next year.
    - `t`: jump immediately to Today.
    - `n`: opens Bottom Capture Bar **pre-seeded with the selected calendar day as unambiguous ISO `YYYY-MM-DD`** (fixes v1 bug #1.9 where clicking a day >30 days in the past scheduled it next year!).
    - `Enter` or `Ctrl-l`: shifts focus into the **Day Agenda** (right pane) on the first item of the selected day.
- **Day Agenda + Inline Inspector (Right Pane):**
  - Top half (~45%): Selected Day Agenda list (`Thu, Jan 15 · 3 items`), sorted timed-first (`10:00–10:30`), then all-day due/start items, with `↻` marker for projected repeating occurrences.
  - Bottom half (~55%): Live **Inline Inspector** for the highlighted Day Agenda item (expands to 75% when entering Edit Mode with `e`!).
  - When Day Agenda is focused: `j`/`k` moves across items on that day; `e` enters inline edit; `x`, `*`, `s`, `p`, `S`, `o`, `w`, `E`, `L`, `D` act on the item; `n` adds another item on that selected day; `h`, `Ctrl-h`, or `Esc` returns focus to the Month Grid.
  - Empty day state: `"Nothing scheduled on Tue, Jan 13. Press n to add an item for this day."`

### 5.4 View `4` — Board (4-Column Kanban)

- **Columns:** Derived from `Snapshot::board_for(zoom_id, type_filter)`:
  - Default 4 columns mapped to canonical workflow states: **`To do`** (`Open`), **`In progress`** (`Active`), **`Waiting`** (`Waiting`), **`Done`** (`Done`, last 14 days—or all when `a` is toggled). `Dropped` is excluded unless `a` is toggled (when toggled, a 5th `Dropped` column appears or is accessible via `l`).
  - Custom `config.yaml` status names render cleanly as column titles (`todo`, `doing`, `waiting`, `done`), always reading effective `Snapshot::status(item)` (fixes v1 bug #1.7).
- **Card Anatomy (2–3 lines inside each column):**
  - Line 1: Mark + Title (truncated cleanly; `★` gold if focused, `!` red if high).
  - Line 2: Muted parent breadcrumb (`Research › Scify`) + right-aligned date (`Fri` / `3d late`) + `≡` / `⊘`.
  - Focused column has `theme.border_focus` header/divider; selected card has `theme.selection` background + `▎` bar.
- **Ergonomics (zero collision with Tree keys, fixing v1 bug #1.2):**
  - `h` / `l` (`←`/`→`): move column focus left/right (clamping selected card index cleanly to target column length, even if 0).
  - `j` / `k` (`↑`/`↓`): move card selection up/down within the column.
  - `<` / `>`: move selected card to the previous / next column (updates status via `Notebook::update`, follows the card into the destination column!). Strictly guarded: only fires when Board pane is focused, selected card exists, and target column is in bounds (never crashes on `dropped` or empty columns).
  - `i` / `Enter` / `e`: toggles/focuses the Inline Inspector pane (on Wide `≥140`, displays alongside all 4 columns; on `90–139`, opens as a right-hand `46%` drawer over the non-focused columns; on Compact `<90`, switches to full-screen Inspector).
  - `n`: opens Capture Bar pre-seeded with the focused column's status (e.g. `status:doing`) and active zoom parent!

### 5.5 View `5` — History (Unified Git Timeline + Live Diff)

Built on `History::log()` + batched `History::blobs()` + `similar::TextDiff`:
- **Left Pane (Commit List):**
  - Each row: Plane pill (`tasks` in `theme.accent` / `kb` in `theme.kb_badge`) + undo/redo glyph (`↩` when `commit.undoes.is_some()`—correctly checking `commit.summary.starts_with("Undid:")` to fix v1 bug #1.9!) + commit summary + right-aligned relative time (`4m ago`, `Dec 30`) + file count.
  - `f` cycles plane filter: `All` → `Tasks` → `KB` (shown in Filter Bar).
  - `/` filters commits by summary or changed file path.
- **Right Pane (Live Syntax-Colored Diff):**
  - Header: Full commit SHA (short 8 chars), timestamp, actor, `Bn-Op`, `Bn-Plane`, and list of touched files.
  - Body: Unified diff per file computed via `similar::TextDiff::from_lines`, with `+` lines in `theme.ok`, `-` lines in `theme.alarm`, `@@` hunk headers in `theme.accent`, context lines in `theme.fg_muted`. Missing blobs degrade gracefully to `"(blob unavailable)"` (fixes v1 bug #2.2).
  - Scrollable via `Ctrl-d`/`Ctrl-u` from Commit List, or `j`/`k` after focusing Diff pane (`l` / `Enter`).
- **Actions:**
  - `u`: Undo selected commit. If it is the latest commit on its plane, executes plane-isolated undo directly (with toast `"Undid: <summary>"`); if older, prompts confirmation in the bottom bar (`Undo commit a1b2c3d "<summary>"? [y/N]`).
  - `r`: Restore item/file(s) from the selected commit (with confirmation listing affected items and validating parent existence to prevent orphaned items—fixing v1 bug #2.4!).

---

## 6. Inline Inspector & Zero-Modal Editing

The **Inline Inspector** replaces v1's popup card completely. It lives in the right-hand pane of `Tree`, `Now`, `Calendar` (bottom of right pane), and `Board` (toggleable drawer), as well as the header card of `KB Preview`.

### 6.1 Inspector Sub-Modes

```text
  [List Focused] ──(i / l / Enter on leaf)──▶ [Inspector View] ──(e)──▶ [Field Select]
        ▲                                            │                        │
        └──────────────────(h / Esc)─────────────────┘            (Enter)     │ (Esc)
                                                                     ▼        │
                                                               [Field Edit] ──┘
                                                       (Enter / Ctrl-S saves field;
                                                        Esc cancels draft of field)
```

> **Shortcut:** Pressing `e` directly from any main list jumps straight to **Field Select** (unhiding the Inspector if collapsed), focusing the first field (`Title`)—or clicking any field with the mouse jumps straight into **Field Edit** for that field!

### 6.2 Tasks Inspector Field Schema

| # | Field | Widget Type | Live Preview / Validation |
|---|---|---|---|
| 1 | `Title` | Inline text | Non-empty check (`clean_line`) |
| 2 | `Status` | Inline enum cycler | Cycles `TypeSpec.statuses` (`←`/`→`/`Space`/`Enter`) |
| 3 | `Type` | Inline enum cycler | Cycles `Config.types`; auto-maps status to equivalent `State` |
| 4 | `Priority` | Segmented pills | `[low]` `[normal]` `[high]` |
| 5 | `Focus` | Toggle pill | `[★ On]` / `[☆ Off]` |
| 6 | `When` | Inline NL date text | **Live parsed preview line** via `dates::parse_span` (e.g. `jan 12-14` → `→ Jan 12 – Jan 14 (start..end)`). Filters `Option::None` safely—fixes v1 crash #1.1! Empty clears date. |
| 7 | `Repeat` | Inline NL repeat text | **Live preview** showing canonical rule + next 2 occurrences (e.g. `→ every fri · next Jan 8, Jan 15`). Empty clears repeat. |
| 8 | `Parent` | Inline `@place` autocomplete | Live fuzzy match against `Snapshot::place`; empty moves to root. |
| 9 | `Tags` | Inline chip editor | Space/comma tokens (`ml writing`), Tab-completes existing tags. |
| 10 | `KB Ref` | Inline `[[ref]]` autocomplete | Live lookup against `Vault::resolve` (`✓ found` in `ok` or `new path` in `fg_muted`). In View Mode, `Enter`/`o` on this row jumps directly to KB! |
| 11 | `Blocked by` | Inline item ref list | Live fuzzy match; rejects self-loops, cycles, and repeating blockers with inline error message. |
| 12 | `Color` | 8-color swatch selector | `[none]` + `COLORS` (`blue` `amber` `green` `rose` `violet` `teal` `orange` `slate`), rendered in real `theme.area_color`. |

Below the field grid (separated by `──` hairlines):
- **Description** (`markdown.rs` rendered at pane width; `E` launches `$EDITOR`, respecting empty saves—fixes v1 bug #1.5!).
- **Attachments** (only shown when non-empty; `o` opens link/file).
- **Log** (newest first, up to 5 recent notes + `… N more`; `L` appends a log line via bottom bar).

### 6.3 Save & Cancel Semantics (Zero Anxiety)
- **Enum / Toggle fields** (`Status`, `Type`, `Priority`, `Focus`, `Color`): `Space`/`Enter`/`l`/`→` cycles forward, `h`/`←` cycles backward and **commits immediately** via `Notebook::update` (showing a subtle 1.5s `✓ saved` badge in the Inspector title bar).
- **Text / Parsed fields** (`Title`, `When`, `Repeat`, `Parent`, `Tags`, `KB Ref`, `Blocked by`):
  - `Enter` enters **Field Edit** (inline cursor, `←`/`→`/`Home`/`End`/`Ctrl-a`/`Ctrl-e`/`Ctrl-w`/`Ctrl-u`/`Backspace`/`Delete`, plus `Tab` completion on `@`/`#`/`[[` fields).
  - `Enter` validates and **saves immediately**, returning to Field Select. If invalid (e.g. unparseable date or blocker cycle), keeps cursor in the field and shows the exact error line in `theme.alarm` right underneath.
  - `Ctrl-S` validates, saves, and **exits Edit Mode** straight back to the main list in one stroke.
  - `Esc` inside **Field Edit** discards changes to *this field only* and returns to Field Select.
  - `Esc` inside **Field Select** exits Edit Mode cleanly back to the main list.

---

## 7. Plane 2: Knowledge Base Workspace (`Tab`)

```text
 Tasks  KB │ 1 All  2 Active  3 Sources  4 Unread                    Thu Dec 31  ?
╭─ Scopes ──────────╮╭─ scify/legibility (4) ──────╮╭─ Preview · greedy-exp.md ───────────╮
│  All           42 ││▎● Greedy winter eval   [exp]││ Greedy winter eval            [exp] │
│  Active Work    6 ││   scify/legibility · ↗ 2 tsk││ Status [● active]   Repo ~/proj/sci │
│  Sources       21 ││                             ││ Topics scify/legibility             │
│  Unread         4 ││ ● [arXiv] Sensor placement  ││ ─────────────────────────────────── │
│ ── Scopes ─────── ││   Ortiz 2025 · scify/legib  ││ ## Plan                             │
│ ▾ scify     12 ●  ││                             ││ Test submodular greedy from         │
│   legibility 4 ●  ││ ◇ Eval design               ││ ⟦ortiz-2025-sensor-placement⟧       │
│ ▸ bizdev     8    ││   scify/legibility · 2d ago ││ against lasso on 2024 winter gauges.│
│   ml         9    ││                             ││                                     │
│                   ││ ◐ [Web] Submodular primer   ││ ## Notes & results                  │
│                   ││   Blog 2024 · ml            ││ • Branch `exp/greedy-winter` beats  │
│                   ││                             ││   lasso at 3 of 5 sites.            │
│                   ││                             ││ ── Connections (1 back · 2 tasks) ─ │
│                   ││                             ││ Tasks:                              │
│                   ││                             ││   = Run submodular sweep ★    today │
│                   ││                             ││   ⊘ Write drift section        Mon  │
│                   ││                             ││ Backlinks:                          │
│                   ││                             ││   ← scify/legibility/eval-design    │
╰───────────────────╯╰─────────────────────────────╯╰─────────────────────────────────────╯
 h/l panes · Enter read · e meta · E vim · o open · T spawn task · n note · A source · / fts
```

### 7.1 Left Pane — Scopes & Virtual Lenses (~22% on Wide)
- **Virtual Lenses (pinned at top, jumpable from any KB pane with `1`–`4`):**
  1. `All` — all documents and sources.
  2. `Active Work` — docs with `status` in `{Todo, Active, Waiting}` **plus** any plain doc currently referenced by an open Plane 1 task (`kb-design.md` §10.2).
  3. `Sources` — all external sources (`paper`, `web`, `tweet`, `file`).
  4. `Unread` — sources with `status == Unread` or empty `topics` (`unfiled`), badge highlighted in `theme.warn` when `> 0`.
- **Divider (`── Scopes ──`) + Hierarchical Scope Tree:**
  - Built from `Vault::scopes()`, nested by `/`.
  - Shows fold chevron (`▸`/`▾`) for scopes with child scopes, scope segment name, total item count (rollup), and a green `●` dot when `active_count > 0`.
  - Selecting any scope filters the Entries pane using prefix rollup semantics (`topic_matches_scope`).

### 7.2 Middle Pane — Entries List (~33% on Wide)
- **2-line scannable cards** (collapses to 1-line on terminal height `< 28` or Compact width):
  - **Active Work Doc:** Line 1 = status dot (`●`/`○`/`◐`/`✓`/`◌`) + title + optional `[kind]`; Line 2 = scope path + live linked Plane 1 task count (`↗ 2 tasks` in `theme.accent` or `nothing next` in `theme.fg_dim` when in Active Work lens).
  - **Source:** Line 1 = reading status dot (`●`/`◐`/`✓`/`◌`) + kind badge (`[PDF]`/`[arXiv]`/`[Web]`/`[X]`/`[File]`) + title; Line 2 = `source.byline()` (e.g. `Ortiz 2025`) + topics + `[txt]` micro-badge if extracted text exists.
  - **Plain Note:** Line 1 = `◇` + title; Line 2 = scope path + relative updated date.
- **Scoped Sub-Filter (`f`):** When browsing a Scope (rather than a fixed lens), pressing `f` cycles `All` → `Active` → `Sources` → `Notes`, displaying a pill in the Filter Bar.
- **Live FTS5 Search (`/`):**
  - Typing in `/` runs `Vault::search(query, scope, None, include_full_text, 100)`.
  - Entries list switches to ranked `SearchHit` rows: Line 1 = badge + title + (`[full-text]` pill in `theme.kb_badge` when matched inside `.cache/text/`), Line 2 = highlighted FTS5 snippet!
  - `Alt-m` (or `:mine` in search/command bar) toggles `include_full_text` (own notes only vs notes + extracted source text).

### 7.3 Right Pane — Preview, Inline Metadata & Connections (~45% on Wide)
Three cleanly separated regions inside one rounded pane:

1. **Compact Header Card (inline-editable with `e`, zero modal!):**
   - **For Docs:** `Title`, `Status` (`none`/`planned`/`active`/`pending`/`done`/`parked`), `Kind` (freeform e.g. `experiment`, `thread`, `brief`), `Topics` (extra cross-cutting scopes), `Tags`, `Repo`. (If a folder's *own doc* is linked to a Plane 1 item via `ref`, displays the Plane 1 item's live status alongside a subtle `from task` indicator.)
   - **For Sources:** `Title`, `Status` (`unread`/`reading`/`read`/`archived`), `Kind`, `Authors`, `Year`, `Venue`, `URL`, `Topics`, `Tags`, plus read-only artifact indicator (`PDF ✓` / `URL` / `Extracted text ✓`).
   - Pressing `e` activates the exact same inline Field Select / Field Edit flow as the Tasks Inspector—calling `Vault::update_doc_meta` / `Vault::update_source_meta` so user Markdown prose is preserved byte-for-byte!
2. **Rendered Markdown Body (`markdown.rs`):**
   - Scrollable via `Ctrl-d` / `Ctrl-u` from **any** KB pane, or `j`/`k` when Preview is focused.
   - Renders headings, bold/italic/strikethrough, GFM tables, task checkboxes, fenced code blocks, and `⟦wikilinks⟧` in `theme.kb_badge`.
   - **Extracted Text Peek (`v` on Sources):** Toggles Preview body between user's personal notes (`kb/sources/<slug>.md`) and read-only extracted source text (`.cache/text/<slug>.md`, badged `Viewing extracted full text · press v for your notes`). If personal notes are empty, displays a friendly prompt (`"No personal notes yet — press E to write in $EDITOR, o to open PDF/URL, or v to read extracted text"`).
3. **Connections Footer (collapsible via `c`; focusable by scrolling down or pressing `g`):**
   - Divider shows live counts: `── Connections (2 tasks · 1 backlink · 2 links) ──`.
   - **Live Linked Plane 1 Tasks** (via Bridge): shows open tasks whose `kb_ref` points here or falls under this scope (mark, title, `★`, due date). Pressing `Enter` on a linked task **switches to Tasks mode with that exact task focused and selected!**
   - **Backlinks (`←`) & Outgoing `[[wikilinks]]` (`→`):** pressing `Enter` jumps directly to that KB entry, pushing the previous entry onto a KB navigation history stack (`Ctrl-o` jumps back!).

### 7.4 Key KB Workflows
- **`E` (`$EDITOR`):** Cleanly suspends ratatui (leaves alt screen, disables raw mode & mouse capture), spawns `$VISUAL` / `$EDITOR` / `vi` on the entry's `.md` path, restores terminal, clears screen, reloads + runs incremental `Vault::sync_index()`, and shows toast if modified.
- **`o` (Open natively):** Calls `Vault::open_target(path, true)` and launches via `open` (macOS) / `xdg-open` (Linux) detached. Automatically transitions `unread` → `reading` and shows toast (`"Opened ortiz-2025.pdf · marked reading"`). On a Doc with `repo:`, opens the repo URL or Finder/folder.
- **`T` (Spawn linked Plane 1 task):** Opens Bottom Capture Bar pre-filled with `[[<entry-ref>]] ` and shows the Bridge's nearest-scope resolved `@parent` as a live chip (`@Scify` or `@Legibility`)—user types `"Run ablation fri *"` and hits `Enter` to spawn the linked task without leaving KB mode!
- **`n` / `N` (New note / active doc):** Opens Bottom Capture Bar in current scope (`[+ Note in scify/legibility]` / `[+ Active doc in scify/legibility]`). Pressing `Enter` creates the file, selects it in Entries, and focuses Preview (press `E` to jump right into `$EDITOR`, or suffix with `!e` / press `Ctrl-E` in bar to create & open in `$EDITOR` immediately).
- **`A` (Add source async):** Opens Bottom Capture Bar (`[+ Source] URL, arXiv, DOI, tweet, or file path...`) pre-seeded with current scope's topic pill. On `Enter`, spawns a background worker thread calling `Vault::add_source_input` (never blocking the UI loop!). Status bar shows animated spinner `⠋ Fetching…`; on completion, inserts/selects the new source, refreshes scopes, and shows toast (`✓ Added "Sensor placement…" (PDF + text extracted)` or warning if offline stubbed).
- **`I` (Quick Idea):** Opens Bottom Capture Bar (`[+ Idea → legibility-ideas.md]`) and appends a bullet to the current scope's ideas file (or `kb/inbox.md` if at root).

---

## 8. Bottom Capture, Search, Command & Confirm Bar

Docked flush at the bottom of the screen (never obscuring the workspace with a floating center modal).

### 8.1 Capture Bar (2 rows when active)

```text
╭─ Completions (Tab cycle · Enter accept) ───────────────────╮  ← Anchored above bar only when active
│ ▎@scify/legibility     Research › Scify › Legibility       │
│  @scify                Research › Scify                    │
╰────────────────────────────────────────────────────────────╯
 [+ Task] Send eval to Dana @scify/legibility fri 3pm #ml !high * [[scify/legibility]]█
   ↳ "Send eval to Dana"  [@Legibility] [due: Fri 3pm] [#ml] [!high] [★] [≡ scify/legibility]
```

- **Line 1 (Input):** Colored mode badge (`[+ Task]`, `[+ Child of Scify]`, `[+ Cal: 2027-01-15]`, `[+ Task from KB]`, `[+ Source]`, `[+ Note in scify]`, `[+ Idea]`, `[+ Log]`, `[Move to]`) + full cursor-editable text input (`←`/`→`/`Home`/`End`/`Ctrl-a`/`Ctrl-e`/`Ctrl-w`/`Ctrl-u`/`Backspace`/`Delete`).
- **Line 2 (Live Parsed Token Chips):** Re-parsed on **every keystroke** via `capture::parse_line_with_templates()` (zero disk writes):
  - Clean title preview in quotes (`"Send eval to Dana"`).
  - Colored chips: `[@Parent]` (`area_color`), `[due: Fri 3pm]` / `[start: Jan 12–14]` (`warn`), `[↻ every fri]` (`accent`), `[/milestone]` (`accent`), `[#tag]` (`fg_muted`), `[!high]` (`alarm`), `[★]` (`star`), `[≡ kb/ref]` (`kb_badge`), `[🔗 1 link]` (`accent`).
  - **Live warnings/ambiguity:** If `captured.unclear.is_some()` or `!captured.warnings.is_empty()`, displays the exact message inline in `theme.alarm` (and never panics on ambiguous `@place` + repeat—fixing v1 crash #1.2!).
- **Anchored Tab-Completion Popup (max 6 rows, right above the Capture Bar):**
  - Triggered by `Tab` (or live when typing `@`, `#`, `/`, `[[`):
    - `@` → fuzzy matches `Snapshot` places (`@slug` + ancestor path).
    - `#` → existing notebook tags.
    - `/` → `Config.types` + templates (honoring v2's ≥2-char rule so `/a` never hijacks).
    - `[[` → live KB scopes, docs, and sources from `Vault`.
  - `Tab`/`↓` and `Shift-Tab`/`↑` cycle candidates; `Enter` or `Space` inserts completion; `Esc` closes the completion popup without discarding the capture line.

### 8.2 Live Search Bar (`/` — 1 row)
- ` / eval█                                        12 matches · Enter keep · Esc clear `
- Filters Tasks (title, body, tags, kb_ref, notes) or runs KB FTS5 search live on every keystroke (debounced 80 ms for KB FTS5 to stay silky-smooth at 60 fps).
- `Enter`: commits the query as a visible pill in the Filter Bar and returns focus to the filtered list.
- `Esc`: clears search and restores prior selection.

### 8.3 Command Bar (`:` — 1 row)
- Power commands with Tab completion: `:theme` (toggle dark/light), `:doctor` (run Plane 1 + KB diagnostics into a scrollable report pane), `:index` / `:reextract` (rebuild KB SQLite / re-extract PDFs async), `:zoom <place>`, `:mine` (toggle KB full-text search scope), `:open`, `:q` / `:quit`.

### 8.4 Confirmation Bar (`D`, History `r`, non-HEAD History `u` — 1 row)
- ` Delete "Scify" and 4 subtasks?   [y] Delete   [n / Esc] Cancel ` (`bg: theme.panel`, prompt in `theme.alarm` bold).
- In KB mode, explicitly lists impact: ` Delete "greedy-exp.md" (2 backlinks, 1 linked task)?   [y] Delete   [n / Esc] Cancel `.
- Only `y` / `Y` confirms; `n`, `Esc`, or any other key safely cancels.

---

## 9. Conflict-Free Keybinding Matrix

### 9.1 Core Invariants & Resolved v1/Scaffold Collisions

Before listing the matrix, four key collisions from v1 / early scaffolds are explicitly resolved:
1. **`u` (Undo) vs Zoom-out:** `u` is **always plane-aware Undo** (`U` / `Ctrl-r` = Redo). Zoom-out is **`Backspace` / `Z`** (and `0` for root, plus layered `Esc`), so pressing `u` never accidentally mutates data when trying to zoom out—or fails to undo when needed.
2. **`T` (Spawn Task) vs Theme toggle:** Theme toggle moves to **`~`** (and `:theme`), keeping **`T`** 100% dedicated to "Spawn linked Plane 1 Task" in KB mode.
3. **`n`/`N` (New) vs Log vs Move:** **`n`** is universally **New** (sibling task / calendar day item / KB note), **`N`** is **New child / active doc**, **`L`** is **add Log entry**, and **`m`** is **Move / Reparent** across both planes.
4. **Safe `D` / `Delete`:** Neither `D` nor `Delete` ever silently deletes a branch or KB file; both route through the confirmation bar when destructive (containers with children or any KB entry).

### 9.2 Layered `Esc` Unwinding Stack (Zero Surprises)

Pressing `Esc` always unwinds **exactly one layer** from innermost to outermost:
1. Close active Help overlay / Doctor report.
2. Close Completion popup (keeping Capture Bar open).
3. Cancel active Capture / Search / Command / Confirm bar.
4. In Inspector **Field Edit**: revert current field draft → return to **Field Select**.
5. In Inspector **Field Select**: exit Edit Mode → return to main list.
6. In Inspector **View Mode** / Calendar Day Agenda / History Diff / Compact secondary pane: return focus to primary pane.
7. Clear active Filter / Search pills (all active pills at once, showing `"Filters cleared"` toast).
8. Zoom out one level in the Breadcrumb stack (Tasks mode).
9. At clean root navigation: no-op (never quits accidentally—`q` quits!).

### 9.3 Complete Keybinding Matrix

| Key | Global (Nav) | Tasks: Tree (`1`) | Tasks: Now (`2`) | Tasks: Cal Grid (`3`) | Tasks: Cal Agenda (`3`) | Tasks: Board (`4`) | Tasks: History (`5`) | Inspector View / Edit | KB: Scopes | KB: Entries | KB: Preview |
|---|---|---|---|---|---|---|---|---|---|---|---|
| `Tab` | Switch Tasks ↔ KB | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | View: Global / **Edit: next field** | ← Global | ← Global | ← Global |
| `Shift-Tab` | Switch Tasks ↔ KB | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | View: Global / **Edit: prev field** | ← Global | ← Global | ← Global |
| `1`–`5` | Tasks views / KB lenses (`1`–`4`) | Views `1`–`5` | Views `1`–`5` | Views `1`–`5` | Views `1`–`5` | Views `1`–`5` | Views `1`–`5` | View: Global / Edit: literal | Lenses `1`–`4` | Lenses `1`–`4` | Lenses `1`–`4` |
| `j` / `↓` | — | Next row | Next item | +7 days | Next day item | Next card | Next commit | View: scroll / Edit: next field | Next scope | Next entry | Scroll down / next link |
| `k` / `↑` | — | Prev row | Prev item | -7 days | Prev day item | Prev card | Prev commit | View: scroll / Edit: prev field | Prev scope | Prev entry | Scroll up / prev link |
| `h` / `←` | — | Fold or parent | Fold bucket | -1 day | Back to Grid | Prev col | — | View: back to list / Edit: cycle prev | Fold scope | Focus Scopes | Focus Entries |
| `l` / `→` | — | Unfold, child, or Insp | Unfold or Insp | +1 day | Focus Insp | Next col | Focus Diff | Edit: cycle next | Unfold or Entries | Focus Preview | — |
| `Ctrl-h`/`l` | Force pane focus L/R | ← Global | ← Global | Grid ↔ Agenda | Grid ↔ Agenda | Board ↔ Insp | List ↔ Diff | Back to list | Pane L/R | Pane L/R | Pane L/R |
| `Ctrl-d`/`u` | Scroll right pane ½ pg | Scroll Inspector | Scroll Inspector | Scroll Inspector | Scroll Inspector | Scroll Inspector | Scroll Diff | Scroll Inspector | Scroll Preview | Scroll Preview | Scroll Preview |
| `Enter` | — | Zoom container / Focus Insp leaf | Fold header / Focus Insp | Focus Day Agenda | Edit or focus Insp | Focus Insp | Focus Diff | View: open ref / Edit: edit or save | Focus Entries | Focus Preview | Jump to Connection link/task |
| `Space` | — | Toggle fold | Toggle bucket fold | — | — | — | — | Edit: toggle/cycle enum | Toggle scope fold | — | — |
| `z` | — | Zoom into branch | Zoom into item | — | — | — | — | — | — | — | — |
| `Z`/`Bksp` | — | Zoom out 1 level | Zoom out 1 level | Zoom out 1 level | Zoom out 1 level | Zoom out 1 level | — | — | — | — | Back in KB nav |
| `0` | — | Zoom to Everything | Zoom to Everything | Zoom to Everything | Zoom to Everything | Zoom to Everything | — | — | — | — | — |
| `[` / `]` | — | — | — | Prev / Next month | Prev / Next month | — | — | — | — | Toggle Scopes (<100w) | — |
| `{` / `}` | — | — | — | Prev / Next year | Prev / Next year | — | — | — | — | — | — |
| `t` | — | — | — | Jump to Today | Jump to Today | — | — | — | — | — | — |
| `<` / `>` | — | — | — | — | — | Move card L/R col | — | — | — | — | — |
| `i` | — | Toggle Inspector | Toggle Inspector | — | — | Toggle Inspector | — | Close Inspector | — | — | — |
| `e` | — | Inline edit in Insp | Inline edit in Insp | — | Inline edit | Inline edit in Insp | — | Enter Field Select | — | Inline edit meta | Inline edit meta |
| `E` | — | Desc in `$EDITOR` | Desc in `$EDITOR` | — | Desc in `$EDITOR` | Desc in `$EDITOR` | — | Desc in `$EDITOR` | — | Open in `$EDITOR` | Open in `$EDITOR` |
| `n` | — | Add sibling task | Add task | Add on sel. day | Add on sel. day | Add in column | — | — | New note in scope | New note in scope | New note in scope |
| `N` | — | Add child task | Add child task | — | Add child task | Add child task | — | — | New active doc | New active doc | New active doc |
| `A` | — | — | — | — | — | — | — | — | Add Source (async) | Add Source (async) | Add Source (async) |
| `I` | — | — | — | — | — | — | — | — | Quick Idea | Quick Idea | Quick Idea |
| `T` | — | — | — | — | — | — | — | — | Spawn Task (scope) | Spawn linked Task | Spawn linked Task |
| `x` | — | Toggle done | Toggle done | — | Toggle done | Toggle done | — | Toggle done (View) | — | — | — |
| `*` | — | Toggle focus ★ | Toggle focus ★ | — | Toggle focus ★ | Toggle focus ★ | — | Toggle focus (View) | — | — | — |
| `s` | — | Cycle status | Cycle status | — | Cycle status | Cycle status | — | Cycle status (View) | — | Cycle doc/read status | Cycle doc/read status |
| `p` | — | Cycle priority | Cycle priority | — | Cycle priority | Cycle priority | — | Cycle priority (View) | — | — | — |
| `S` | — | Skip repeating | Skip repeating | — | Skip repeating | Skip repeating | — | Skip repeating (View) | — | — | — |
| `J` / `K` | — | Reorder sibling ↓/↑ | — | — | — | — | — | — | — | — | — |
| `L` | — | Add log entry | Add log entry | — | Add log entry | Add log entry | — | Add log entry (View) | — | — | — |
| `m` | — | Move / reparent | Move / reparent | — | Move / reparent | Move / reparent | — | — | — | Move / rename entry | Move / rename entry |
| `o` | — | Open link/KB ref | Open link/KB ref | — | Open link/KB ref | Open link/KB ref | — | Open link/KB ref | — | Open PDF/URL/repo | Open PDF/URL/repo |
| `w` | — | Open/create KB doc | Open/create KB doc | — | Open/create KB doc | Open/create KB doc | — | Open/create KB doc | — | — | — |
| `v` | — | — | — | — | — | — | — | — | — | Toggle extracted txt | Toggle extracted txt |
| `c` | — | — | — | — | — | — | — | — | — | — | Toggle Connections |
| `g` | — | — | — | — | — | — | — | — | — | Jump to Connections | Jump to Connections |
| `Ctrl-o` | — | — | — | — | — | — | — | — | KB nav back | KB nav back | KB nav back |
| `a` (`.` alias) | — | Toggle show done | Toggle show done | Toggle show done | Toggle show done | Toggle show done | — | — | — | — | — |
| `f` | — | Toggle focus-only | Toggle focus-only | Toggle focus-only | Toggle focus-only | Toggle focus-only | Cycle plane filter | — | — | Cycle scope type filter | — |
| `D` | — | Delete (confirms) | Delete (confirms) | — | Delete (confirms) | Delete (confirms) | — | Delete (View) | — | Delete (confirms) | Delete (confirms) |
| `u` | Plane-aware Undo | Undo task | Undo task | Undo task | Undo task | Undo task | Undo sel. commit | Undo task (View) | Undo KB | Undo KB | Undo KB |
| `U`/`Ctrl-r` | Plane-aware Redo | Redo task | Redo task | Redo task | Redo task | Redo task | — | Redo task (View) | Redo KB | Redo KB | Redo KB |
| `r` | — | — | — | — | — | — | Restore from rev | — | — | — | — |
| `/` | Live Search / FTS5 | Live filter | Live filter | Live filter | Live filter | Live filter | Filter commits | — | FTS5 search | FTS5 search | FTS5 search |
| `:` | Command bar | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | View: Global | ← Global | ← Global | ← Global |
| `~` | Toggle Dark/Light | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | View: Global | ← Global | ← Global | ← Global |
| `?` | Toggle Help | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | View: Global | ← Global | ← Global | ← Global |
| `q` | Quit | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | View: Global | ← Global | ← Global | ← Global |
| `Ctrl-c` | Force Quit (always) | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global | ← Global |

> **Note:** Update `src/tui/help.rs` in Wave 3 so the in-app `?` overlay reflects this exact conflict-free matrix (`~` for theme, `n`/`N` for new, `L` for log, `a`/`f` for filters, `Backspace`/`Z` for zoom out, `A` for add source).

---

## 10. Mouse Interaction Specification

Enable `crossterm::event::EnableMouseCapture` on TUI startup and cleanly disable it before suspending for `$EDITOR` and on exit. Each render frame populates a lightweight `LayoutRegions` hit-test map (`Vec<(Rect, HitTarget)>`).

| Target | Left Click | Double Click | Scroll Wheel (`Up`/`Down`) |
|---|---|---|---|
| **Top Bar Workspace Pill** (`Tasks` / `KB`) | Switch workspace | — | — |
| **Top Bar View Tab** (`1`–`5` / `1`–`4`) | Switch view / lens | — | — |
| **Breadcrumb Segment** | Zoom directly to that ancestor | — | — |
| **Filter Pill** (`×`) | Clear that specific filter | — | — |
| **Tree / Now / History / KB Row** | Focus pane + select row (clicking fold chevron `▸`/`▾` toggles fold directly!) | Tree container: zoom in; Tree leaf: edit in Inspector; KB entry: open (`o` for Source, `$EDITOR` for Doc) | Scrolls hovered pane 3 rows without stealing focus |
| **Calendar Day Cell** | Focus Grid + select day | Focus Day Agenda for that day | Prev / Next month when hovered over Grid |
| **Board Card** | Focus column + select card | Open Inline Inspector for card | Scrolls hovered column |
| **Inspector / KB Meta Field** | Focus Inspector + enter Field Edit (or cycle enum) on that exact field | — | Scrolls Inspector / Preview body |
| **KB Connections Row** | Select connection | Jump to KB entry or linked Plane 1 task | Scrolls Connections / Preview |

Double-click threshold: `350 ms` on the same `(HitTarget)` variant and coordinates within 1 cell.

---

## 11. Rust Implementation Architecture (Wave 3 Blueprint)

### 11.1 Module Layout under `src/tui/`

```text
src/tui/
  mod.rs          # Terminal lifecycle (raw mode, alt screen, mouse, panic hook, $EDITOR suspend/resume, main loop)
  app.rs          # App struct, event dispatch, BgEvent channel, external-change polling, undo/redo/mutation wiring
  state.rs        # Workspace, TasksView, KbLens, Focus, InputMode, InspectorState, CaptureState, LayoutRegions
  theme.rs        # (Existing) Dark/light Theme palette
  markdown.rs     # (Existing) pulldown-cmark -> Ratatui rich renderer
  help.rs         # (Update) Conflict-free help overlay matching Section 9
  views/
    mod.rs
    chrome.rs     # Top bar, conditional Breadcrumb & Filter pill bar, Bottom status bar, Toasts
    tree.rs       # View 1: unified outline builder + renderer
    now.rs        # View 2: Snapshot::agenda() sections + renderer
    calendar.rs   # View 3: month grid + day agenda renderer
    board.rs      # View 4: 4-column Kanban renderer
    history.rs    # View 5: git commit list + similar::TextDiff renderer
    inspector.rs  # Inline Inspector (Tasks fields + KB metadata card + Field Edit widget)
    kb.rs         # Plane 2 3-pane workspace (Scopes, Entries/FTS5, Preview + Connections)
    capture_bar.rs# Unified bottom Capture / Search / Command / Confirm bar + anchored completion popup
```

### 11.2 Core State Enums (`src/tui/state.rs`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workspace { Tasks, Kb }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TasksView { Tree, Now, Calendar, Board, History }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KbLens { All, Active, Sources, Unread }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Main,              // Tree, Now, Board, History commit list
    CalendarGrid,
    CalendarAgenda,
    HistoryDiff,
    InspectorView,
    InspectorFieldSelect,
    InspectorFieldEdit,
    KbScopes,
    KbEntries,
    KbPreview,
    KbConnections,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    Capture(CaptureKind),   // TaskSibling, TaskChild(id), TaskOnDate(NaiveDate), TaskFromKb(ref), KbNote, KbActiveDoc, KbSource, KbIdea, TaskLog(id), MoveTask(id), MoveKb(path)
    Search,
    Command,
    Confirm(ConfirmAction), // DeleteTask { id, child_count }, DeleteKb { path, backlinks, tasks }, RestoreCommit { rev }, UndoCommit { rev }
    Help,
    Doctor(Vec<String>),    // Scrollable diagnostics report
}
```

### 11.3 Background Worker & External Sync Protocol

```rust
pub enum BgEvent {
    SourceFetchFinished {
        input: String,
        result: crate::error::Result<crate::kb::vault::AddSourceOutcome>,
    },
    IndexRebuilt {
        count: usize,
        re_extracted: bool,
    },
}
```

- Event loop polls `crossterm::event::poll(Duration::from_millis(80))` so the spinner (`⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏`) animates smoothly while background fetches run and CPU usage stays near zero when idle.
- Every ~500 ms (when idle in `InputMode::Normal`), check `notebook.cache_version()` and `vault.sync_index()` if mtimes changed; if updated externally (CLI, vim, Claude Code), refresh `Snapshot` / KB cache while **preserving cursor by `Item.id` / `KbEntry.path`**!
- **Panic hook:** Install a panic hook before entering alternate screen that calls `disable_raw_mode()`, `LeaveAlternateScreen`, and `DisableMouseCapture` so a panic never leaves the user's shell corrupted.

### 11.4 Regression Checklist Against v1 Review (`docs/review.md`)

| v1 Bug (`review.md`) | v2 TUI Guarantee |
|---|---|
| #1.1 Typing date range crashes TUI (`None` in `.values()`) | `Inspector` `When` preview calls `dates::parse_span` returning `(String, Option<String>)`—no `None` unwrapping. |
| #1.2 Ambiguous `@place` + repeat crashes Capture preview | `capture::parse_line_with_templates` handles `unclear` safely; preview renders `captured.unclear` chip without unwrapping date. |
| #1.2 `<`/`>` in Board crashes when sidebar focused on dropped item | Board has no LHS gutter; `<`/`>` checks `focus == Focus::Main && view == TasksView::Board` and bounds-checks target column. |
| #1.2 Thread-unsafe `call_later` in background fetch | Pure Rust `std::sync::mpsc::channel::<BgEvent>()` drained on main TUI thread. |
| #1.5 `$EDITOR` clearing description reverts to old text | Compare edited file bytes/mtime explicitly; empty string saved intentionally clears `body`. |
| #1.7 Board omits items with empty `status` | Board reads `Snapshot::board_for()`, which uses effective `Snapshot::status(item)`. |
| #1.9 Calendar add >30d in past schedules next year | Calendar `n` seeds unambiguous ISO `YYYY-MM-DD` (not relative `"Nov 15"`). |
| #1.9 Overdue timed spans styled wrong | Overdue check requires `end_day.unwrap_or(start_day) < today`. |
| #1.9 History mislabels `"Redid:"` as `"Redo"` | Check `commit.undoes.is_some() && commit.summary.starts_with("Undid:")`. |
| #4.3 One-keystroke recursive `D`/`Delete` with no confirm | `D` routes through `InputMode::Confirm` for containers with children and all KB entries; `Delete` is never an unconfirmed shortcut. |
| §10.4 Two presses of `Enter` deleted library rows | `Enter` is strictly navigational/read-only across all lists; only confirmed `D` deletes. |
