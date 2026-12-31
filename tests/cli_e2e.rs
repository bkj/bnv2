//! Real binary end-to-end tests driving `bn` via `assert_cmd::Command`.

use assert_cmd::Command;
use chrono::{Duration, NaiveDate};
use serde_json::Value;
use tempfile::TempDir;

#[allow(deprecated)]
fn bn_cmd(tmp: &TempDir) -> Command {
    let mut cmd = Command::cargo_bin("bn").unwrap();
    cmd.env("BN_HOME", tmp.path())
        .env("BN_ACTOR", "test")
        .env("NO_COLOR", "1");
    cmd
}

fn run_json(tmp: &TempDir, args: &[&str]) -> Value {
    let out = bn_cmd(tmp)
        .args(args)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    serde_json::from_slice(&out).unwrap_or_else(|e| {
        panic!(
            "invalid JSON for `bn {}`: {e}\nstdout:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&out)
        )
    })
}

#[test]
fn cli_demo_agenda_tree_cal_and_board_views() {
    let tmp = TempDir::new().unwrap();

    // 1. `bn demo --json`
    let demo = run_json(&tmp, &["demo", "--json"]);
    assert_eq!(demo["demo"], Value::Bool(true));
    assert!(demo["items"].as_u64().unwrap_or(0) >= 14);
    assert!(demo["scopes"].as_u64().unwrap_or(0) >= 2);

    // 2. `bn --json` (default `now` command)
    let now = run_json(&tmp, &["--json"]);
    assert!(!now["focus"].as_array().unwrap().is_empty());
    assert!(!now["overdue"].as_array().unwrap().is_empty());

    // 3. `bn tree` (human-readable box-drawing outline)
    let tree_stdout = String::from_utf8(
        bn_cmd(&tmp)
            .arg("tree")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert!(tree_stdout.contains("Research"));
    assert!(tree_stdout.contains("Scify"));
    assert!(tree_stdout.contains("Biz Dev"));
    assert!(tree_stdout.contains("Back Office"));

    // 4. `bn cal --json`
    let cal = run_json(&tmp, &["cal", "--json"]);
    assert!(cal["start"].is_string());
    assert!(cal["end"].is_string());
    assert!(cal["days"].is_object());

    // 5. `bn board --json`
    let board = run_json(&tmp, &["board", "--json"]);
    let cols = board.as_array().unwrap();
    let statuses: Vec<&str> = cols
        .iter()
        .filter_map(|c| c["status"].as_str())
        .collect();
    assert_eq!(statuses, vec!["todo", "active", "waiting", "done", "archived"]);
}

#[test]
fn cli_add_show_set_done_log_stdin_guard_and_history_limit_zero() {
    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["demo", "--json"]);

    // 1. `bn add ... --json`
    let added = run_json(
        &tmp,
        &[
            "add",
            "Draft design doc tomorrow @Scify #ml !high * [[scify/legibility]]",
            "--json",
        ],
    );
    let item = &added["item"];
    let id = item["id"].as_str().unwrap().to_string();
    let orig_due = item["due"].as_str().unwrap().to_string();
    assert_eq!(item["title"], "Draft design doc");
    assert_eq!(item["parent_title"], "Scify");
    assert_eq!(item["priority"], "high");
    assert_eq!(item["focus"], true);
    assert_eq!(item["ref"], "scify/legibility");
    assert!(
        item["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "ml")
    );

    // 2. `bn show <id> --json` resolves cross-plane `kb_target`
    let shown = run_json(&tmp, &["show", &id, "--json"]);
    assert_eq!(shown["id"], id);
    assert!(
        !shown["kb_target"].is_null(),
        "show --json should include resolved kb_target: {shown}"
    );

    // 3. `bn set <id> due+=2d tags+=urgent ref= --json`
    let expected_due = (NaiveDate::parse_from_str(&orig_due, "%Y-%m-%d").unwrap()
        + Duration::days(2))
    .format("%Y-%m-%d")
    .to_string();
    let updated = run_json(
        &tmp,
        &["set", &id, "due+=2d", "tags+=urgent", "ref=", "--json"],
    );
    assert_eq!(updated["item"]["due"], expected_due);
    assert!(updated["item"]["ref"].is_null());
    let tags: Vec<&str> = updated["item"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(tags.contains(&"ml") && tags.contains(&"urgent"));

    // 4. `bn log <id>` with piped stdin MUST stay strictly read-only (does NOT append!)
    let log_readonly_out = bn_cmd(&tmp)
        .args(["log", &id, "--json"])
        .write_stdin("SHOULD NOT APPEND\n")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let log_readonly: Value = serde_json::from_slice(&log_readonly_out).unwrap();
    assert!(
        log_readonly["notes"].as_array().unwrap().is_empty(),
        "`bn log <id>` without `-` must NOT consume piped stdin"
    );

    // Verify on disk via a second read that nothing was appended
    let check_after = run_json(&tmp, &["log", &id, "--json"]);
    assert!(check_after["notes"].as_array().unwrap().is_empty());

    // Whereas `bn log <id> -` with piped stdin DOES append!
    let log_append_out = bn_cmd(&tmp)
        .args(["log", &id, "-", "--json"])
        .write_stdin("Appended explicitly from stdin\n")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let log_appended: Value = serde_json::from_slice(&log_append_out).unwrap();
    let notes_after_stdin = log_appended["item"]["notes"].as_array().unwrap();
    assert_eq!(notes_after_stdin.len(), 1);
    assert_eq!(notes_after_stdin[0]["text"], "Appended explicitly from stdin");

    // 5. `bn done <id> -m "Done!" --json`
    let done = run_json(&tmp, &["done", &id, "-m", "Done!", "--json"]);
    assert_eq!(done["item"]["state"], "done");
    assert_eq!(done["item"]["status"], "done");
    assert_eq!(done["item"]["live"], false);
    assert!(
        done["item"]["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["text"] == "Done!")
    );

    // 6. `bn history -n 0 --json` returns ALL commits (never 0!)
    let limited_hist = run_json(&tmp, &["history", "-n", "2", "--json"]);
    assert_eq!(limited_hist.as_array().unwrap().len(), 2);

    let all_hist = run_json(&tmp, &["history", "-n", "0", "--json"]);
    assert!(
        all_hist.as_array().unwrap().len() > 10,
        "`bn history -n 0` must return all commits, got {}",
        all_hist.as_array().unwrap().len()
    );
}

#[test]
fn cli_kb_workflow_doctor_and_error_json_envelope() {
    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["demo", "--json"]);

    // 1. `bn kb ls --json`
    let entries = run_json(&tmp, &["kb", "ls", "--json"]);
    assert!(entries.as_array().unwrap().len() >= 8);

    // 2. `bn kb note "Experiment log" -s scify/legibility --status active --body ... --json`
    let note_res = run_json(
        &tmp,
        &[
            "kb",
            "note",
            "Experiment log",
            "-s",
            "scify/legibility",
            "--status",
            "active",
            "--body",
            "# Exp\n\nBody\n",
            "--json",
        ],
    );
    assert_eq!(note_res["created"], true);
    let created_path = note_res["doc"]["path"].as_str().unwrap().to_string();
    assert_eq!(created_path, "scify/legibility/experiment-log.md");
    assert_eq!(note_res["doc"]["status"], "active");

    // 3. `bn kb search CELF --json`
    let search_hits = run_json(&tmp, &["kb", "search", "CELF", "--json"]);
    let hits_arr = search_hits.as_array().unwrap();
    assert!(!hits_arr.is_empty());
    assert!(
        hits_arr
            .iter()
            .any(|h| h["matched_full_text"] == Value::Bool(true)),
        "expected full-text hit on Ortiz paper for CELF"
    );

    // 4. `bn kb context scify/legibility --json` AND Markdown stdout
    let ctx_json = run_json(&tmp, &["kb", "context", "scify/legibility", "--json"]);
    assert_eq!(ctx_json["scope"], "scify/legibility");
    assert!(!ctx_json["sources"].as_array().unwrap().is_empty());
    assert!(!ctx_json["active_docs"].as_array().unwrap().is_empty());
    assert!(!ctx_json["tasks"].as_array().unwrap().is_empty());

    let ctx_md = String::from_utf8(
        bn_cmd(&tmp)
            .args(["kb", "context", "scify/legibility"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert!(ctx_md.contains("# Scope: `scify/legibility`"));
    assert!(ctx_md.contains("## Active Work Docs"));
    assert!(ctx_md.contains("## Live Tasks (Plane 1)"));
    assert!(ctx_md.contains("## Sources"));

    // 5. `bn kb todo scify/legibility "Run ablation fri *" --json`
    // (`scify/legibility` resolves to `scify/legibility/index.md`, matching `Focus on legibility thread`
    //  under `Research / Scify`)
    let spawned = run_json(
        &tmp,
        &[
            "kb",
            "todo",
            "scify/legibility",
            "Run ablation fri *",
            "--json",
        ],
    );
    let spawned_id = spawned["item"]["id"].as_str().unwrap().to_string();
    assert_eq!(spawned["item"]["title"], "Run ablation");
    assert_eq!(spawned["item"]["focus"], true);
    assert_eq!(spawned["item"]["ref"], "scify/legibility/index.md");
    assert!(
        spawned["item"]["path"]
            .as_array()
            .unwrap()
            .iter()
            .any(|seg| seg == "Scify"),
        "expected spawned task under Scify hierarchy, got path: {}",
        spawned["item"]["path"]
    );

    // Link a task directly to `experiment-log.md` (nearest scope ancestor is `scify` -> `Scify`)
    let exp_task = run_json(
        &tmp,
        &[
            "kb",
            "todo",
            "scify/legibility/experiment-log.md",
            "Verify exp log plots",
            "--json",
        ],
    );
    let exp_task_id = exp_task["item"]["id"].as_str().unwrap().to_string();
    assert_eq!(exp_task["item"]["parent_title"], "Scify");

    // 6. `bn kb tag ... +ml -scify --json` (also verifies hyphenated removal token + `--json` hoisting)
    run_json(&tmp, &["kb", "tag", "ortiz", "+scify", "--json"]);
    let tagged = run_json(
        &tmp,
        &["kb", "tag", "ortiz", "+ml", "-scify", "--json"],
    );
    let ortiz_topics: Vec<&str> = tagged["entry"]["topics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(ortiz_topics.contains(&"ml"));
    assert!(!ortiz_topics.contains(&"scify"));

    // 7. `bn kb mv ... --json`
    let moved = run_json(
        &tmp,
        &[
            "kb",
            "mv",
            "scify/legibility/experiment-log.md",
            "scify/legibility/experiment-log-v2.md",
            "--json",
        ],
    );
    assert_eq!(
        moved["report"]["old_path"],
        "scify/legibility/experiment-log.md"
    );
    assert_eq!(
        moved["report"]["new_path"],
        "scify/legibility/experiment-log-v2.md"
    );
    assert!(
        moved["updated_tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id == &exp_task_id)
    );
    let _ = spawned_id;

    // 8. `bn doctor --json` exits 0 on healthy two-plane notebook
    let doc_report = run_json(&tmp, &["doctor", "--json"]);
    assert!(doc_report["task_problems"].as_array().unwrap().is_empty());
    assert!(doc_report["kb_problems"].as_array().unwrap().is_empty());
    assert!(doc_report["bridge_problems"].as_array().unwrap().is_empty());

    // 9. Error JSON envelope (`bn show nonexistent-xyz --json` -> exit code 1 + valid `"error"` JSON)
    let err_assert = bn_cmd(&tmp)
        .args(["show", "nonexistent-xyz", "--json"])
        .assert()
        .code(1);
    let err_stdout = &err_assert.get_output().stdout;
    let err_json: Value = serde_json::from_slice(err_stdout).expect("error stdout must be valid JSON");
    assert!(
        err_json["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("nonexistent-xyz")),
        "expected error message mentioning nonexistent-xyz, got: {err_json}"
    );
    assert!(err_json["candidates"].is_array());
}

#[test]
fn cli_legend_reflects_live_config_and_kb_uses_unified_glyphs() {
    let tmp = TempDir::new().unwrap();

    // 1. `bn legend --json` works even before a notebook is initialized (falls back to DEFAULT_CONFIG)
    let fallback = run_json(&tmp, &["legend", "--json"]);
    assert_eq!(fallback["using_default_config"], Value::Bool(true));
    assert_eq!(fallback["default_type"], "task");
    assert_eq!(fallback["kb"]["plain_note_mark"], "◇");

    // 2. Initialize demo notebook -> `bn legend` switches to live config.yaml + active scopes
    run_json(&tmp, &["demo", "--json"]);
    let live = run_json(&tmp, &["legend", "--json"]);
    assert_eq!(live["using_default_config"], Value::Bool(false));
    assert!(
        live["kb"]["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["scope"] == "scify/legibility")
    );

    // Check unified glyphs across states, doc statuses, and reading statuses
    let doc_marks: Vec<(&str, &str)> = live["kb"]["doc_statuses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), s["mark"].as_str().unwrap()))
        .collect();
    assert_eq!(
        doc_marks,
        vec![
            ("todo", "○"),
            ("active", "◐"),
            ("waiting", "◌"),
            ("done", "✓"),
            ("archived", "×"),
        ]
    );
    let read_marks: Vec<(&str, &str)> = live["kb"]["reading_statuses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), s["mark"].as_str().unwrap()))
        .collect();
    assert_eq!(
        read_marks,
        vec![
            ("unread", "○"),
            ("reading", "◐"),
            ("read", "✓"),
            ("archived", "×"),
        ]
    );

    // 3. Human `bn legend` output contains all sections on one page, with `⊘ blocked` in Signals
    //    and container `area` omitting suppressed live glyphs.
    let legend_out = String::from_utf8(
        bn_cmd(&tmp)
            .arg("legend")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert!(legend_out.contains("generated from config.yaml"));
    assert!(legend_out.contains("Lifecycle Glyphs"));
    assert!(legend_out.contains("Plane 1 — Configured Types"));
    assert!(legend_out.contains("Plane 2 — Knowledge Base"));
    assert!(legend_out.contains("⊘ blocked (blocked_by)"));
    assert!(legend_out.contains("active, archived (×)"));

    // 4. `bn kb ls` shows unified glyphs + section headers
    let kb_ls_out = String::from_utf8(
        bn_cmd(&tmp)
            .args(["kb", "ls"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert!(kb_ls_out.contains("Notes & Docs"));
    assert!(kb_ls_out.contains("Sources"));
    assert!(kb_ls_out.contains("○ unread"));
    assert!(kb_ls_out.contains("◐ reading"));
    assert!(kb_ls_out.contains("✓ read"));
    assert!(kb_ls_out.contains("× archived"));
    assert!(kb_ls_out.contains("○ todo"));
    assert!(kb_ls_out.contains("◐ active"));
    assert!(kb_ls_out.contains("◌ waiting"));
    assert!(kb_ls_out.contains("✓ done"));
    assert!(kb_ls_out.contains("◇ note"));
}
