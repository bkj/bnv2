//! End-to-end integration tests for Plane 1 (`bn::tasks::*`).

use std::fs;
use std::sync::Arc;

use chrono::{DateTime, Local, NaiveDate, TimeZone};
use tempfile::TempDir;

use bn::BnError;
use bn::bridge::Bridge;
use bn::tasks::model::{Priority, State};
use bn::tasks::notebook::{AddParams, Clock, Notebook, PatchField, UpdatePatch};
use bn::tasks::snapshot::Bucket;

fn fixed_clock(year: i32, month: u32, day: u32, hour: u32, min: u32) -> Clock {
    let dt: DateTime<Local> = Local
        .with_ymd_and_hms(year, month, day, hour, min, 0)
        .single()
        .expect("valid local timestamp");
    Arc::new(move || dt)
}

#[test]
fn capture_syntax_places_tags_priority_focus_type_kbref_dates_repeats_and_guards() {
    let tmp = TempDir::new().unwrap();
    // Monday 2026-06-15 10:00:00
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 6, 15, 10, 0));

    let research = nb
        .add(AddParams {
            title: "Research".into(),
            item_type: Some("area".into()),
            ..AddParams::default()
        })
        .unwrap();

    let scify = nb
        .add(AddParams {
            title: "Scify".into(),
            item_type: Some("project".into()),
            parent: Some(research.id.clone()),
            ..AddParams::default()
        })
        .unwrap();

    // 1. Full capture expression: @place, #tag, !high, *, /type, [[kb-ref]], trailing date/time
    let task = nb
        .capture(
            "Draft design proposal fri 3pm @Scify #ml #writing !high * /task [[scify/legibility]]",
            None,
        )
        .unwrap();
    assert_eq!(task.title, "Draft design proposal");
    assert_eq!(task.parent.as_deref(), Some(scify.id.as_str()));
    assert_eq!(task.tags, vec!["ml", "writing"]);
    assert_eq!(task.priority, Priority::High);
    assert!(task.focus);
    assert_eq!(task.item_type, "task");
    assert_eq!(task.kb_ref.as_deref(), Some("scify/legibility"));
    assert_eq!(task.due.as_deref(), Some("2026-06-19T15:00"));

    // 2. Trailing recurrence + time span on an event
    let sync = nb
        .capture(
            "Weekly lab sync every wed 2pm-3pm @Scify /event",
            None,
        )
        .unwrap();
    assert_eq!(sync.title, "Weekly lab sync");
    assert_eq!(sync.item_type, "event");
    assert_eq!(sync.parent.as_deref(), Some(scify.id.as_str()));
    assert!(sync.repeat.is_some());
    assert_eq!(sync.start.as_deref(), Some("2026-06-17T14:00"));
    assert_eq!(sync.end.as_deref(), Some("2026-06-17T15:00"));

    // 3. Single-letter `/p` and `/a` protection (must NOT hijack type to `project` or `area`)
    let protected = nb
        .capture("Benchmark /p and /a runner flags tomorrow", None)
        .unwrap();
    assert_eq!(protected.item_type, "task");
    assert_eq!(protected.title, "Benchmark /p and /a runner flags");
    assert_eq!(protected.due.as_deref(), Some("2026-06-16"));

    // 4. Duplicate `@place` produces an explicit warning instead of silently dropping
    let parsed_dup = nb
        .parse("Write quarterly summary @Research @Scify")
        .unwrap();
    assert_eq!(parsed_dup.parent_id.as_deref(), Some(research.id.as_str()));
    assert!(
        parsed_dup
            .warnings
            .iter()
            .any(|w| w.contains("multiple @places")),
        "expected duplicate @place warning, got: {:?}",
        parsed_dup.warnings
    );

    // 5. Orphan `end` without `start` is rejected on add, capture, and update
    let err_add = nb
        .add(AddParams {
            title: "Orphan end date".into(),
            end: Some("2026-06-20".into()),
            ..AddParams::default()
        })
        .unwrap_err();
    assert!(
        matches!(err_add, BnError::Invalid(ref msg) if msg.contains("without a `start` date")),
        "unexpected error: {err_add:?}"
    );

    let err_cap = nb
        .capture("Broken span end:2026-06-20", None)
        .unwrap_err();
    assert!(
        matches!(err_cap, BnError::Invalid(ref msg) if msg.contains("without a `start` date")),
        "unexpected error: {err_cap:?}"
    );

    let err_upd = nb
        .update(
            &task.id,
            UpdatePatch {
                end: PatchField::Set("2026-06-25".into()),
                ..UpdatePatch::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(err_upd, BnError::Invalid(ref msg) if msg.contains("without a `start` date")),
        "unexpected error: {err_upd:?}"
    );
}

#[test]
fn o1_repeating_advancement_across_multi_year_gap_finish_on_and_skip() {
    let tmp = TempDir::new().unwrap();
    let nb_2020 = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2020, 1, 1, 9, 0));

    // Repeating event (`passes: true`) created 6.5 years in the past
    let standup = nb_2020
        .add(AddParams {
            title: "Daily standup".into(),
            item_type: Some("event".into()),
            start: Some("2020-01-01T10:00".into()),
            end: Some("2020-01-01T10:30".into()),
            repeat: Some("every day".into()),
            ..AddParams::default()
        })
        .unwrap();

    // Jump clock forward > 6 years to 2026-06-15 12:00 (after today's 10:30 window)
    let nb_2026 = nb_2020.with_clock(fixed_clock(2026, 6, 15, 12, 0));
    let snap = nb_2026.snapshot().unwrap();
    let standup_now = snap.get(&standup.id).unwrap();

    // O(1) advancement jumps straight to tomorrow's window without touching disk
    assert!(snap.moved_on(standup_now));
    assert_eq!(
        snap.current_span(standup_now),
        (
            Some("2026-06-16T10:00".into()),
            Some("2026-06-16T10:30".into()),
        )
    );
    let occs = snap.occurrences(
        standup_now,
        NaiveDate::from_ymd_opt(2026, 6, 16).unwrap(),
        NaiveDate::from_ymd_opt(2026, 6, 18).unwrap(),
    );
    assert_eq!(
        occs,
        vec![
            NaiveDate::from_ymd_opt(2026, 6, 16).unwrap(),
            NaiveDate::from_ymd_opt(2026, 6, 17).unwrap(),
            NaiveDate::from_ymd_opt(2026, 6, 18).unwrap(),
        ]
    );

    // Repeating task finished with `--on` past date preserves remark timestamp and advances
    let weekly = nb_2026
        .add(AddParams {
            title: "Weekly sensor calibration".into(),
            due: Some("2026-06-10".into()),
            repeat: Some("every week".into()),
            ..AddParams::default()
        })
        .unwrap();

    let after_finish = nb_2026
        .finish(
            &weekly.id,
            Some("Calibrated array B"),
            Some("2026-06-12"),
            false,
        )
        .unwrap();
    assert_eq!(after_finish.due.as_deref(), Some("2026-06-17"));
    assert_eq!(after_finish.closed.as_deref(), Some("2026-06-12"));
    let finish_note = after_finish.notes.last().expect("completion note recorded");
    assert_eq!(finish_note.at, "2026-06-12");
    assert!(
        finish_note
            .text
            .contains("completed 2026-06-12: Calibrated array B"),
        "unexpected note text: {}",
        finish_note.text
    );

    // Non-repeating task finished with `--on` also preserves the exact past date on closed & note
    let one_off = nb_2026
        .add(AddParams {
            title: "Submit camera-ready PDF".into(),
            due: Some("2026-06-14".into()),
            ..AddParams::default()
        })
        .unwrap();
    let finished_one_off = nb_2026
        .finish(&one_off.id, Some("Uploaded to OpenReview"), Some("2026-06-13"), false)
        .unwrap();
    assert_eq!(finished_one_off.closed.as_deref(), Some("2026-06-13"));
    assert_eq!(finished_one_off.notes[0].at, "2026-06-13");
    assert_eq!(finished_one_off.notes[0].text, "Uploaded to OpenReview");

    // `skip` advances repeating task to the next occurrence without marking completed
    let after_skip = nb_2026.skip(&weekly.id).unwrap();
    assert_eq!(after_skip.due.as_deref(), Some("2026-06-24"));
    let skip_note = after_skip.notes.last().unwrap();
    assert_eq!(skip_note.text, "skipped 2026-06-17");
    let snap_after = nb_2026.snapshot().unwrap();
    assert_eq!(
        snap_after.state(snap_after.get(&weekly.id).unwrap()),
        State::Open
    );
}

#[test]
fn blocked_by_live_only_and_cleanup_on_delete() {
    let tmp = TempDir::new().unwrap();
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 6, 15, 10, 0));

    let blocker_a = nb
        .add(AddParams {
            title: "Prepare synthetic grid".into(),
            ..AddParams::default()
        })
        .unwrap();
    let blocker_b = nb
        .add(AddParams {
            title: "Verify covariance kernel".into(),
            ..AddParams::default()
        })
        .unwrap();
    let dependent = nb
        .add(AddParams {
            title: "Run 50-seed ablation".into(),
            blocked_by: vec![blocker_a.id.clone(), blocker_b.id.clone()],
            ..AddParams::default()
        })
        .unwrap();

    // Both blockers are live -> blocked by 2 items
    let snap1 = nb.snapshot().unwrap();
    let dep1 = snap1.get(&dependent.id).unwrap();
    assert!(snap1.is_blocked(dep1));
    assert_eq!(snap1.active_blockers(dep1).len(), 2);

    // Finish blocker A -> still blocked by B only
    nb.finish(&blocker_a.id, None, None, false).unwrap();
    let snap2 = nb.snapshot().unwrap();
    let dep2 = snap2.get(&dependent.id).unwrap();
    assert!(snap2.is_blocked(dep2));
    let active_ids: Vec<&str> = snap2
        .active_blockers(dep2)
        .into_iter()
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(active_ids, vec![blocker_b.id.as_str()]);

    // Finish blocker B -> no longer blocked (`blocked_by` only considers live items!)
    nb.finish(&blocker_b.id, None, None, false).unwrap();
    let snap3 = nb.snapshot().unwrap();
    assert!(!snap3.is_blocked(snap3.get(&dependent.id).unwrap()));

    // Reopen blocker B -> blocked again
    nb.toggle(&blocker_b.id).unwrap();
    let snap4 = nb.snapshot().unwrap();
    assert!(snap4.is_blocked(snap4.get(&dependent.id).unwrap()));

    // Delete blocker B -> `dependent.blocked_by` is cleaned up automatically on disk
    nb.delete(&blocker_b.id, false).unwrap();
    let reloaded_dep = nb.get(&dependent.id).unwrap();
    assert!(!reloaded_dep.blocked_by.contains(&blocker_b.id));
    assert_eq!(reloaded_dep.blocked_by, vec![blocker_a.id]);
    assert!(nb.problems().unwrap().is_empty());
}

#[test]
fn board_effective_status_when_omitted_and_active_parent_stays_in_focus() {
    let tmp = TempDir::new().unwrap();
    let _nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 6, 15, 10, 0));

    // Write a hand-authored item YAML with `status` completely omitted
    let omitted_id = "hand01";
    let omitted_path = tmp.path().join("items").join(format!("{omitted_id}.yaml"));
    fs::write(
        &omitted_path,
        "id: hand01\ntype: task\ntitle: Hand-authored task without status\n",
    )
    .unwrap();

    // Re-open so Store picks up the hand-edited file cleanly
    let nb = Notebook::open(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 6, 15, 10, 0));

    // Active parent task that also has open subtasks
    let parent_task = nb
        .add(AddParams {
            title: "Implement lazy CELF solver".into(),
            item_type: Some("task".into()),
            ..AddParams::default()
        })
        .unwrap();
    nb.start(&parent_task.id).unwrap();

    let _sub1 = nb
        .add(AddParams {
            title: "Write binary heap priority queue".into(),
            parent: Some(parent_task.id.clone()),
            ..AddParams::default()
        })
        .unwrap();
    let _sub2 = nb
        .add(AddParams {
            title: "Add marginal gain unit tests".into(),
            parent: Some(parent_task.id.clone()),
            ..AddParams::default()
        })
        .unwrap();

    let snap = nb.snapshot().unwrap();

    // 1. Omitted status resolves to effective `"todo"` and appears in Board `"todo"` column
    let omitted = snap.get(omitted_id).expect("hand01 loaded");
    assert!(omitted.status.is_empty());
    assert_eq!(snap.status(omitted), "todo");
    let board = snap.board();
    let (_, todo_col) = board
        .iter()
        .find(|(col, _)| col == "todo")
        .expect("todo column exists");
    assert!(
        todo_col.iter().any(|i| i.id == omitted_id),
        "item with omitted status must appear in Board `todo` column"
    );

    // 2. Active parent task with subtasks remains in Focus bucket & Agenda.focus
    let pt = snap.get(&parent_task.id).unwrap();
    assert!(snap.is_place(pt), "task with subtasks acts as a place");
    assert_eq!(snap.state(pt), State::Active);
    assert_eq!(snap.bucket(pt), Some(Bucket::Focus));
    let agenda = snap.agenda();
    assert!(agenda.focus.contains(&parent_task.id));
}

#[test]
fn plane_isolated_undo_skips_kb_commits_and_restore_clears_dangling_parent() {
    let tmp = TempDir::new().unwrap();
    let mut bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();

    // Plane 1 commit 1: create task
    let task = bridge
        .notebook()
        .add(AddParams {
            title: "Original task title".into(),
            ..AddParams::default()
        })
        .unwrap();

    // Plane 1 commit 2: rename task
    bridge
        .notebook()
        .update(
            &task.id,
            UpdatePatch {
                title: Some("Renamed task title".into()),
                ..UpdatePatch::default()
            },
        )
        .unwrap();
    assert_eq!(
        bridge.notebook().get(&task.id).unwrap().title,
        "Renamed task title"
    );

    // Plane 2 commit 3: create KB note (`Bn-Plane: kb`)
    bridge
        .vault_mut()
        .create_note(
            "scify/experiment-notes.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Experiment Notes\n\nKeep me intact across task undo.\n"),
        )
        .unwrap();

    let commits_before = bridge.notebook().log_history(None, None, None).unwrap();
    assert_eq!(commits_before[0].plane, "kb");

    // Plane 1 `undo(None)` must skip the `Bn-Plane: kb` commit and revert the task rename!
    let undo_commit = bridge.notebook().undo(None).unwrap();
    assert!(
        undo_commit.summary.starts_with("Undid:"),
        "unexpected undo summary: {}",
        undo_commit.summary
    );
    assert_eq!(
        bridge.notebook().get(&task.id).unwrap().title,
        "Original task title"
    );
    // KB note must still exist untouched
    let kb_doc = bridge
        .vault_mut()
        .get_entry("scify/experiment-notes.md")
        .expect("KB note must survive Plane 1 undo");
    assert_eq!(kb_doc.title(), "Experiment Notes");

    // Now test `restore` clearing a dangling parent when the parent container was deleted
    let container = bridge
        .notebook()
        .add(AddParams {
            title: "Temporary Project".into(),
            item_type: Some("project".into()),
            ..AddParams::default()
        })
        .unwrap();
    let child = bridge
        .notebook()
        .add(AddParams {
            title: "Nested Deliverable".into(),
            parent: Some(container.id.clone()),
            ..AddParams::default()
        })
        .unwrap();
    assert_eq!(child.parent.as_deref(), Some(container.id.as_str()));

    // Recursively delete both container and child
    let deleted = bridge.notebook().delete(&container.id, true).unwrap();
    assert_eq!(deleted.len(), 2);

    // Restore ONLY the child while its former parent remains deleted
    let restored = bridge.notebook().restore(&child.id, None).unwrap();
    assert_eq!(restored.id, child.id);
    assert_eq!(restored.title, "Nested Deliverable");
    assert_eq!(
        restored.parent, None,
        "dangling parent must be cleared on restore"
    );
    assert!(bridge.notebook().problems().unwrap().is_empty());
}

#[test]
fn bad_yaml_resilience_preserves_valid_items_and_surfaces_in_problems() {
    let tmp = TempDir::new().unwrap();
    let nb = Notebook::create(tmp.path(), Some("tester".into())).unwrap();

    let v1 = nb
        .add(AddParams {
            title: "Valid item alpha".into(),
            ..AddParams::default()
        })
        .unwrap();
    let v2 = nb
        .add(AddParams {
            title: "Valid item beta".into(),
            ..AddParams::default()
        })
        .unwrap();

    // Inject a malformed YAML file directly into `items/`
    let bad_path = tmp.path().join("items").join("corrupt99.yaml");
    fs::write(&bad_path, "id: corrupt99\ntitle: [unterminated:\n  - :::bad\n").unwrap();

    // Re-opening and reading valid items must NOT fail
    let nb_reopened = Notebook::open(tmp.path(), Some("tester".into())).unwrap();
    let snap = nb_reopened.snapshot().unwrap();
    assert!(snap.get(&v1.id).is_some());
    assert!(snap.get(&v2.id).is_some());
    assert!(snap.get("corrupt99").is_none());

    // `problems()` surfaces the corrupt file clearly for `bn doctor`
    let problems = nb_reopened.problems().unwrap();
    assert!(
        problems
            .iter()
            .any(|p| p.id.as_deref() == Some("corrupt99")
                && p.path.as_deref() == Some("items/corrupt99.yaml")),
        "expected corrupt99 in problems(), got: {problems:?}"
    );
}
