//! Headless `ratatui::backend::TestBackend` integration tests driving `bn::tui::App`.

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Local, NaiveDate, TimeDelta, TimeZone};
use crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use tempfile::TempDir;

use bn::bridge::Bridge;
use bn::demo::create_demo;
use bn::kb::frontmatter;
use bn::kb::model::DocStatus;
use bn::kb::vault::{KbFilter, Vault};
use bn::tasks::dates;
use bn::tasks::notebook::{AddParams, Notebook};
use bn::tui::state::{
    BgEvent, CaptureKind, ConfirmAction, Focus, InputMode, KbLens, PinnedPane, TasksView,
    ToastLevel, Workspace,
};
use bn::tui::{App, ExternalEditorRequest, ExternalEditorResult};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn type_str(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
}

fn buffer_text(buf: &Buffer) -> String {
    let area = buf.area;
    let mut out = String::with_capacity((area.width as usize + 1) * area.height as usize);
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn render_to_string(app: &mut App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    buffer_text(terminal.backend().buffer())
}

/// Navigate to a specific KB entry path using real arrow-key input (`1` All lens, `↑` to top, `↓` down).
fn select_kb_path_via_keys(app: &mut App, target_path: &str) {
    assert_eq!(app.workspace(), Workspace::Kb);
    app.handle_key(key(KeyCode::Char('1')));
    // Ensure focus is on KbEntries
    while app.focus() != Focus::KbEntries {
        match app.focus() {
            Focus::KbScopes => app.handle_key(key(KeyCode::Right)),
            _ => app.handle_key(key(KeyCode::Left)),
        }
    }
    for _ in 0..30 {
        app.handle_key(key(KeyCode::Up));
    }
    for _ in 0..40 {
        if app.selected_kb_path() == Some(target_path) {
            return;
        }
        app.handle_key(key(KeyCode::Down));
    }
    assert_eq!(
        app.selected_kb_path(),
        Some(target_path),
        "could not locate KB entry {target_path}"
    );
}

#[test]
fn renders_all_tasks_views_help_and_kb_at_responsive_breakpoints_and_tiny_guard() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    let today = app.snapshot().today();
    let expected_month = today.format("%b").to_string().to_ascii_uppercase();

    // 1. Tiny-terminal guard (`30×10` < `40×12` minimum) across every view & workspace
    for view_key in ['1', '2', '3', '4', '5'] {
        app.handle_key(key(KeyCode::Char(view_key)));
        let tiny = render_to_string(&mut app, 30, 10);
        assert!(
            tiny.contains("30×10 < 40×12"),
            "expected tiny-terminal guard at 30×10 for view {view_key}, got:\n{tiny}"
        );
    }
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    let tiny_kb = render_to_string(&mut app, 30, 10);
    assert!(tiny_kb.contains("30×10 < 40×12"));
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Tasks);

    // 2. Full responsive breakpoints: Compact (80×24), Wide (120×40), Extra-Wide (180×50)
    for (w, h) in [(80, 24), (120, 40), (180, 50)] {
        // View 1: Tree
        app.handle_key(key(KeyCode::Char('1')));
        assert_eq!(app.tasks_view(), TasksView::Tree);
        let tree_screen = render_to_string(&mut app, w, h);
        assert!(
            tree_screen.contains("Research") && tree_screen.contains("Scify"),
            "Tree at {w}×{h} missing Research/Scify:\n{tree_screen}"
        );

        // View 2: Now
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(app.tasks_view(), TasksView::Now);
        let now_screen = render_to_string(&mut app, w, h);
        assert!(
            now_screen.contains("Focus"),
            "Now at {w}×{h} missing Focus bucket:\n{now_screen}"
        );

        // View 3: Calendar (Sun–Sat continuous rolling weeks, 3-letter uppercase month labels, hatched weekends)
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(app.tasks_view(), TasksView::Calendar);
        let cal_screen = render_to_string(&mut app, w, h);
        assert!(
            cal_screen.contains(&expected_month)
                && cal_screen.contains("Sun")
                && cal_screen.contains("Sat")
                && cal_screen.contains('░'),
            "Calendar at {w}×{h} missing 3-letter month `{expected_month}`, Sun..Sat header, or weekend hatching:\n{cal_screen}"
        );

        // View 4: Board
        app.handle_key(key(KeyCode::Char('4')));
        assert_eq!(app.tasks_view(), TasksView::Board);
        let board_screen = render_to_string(&mut app, w, h);
        assert!(
            board_screen.to_ascii_lowercase().contains("todo"),
            "Board at {w}×{h} missing todo column:\n{board_screen}"
        );

        // View 5: History
        app.handle_key(key(KeyCode::Char('5')));
        assert_eq!(app.tasks_view(), TasksView::History);
        let hist_screen = render_to_string(&mut app, w, h);
        assert!(
            hist_screen.contains("Hist"),
            "History at {w}×{h} missing Hist tab:\n{hist_screen}"
        );

        // Help overlay (`?`) and close (`Esc`)
        app.handle_key(key(KeyCode::Char('?')));
        assert!(matches!(app.input_mode(), InputMode::Help { .. }));
        let help_screen = render_to_string(&mut app, w, h);
        assert!(
            help_screen.contains("Esc"),
            "Help overlay at {w}×{h} missing Esc hint:\n{help_screen}"
        );
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.input_mode(), &InputMode::Normal);

        // KB Workspace (`Tab`)
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.workspace(), Workspace::Kb);
        let kb_screen = render_to_string(&mut app, w, h);
        if w >= 120 {
            // Wide tier displays Scopes, Entries, and Preview side-by-side simultaneously
            assert!(
                kb_screen.contains("Scopes") && kb_screen.contains("Preview"),
                "Wide KB at {w}×{h} missing Scopes/Preview:\n{kb_screen}"
            );
        } else {
            // Compact 80×24 shows Entries first; `[` opens Scopes drawer and `Enter` opens Preview
            app.handle_key(key(KeyCode::Char('[')));
            let scopes_drawer = render_to_string(&mut app, w, h);
            assert!(
                scopes_drawer.contains("Scopes"),
                "Compact KB Scopes drawer at {w}×{h} missing Scopes:\n{scopes_drawer}"
            );
            app.handle_key(key(KeyCode::Char('['))); // close drawer
            app.handle_key(key(KeyCode::Enter)); // focus Preview
            let preview_compact = render_to_string(&mut app, w, h);
            assert!(
                preview_compact.contains("Preview"),
                "Compact KB Preview at {w}×{h} missing Preview:\n{preview_compact}"
            );
            app.handle_key(key(KeyCode::Left)); // back to Entries
        }

        // Return to Tasks workspace for next breakpoint iteration
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.workspace(), Workspace::Tasks);
    }
}

#[test]
fn tree_zoom_hoist_breadcrumbs_and_unwind() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    app.handle_key(key(KeyCode::Char('1')));
    assert_eq!(app.tasks_state().zoom_root, None);

    // Ensure selection starts on `Research` area at top of Tree
    for _ in 0..20 {
        app.handle_key(key(KeyCode::Up));
    }
    let first_id = app.selected_task_id().unwrap().to_string();
    assert_eq!(app.snapshot().get(&first_id).unwrap().title, "Research");

    // `Enter` on container (`Research`) opens RHS Inspector EDIT mode (never surprises with zoom!)
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::InspectorFieldSelect);
    assert_eq!(app.tasks_state().zoom_root, None);
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.focus(), Focus::Main);

    // `z` explicitly zooms/hoists into `Research` and shows Breadcrumb bar
    app.handle_key(key(KeyCode::Char('z')));
    assert_eq!(app.tasks_state().zoom_root.as_deref(), Some(first_id.as_str()));
    let zoomed_area = render_to_string(&mut app, 120, 40);
    assert!(
        zoomed_area.contains("Everything › Research"),
        "expected Breadcrumb bar `Everything › Research`:\n{zoomed_area}"
    );
    assert!(
        !zoomed_area.contains("Back Office"),
        "sibling areas outside zoom root must be hidden"
    );

    // Top child inside `Research` is `Scify`; press `z` to zoom deeper
    let scify_id = app.selected_task_id().unwrap().to_string();
    assert_eq!(app.snapshot().get(&scify_id).unwrap().title, "Scify");
    app.handle_key(key(KeyCode::Char('z')));
    assert_eq!(
        app.tasks_state().zoom_root.as_deref(),
        Some(scify_id.as_str())
    );
    let zoomed_proj = render_to_string(&mut app, 120, 40);
    assert!(
        zoomed_proj.contains("Everything › Research › Scify"),
        "expected nested Breadcrumb bar:\n{zoomed_proj}"
    );

    // `Backspace` unwinds one zoom level back to `Research`
    app.handle_key(key(KeyCode::Backspace));
    assert_eq!(app.tasks_state().zoom_root.as_deref(), Some(first_id.as_str()));
    let unwound_once = render_to_string(&mut app, 120, 40);
    assert!(unwound_once.contains("Everything › Research"));
    assert!(!unwound_once.contains("› Scify"));

    // Zoom back into `Scify`, then press `0` to unwind directly to root (`Everything`)
    app.handle_key(key(KeyCode::Char('z')));
    assert!(app.tasks_state().zoom_root.is_some());
    app.handle_key(key(KeyCode::Char('0')));
    assert_eq!(app.tasks_state().zoom_root, None);
    let root_screen = render_to_string(&mut app, 120, 40);
    assert!(!root_screen.contains("Everything ›"));
    assert!(root_screen.contains("Back Office"));
}

#[test]
fn zero_modal_inline_inspector_editing_persists_to_disk() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    // Move down in Tree to a concrete task under Research / Scify using arrow keys
    app.handle_key(key(KeyCode::Char('1')));
    for _ in 0..20 {
        app.handle_key(key(KeyCode::Up));
    }
    app.handle_key(key(KeyCode::Down)); // Scify
    app.handle_key(key(KeyCode::Down)); // first task under Scify
    let task_id = app.selected_task_id().unwrap().to_string();

    // Press `Enter` -> focuses inline Inspector fields (`InputMode::Normal`, NO modal!)
    // (`e` is removed in Tasks since `Enter` is the single edit entry key.)
    app.handle_key(key(KeyCode::Char('e')));
    assert_eq!(app.focus(), Focus::Main, "`e` must be a no-op in Tasks normal mode");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::InspectorFieldSelect);
    assert_eq!(app.input_mode(), &InputMode::Normal);

    // Press `Enter` on field 0 (`Title`) -> inline edit directly inside the Inspector pane
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);
    assert_eq!(app.input_mode(), &InputMode::Normal);

    app.handle_key(ctrl('u'));
    type_str(&mut app, "Zero-Modal Inline Edited Task");
    let during_edit = render_to_string(&mut app, 120, 40);
    assert!(
        during_edit.contains("Zero-Modal Inline Edited Task"),
        "inline edit buffer must render directly inside the Inspector pane:\n{during_edit}"
    );
    assert_eq!(
        app.input_mode(),
        &InputMode::Normal,
        "editing must stay strictly zero-modal"
    );

    // Commit with `Ctrl-S` -> persists straight to disk and returns focus cleanly
    app.handle_key(ctrl('s'));
    assert_eq!(app.focus(), Focus::Main);
    assert_eq!(
        app.snapshot().get(&task_id).unwrap().title,
        "Zero-Modal Inline Edited Task"
    );

    // Open a brand-new Notebook handle from disk to verify persistence
    let disk_nb = Notebook::open(tmp.path(), Some("verifier".into())).unwrap();
    assert_eq!(
        disk_nb.get(&task_id).unwrap().title,
        "Zero-Modal Inline Edited Task"
    );

    // 1. Verify Arrow-Only navigation (`h`/`j`/`k` no longer move or fold; Left/Right only fold),
    //    `Enter` on a leaf opens RHS EDIT (never Cell Edit!), and `c` explicitly enters Cell Edit!
    app.handle_key(key(KeyCode::Char('j')));
    app.handle_key(key(KeyCode::Char('k')));
    app.handle_key(key(KeyCode::Char('h')));
    assert_eq!(app.focus(), Focus::Main);
    assert_eq!(app.selected_task_id(), Some(task_id.as_str()));
    app.handle_key(key(KeyCode::Right)); // right on leaf -> no-op, stays in Main
    assert_eq!(app.focus(), Focus::Main);
    assert_eq!(app.selected_task_id(), Some(task_id.as_str()));
    app.handle_key(key(KeyCode::Left)); // left on leaf -> no-op, stays on same leaf
    assert_eq!(app.focus(), Focus::Main);
    assert_eq!(app.selected_task_id(), Some(task_id.as_str()));

    // Enter on leaf -> consistent RHS Inspector EDIT mode (never enters Cell Edit unexpectedly)
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.workspace(), Workspace::Tasks);
    assert_eq!(app.focus(), Focus::InspectorFieldSelect);
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.focus(), Focus::Main);

    // Explicit `c` -> Direct Spreadsheet Cell-Edit Mode (`TreeCellEdit`) on Title cell
    app.handle_key(key(KeyCode::Char('c')));
    assert_eq!(app.workspace(), Workspace::Tasks);
    assert_eq!(app.focus(), Focus::TreeCellEdit);
    let cell_screen = render_to_string(&mut app, 120, 40);
    assert!(
        cell_screen.contains("[CELL: Title]") && cell_screen.contains(" CELL EDIT "),
        "expected `[CELL: Title]` and bottom `CELL EDIT` mode pill:\n{cell_screen}"
    );
    // `l` / `L` works while inside edit mode, and `Tab` <-> `c` cleanly flip between CELL EDIT and EDIT!
    app.handle_key(key(KeyCode::Char('l')));
    assert!(app.is_legend_open());
    app.handle_key(key(KeyCode::Char('l')));
    assert!(!app.is_legend_open());
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.focus(), Focus::InspectorFieldSelect);
    let card_edit_screen = render_to_string(&mut app, 120, 40);
    assert!(
        card_edit_screen.contains(" EDIT ")
            && card_edit_screen.contains("[EDIT]")
            && !card_edit_screen.contains('█'),
        "expected `EDIT` mode pill, `[EDIT]` title badge, and NO progress bars:\n{card_edit_screen}"
    );
    app.handle_key(key(KeyCode::Char('c')));
    assert_eq!(app.focus(), Focus::TreeCellEdit);
    // Left moves Title -> Status -> Priority; Enter opens the exact RHS Priority dropdown!
    app.handle_key(key(KeyCode::Left)); // Status
    app.handle_key(key(KeyCode::Left)); // Priority
    let prio_cell_screen = render_to_string(&mut app, 120, 40);
    assert!(prio_cell_screen.contains("[CELL: Priority]"));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::InspectorDropdown);
    // In dropdown: Right/Down goes next, Left/Up goes previous!
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Left));
    app.handle_key(key(KeyCode::Esc)); // closes dropdown back to TreeCellEdit
    assert_eq!(app.focus(), Focus::TreeCellEdit);
    app.handle_key(key(KeyCode::Esc)); // exits TreeCellEdit cleanly back to Main
    assert_eq!(app.focus(), Focus::Main);

    // Dropdown picker + live LHS preview + Esc-revert + Enter-saves flow!
    // Field 0 = Title, Field 1 = Type, Field 2 = Status.
    // Browsing a dropdown OR typing in RHS previews LIVE on the LHS pane with ZERO disk writes;
    // pressing Esc reverts LHS instantaneously; pressing Enter persists cleanly!
    let head_before = disk_nb.version().unwrap();
    app.handle_key(key(KeyCode::Enter));

    // Live Title preview on LHS as you type, and instant revert on Esc!
    app.handle_key(key(KeyCode::Enter)); // open Title text edit
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);
    app.handle_key(ctrl('u'));
    type_str(&mut app, "LIVE_LHS_TITLE_PREVIEW");
    let live_title_screen = render_to_string(&mut app, 120, 40);
    // Count occurrences: must appear on BOTH LHS Tree AND RHS Inspector!
    let occurrences = live_title_screen.matches("LIVE_LHS_TITLE_PREVIEW").count();
    assert!(
        occurrences >= 2,
        "typed Title must live-preview on LHS AND RHS before saving (found {occurrences}):\n{live_title_screen}"
    );
    assert_eq!(disk_nb.version().unwrap(), head_before, "live typing must not write to disk");
    app.handle_key(key(KeyCode::Esc)); // cancel -> LHS reverts immediately!
    let reverted_screen = render_to_string(&mut app, 120, 40);
    assert!(
        !reverted_screen.contains("LIVE_LHS_TITLE_PREVIEW")
            && reverted_screen.contains("Zero-Modal Inline Edited Task"),
        "Esc must revert live LHS preview cleanly:\n{reverted_screen}"
    );

    // Live Type dropdown preview on LHS (`milestone` -> `◆`), revert on Esc, then save on Enter!
    app.handle_key(key(KeyCode::Down)); // field 1: Type
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::InspectorDropdown);
    app.handle_key(key(KeyCode::Char('m'))); // highlight `milestone` (unsaved!)
    let live_type_screen = render_to_string(&mut app, 120, 40);
    let lhs_task_line = live_type_screen
        .lines()
        .filter_map(|l| l.split("││").next())
        .find(|lhs| lhs.contains("Zero-Modal Inline"))
        .unwrap_or("");
    assert!(
        lhs_task_line.contains('◆'),
        "hovering `milestone` in Type dropdown must live-preview `◆` on LHS row:\n{lhs_task_line}"
    );
    assert_eq!(disk_nb.version().unwrap(), head_before, "hovering dropdown must not write");
    app.handle_key(key(KeyCode::Esc)); // cancel -> LHS reverts away from `◆`!
    let reverted_type_screen = render_to_string(&mut app, 120, 40);
    let lhs_reverted_line = reverted_type_screen
        .lines()
        .filter_map(|l| l.split("││").next())
        .find(|lhs| lhs.contains("Zero-Modal Inline"))
        .unwrap_or("");
    assert!(
        !lhs_reverted_line.contains('◆'),
        "Esc must revert live `◆` preview on LHS row:\n{lhs_reverted_line}"
    );

    // Now actually pick `milestone` and save with Enter!
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::InspectorDropdown);
    app.handle_key(key(KeyCode::Right)); // browse with Right -> zero writes!
    app.handle_key(key(KeyCode::Left));  // browse back with Left -> zero writes!
    assert_eq!(disk_nb.version().unwrap(), head_before, "browsing dropdown must not write");
    app.handle_key(key(KeyCode::Char('m'))); // jump to `milestone`
    app.handle_key(key(KeyCode::Enter)); // Enter saves directly!
    assert_eq!(app.focus(), Focus::InspectorFieldSelect);
    assert_eq!(app.snapshot().get(&task_id).unwrap().item_type, "milestone");
    assert_ne!(disk_nb.version().unwrap(), head_before);
    // Verify `✓ saved` renders to the RIGHT of `[EDIT]` so `[EDIT]` never shifts!
    let saved_hdr_screen = render_to_string(&mut app, 120, 40);
    assert!(
        saved_hdr_screen.contains("[EDIT]  ✓ saved"),
        "expected `✓ saved` to appear to the right of `[EDIT]`:\n{saved_hdr_screen}"
    );

    // Field 2: Status -> open dropdown, verify options, press Enter to save `waiting`!
    app.handle_key(key(KeyCode::Down)); // field 2: Status
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::InspectorDropdown);
    let dd_screen = render_to_string(&mut app, 120, 40);
    assert!(
        dd_screen.contains("Status") && dd_screen.contains("waiting") && dd_screen.contains("done"),
        "expected Status dropdown options rendered:\n{dd_screen}"
    );
    app.handle_key(key(KeyCode::Char('w'))); // jump to `waiting`
    app.handle_key(key(KeyCode::Enter)); // Enter saves directly!
    assert_eq!(app.focus(), Focus::InspectorFieldSelect);
    assert_eq!(app.snapshot().get(&task_id).unwrap().status, "waiting");

    // Verify RHS Inspector displays 1:1 glyphs (`◌ waiting`, `◆ milestone`),
    // consistent single-pill Priority (`[· normal]` / `[! high]`, NOT all 3 expanded),
    // and navigable Description (built-in Markdown editor!) + `+ Add log entry`!
    let rhs_screen = render_to_string(&mut app, 120, 40);
    assert!(
        rhs_screen.contains("◌ waiting")
            && rhs_screen.contains("◆ milestone")
            && !rhs_screen.contains("[↓ low] [· normal] [! high]")
            && rhs_screen.contains("+ Add log entry"),
        "RHS Inspector must render 1:1 glyphs, single-pill Priority, and + Add log entry:\n{rhs_screen}"
    );

    // Navigate down to `Description` in RHS and press `Enter` -> opens built-in Markdown Editor!
    while app.focus() == Focus::InspectorFieldSelect {
        let screen = render_to_string(&mut app, 120, 40);
        if screen.contains("[Enter edit · E vim]") {
            break;
        }
        app.handle_key(key(KeyCode::Down));
    }
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::TaskDescEditor);
    assert!(app.is_editing_task_description());
    let desc_ed_screen = render_to_string(&mut app, 120, 40);
    assert!(
        desc_ed_screen.contains("[DESC EDIT]") && desc_ed_screen.contains(" DESC EDIT "),
        "expected built-in Task Description Markdown editor:\n{desc_ed_screen}"
    );
    app.handle_key(key(KeyCode::End));
    app.handle_key(key(KeyCode::Enter));
    type_str(&mut app, "Built-in editor note");
    app.handle_key(ctrl('s')); // save description
    app.handle_key(key(KeyCode::Esc)); // close cleanly back to InspectorFieldSelect
    assert_eq!(app.focus(), Focus::InspectorFieldSelect);
    assert!(
        app.snapshot()
            .get(&task_id)
            .unwrap()
            .body
            .contains("Built-in editor note")
    );

    // Move one step down to `+ Add log entry` and press `Enter` -> opens log capture bar!
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(
        app.input_mode(),
        InputMode::Capture(CaptureKind::TaskLog { .. })
    ));
    type_str(&mut app, "Added right from RHS");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.input_mode(), &InputMode::Normal);
    assert!(
        app.snapshot()
            .get(&task_id)
            .unwrap()
            .notes
            .iter()
            .any(|n| n.text.contains("Added right from RHS"))
    );

    // Esc exits cleanly with zero confirmation prompt since Enter already saved!
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.input_mode(), &InputMode::Normal);
    assert_eq!(app.focus(), Focus::Main);

    // Verify `l` (and `L`) toggles the floating lower-right Legend popup and Esc closes it!
    app.handle_key(key(KeyCode::Char('l')));
    assert!(app.is_legend_open());
    let legend_screen = render_to_string(&mut app, 120, 40);
    assert!(
        legend_screen.contains("Legend (l / Esc)")
            && legend_screen.contains("Lifecycle")
            && legend_screen.contains("blocked"),
        "expected lower-right Legend popup:\n{legend_screen}"
    );
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.is_legend_open());

    // Verify `M` toggles tactile sound state cleanly and top bar renders `♪`
    assert!(!app.is_sound_enabled(), "tests start with silent sound engine");
    app.handle_key(key(KeyCode::Char('M')));
    assert!(app.is_sound_enabled());
    let sound_on_screen = render_to_string(&mut app, 120, 40);
    assert!(
        sound_on_screen.contains('♪'),
        "top bar must show `♪` sound toggle:\n{sound_on_screen}"
    );
    app.handle_key(key(KeyCode::Char(':')));
    type_str(&mut app, "sound off");
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.is_sound_enabled());

    // Verify clear bottom-bar filter labels (`a show closed`, `f only focus`) and top-bar `(Tab)` cue
    let main_screen = render_to_string(&mut app, 120, 40);
    assert!(
        main_screen.contains("a show closed")
            && main_screen.contains("f only focus")
            && main_screen.contains("(Tab)")
            && main_screen.contains(" NORMAL "),
        "expected `a show closed`, `f only focus`, `(Tab)` cue, and `NORMAL` pill:\n{main_screen}"
    );

    // 4. Select `Scify` container and verify Space does NOT fold, Left folds, Right unfolds, and `x` prompts confirmation!
    app.handle_key(key(KeyCode::Up)); // Scify
    let scify_id = app.selected_task_id().unwrap().to_string();
    assert_eq!(app.snapshot().get(&scify_id).unwrap().title, "Scify");
    app.handle_key(key(KeyCode::Char(' ')));
    assert!(!app.tasks_state().folded.contains(&scify_id), "Space must not fold branches");
    app.handle_key(key(KeyCode::Left));
    assert!(app.tasks_state().folded.contains(&scify_id));
    app.handle_key(key(KeyCode::Right));
    assert!(!app.tasks_state().folded.contains(&scify_id));

    // Verify Shift+Down / Shift+Up reorders siblings (replacing J/K)
    app.handle_key(key(KeyCode::Down)); // first task under Scify
    let first_child_id = app.selected_task_id().unwrap().to_string();
    let order_before: Vec<String> = app
        .snapshot()
        .children(Some(&scify_id))
        .iter()
        .map(|i| i.id.clone())
        .collect();
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
    let order_after: Vec<String> = app
        .snapshot()
        .children(Some(&scify_id))
        .iter()
        .map(|i| i.id.clone())
        .collect();
    assert_eq!(order_after[1], first_child_id);
    assert_ne!(order_after, order_before);
    app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    let order_restored: Vec<String> = app
        .snapshot()
        .children(Some(&scify_id))
        .iter()
        .map(|i| i.id.clone())
        .collect();
    assert_eq!(order_restored, order_before);
    app.handle_key(key(KeyCode::Up)); // back to Scify for the `x` container-close check below

    app.handle_key(key(KeyCode::Char('x')));
    assert!(
        matches!(app.input_mode(), InputMode::Confirm(_)),
        "closing a project with live subtasks must ask for confirmation"
    );
    app.handle_key(key(KeyCode::Esc)); // cancel
    assert_eq!(app.input_mode(), &InputMode::Normal);
    assert!(app.snapshot().is_live(app.snapshot().get(&scify_id).unwrap()));
}

#[test]
fn calendar_navigation_and_predated_iso_capture() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    app.handle_key(key(KeyCode::Char('3')));
    assert_eq!(app.tasks_view(), TasksView::Calendar);
    assert_eq!(app.focus(), Focus::CalendarGrid);

    let today = app.snapshot().today();
    assert_eq!(app.tasks_state().cal_date, today);

    // Arrow-key day & week movement
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.tasks_state().cal_date, today + TimeDelta::days(1));

    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.tasks_state().cal_date, today + TimeDelta::days(8));

    app.handle_key(key(KeyCode::Left));
    assert_eq!(app.tasks_state().cal_date, today + TimeDelta::days(7));

    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.tasks_state().cal_date, today);

    // Continuous week-by-week rolling scroll: stepping down 5 weeks shifts `cal_top_week`
    // smoothly by 1 week at a time rather than snapping to a whole month boundary.
    let _ = render_to_string(&mut app, 120, 40);
    let top_before = app.tasks_state().cal_top_week;
    for _ in 0..5 {
        app.handle_key(key(KeyCode::Down));
    }
    assert_eq!(
        app.tasks_state().cal_top_week,
        top_before + TimeDelta::days(7),
        "crossing bottom week row should roll viewport down by exactly 1 week"
    );

    // `[` / `]` month jumps and `t` snap back to today
    app.handle_key(key(KeyCode::Char('t')));
    assert_eq!(app.tasks_state().cal_date, today);
    app.handle_key(key(KeyCode::Char(']')));
    assert_eq!(app.tasks_state().cal_date, dates::add_months(today, 1));

    app.handle_key(key(KeyCode::Char('[')));
    assert_eq!(app.tasks_state().cal_date, today);

    app.handle_key(key(KeyCode::Char(']')));
    app.handle_key(key(KeyCode::Right));
    let target_date = app.tasks_state().cal_date;
    let target_iso = target_date.format("%Y-%m-%d").to_string();

    app.handle_key(key(KeyCode::Char('t')));
    assert_eq!(app.tasks_state().cal_date, today);

    // Navigate back to `target_date` and press `n` for pre-dated ISO `YYYY-MM-DD` capture
    app.handle_key(key(KeyCode::Char(']')));
    app.handle_key(key(KeyCode::Right));
    assert_eq!(app.tasks_state().cal_date, target_date);

    app.handle_key(key(KeyCode::Char('n')));
    assert_eq!(
        app.input_mode(),
        &InputMode::Capture(CaptureKind::TaskOnDate { date: target_date })
    );
    assert!(
        app.capture_state().input.contains(&target_iso),
        "expected pre-seeded ISO date {target_iso} in capture input, got: {:?}",
        app.capture_state().input
    );
    assert_eq!(app.capture_state().cursor, 0);

    type_str(&mut app, "Coastal grid review 3pm-4pm");
    let _ = render_to_string(&mut app, 120, 40);
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.input_mode(), &InputMode::Normal);

    let created_id = app.selected_task_id().unwrap().to_string();
    let created = app.snapshot().get(&created_id).unwrap();
    assert_eq!(created.title, "Coastal grid review");
    assert_eq!(
        created.start.as_deref(),
        Some(format!("{target_iso}T15:00").as_str())
    );
    assert_eq!(
        created.end.as_deref(),
        Some(format!("{target_iso}T16:00").as_str())
    );
}

#[test]
fn kb_markdown_editor_wikilink_autocomplete_lossless_save_and_dirty_esc_guard() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    // Switch to KB workspace and select `scify/legibility/eval-harness.md` via keyboard
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    let target_path = "scify/legibility/eval-harness.md";
    select_kb_path_via_keys(&mut app, target_path);

    let abs_path = app.bridge().vault().abs_path(target_path).unwrap();
    let raw_before = fs::read_to_string(&abs_path).unwrap();
    let (frontmatter_before, _) = frontmatter::split(&raw_before);
    assert!(!frontmatter_before.is_empty());

    let ortiz_path = app
        .bridge_mut()
        .vault_mut()
        .list_entries(&KbFilter {
            sources_only: true,
            ..KbFilter::default()
        })
        .unwrap()
        .into_iter()
        .find(|e| e.slug().contains("ortiz"))
        .unwrap()
        .path()
        .to_string();

    // Open in-TUI Markdown Editor (`i`)
    app.handle_key(key(KeyCode::Char('i')));
    assert!(app.is_editing_markdown());
    assert_eq!(app.focus(), Focus::KbEditor);

    // Type `See [[ort` -> triggers live scope-ranked wikilink autocomplete popup
    app.handle_key(key(KeyCode::End));
    app.handle_key(key(KeyCode::Enter));
    type_str(&mut app, "See [[ort");

    let popup_screen = render_to_string(&mut app, 120, 40);
    assert!(popup_screen.contains("See [[ort"));
    {
        let ed = app.editor().expect("editor active");
        assert!(ed.autocomplete_active);
        assert!(!ed.suggestions.is_empty());
        assert!(ed.suggestions[0].insert_target.contains("ortiz"));
        assert!(ed.suggestions[0].in_current_scope);
    }

    // `Tab` autocompletes `[[<ortiz-slug>]]`
    app.handle_key(key(KeyCode::Tab));
    let inserted_target = {
        let ed = app.editor().unwrap();
        assert!(!ed.autocomplete_active);
        assert!(ed.dirty);
        let text = ed.text();
        let start = text.find("See [[").unwrap() + 6;
        let end = start + text[start..].find("]]").unwrap();
        text[start..end].to_string()
    };

    // `Ctrl-S` saves losslessly to disk and refreshes SQLite backlinks
    app.handle_key(ctrl('s'));
    assert!(!app.editor().unwrap().dirty);

    let raw_after = fs::read_to_string(&abs_path).unwrap();
    let (frontmatter_after, body_after) = frontmatter::split(&raw_after);
    assert_eq!(
        frontmatter_after, frontmatter_before,
        "YAML frontmatter must be preserved byte-for-byte"
    );
    assert!(body_after.contains(&format!("[[{inserted_target}]]")));

    let backlinks = app.bridge_mut().vault_mut().backlinks(&ortiz_path).unwrap();
    assert!(
        backlinks.iter().any(|b| b.path() == target_path),
        "SQLite backlink index must reflect newly saved wikilink immediately"
    );

    // Dirty edit + `Esc` confirm guard
    type_str(&mut app, " UNSAVED_DRAFT_TOKEN");
    assert!(app.editor().unwrap().dirty);
    app.handle_key(key(KeyCode::Esc));
    assert!(matches!(
        app.input_mode(),
        InputMode::Confirm(ConfirmAction::DiscardEditorChanges { .. })
    ));
    let guard_screen = render_to_string(&mut app, 120, 40);
    assert!(guard_screen.contains("Unsaved edits"));

    // Pressing `Esc` at the confirm bar keeps editing without losing the draft
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.input_mode(), &InputMode::Normal);
    assert!(app.is_editing_markdown());
    assert!(app.editor().unwrap().text().contains("UNSAVED_DRAFT_TOKEN"));

    // Pressing `Esc` -> `y` discards unsaved changes and exits editor cleanly
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Char('y')));
    assert_eq!(app.input_mode(), &InputMode::Normal);
    assert!(!app.is_editing_markdown());
    assert!(!fs::read_to_string(&abs_path).unwrap().contains("UNSAVED_DRAFT_TOKEN"));
}

#[test]
fn light_tiling_pinned_split_panes_citations_and_zen_mode_across_sizes() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    let render_tiling_sizes = |app: &mut App| {
        for (w, h) in [(140, 40), (100, 30), (80, 24)] {
            let _ = render_to_string(app, w, h);
        }
    };

    // Enter KB workspace and select `scify/legibility/eval-harness.md`
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    select_kb_path_via_keys(&mut app, "scify/legibility/eval-harness.md");

    // 1. `|` pins Sources split pane
    app.handle_key(key(KeyCode::Char('|')));
    assert!(matches!(
        app.split_state().pinned,
        Some(PinnedPane::Sources { .. })
    ));
    render_tiling_sizes(&mut app);

    // 2. `i` enters Markdown editor alongside the pinned Sources split
    app.handle_key(key(KeyCode::Char('i')));
    assert!(app.is_editing_markdown());
    assert_eq!(app.focus(), Focus::KbEditor);
    render_tiling_sizes(&mut app);

    // 3. `Ctrl-w w` hops focus to the pinned Sources pane
    app.handle_key(ctrl('w'));
    assert!(app.split_state().awaiting_ctrl_w);
    render_tiling_sizes(&mut app);
    app.handle_key(key(KeyCode::Char('w')));
    assert!(!app.split_state().awaiting_ctrl_w);
    assert_eq!(app.focus(), Focus::PinnedPane);
    render_tiling_sizes(&mut app);

    // 4. `y` cites the highlighted source directly into the active Markdown editor buffer
    let len_before_y = app.editor().unwrap().text().len();
    app.handle_key(key(KeyCode::Char('y')));
    let text_after_y = app.editor().unwrap().text();
    assert!(text_after_y.len() > len_before_y);
    assert!(text_after_y.contains("[["));

    // 5. `Ctrl-w w` hops back into the editor, and `Ctrl-]` cites directly from inside the editor!
    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('w')));
    assert_eq!(app.focus(), Focus::KbEditor);

    let len_before_bracket = app.editor().unwrap().text().len();
    app.handle_key(ctrl(']'));
    assert!(app.editor().unwrap().text().len() > len_before_bracket);
    render_tiling_sizes(&mut app);

    // 6. `Ctrl-w z` toggles Zen maximize
    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('z')));
    assert!(app.split_state().zen_maximized);
    render_tiling_sizes(&mut app);

    // 7. First `Ctrl-w q` exits Zen maximize while keeping the pinned split open;
    //    second `Ctrl-w q` closes the pinned split pane cleanly.
    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('q')));
    assert!(!app.split_state().zen_maximized);
    assert!(app.split_state().pinned.is_some());
    render_tiling_sizes(&mut app);

    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('q')));
    assert!(app.split_state().pinned.is_none());
    render_tiling_sizes(&mut app);
}

fn mouse_wheel_down(column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn mouse_left_click(column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

// =============================================================================
// Hardening Regression Suite (Wave 2)
// =============================================================================

#[test]
fn empty_board_column_and_empty_calendar_day_never_phantom_mutate_previous_task() {
    let tmp = TempDir::new().unwrap();
    let bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();
    let task = bridge
        .notebook()
        .add(AddParams {
            title: "Only live task".into(),
            start: Some("today".into()),
            ..AddParams::default()
        })
        .unwrap();
    let mut app = App::new(bridge).unwrap();

    let yaml_path = tmp.path().join("items").join(format!("{}.yaml", task.id));
    let yaml_before = fs::read_to_string(&yaml_path).unwrap();
    let head_before = app.bridge().notebook().version().unwrap();

    // 1. Switch to Board (`4`): col 0 (`todo`) selects our task; stepping Right into empty `doing`
    //    must set `selected_id = None` and render all item actions as strict no-ops.
    app.handle_key(key(KeyCode::Char('4')));
    assert_eq!(app.tasks_view(), TasksView::Board);
    assert_eq!(app.selected_task_id(), Some(task.id.as_str()));

    app.handle_key(key(KeyCode::Right));
    assert_eq!(
        app.selected_task_id(),
        None,
        "moving onto an empty Board column must clear selected_id"
    );

    for ch in ['x', 'D', '*', 's', 'N', 'g', 'c'] {
        app.handle_key(key(KeyCode::Char(ch)));
        assert_eq!(
            app.input_mode(),
            &InputMode::Normal,
            "pressing `{ch}` on empty board column must not open modal/capture"
        );
    }
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::Main);
    assert_eq!(app.bridge().notebook().version().unwrap(), head_before);
    assert_eq!(fs::read_to_string(&yaml_path).unwrap(), yaml_before);

    // 2. Switch to Calendar (`3`): today has our task; step Right to tomorrow (empty day).
    app.handle_key(key(KeyCode::Char('3')));
    assert_eq!(app.tasks_view(), TasksView::Calendar);
    assert_eq!(app.selected_task_id(), Some(task.id.as_str()));

    app.handle_key(key(KeyCode::Right));
    assert_eq!(
        app.selected_task_id(),
        None,
        "moving onto an empty Calendar day must clear selected_id"
    );

    // Try on both CalendarGrid and CalendarAgenda focus.
    for _ in 0..2 {
        for ch in ['x', 'D', '*', 's', 'N', 'g', 'c'] {
            app.handle_key(key(KeyCode::Char(ch)));
            assert_eq!(
                app.input_mode(),
                &InputMode::Normal,
                "pressing `{ch}` on empty calendar day must not mutate or prompt"
            );
        }
        app.handle_key(key(KeyCode::Enter));
    }

    assert_eq!(app.bridge().notebook().version().unwrap(), head_before);
    assert_eq!(fs::read_to_string(&yaml_path).unwrap(), yaml_before);
}

#[test]
fn mouse_wheel_during_inspector_edit_never_redirects_target_and_field_click_commits() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    // 1. Plane 1 (Tasks Tree): select a concrete task, enter InspectorFieldEdit on Title,
    //    wheel-scroll over LHS Tree, then commit -> must update ONLY the locked target task!
    app.handle_key(key(KeyCode::Char('1')));
    for _ in 0..20 {
        app.handle_key(key(KeyCode::Up));
    }
    app.handle_key(key(KeyCode::Down)); // Scify
    app.handle_key(key(KeyCode::Down)); // task A
    let target_id = app.selected_task_id().unwrap().to_string();

    // Record every other task's title before edit.
    let other_titles_before: Vec<(String, String)> = app
        .snapshot()
        .items()
        .iter()
        .filter(|i| i.id != target_id)
        .map(|i| (i.id.clone(), i.title.clone()))
        .collect();

    let _ = render_to_string(&mut app, 120, 40);
    app.handle_key(key(KeyCode::Enter)); // InspectorFieldSelect (field 0 = Title)
    app.handle_key(key(KeyCode::Enter)); // InspectorFieldEdit
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);

    app.handle_key(ctrl('u'));
    type_str(&mut app, "Locked Target Task Title");

    // Scroll mouse wheel repeatedly over the LHS Tree pane while editing.
    for _ in 0..6 {
        app.handle_mouse(mouse_wheel_down(12, 10));
    }
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);
    assert_eq!(app.selected_task_id(), Some(target_id.as_str()));

    // Save with Enter.
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::InspectorFieldSelect);
    assert_eq!(
        app.snapshot().get(&target_id).unwrap().title,
        "Locked Target Task Title"
    );
    for (id, old_title) in &other_titles_before {
        assert_eq!(
            &app.snapshot().get(id).unwrap().title,
            old_title,
            "neighbor task {id} must not have been overwritten by wheel scroll"
        );
    }

    // Clicking another Inspector field while typing in InspectorFieldEdit commits instead of wiping!
    app.handle_key(key(KeyCode::Enter)); // edit Title again
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);
    app.handle_key(ctrl('u'));
    type_str(&mut app, "Committed Via Field Click");
    let _ = render_to_string(&mut app, 120, 40);
    // Click lower down inside the RHS Inspector pane (e.g. a different field row).
    let active_rect = app.inspector_state().active_field_rect.unwrap();
    app.handle_mouse(mouse_left_click(active_rect.x + 2, active_rect.y + 3));
    assert_eq!(
        app.snapshot().get(&target_id).unwrap().title,
        "Committed Via Field Click",
        "clicking another Inspector field while typing must commit instead of clearing typed text"
    );

    // Exit Inspector before switching to KB.
    app.handle_key(key(KeyCode::Esc));
    if app.focus() != Focus::Main {
        app.handle_key(key(KeyCode::Esc));
    }

    // 2. Plane 2 (KB Entries): select eval-harness.md, enter KB metadata edit on Title,
    //    wheel-scroll over KB Entries pane, then save -> must update ONLY eval-harness.md!
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    let kb_target = "scify/legibility/eval-harness.md";
    select_kb_path_via_keys(&mut app, kb_target);
    let _ = render_to_string(&mut app, 140, 40);

    app.handle_key(key(KeyCode::Char('e')));
    assert_eq!(app.focus(), Focus::InspectorFieldSelect);
    app.handle_key(key(KeyCode::Enter)); // edit Title
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);
    app.handle_key(ctrl('u'));
    type_str(&mut app, "Locked KB Doc Title");

    // Wheel-scroll over the middle KB Entries pane (around col 40, row 10 at 140×40).
    for _ in 0..6 {
        app.handle_mouse(mouse_wheel_down(40, 10));
    }
    assert_eq!(app.selected_kb_path(), Some(kb_target));
    app.handle_key(key(KeyCode::Enter)); // commit & save
    app.handle_key(key(KeyCode::Esc));

    let entry = app.bridge_mut().vault_mut().get_entry(kb_target).unwrap();
    assert_eq!(entry.title(), "Locked KB Doc Title");
}

#[test]
fn dirty_task_desc_and_kb_editors_never_lose_drafts_detect_conflicts_and_protect_external_edits() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    // --- Part A: TaskDescEditor ---
    app.handle_key(key(KeyCode::Char('1')));
    for _ in 0..20 {
        app.handle_key(key(KeyCode::Up));
    }
    app.handle_key(key(KeyCode::Down)); // Scify
    app.handle_key(key(KeyCode::Down)); // concrete task
    let task_id = app.selected_task_id().unwrap().to_string();

    app.handle_key(key(KeyCode::Enter)); // InspectorFieldSelect
    // Move down to Description field
    while app.focus() == Focus::InspectorFieldSelect {
        let screen = render_to_string(&mut app, 120, 40);
        if screen.contains("[Enter edit · E vim]") {
            break;
        }
        app.handle_key(key(KeyCode::Down));
    }
    app.handle_key(key(KeyCode::Enter)); // TaskDescEditor
    assert_eq!(app.focus(), Focus::TaskDescEditor);
    type_str(&mut app, "DIRTY_TASK_DRAFT_99");
    assert!(app.task_editor().unwrap().dirty);

    // Clicking LHS Tree while TaskDescEditor is dirty must NOT silently discard!
    let _ = render_to_string(&mut app, 120, 40);
    app.handle_mouse(mouse_left_click(10, 6));
    assert!(
        app.task_editor()
            .is_some_and(|e| e.dirty && e.text().contains("DIRTY_TASK_DRAFT_99")),
        "clicking LHS tree must not wipe dirty task description buffer"
    );
    // Cancel confirm if opened, then ensure rendered screen STILL shows the dirty task editor!
    if matches!(app.input_mode(), InputMode::Confirm(_)) {
        app.handle_key(key(KeyCode::Esc));
    }
    let still_rendered = render_to_string(&mut app, 120, 40);
    assert!(
        still_rendered.contains("DIRTY_TASK_DRAFT_99"),
        "dirty TaskDescEditor must remain visible on RHS pane"
    );

    // Pressing `:q` while dirty must prompt instead of quitting!
    app.handle_key(key(KeyCode::Esc)); // opens DiscardTaskDescChanges confirm
    assert!(matches!(
        app.input_mode(),
        InputMode::Confirm(ConfirmAction::DiscardTaskDescChanges { .. })
    ));
    app.handle_key(key(KeyCode::Esc)); // cancel confirm, stay in TaskDescEditor

    // Simulate concurrent external edit to this task's body via a second Notebook handle.
    let ext_nb = Notebook::open(tmp.path(), Some("external".into())).unwrap();
    let cur_body = ext_nb.get(&task_id).unwrap().body;
    ext_nb
        .replace_text(&task_id, &cur_body, "EXTERNAL_TASK_BODY", false)
        .unwrap();

    // `Ctrl-S` in TUI must detect optimistic conflict, preserve user draft, and NOT clobber disk!
    app.handle_key(ctrl('s'));
    assert_eq!(app.toast().unwrap().level, ToastLevel::Error);
    assert!(
        app.toast()
            .unwrap()
            .text
            .to_ascii_lowercase()
            .contains("modified")
            || app
                .toast()
                .unwrap()
                .text
                .to_ascii_lowercase()
                .contains("conflict"),
        "expected conflict toast, got: {:?}",
        app.toast()
    );
    assert!(app.task_editor().unwrap().dirty);
    assert!(app.task_editor().unwrap().text().contains("DIRTY_TASK_DRAFT_99"));
    assert_eq!(ext_nb.get(&task_id).unwrap().body, "EXTERNAL_TASK_BODY");

    // Discard task desc draft cleanly so we can test KB editor next.
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Char('y')));
    assert!(app.task_editor().is_none());
    app.handle_key(key(KeyCode::Esc)); // back to Main

    // --- Part B: KbEditor + Resume + Conflict + External KB Editor Recovery ---
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    let kb_path = "scify/legibility/eval-harness.md";
    select_kb_path_via_keys(&mut app, kb_path);

    // Pin Sources split so we can hop focus with `Ctrl-w w` while dirty!
    app.handle_key(key(KeyCode::Char('|')));
    app.handle_key(key(KeyCode::Char('i')));
    assert_eq!(app.focus(), Focus::KbEditor);
    type_str(&mut app, "DIRTY_KB_DRAFT_77");
    assert!(app.editor().unwrap().dirty);

    // Hop focus away with `Ctrl-w w` -> press `i` again -> must resume dirty buffer, not reload disk!
    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('w')));
    assert_eq!(app.focus(), Focus::PinnedPane);
    assert!(app.editor().unwrap().text().contains("DIRTY_KB_DRAFT_77"));

    // Pressing `q` from PinnedPane while `self.editor` is dirty must prompt instead of quitting!
    app.handle_key(key(KeyCode::Char('q')));
    assert!(!app.should_quit());
    assert!(matches!(
        app.input_mode(),
        InputMode::Confirm(ConfirmAction::DiscardEditorChanges { .. })
    ));
    app.handle_key(key(KeyCode::Esc)); // cancel

    // Pressing `:q` while dirty must also prompt instead of quitting!
    app.handle_key(key(KeyCode::Char(':')));
    type_str(&mut app, "q");
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.should_quit());
    assert!(matches!(
        app.input_mode(),
        InputMode::Confirm(ConfirmAction::DiscardEditorChanges { .. })
    ));
    app.handle_key(key(KeyCode::Esc));

    // Hop back to KbEditor (`Ctrl-w w` or `i` on same path) -> draft still preserved!
    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('w')));
    assert_eq!(app.focus(), Focus::KbEditor);
    assert!(app.editor().unwrap().text().contains("DIRTY_KB_DRAFT_77"));

    // Externally edit `eval-harness.md` on disk via a separate Vault handle.
    let mut ext_vault = Vault::open(tmp.path(), "external").unwrap();
    ext_vault
        .update_entry_body(kb_path, "EXTERNAL_KB_BODY_ON_DISK")
        .unwrap();

    // `Ctrl-S` must detect conflict, preserve dirty buffer, and NOT overwrite external disk body!
    app.handle_key(ctrl('s'));
    assert_eq!(app.toast().unwrap().level, ToastLevel::Error);
    assert!(app.editor().unwrap().dirty);
    assert!(app.editor().unwrap().text().contains("DIRTY_KB_DRAFT_77"));
    let disk_body = ext_vault.get_entry(kb_path).unwrap().body().to_string();
    assert!(disk_body.contains("EXTERNAL_KB_BODY_ON_DISK"));

    // Test `:q!` force-quits even with a dirty editor (on a second Esc/check after testing external editor).
    // First discard the dirty KB editor so we can test `E` (ExternalEditorRequest::KbMarkdown) recovery!
    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Char('y')));
    assert!(app.editor().is_none());

    // Close pinned split (`Ctrl-w q`) and launch external editor (`E`) on `eval-harness.md`.
    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('q')));
    app.handle_key(key(KeyCode::Char('E')));
    let req = app
        .take_pending_editor()
        .expect("E must produce ExternalEditorRequest::KbMarkdown");
    assert!(matches!(req, ExternalEditorRequest::KbMarkdown { .. }));

    // Simulate external conflict / broken YAML: write a temp recovery file and alter disk concurrently.
    let recovery_tmp = tmp.path().join("kept-external-draft.md");
    fs::write(&recovery_tmp, "---\ntitle: [unterminated yaml\n---\nmy draft").unwrap();
    app.finish_external_editor(
        req,
        ExternalEditorResult::Edited {
            content: "---\ntitle: [unterminated yaml\n---\nmy draft".into(),
            temp_path: Some(recovery_tmp.clone()),
        },
    );
    assert_eq!(app.toast().unwrap().level, ToastLevel::Error);
    assert!(
        app.toast().unwrap().text.contains("draft kept at"),
        "error toast must tell user where recovery draft is kept: {:?}",
        app.toast()
    );
    assert!(
        recovery_tmp.exists(),
        "recovery temp file must be preserved when external KB save fails"
    );

    // Finally verify `:q!` force-quits even when a buffer is dirty.
    app.handle_key(key(KeyCode::Char('i')));
    type_str(&mut app, "FORCE_QUIT_DIRTY");
    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('s'))); // open split
    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('w'))); // leave editor focus while keeping editor dirty
    app.handle_key(key(KeyCode::Char(':')));
    type_str(&mut app, "q!");
    app.handle_key(key(KeyCode::Enter));
    assert!(app.should_quit(), ":q! must force quit even with dirty editor");
}

#[test]
fn async_source_fetch_finished_during_kb_edit_preserves_selection_and_draft() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    let doc_path = "scify/legibility/eval-harness.md";
    select_kb_path_via_keys(&mut app, doc_path);

    // Enter inline KB metadata edit on Title.
    app.handle_key(key(KeyCode::Char('e')));
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);
    app.handle_key(ctrl('u'));
    type_str(&mut app, "Edited While Fetching");

    // Simulate a newly fetched Source arriving asynchronously via BgEvent::SourceFetchFinished.
    let local_src = tmp.path().join("async-paper.txt");
    fs::write(&local_src, "Async fetched paper content").unwrap();
    let mut ext_vault = Vault::open(tmp.path(), "bg").unwrap();
    let outcome = ext_vault
        .add_source_input(
            &local_src.to_string_lossy(),
            &bn::kb::fetch::UreqClient,
            &[],
            &[],
            Some("Async Fetched Paper"),
            true,
            true,
        )
        .unwrap();
    let fetched_path = outcome.source.path.clone();
    app.handle_bg_event(BgEvent::SourceFetchFinished {
        input: local_src.to_string_lossy().into_owned(),
        result: Ok(outcome),
    });

    // Selection MUST remain on `eval-harness.md` and the in-progress edit must remain intact!
    assert_eq!(app.selected_kb_path(), Some(doc_path));
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);

    // Committing saves cleanly onto `eval-harness.md`, NOT the fetched source.
    app.handle_key(key(KeyCode::Enter));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(
        app.bridge_mut().vault_mut().get_entry(doc_path).unwrap().title(),
        "Edited While Fetching"
    );
    assert_eq!(
        app.bridge_mut()
            .vault_mut()
            .get_entry(&fetched_path)
            .unwrap()
            .title(),
        "Async Fetched Paper"
    );
}

#[test]
fn bracketed_paste_in_editor_normal_mode_and_capture() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    // 1. InputMode::Normal: paste containing hotkeys (`x D y q`) is completely ignored!
    let head_before = app.bridge().notebook().version().unwrap();
    let sel_before = app.selected_task_id().map(str::to_string);
    app.handle_paste("x D y q");
    assert!(!app.should_quit());
    assert_eq!(app.input_mode(), &InputMode::Normal);
    assert_eq!(app.selected_task_id().map(str::to_string), sel_before);
    assert_eq!(app.bridge().notebook().version().unwrap(), head_before);

    // 2. Capture bar: multiline paste flattens newlines into spaces without auto-submitting!
    app.handle_key(key(KeyCode::Char('n')));
    assert!(matches!(app.input_mode(), InputMode::Capture(_)));
    app.handle_paste("First line\nSecond line\r\nThird line");
    assert!(
        matches!(app.input_mode(), InputMode::Capture(_)),
        "pasting newlines into Capture bar must NOT submit the form"
    );
    assert_eq!(
        app.capture_state().input,
        "First line Second line Third line"
    );
    app.handle_key(key(KeyCode::Esc));

    // 3. MarkdownEditor: paste inserts literal lines with NO bullet doubling and 1 undo step!
    app.handle_key(key(KeyCode::Tab));
    select_kb_path_via_keys(&mut app, "scify/legibility/eval-harness.md");
    app.handle_key(key(KeyCode::Char('i')));
    assert_eq!(app.focus(), Focus::KbEditor);

    let before_paste = app.editor().unwrap().text();
    app.handle_key(key(KeyCode::End));
    app.handle_paste("\nline 1\n- line 2\nD y");
    let after_paste = app.editor().unwrap().text();
    assert!(
        after_paste.contains("line 1\n- line 2\nD y"),
        "pasted text must be inserted literally without bullet continuation, got:\n{after_paste}"
    );
    assert!(!after_paste.contains("- - line 2"));

    // A single `Ctrl-z` must undo the entire multi-line paste in 1 step!
    app.handle_key(ctrl('z'));
    assert_eq!(
        app.editor().unwrap().text(),
        before_paste,
        "single Ctrl-z must undo entire bracketed paste atomically"
    );
}

#[test]
fn inspector_tab_completion_popup_renders_and_kb_topics_preserve_comma_prefix() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    // 1. Tasks Inspector Tags field: Tab opens visible completion popup in rendered screen!
    app.handle_key(key(KeyCode::Char('1')));
    for _ in 0..20 {
        app.handle_key(key(KeyCode::Up));
    }
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Enter)); // InspectorFieldSelect

    // Navigate down to `Tags` field (index 9 in TaskField::ALL).
    for _ in 0..9 {
        app.handle_key(key(KeyCode::Down));
    }
    app.handle_key(key(KeyCode::Enter)); // InspectorFieldEdit on Tags
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);
    app.handle_key(ctrl('u'));
    app.handle_key(key(KeyCode::Tab));

    assert!(
        app.inspector_state().editor.show_completions
            && !app.inspector_state().editor.completions.is_empty(),
        "Tab in Inspector Tags field must populate completions"
    );
    let first_candidate = app.inspector_state().editor.completions[0].label.clone();
    let rendered = render_to_string(&mut app, 120, 40);
    assert!(
        rendered.contains(&first_candidate),
        "Inspector completion popup must render candidate `{first_candidate}` visibly:\n{rendered}"
    );
    while app.focus() != Focus::Main {
        app.handle_key(key(KeyCode::Esc));
    }

    // 2. KB Doc Topics field: comma-separated prefix must NOT be clobbered on Tab completion!
    app.handle_key(key(KeyCode::Tab));
    select_kb_path_via_keys(&mut app, "scify/legibility/eval-harness.md");
    app.handle_key(key(KeyCode::Char('e'))); // InspectorFieldSelect on KB Doc
    // Doc fields: 0=Title, 1=Status, 2=Kind, 3=Topics
    for _ in 0..3 {
        app.handle_key(key(KeyCode::Down));
    }
    app.handle_key(key(KeyCode::Enter)); // edit Topics
    assert_eq!(app.focus(), Focus::InspectorFieldEdit);
    app.handle_key(ctrl('u'));
    type_str(&mut app, "research, scify/leg");
    app.handle_key(key(KeyCode::Tab));
    // If multiple candidates showed up, accept with Enter.
    if app.inspector_state().editor.show_completions {
        app.handle_key(key(KeyCode::Enter));
    }
    assert!(
        app.inspector_state().editor.input.starts_with("research, "),
        "comma-separated KB Topics completion must preserve earlier topic prefix, got: {:?}",
        app.inspector_state().editor.input
    );
}

#[test]
fn kb_split_and_zen_never_trap_focus_in_hidden_entries_and_esc_exits_zen() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    select_kb_path_via_keys(&mut app, "scify/legibility/eval-harness.md");
    assert_eq!(app.focus(), Focus::KbEntries);

    // 1. Toggle Split (`|`) from KbEntries -> must move focus out of hidden KbEntries!
    app.handle_key(key(KeyCode::Char('|')));
    assert!(app.split_state().pinned.is_some());
    assert!(
        matches!(app.focus(), Focus::KbPreview | Focus::PinnedPane),
        "toggling Split on must move focus to a visible pane, got {:?}",
        app.focus()
    );

    // Ensure focus is on KbPreview, then press Left -> must go to PinnedPane, NOT hidden KbEntries!
    if app.focus() == Focus::PinnedPane {
        app.handle_key(ctrl('w'));
        app.handle_key(key(KeyCode::Char('w')));
    }
    assert_eq!(app.focus(), Focus::KbPreview);
    app.handle_key(key(KeyCode::Left));
    assert_eq!(
        app.focus(),
        Focus::PinnedPane,
        "Left from KbPreview while Split is active must go to PinnedPane"
    );

    // 2. Toggle Zen (`F`) -> maximizes preview/editor; Left stays in maximized pane; Esc exits Zen!
    app.handle_key(key(KeyCode::Char('F')));
    assert!(app.split_state().zen_maximized);
    assert_eq!(app.focus(), Focus::KbPreview);
    app.handle_key(key(KeyCode::Left));
    assert_eq!(
        app.focus(),
        Focus::KbPreview,
        "Left inside Zen mode must stay in maximized pane"
    );
    app.handle_key(key(KeyCode::Esc));
    assert!(
        !app.split_state().zen_maximized,
        "Esc in Zen mode must exit Zen cleanly"
    );

    // 3. Close split, return to KbEntries, press `F` -> must move focus out of hidden KbEntries!
    app.handle_key(ctrl('w'));
    app.handle_key(key(KeyCode::Char('q')));
    assert!(app.split_state().pinned.is_none());
    while app.focus() != Focus::KbEntries {
        app.handle_key(key(KeyCode::Left));
    }
    app.handle_key(key(KeyCode::Char('F')));
    assert!(app.split_state().zen_maximized);
    assert_eq!(app.focus(), Focus::KbPreview);
    app.handle_key(key(KeyCode::Esc));
    assert!(!app.split_state().zen_maximized);
}

#[test]
fn scrollable_help_at_80x24_reaches_bottom_and_opens_at_kb_section_from_kb() {
    let tmp = TempDir::new().unwrap();
    let bridge = create_demo(tmp.path(), Some("tester".into())).unwrap();
    let mut app = App::new(bridge).unwrap();

    // 1. Open `?` from Tasks at 80×24 -> starts at scroll 0, scrolling reaches bottom sections!
    let _ = render_to_string(&mut app, 80, 24);
    app.handle_key(key(KeyCode::Char('?')));
    assert_eq!(app.input_mode(), &InputMode::Help { scroll: 0 });
    let top_help = render_to_string(&mut app, 80, 24);
    assert!(top_help.contains("Tasks Mode"));

    app.handle_key(key(KeyCode::End));
    let bottom_help = render_to_string(&mut app, 80, 24);
    assert!(
        bottom_help.contains("Marks & Signs") || bottom_help.contains("Commands (:)"),
        "scrolling Help to bottom at 80×24 must reach Marks & Signs / Commands:\n{bottom_help}"
    );
    assert!(matches!(app.input_mode(), InputMode::Help { scroll } if *scroll > 0));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.input_mode(), &InputMode::Normal);

    // 2. Open `?` from KB workspace at 80×24 -> opens pre-scrolled to KB Mode section!
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    let _ = render_to_string(&mut app, 80, 24);
    app.handle_key(key(KeyCode::Char('?')));
    let kb_help = render_to_string(&mut app, 80, 24);
    assert!(
        kb_help.contains("KB Mode"),
        "opening `?` from KB workspace must start at KB Mode shortcuts:\n{kb_help}"
    );
    assert!(matches!(app.input_mode(), InputMode::Help { scroll } if *scroll > 0));
}

#[test]
fn kb_active_lens_filters_search_and_ctrl_e_targets_newly_created_note() {
    let tmp = TempDir::new().unwrap();
    let mut bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();

    // Create 1 active doc and 1 plain note both containing the same unique search token.
    bridge
        .vault_mut()
        .create_note(
            "active-doc.md",
            Some("research"),
            Some(DocStatus::Active),
            None,
            None,
            &[],
            &[],
            Some("Unique token: ZEBRA_LENS_TOKEN_42"),
        )
        .unwrap();
    bridge
        .vault_mut()
        .create_note(
            "plain-note.md",
            Some("research"),
            None,
            None,
            None,
            &[],
            &[],
            Some("Unique token: ZEBRA_LENS_TOKEN_42"),
        )
        .unwrap();
    let mut app = App::new(bridge).unwrap();

    // Switch to KB workspace and select Active Work lens (`2`).
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    app.handle_key(key(KeyCode::Char('2')));
    assert_eq!(app.kb_state().lens, KbLens::Active);
    assert_eq!(app.kb_state().entries.len(), 1);
    assert_eq!(app.kb_state().entries[0].path(), "research/active-doc.md");

    // Search for shared token -> must ONLY return `research/active-doc.md` (not plain note)!
    app.handle_key(key(KeyCode::Char('/')));
    type_str(&mut app, "ZEBRA_LENS_TOKEN_42");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.kb_state().search_hits.len(), 1);
    assert_eq!(app.kb_state().search_hits[0].path, "research/active-doc.md");
    app.handle_key(key(KeyCode::Esc)); // clear search

    // Still under Active Work lens: press `n`, type new plain note title, press `Ctrl-E`!
    // Must target the newly created note path, NOT the previously selected active doc!
    app.handle_key(key(KeyCode::Char('n')));
    type_str(&mut app, "Scratch Note Outside Lens");
    app.handle_key(ctrl('e'));

    let req = app
        .take_pending_editor()
        .expect("Ctrl-E on new KB note must emit ExternalEditorRequest::KbMarkdown");
    match req {
        ExternalEditorRequest::KbMarkdown { kb_rel_path, .. } => {
            assert!(
                kb_rel_path.ends_with("scratch-note-outside-lens.md"),
                "Ctrl-E must target newly created note, not previously visible active doc; got {kb_rel_path}"
            );
        }
        other => panic!("expected KbMarkdown request, got {other:?}"),
    }
}

#[test]
fn midnight_rollover_refreshes_today_preserves_calendar_date_and_t_jumps_to_new_day() {
    let tmp = TempDir::new().unwrap();
    let day1 = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
    let day2 = NaiveDate::from_ymd_opt(2026, 6, 16).unwrap();
    let dt1: DateTime<Local> = Local
        .from_local_datetime(&day1.and_hms_opt(23, 59, 0).unwrap())
        .single()
        .unwrap();
    let dt2: DateTime<Local> = Local
        .from_local_datetime(&day2.and_hms_opt(0, 5, 0).unwrap())
        .single()
        .unwrap();
    let clock_now = Arc::new(Mutex::new(dt1));
    let clock_handle = Arc::clone(&clock_now);

    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(Arc::new(move || *clock_handle.lock().unwrap()));
    let vault = Vault::open(nb.home(), nb.actor().to_string()).unwrap();
    let bridge = Bridge::from_parts(nb, vault);
    let mut app = App::new(bridge).unwrap();

    assert_eq!(app.snapshot().today(), day1);

    // Switch to Calendar (`3`) and pick a user-selected date 2 days ahead (`2026-06-17`).
    app.handle_key(key(KeyCode::Char('3')));
    assert_eq!(app.tasks_view(), TasksView::Calendar);
    app.handle_key(key(KeyCode::Right));
    app.handle_key(key(KeyCode::Right));
    let picked = day1 + TimeDelta::days(2);
    assert_eq!(app.tasks_state().cal_date, picked);

    // Advance the clock past midnight and run the external sync poll.
    *clock_now.lock().unwrap() = dt2;
    app.poll_external_changes();

    assert_eq!(
        app.snapshot().today(),
        day2,
        "poll_external_changes must refresh Snapshot across midnight rollover"
    );
    assert_eq!(
        app.tasks_state().cal_date,
        picked,
        "midnight rollover must preserve the user-selected calendar date until they press `t`"
    );

    // Pressing `t` jumps to the NEW today (`2026-06-16`), and `n` schedules on the new day!
    app.handle_key(key(KeyCode::Char('t')));
    assert_eq!(app.tasks_state().cal_date, day2);

    app.handle_key(key(KeyCode::Char('n')));
    type_str(&mut app, "Post-midnight standup");
    app.handle_key(key(KeyCode::Enter));

    let created_id = app.selected_task_id().unwrap().to_string();
    let created = app.snapshot().get(&created_id).unwrap();
    assert_eq!(created.title, "Post-midnight standup");
    assert_eq!(
        created.due.as_deref().or(created.start.as_deref()),
        Some("2026-06-16")
    );
}

#[test]
fn history_restore_of_deleted_parent_and_child_keeps_hierarchy_in_one_commit() {
    let tmp = TempDir::new().unwrap();
    let bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();
    let parent = bridge
        .notebook()
        .add(AddParams {
            title: "Apollo Program".into(),
            item_type: Some("project".into()),
            ..AddParams::default()
        })
        .unwrap();
    let child = bridge
        .notebook()
        .add(AddParams {
            title: "Launch Readiness".into(),
            parent: Some(parent.id.clone()),
            ..AddParams::default()
        })
        .unwrap();
    // Delete parent + child atomically in one commit.
    bridge.notebook().delete(&parent.id, true).unwrap();

    let mut app = App::new(bridge).unwrap();
    assert!(app.snapshot().get(&parent.id).is_none());
    assert!(app.snapshot().get(&child.id).is_none());

    let commits_before = app
        .bridge()
        .notebook()
        .history()
        .log(None, None, None, Some(50))
        .unwrap()
        .len();

    // Switch to History (`5`), top commit is the delete commit; press `r` then `y`!
    app.handle_key(key(KeyCode::Char('5')));
    assert_eq!(app.tasks_view(), TasksView::History);
    app.handle_key(key(KeyCode::Char('r')));
    assert!(matches!(
        app.input_mode(),
        InputMode::Confirm(ConfirmAction::RestoreCommit { .. })
    ));
    app.handle_key(key(KeyCode::Char('y')));

    let restored_parent = app
        .snapshot()
        .get(&parent.id)
        .expect("parent must be restored");
    let restored_child = app
        .snapshot()
        .get(&child.id)
        .expect("child must be restored");
    assert_eq!(restored_parent.title, "Apollo Program");
    assert_eq!(restored_child.title, "Launch Readiness");
    assert_eq!(
        restored_child.parent.as_deref(),
        Some(parent.id.as_str()),
        "restored child must preserve parent relationship"
    );

    let commits_after = app
        .bridge()
        .notebook()
        .history()
        .log(None, None, None, Some(50))
        .unwrap()
        .len();
    assert_eq!(
        commits_after,
        commits_before + 1,
        "restoring parent+child commit must create exactly 1 atomic commit"
    );
}

#[test]
fn recurring_completion_via_board_and_inspector_advances_while_dropped_closes_series() {
    let tmp = TempDir::new().unwrap();
    let day1 = NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
    let dt1: DateTime<Local> = Local
        .from_local_datetime(&day1.and_hms_opt(9, 0, 0).unwrap())
        .single()
        .unwrap();
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(Arc::new(move || dt1));
    let item = nb
        .add(AddParams {
            title: "Daily water plants".into(),
            start: Some("2026-06-15".into()),
            repeat: Some("daily".into()),
            ..AddParams::default()
        })
        .unwrap();
    let vault = Vault::open(nb.home(), nb.actor().to_string()).unwrap();
    let bridge = Bridge::from_parts(nb, vault);
    let mut app = App::new(bridge).unwrap();

    // 1. Board (`4`): push card across todo -> doing -> waiting -> done (`>`)
    app.handle_key(key(KeyCode::Char('4')));
    assert_eq!(app.selected_task_id(), Some(item.id.as_str()));
    // Move through todo -> doing -> waiting -> done
    for _ in 0..3 {
        app.handle_key(key(KeyCode::Char('>')));
    }
    let after_board = app.snapshot().get(&item.id).unwrap();
    assert!(
        app.snapshot().is_live(after_board),
        "moving repeating task into Done column on Board must advance instead of closing"
    );
    assert_eq!(after_board.start.as_deref(), Some("2026-06-16"));
    assert!(
        app.toast()
            .unwrap()
            .text
            .to_ascii_lowercase()
            .contains("advanced")
    );

    // 2. Inspector (`Enter`): pick `done` in Status dropdown -> advances again to 2026-06-17!
    app.handle_key(key(KeyCode::Char('1')));
    assert_eq!(app.selected_task_id(), Some(item.id.as_str()));
    app.handle_key(key(KeyCode::Enter)); // InspectorFieldSelect
    app.handle_key(key(KeyCode::Down)); // Type
    app.handle_key(key(KeyCode::Down)); // Status
    app.handle_key(key(KeyCode::Enter)); // Status dropdown
    assert_eq!(app.focus(), Focus::InspectorDropdown);
    for _ in 0..10 {
        let dd = app.inspector_state().dropdown.as_ref().unwrap();
        if dd.options[dd.selected].value == "done" {
            break;
        }
        app.handle_key(key(KeyCode::Down));
    }
    app.handle_key(key(KeyCode::Enter));
    let after_insp = app.snapshot().get(&item.id).unwrap();
    assert!(app.snapshot().is_live(after_insp));
    assert_eq!(after_insp.start.as_deref(), Some("2026-06-17"));

    // 3. Inspector Status -> `archived` (State::Dropped) permanently closes the repeating series!
    app.handle_key(key(KeyCode::Enter)); // Status dropdown
    assert_eq!(app.focus(), Focus::InspectorDropdown);
    for _ in 0..10 {
        let dd = app.inspector_state().dropdown.as_ref().unwrap();
        if dd.options[dd.selected].value == "archived" {
            break;
        }
        app.handle_key(key(KeyCode::Down));
    }
    app.handle_key(key(KeyCode::Enter));
    let after_drop = app.snapshot().get(&item.id).unwrap();
    assert!(
        !app.snapshot().is_live(after_drop),
        "selecting archived (State::Dropped) on a repeating task must permanently close the series"
    );
}

#[test]
fn kb_navigation_with_200_linked_tasks_stays_fast_per_keypress() {
    let tmp = TempDir::new().unwrap();
    let mut bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();

    for i in 0..20 {
        bridge
            .vault_mut()
            .create_note(
                &format!("note-{i:02}.md"),
                Some("bench"),
                Some(DocStatus::Active),
                None,
                None,
                &[],
                &[],
                Some(&format!("Benchmark note {i} body content.")),
            )
            .unwrap();
    }
    for t in 0..200 {
        let target = format!("bench/note-{:02}.md", t % 20);
        bridge
            .notebook()
            .add(AddParams {
                title: format!("Linked task {t}"),
                kb_ref: Some(target),
                ..AddParams::default()
            })
            .unwrap();
    }

    let mut app = App::new(bridge).unwrap();
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.workspace(), Workspace::Kb);
    assert_eq!(app.focus(), Focus::KbEntries);
    let _ = render_to_string(&mut app, 140, 40);

    let start = Instant::now();
    for _ in 0..15 {
        app.handle_key(key(KeyCode::Down));
    }
    for _ in 0..15 {
        app.handle_key(key(KeyCode::Up));
    }
    let elapsed = start.elapsed();
    let per_key_ms = elapsed.as_secs_f64() * 1000.0 / 30.0;
    assert!(
        per_key_ms < 15.0,
        "KB arrow navigation with 200 linked tasks took {per_key_ms:.2}ms/key ({elapsed:?} total)"
    );
}
