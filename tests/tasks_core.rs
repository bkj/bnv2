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

#[test]
fn ambiguous_items_and_places_return_candidates_without_stack_overflow() {
    let tmp = TempDir::new().unwrap();
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 10, 0));

    // Agy 1.1: two `/opportunity` projects create identically named `"Proposal"` children.
    nb.capture("Harbor /opportunity", None).unwrap();
    nb.capture("Atlas /opportunity", None).unwrap();

    // Codex 12: two root-level projects sharing the exact same title `"Planning"`.
    let p1 = nb
        .add(AddParams {
            title: "Planning".into(),
            item_type: Some("project".into()),
            ..Default::default()
        })
        .unwrap();
    let p2 = nb
        .add(AddParams {
            title: "Planning".into(),
            item_type: Some("project".into()),
            ..Default::default()
        })
        .unwrap();

    // Agy 1.8 #6: strict resolution when 1 live and 1 closed item share a title.
    let live_dup = nb
        .add(AddParams {
            title: "Draft intro".into(),
            ..Default::default()
        })
        .unwrap();
    let closed_dup = nb
        .add(AddParams {
            title: "Draft intro".into(),
            status: Some("done".into()),
            ..Default::default()
        })
        .unwrap();

    let snap = nb.snapshot().unwrap();

    // Ambiguous `"Proposal"` must return BnError::Ambiguous with qualified @mentions, never SIGABRT.
    match snap.resolve("Proposal", true).unwrap_err() {
        BnError::Ambiguous { candidates, .. } => {
            assert_eq!(candidates.len(), 2);
            let mentions: Vec<&str> = candidates.iter().map(|c| c.mention.as_str()).collect();
            assert!(mentions.contains(&"@harbor/proposal"), "got {mentions:?}");
            assert!(mentions.contains(&"@atlas/proposal"), "got {mentions:?}");
        }
        other => panic!("expected Ambiguous for Proposal, got {other:?}"),
    }

    assert!(matches!(
        snap.place("proposal"),
        Err(BnError::Ambiguous { .. })
    ));
    let parsed_prop = nb.parse("Review @proposal tomorrow").unwrap();
    assert!(parsed_prop.unclear.is_some());

    // Two identical root projects fall back cleanly to `@<id>` mentions.
    match snap.resolve("Planning", true).unwrap_err() {
        BnError::Ambiguous { candidates, .. } => {
            assert_eq!(candidates.len(), 2);
            let mentions: Vec<&str> = candidates.iter().map(|c| c.mention.as_str()).collect();
            assert!(mentions.contains(&format!("@{}", p1.id).as_str()));
            assert!(mentions.contains(&format!("@{}", p2.id).as_str()));
        }
        other => panic!("expected Ambiguous for Planning, got {other:?}"),
    }
    let parsed_plan = nb.parse("Agenda @Planning every mon").unwrap();
    assert!(parsed_plan.unclear.is_some());

    // Fuzzy resolves single live item; strict (`fuzzy == false`) reports BOTH live and closed candidates!
    assert_eq!(snap.resolve("Draft intro", true).unwrap().id, live_dup.id);
    match snap.resolve("Draft intro", false).unwrap_err() {
        BnError::Ambiguous {
            message,
            candidates,
        } => {
            assert!(
                message.contains("matches 2 items"),
                "unexpected message: {message}"
            );
            assert_eq!(candidates.len(), 2);
            let ids: Vec<&str> = candidates.iter().map(|c| c.id.as_str()).collect();
            assert!(ids.contains(&live_dup.id.as_str()));
            assert!(ids.contains(&closed_dup.id.as_str()));
        }
        other => panic!("expected Ambiguous for strict Draft intro, got {other:?}"),
    }
}

#[test]
fn undo_after_redo_undoes_redo_instead_of_deleting_unrelated_task() {
    let tmp = TempDir::new().unwrap();
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 10, 0));

    let t1 = nb
        .add(AddParams {
            title: "Task ONE".into(),
            ..Default::default()
        })
        .unwrap();
    let u1 = nb.undo(None).unwrap();
    assert!(nb.get(&t1.id).is_err());

    let t2 = nb
        .add(AddParams {
            title: "Task TWO".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(nb.get(&t2.id).is_ok());

    // Redo Task ONE by undoing `u1`.
    let r1 = nb.undo(Some(&u1.rev)).unwrap();
    assert!(r1.summary.starts_with("Redid:"), "got {}", r1.summary);
    assert!(nb.get(&t1.id).is_ok());
    assert!(nb.get(&t2.id).is_ok());

    // Plain `undo(None)` must undo `r1` (removing Task ONE) and leave Task TWO intact!
    let u2 = nb.undo(None).unwrap();
    assert!(u2.summary.starts_with("Undid:"), "got {}", u2.summary);
    assert!(nb.get(&t1.id).is_err(), "Task ONE should be undone");
    assert!(nb.get(&t2.id).is_ok(), "Task TWO must remain alive");

    // Next `undo(None)` undoes Task TWO.
    nb.undo(None).unwrap();
    assert!(nb.get(&t2.id).is_err());
    assert!(nb.get(&t1.id).is_err());

    // Nothing left to undo.
    assert!(nb.undo(None).is_err());
}

#[test]
fn rescheduling_spanned_events_standalone_end_and_repeat_time_on_existing_schedule() {
    let tmp = TempDir::new().unwrap();
    // 2026-12-31 at 16:05 (after 4pm)
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 16, 5));

    // 1. Spanned event rescheduled forward & backward via `when=` preserves duration.
    let ev = nb
        .capture("Standup /event 2027-01-10 2pm-3pm", None)
        .unwrap();
    assert_eq!(ev.start.as_deref(), Some("2027-01-10T14:00"));
    assert_eq!(ev.end.as_deref(), Some("2027-01-10T15:00"));

    // Postpone past old end (previously failed with `end date cannot be before start date`).
    let postponed = nb
        .update(
            &ev.id,
            UpdatePatch {
                when: Some("2027-01-15 2pm".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(postponed.start.as_deref(), Some("2027-01-15T14:00"));
    assert_eq!(postponed.end.as_deref(), Some("2027-01-15T15:00"));

    // Move earlier (previously stretched into a multi-day event).
    let earlier = nb
        .update(
            &ev.id,
            UpdatePatch {
                when: Some("2027-01-08 10am".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(earlier.start.as_deref(), Some("2027-01-08T10:00"));
    assert_eq!(earlier.end.as_deref(), Some("2027-01-08T11:00"));

    // 2. Standalone `--end` / `end=` anchors to `start`, not wall-clock `now`.
    let review = nb
        .add(AddParams {
            title: "Review".into(),
            item_type: Some("event".into()),
            start: Some("2027-02-10 2pm".into()),
            end: Some("4pm".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(review.start.as_deref(), Some("2027-02-10T14:00"));
    assert_eq!(review.end.as_deref(), Some("2027-02-10T16:00"));

    // At 16:05 wall clock, setting `end=4pm` on today's 2pm event stays on today (not tomorrow!).
    let today_ev = nb
        .add(AddParams {
            title: "Afternoon sync".into(),
            item_type: Some("event".into()),
            start: Some("2026-12-31T14:00".into()),
            ..Default::default()
        })
        .unwrap();
    let updated_end = nb
        .update(
            &today_ev.id,
            UpdatePatch {
                end: PatchField::Set("4pm".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated_end.end.as_deref(), Some("2026-12-31T16:00"));

    // Overnight wrap: 10pm start + `end=1am` -> next day 01:00.
    let overnight = nb
        .add(AddParams {
            title: "Maintenance window".into(),
            item_type: Some("event".into()),
            start: Some("2027-02-10 10pm".into()),
            end: Some("1am".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(overnight.start.as_deref(), Some("2027-02-10T22:00"));
    assert_eq!(overnight.end.as_deref(), Some("2027-02-11T01:00"));

    // 3. Setting `repeat=every wed 2pm-3pm` on a dated event applies the explicit times.
    let meeting = nb
        .add(AddParams {
            title: "Meeting".into(),
            item_type: Some("event".into()),
            start: Some("2027-01-04T09:00".into()),
            ..Default::default()
        })
        .unwrap();
    let repeating = nb
        .update(
            &meeting.id,
            UpdatePatch {
                repeat: PatchField::Set("every wed 2pm-3pm".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(repeating.start.as_deref(), Some("2027-01-04T14:00"));
    assert_eq!(repeating.end.as_deref(), Some("2027-01-04T15:00"));
    assert_eq!(repeating.repeat.as_deref(), Some("every wednesday"));

    let snap = nb.snapshot().unwrap();
    let cal = snap.calendar_month(2027, 1);
    let wed = NaiveDate::from_ymd_opt(2027, 1, 6).unwrap();
    let entry = cal
        .get(&wed)
        .unwrap()
        .iter()
        .find(|e| e.id == meeting.id)
        .expect("Wednesday occurrence present");
    assert_eq!(entry.time_label.as_deref(), Some("2pm–3pm"));
}

#[test]
fn capture_overrides_start_plus_due_quoted_places_and_nl_dates() {
    let tmp = TempDir::new().unwrap();
    // Thursday 2026-12-31 10:00
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 10, 0));

    let biz = nb
        .add(AddParams {
            title: "Biz Dev".into(),
            item_type: Some("project".into()),
            ..Default::default()
        })
        .unwrap();

    // 1. `--type event` override applied BEFORE routing captured dates & repeat times.
    let webinar = nb
        .capture(
            "Webinar every fri 3pm",
            Some(AddParams {
                item_type: Some("event".into()),
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(webinar.item_type, "event");
    assert_eq!(webinar.start.as_deref(), Some("2027-01-01T15:00"));
    assert_eq!(webinar.due, None);
    assert_eq!(webinar.repeat.as_deref(), Some("every friday"));

    let kickoff = nb
        .capture(
            "Kickoff tomorrow 2pm",
            Some(AddParams {
                item_type: Some("event".into()),
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(kickoff.start.as_deref(), Some("2027-01-01T14:00"));
    assert_eq!(kickoff.due, None);

    // 2. Overriding `--due` on a captured span clears stale `start`/`end`.
    let summit = nb
        .capture(
            "Summit jan 12-14",
            Some(AddParams {
                due: Some("2027-01-20".into()),
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(summit.due.as_deref(), Some("2027-01-20"));
    assert_eq!(summit.start, None);
    assert_eq!(summit.end, None);

    // 3. Explicit `--under` override skips unmatched `@dana` place failure.
    let email = nb
        .capture(
            "Email @dana",
            Some(AddParams {
                parent: Some("Biz Dev".into()),
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(email.parent.as_deref(), Some(biz.id.as_str()));

    // 4. Explicit `start:` + `due:` together are both preserved.
    let publish = nb
        .capture("Publish start:2027-01-04 due:2027-01-08", None)
        .unwrap();
    assert_eq!(publish.start.as_deref(), Some("2027-01-04"));
    assert_eq!(publish.due.as_deref(), Some("2027-01-08"));

    // 5. Quoted `@"Biz Dev"` and underscored `@Biz_Dev` both resolve to `"Biz Dev"`.
    let quoted_place = nb.capture("Call @\"Biz Dev\" tomorrow", None).unwrap();
    assert_eq!(quoted_place.parent.as_deref(), Some(biz.id.as_str()));
    assert_eq!(quoted_place.due.as_deref(), Some("2027-01-01"));

    let under_place = nb.capture("Pitch @Biz_Dev tomorrow", None).unwrap();
    assert_eq!(under_place.parent.as_deref(), Some(biz.id.as_str()));
    assert_eq!(under_place.due.as_deref(), Some("2027-01-01"));

    // 6. `DAY_PART_RE` handles two-digit days (`10..=31`) and `"a"` no longer blocks trailing dates.
    let flight = nb.capture("Flight jan 15 morning", None).unwrap();
    assert_eq!(flight.title, "Flight");
    assert_eq!(flight.due.as_deref(), Some("2027-01-15"));

    let plan_a = nb.capture("Review Plan A tomorrow", None).unwrap();
    assert_eq!(plan_a.title, "Review Plan A");
    assert_eq!(plan_a.due.as_deref(), Some("2027-01-01"));
}

#[test]
fn passes_repeating_finish_skip_toggle_until_monthly_pin_and_select_overlap() {
    let tmp = TempDir::new().unwrap();
    // Thursday 2026-12-31 08:31 (1 minute after an 08:00-08:30 meeting ended)
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 8, 31));

    // 1. Codex 17: recording yesterday's completion on a daily event must advance to TODAY, not tomorrow.
    let calibrate = nb
        .add(AddParams {
            title: "Calibrate".into(),
            item_type: Some("event".into()),
            start: Some("2026-12-30".into()),
            repeat: Some("every day".into()),
            ..Default::default()
        })
        .unwrap();
    let cal_after = nb
        .finish(&calibrate.id, None, Some("yesterday"), false)
        .unwrap();
    assert_eq!(cal_after.start.as_deref(), Some("2026-12-31"));
    assert_eq!(cal_after.closed.as_deref(), Some("2026-12-30"));

    // 2. Agy 1.4: completing an elapsed weekly event advances ONCE (to Jan 7, not Jan 14),
    // reopens done children synced to Jan 7, and skips dropped/archived children.
    let standup = nb
        .add(AddParams {
            title: "Weekly standup".into(),
            item_type: Some("event".into()),
            start: Some("2026-12-31T08:00".into()),
            end: Some("2026-12-31T08:30".into()),
            repeat: Some("every week".into()),
            ..Default::default()
        })
        .unwrap();
    let done_child = nb
        .add(AddParams {
            title: "Prepare slides".into(),
            parent: Some(standup.id.clone()),
            due: Some("2026-12-31T07:30".into()),
            status: Some("done".into()),
            ..Default::default()
        })
        .unwrap();
    let dropped_child = nb
        .add(AddParams {
            title: "Retired metric".into(),
            parent: Some(standup.id.clone()),
            due: Some("2026-12-31".into()),
            status: Some("archived".into()),
            ..Default::default()
        })
        .unwrap();

    let after_done = nb
        .finish(&standup.id, Some("Synced roadmap"), None, false)
        .unwrap();
    assert_eq!(after_done.start.as_deref(), Some("2027-01-07T08:00"));
    assert_eq!(after_done.end.as_deref(), Some("2027-01-07T08:30"));

    let reloaded_done_child = nb.get(&done_child.id).unwrap();
    assert_eq!(reloaded_done_child.status, "todo");
    assert_eq!(reloaded_done_child.due.as_deref(), Some("2027-01-07T07:30"));

    let reloaded_dropped = nb.get(&dropped_child.id).unwrap();
    assert_eq!(reloaded_dropped.status, "archived");
    assert_eq!(reloaded_dropped.due.as_deref(), Some("2026-12-31"));

    // 3. `skip` on an elapsed repeating event keeps child dates synced to the parent.
    let elapsed_ev = nb
        .add(AddParams {
            title: "Elapsed weekly".into(),
            item_type: Some("event".into()),
            start: Some("2026-12-17T08:00".into()),
            end: Some("2026-12-17T08:30".into()),
            repeat: Some("every week".into()),
            ..Default::default()
        })
        .unwrap();
    let elapsed_child = nb
        .add(AddParams {
            title: "Prep notes".into(),
            parent: Some(elapsed_ev.id.clone()),
            due: Some("2026-12-17".into()),
            ..Default::default()
        })
        .unwrap();
    // Clock is 2026-12-31 08:31 -> projected current_span is 2027-01-07 -> skip jumps to 2027-01-14.
    let after_skip = nb.skip(&elapsed_ev.id).unwrap();
    assert_eq!(after_skip.start.as_deref(), Some("2027-01-14T08:00"));
    assert_eq!(
        nb.get(&elapsed_child.id).unwrap().due.as_deref(),
        Some("2027-01-14")
    );

    // 4. `toggle` on a passed one-off event returns an explicit error (not a silent no-op).
    let passed_ev = nb
        .add(AddParams {
            title: "Yesterday demo".into(),
            item_type: Some("event".into()),
            start: Some("2026-12-30T10:00".into()),
            end: Some("2026-12-30T11:00".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(nb.toggle(&passed_ev.id), Err(BnError::Invalid(_))));

    // 5. `finish` on an `area` (no `done` status) returns Invalid rather than silently archiving.
    let area = nb
        .add(AddParams {
            title: "Work".into(),
            item_type: Some("area".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(
        nb.finish(&area.id, None, None, false),
        Err(BnError::Invalid(_))
    ));
    assert_eq!(nb.get(&area.id).unwrap().status, "active");
    // Explicit cancel (`archived`) still works.
    let archived_area = nb.finish(&area.id, None, None, true).unwrap();
    assert_eq!(archived_area.status, "archived");

    // 6. Closed repeating item must not advertise a fake `next_occurrence`.
    let rent = nb
        .add(AddParams {
            title: "Rent".into(),
            due: Some("2027-01-01".into()),
            repeat: Some("every month on the 1st".into()),
            ..Default::default()
        })
        .unwrap();
    nb.update(
        &rent.id,
        UpdatePatch {
            status: PatchField::Set("done".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let snap_now = nb.snapshot().unwrap();
    assert_eq!(
        snap_now.next_occurrence(snap_now.get(&rent.id).unwrap(), None),
        None
    );

    // 7. Expired `passes: true` series past `until` rests on last occurrence <= until, not initial start.
    let nb_jan = nb.clone().with_clock(fixed_clock(2026, 1, 1, 9, 0));
    let expired = nb_jan
        .add(AddParams {
            title: "Spring seminar".into(),
            item_type: Some("event".into()),
            start: Some("2026-01-01T10:00".into()),
            end: Some("2026-01-01T11:00".into()),
            repeat: Some("every week until 2026-06-30".into()),
            ..Default::default()
        })
        .unwrap();
    let snap_exp = nb.snapshot().unwrap();
    let exp_item = snap_exp.get(&expired.id).unwrap();
    // Thursdays in June 2026: 4, 11, 18, 25 -> last <= June 30 is 2026-06-25.
    assert_eq!(
        snap_exp.current_span(exp_item),
        (
            Some("2026-06-25T10:00".into()),
            Some("2026-06-25T11:00".into())
        )
    );
    assert_eq!(snap_exp.state(exp_item), State::Done);

    // 8. Monthly recurrence starting Jan 31 queried during Feb stays pinned to the 31st.
    let nb_feb = nb.clone().with_clock(fixed_clock(2026, 2, 15, 10, 0));
    let monthly = nb_feb
        .add(AddParams {
            title: "Month-end close".into(),
            item_type: Some("event".into()),
            start: Some("2026-01-31T10:00".into()),
            repeat: Some("every month".into()),
            ..Default::default()
        })
        .unwrap();
    let snap_feb = nb_feb.snapshot().unwrap();
    let m_item = snap_feb.get(&monthly.id).unwrap();
    let occs = snap_feb.occurrences(
        m_item,
        NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(),
        NaiveDate::from_ymd_opt(2026, 5, 31).unwrap(),
    );
    assert_eq!(
        occs,
        vec![
            NaiveDate::from_ymd_opt(2026, 2, 28).unwrap(),
            NaiveDate::from_ymd_opt(2026, 3, 31).unwrap(),
            NaiveDate::from_ymd_opt(2026, 4, 30).unwrap(),
            NaiveDate::from_ymd_opt(2026, 5, 31).unwrap(),
        ]
    );

    // 9. `Snapshot::select` `--before`/`--after` tests `[start_day, end_day]` overlap.
    let conf = nb
        .add(AddParams {
            title: "Multi-day conference".into(),
            item_type: Some("event".into()),
            start: Some("2027-03-05".into()),
            end: Some("2027-03-10".into()),
            ..Default::default()
        })
        .unwrap();
    let snap_sel = nb.snapshot().unwrap();
    let hits = snap_sel.select(&bn::tasks::snapshot::Filter {
        after: Some(NaiveDate::from_ymd_opt(2027, 3, 7).unwrap()),
        before: Some(NaiveDate::from_ymd_opt(2027, 3, 8).unwrap()),
        ..Default::default()
    });
    assert!(hits.iter().any(|i| i.id == conf.id));
}

#[test]
fn calendar_sorts_intra_day_chronologically_and_board_for_all_sorts_old_closed() {
    let tmp = TempDir::new().unwrap();
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2027, 1, 1, 8, 0));

    let e_10pm = nb
        .add(AddParams {
            title: "Late deploy".into(),
            item_type: Some("event".into()),
            start: Some("2027-01-15T22:00".into()),
            ..Default::default()
        })
        .unwrap();
    let e_2pm = nb
        .add(AddParams {
            title: "Afternoon review".into(),
            item_type: Some("event".into()),
            start: Some("2027-01-15T14:00".into()),
            ..Default::default()
        })
        .unwrap();
    let e_10am = nb
        .add(AddParams {
            title: "Design sync".into(),
            item_type: Some("event".into()),
            start: Some("2027-01-15T10:00".into()),
            ..Default::default()
        })
        .unwrap();
    let e_9am = nb
        .add(AddParams {
            title: "Morning coffee".into(),
            item_type: Some("event".into()),
            start: Some("2027-01-15T09:00".into()),
            ..Default::default()
        })
        .unwrap();
    let e_allday = nb
        .add(AddParams {
            title: "All-day deadline".into(),
            due: Some("2027-01-15".into()),
            ..Default::default()
        })
        .unwrap();
    // Repeating occurrence starting earlier in the month at 8:30am must sort BEFORE 9am!
    let e_rep_830 = nb
        .add(AddParams {
            title: "Daily standup".into(),
            item_type: Some("event".into()),
            start: Some("2027-01-01T08:30".into()),
            repeat: Some("every day".into()),
            ..Default::default()
        })
        .unwrap();

    let snap = nb.snapshot().unwrap();
    let jan = snap.calendar_month(2027, 1);
    let jan15 = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap();
    let ids: Vec<&str> = jan
        .get(&jan15)
        .unwrap()
        .iter()
        .map(|e| e.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            e_rep_830.id.as_str(),
            e_9am.id.as_str(),
            e_10am.id.as_str(),
            e_2pm.id.as_str(),
            e_10pm.id.as_str(),
            e_allday.id.as_str(),
        ]
    );

    // `board_for_all(..., true)` includes >14-day old closed items sorted by `cmp_agenda_item`.
    let old_high = nb
        .add(AddParams {
            title: "Old high priority".into(),
            priority: Some(Priority::High),
            ..Default::default()
        })
        .unwrap();
    let old_low = nb
        .add(AddParams {
            title: "Old low priority".into(),
            priority: Some(Priority::Low),
            ..Default::default()
        })
        .unwrap();
    nb.finish(&old_low.id, None, Some("2026-11-01"), false)
        .unwrap();
    nb.finish(&old_high.id, None, Some("2026-11-01"), false)
        .unwrap();

    let snap2 = nb.snapshot().unwrap();
    let recent_done = snap2
        .board_for(None, None)
        .into_iter()
        .find(|(c, _)| c == "done")
        .unwrap()
        .1;
    assert!(recent_done.is_empty());

    let all_done = snap2
        .board_for_all(None, None, true)
        .into_iter()
        .find(|(c, _)| c == "done")
        .unwrap()
        .1;
    assert_eq!(all_done.len(), 2);
    assert_eq!(all_done[0].id, old_high.id);
    assert_eq!(all_done[1].id, old_low.id);
}

#[test]
fn undo_kb_plane_blocker_cycles_repeating_blockers_and_dangling_scrub() {
    let tmp = TempDir::new().unwrap();
    let mut bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();

    // 1. Explicit `undo(Some(&kb_rev))` labels the revert commit `Bn-Plane: kb`.
    bridge
        .vault_mut()
        .create_note(
            "notes/alpha.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Alpha\n"),
        )
        .unwrap();
    let kb_rev = bridge.notebook().version().unwrap();
    let reverted_kb = bridge.notebook().undo(Some(&kb_rev)).unwrap();
    assert_eq!(reverted_kb.plane, "kb");

    let nb = bridge.notebook();

    // 2. Direct & transitive `blocked_by` cycle detection and repeating-blocker rejection.
    let a = nb
        .add(AddParams {
            title: "Task A".into(),
            ..Default::default()
        })
        .unwrap();
    let a_rev = nb.version().unwrap();
    let b = nb
        .add(AddParams {
            title: "Task B".into(),
            blocked_by: vec![a.id.clone()],
            ..Default::default()
        })
        .unwrap();
    let c = nb
        .add(AddParams {
            title: "Task C".into(),
            blocked_by: vec![b.id.clone()],
            ..Default::default()
        })
        .unwrap();

    // Direct cycle: A blocked_by B -> rejected!
    assert!(nb
        .update(
            &a.id,
            UpdatePatch {
                add_blocked_by: vec![b.id.clone()],
                ..Default::default()
            },
        )
        .is_err());
    // Transitive cycle: A blocked_by C (where C -> B -> A) -> rejected!
    assert!(nb
        .update(
            &a.id,
            UpdatePatch {
                add_blocked_by: vec![c.id.clone()],
                ..Default::default()
            },
        )
        .is_err());
    // Repeating blocker rejected on `add` and `update`.
    let rep = nb
        .add(AddParams {
            title: "Weekly chore".into(),
            due: Some("2027-01-01".into()),
            repeat: Some("every week".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(nb
        .add(AddParams {
            title: "Depends on repeat".into(),
            blocked_by: vec![rep.id.clone()],
            ..Default::default()
        })
        .is_err());
    assert!(nb
        .update(
            &c.id,
            UpdatePatch {
                add_blocked_by: vec![rep.id.clone()],
                ..Default::default()
            },
        )
        .is_err());

    // 3. Undoing `a`'s creation rev scrubs `a.id` from surviving `b.blocked_by` -> clean `problems()`.
    nb.undo(Some(&a_rev)).unwrap();
    assert!(nb.get(&a.id).is_err());
    assert!(nb.get(&b.id).unwrap().blocked_by.is_empty());
    assert!(nb.problems().unwrap().is_empty());
}

#[test]
fn restore_by_deleted_title_corrupt_yaml_attachments_and_batch_commit_items() {
    let tmp = TempDir::new().unwrap();
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 10, 0));

    // 1. Lowercase alphanumeric title (`"scify"`) and multi-word title restored by name after deletion.
    let scify = nb
        .add(AddParams {
            title: "scify".into(),
            ..Default::default()
        })
        .unwrap();
    nb.delete(&scify.id, false).unwrap();
    let restored_scify = nb.restore("scify", None).unwrap();
    assert_eq!(restored_scify.id, scify.id);
    assert_eq!(restored_scify.title, "scify");

    // Two deleted items sharing exact title return Ambiguous with both IDs.
    let d1 = nb
        .add(AddParams {
            title: "Renew certificates".into(),
            ..Default::default()
        })
        .unwrap();
    let d2 = nb
        .add(AddParams {
            title: "Renew certificates".into(),
            ..Default::default()
        })
        .unwrap();
    nb.delete(&d1.id, false).unwrap();
    nb.delete(&d2.id, false).unwrap();
    match nb.restore("Renew certificates", None).unwrap_err() {
        BnError::Ambiguous { candidates, .. } => {
            assert_eq!(candidates.len(), 2);
        }
        other => panic!("expected Ambiguous for duplicate deleted title, got {other:?}"),
    }

    // 2. Hand-corrupted YAML file recovered cleanly via `restore(&id, None)`.
    let healthy = nb
        .add(AddParams {
            title: "Important budget".into(),
            ..Default::default()
        })
        .unwrap();
    fs::write(
        tmp.path().join("items").join(format!("{}.yaml", healthy.id)),
        "title: [broken yaml\n",
    )
    .unwrap();
    let recovered = nb.restore(&healthy.id, None).unwrap();
    assert_eq!(recovered.title, "Important budget");
    assert!(nb.problems().unwrap().is_empty());

    // 3. Restoring an existing item to an older rev removes unreferenced tracked attachments.
    let before_attach_rev = nb.version().unwrap();
    let src_file = tmp.path().join("spec.txt");
    fs::write(&src_file, b"spec v1").unwrap();
    let attached = nb
        .attach_file(&healthy.id, &src_file, Some("spec.txt"))
        .unwrap();
    let stored_att = tmp
        .path()
        .join("files")
        .join(&healthy.id)
        .join(&attached.attachments[0].target);
    assert!(stored_att.is_file());

    let reverted = nb
        .restore(&healthy.id, Some(&before_attach_rev))
        .unwrap();
    assert!(reverted.attachments.is_empty());
    assert!(
        !stored_att.exists(),
        "unreferenced tracked attachment must be removed on older-rev restore"
    );
    assert!(nb.problems().unwrap().is_empty());

    // 4. Codex 13: batch `restore_commit_items` preserves parent link even when child ID sorts before parent ID!
    fs::write(
        tmp.path().join("items/pp00.yaml"),
        "id: pp00\ntype: project\ntitle: Parent Project\nstatus: todo\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("items/cc00.yaml"),
        "id: cc00\ntype: task\ntitle: Child Task\nstatus: todo\nparent: pp00\n",
    )
    .unwrap();
    nb.store().lock().unwrap().settle().unwrap();

    nb.delete("pp00", true).unwrap();
    let del_rev = nb.version().unwrap();
    assert!(nb.get("pp00").is_err());
    assert!(nb.get("cc00").is_err());

    let count = nb.restore_commit_items(&del_rev).unwrap();
    assert_eq!(count, 2);
    assert!(nb.get("pp00").is_ok());
    assert_eq!(nb.get("cc00").unwrap().parent.as_deref(), Some("pp00"));
    assert!(nb.problems().unwrap().is_empty());
}

#[test]
fn concurrency_relative_shifts_focus_toggle_short_expect_and_replace_text_conflict() {
    let tmp = TempDir::new().unwrap();
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 10, 0));

    let ticket = nb
        .add(AddParams {
            title: "Ticket".into(),
            due: Some("2027-01-01".into()),
            description: Some("initial".into()),
            ..Default::default()
        })
        .unwrap();

    // 1. Short 7-char SHA accepted by `expect_version`; stale short SHA rejected.
    let head_full = nb.version().unwrap();
    let head_short = head_full[..7].to_string();
    nb.update(
        &ticket.id,
        UpdatePatch {
            title: Some("Ticket v2".into()),
            expect_version: Some(head_short.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(matches!(
        nb.update(
            &ticket.id,
            UpdatePatch {
                title: Some("Stale write".into()),
                expect_version: Some(head_short),
                ..Default::default()
            },
        ),
        Err(BnError::Conflict(_))
    ));

    // 2. Concurrent `due_shift` and `focus_toggle` via two threads on separate `Notebook` handles.
    let nb_a = Notebook::open(tmp.path(), Some("worker-a".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 10, 0));
    let nb_b = Notebook::open(tmp.path(), Some("worker-b".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 10, 0));
    let id_a = ticket.id.clone();
    let id_b = ticket.id.clone();

    let h1 = std::thread::spawn(move || {
        nb_a.update(
            &id_a,
            UpdatePatch {
                due_shift: Some("+1d".into()),
                ..Default::default()
            },
        )
        .unwrap();
        nb_a.focus(&id_a, None).unwrap();
    });
    let h2 = std::thread::spawn(move || {
        nb_b.update(
            &id_b,
            UpdatePatch {
                due_shift: Some("+1d".into()),
                ..Default::default()
            },
        )
        .unwrap();
        nb_b.focus(&id_b, None).unwrap();
    });
    h1.join().unwrap();
    h2.join().unwrap();

    let after_race = nb.get(&ticket.id).unwrap();
    assert_eq!(after_race.due.as_deref(), Some("2027-01-03"));
    assert!(
        !after_race.focus,
        "two concurrent focus toggles must end unfocused"
    );

    // 3. Codex 5: `replace_text(..., false)` rejects clobbering concurrent body edits.
    let orig_body = nb.as_text(&ticket.id, false).unwrap();
    nb.update(
        &ticket.id,
        UpdatePatch {
            description: PatchField::Set("agent update".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let conflict = nb
        .replace_text(&ticket.id, &orig_body, "human update", false)
        .unwrap_err();
    assert!(matches!(conflict, BnError::Conflict(_)));
    assert_eq!(nb.get(&ticket.id).unwrap().body, "agent update");
}

#[test]
fn unknown_yaml_keys_preserved_record_lifecycle_kb_recovery_and_problems_resilience() {
    let tmp = TempDir::new().unwrap();
    let nb = Notebook::create(tmp.path(), Some("tester".into()))
        .unwrap()
        .with_clock(fixed_clock(2026, 12, 31, 10, 0));

    // 1. Codex 15: unrecognized top-level YAML keys (including nested metadata) survive updates.
    fs::write(
        tmp.path().join("items/draft01.yaml"),
        "id: \"  draft01  \"\ntitle: Draft\nstatus: active\ndue: \"  2027-01-15 15:00:00  \"\nowner: Alice\nestimate: 2h\nmeta:\n  reviewer: Bob\n  points: 5\n",
    )
    .unwrap();
    let loaded = nb.get("draft01").unwrap();
    assert_eq!(loaded.id, "draft01");
    assert_eq!(loaded.due.as_deref(), Some("2027-01-15T15:00"));
    assert_eq!(loaded.extra.get("owner").unwrap(), "Alice");
    assert_eq!(loaded.extra.get("estimate").unwrap(), "2h");

    let focused = nb.focus("draft01", Some(true)).unwrap();
    assert!(focused.focus);
    let reloaded = nb.get("draft01").unwrap();
    assert_eq!(reloaded.extra.get("owner").unwrap(), "Alice");
    assert_eq!(reloaded.extra.get("estimate").unwrap(), "2h");
    assert_eq!(reloaded.extra["meta"]["reviewer"], "Bob");
    assert_eq!(reloaded.extra["meta"]["points"], 5);

    // 2. Agy 1.7: `replace_text(..., true)` enforces closed/focus transitions & anchor-date repeat.
    let orig_yaml = nb.as_text("draft01", true).unwrap();
    let closed_yaml = orig_yaml.replace("status: active", "status: done");
    let closed_item = nb
        .replace_text("draft01", &orig_yaml, &closed_yaml, true)
        .unwrap();
    assert!(!closed_item.focus, "closing via --record must clear focus");
    assert!(closed_item.closed.is_some(), "closing via --record must stamp closed");

    let closed_yaml_now = nb.as_text("draft01", true).unwrap();
    let reopened_yaml = closed_yaml_now.replace("status: done", "status: todo");
    let reopened = nb
        .replace_text("draft01", &closed_yaml_now, &reopened_yaml, true)
        .unwrap();
    assert_eq!(reopened.closed, None, "reopening via --record must clear closed");

    let cur_yaml = nb.as_text("draft01", true).unwrap();
    let bad_repeat_yaml = cur_yaml
        .replace("due: 2027-01-15T15:00\n", "")
        + "repeat: every week\n";
    assert!(
        nb.replace_text("draft01", &cur_yaml, &bad_repeat_yaml, true)
            .is_err(),
        "undated repeating item via --record must be rejected"
    );

    // 3. Agy 2.5 #2: `Store::was_committed` must recognize committed `plane == "kb"` tx during recovery.
    {
        use sha2::{Digest, Sha256};
        let mut store = nb.store().lock().unwrap();
        let head_before = store.history().head().unwrap();
        let kb_payload = b"# Committed KB\n";
        store
            .run_change("tester", Some("KB write"), "edit", "kb", |tx| {
                tx.write_bytes("kb/keep.md", Some(kb_payload), false)
            })
            .unwrap();
        // Simulate leftover journal with the EXACT sha256 digest right after commit before unlink.
        let digest_hex: String = Sha256::digest(kb_payload)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let journal = format!(
            "{}\n{}\n",
            serde_json::to_string(&head_before).unwrap(),
            serde_json::to_string(&(
                "kb/keep.md",
                Some(digest_hex),
                Option::<String>::None,
            ))
            .unwrap()
        );
        fs::write(tmp.path().join(".git/bn-journal"), journal).unwrap();
        store.settle().unwrap();
        assert_eq!(
            fs::read_to_string(tmp.path().join("kb/keep.md")).unwrap(),
            "# Committed KB\n"
        );
    }

    // 4. Agy 1.9: `item_has_parent_cycle` flags ONLY cycled ancestors, not innocent children,
    // and invalid `config.yaml` is reported as a Problem without aborting `problems()`.
    fs::write(
        tmp.path().join("items/cyc1.yaml"),
        "id: cyc1\ntitle: Cycle A\nparent: cyc2\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("items/cyc2.yaml"),
        "id: cyc2\ntitle: Cycle B\nparent: cyc1\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("items/inn0.yaml"),
        "id: inn0\ntitle: Innocent Child\nparent: cyc1\n",
    )
    .unwrap();
    let probs = nb.problems().unwrap();
    assert!(probs.iter().any(|p| p.id.as_deref() == Some("cyc1")));
    assert!(probs.iter().any(|p| p.id.as_deref() == Some("cyc2")));
    assert!(
        !probs.iter().any(|p| p.id.as_deref() == Some("inn0")),
        "innocent child of cycled ancestor must not be flagged: {probs:?}"
    );

    fs::write(tmp.path().join("config.yaml"), "types: [\n").unwrap();
    let cfg_probs = nb.problems().unwrap();
    assert!(
        cfg_probs
            .iter()
            .any(|p| p.path.as_deref() == Some("config.yaml")),
        "invalid config.yaml should be reported as a structured Problem: {cfg_probs:?}"
    );
}
