//! Real binary end-to-end tests driving `bn` via `assert_cmd::Command`.

use std::fs;
use std::path::Path;
use std::process::Stdio;

use assert_cmd::Command;
use chrono::{Datelike, Duration, NaiveDate, Weekday};
use fs2::FileExt;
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

#[test]
fn cli_kb_ls_on_uninitialized_home_is_read_only_and_fails() {
    let empty = TempDir::new().unwrap();
    let missing = empty.path().join("does-not-exist");

    #[allow(deprecated)]
    let out1 = Command::cargo_bin("bn")
        .unwrap()
        .env_remove("BN_HOME")
        .env("NO_COLOR", "1")
        .args(["--home", empty.path().to_str().unwrap(), "kb", "ls", "--json"])
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();
    let err1: Value = serde_json::from_slice(&out1).unwrap();
    assert!(err1["error"].is_string());
    assert!(
        fs::read_dir(empty.path()).unwrap().next().is_none(),
        "read-only `bn kb ls` must not create any files or directories in an uninitialized home"
    );

    #[allow(deprecated)]
    Command::cargo_bin("bn")
        .unwrap()
        .env_remove("BN_HOME")
        .env("NO_COLOR", "1")
        .args(["--home", missing.to_str().unwrap(), "kb", "ls", "--json"])
        .assert()
        .failure();
    assert!(
        !missing.exists(),
        "read-only `bn kb ls` must not create a missing home directory"
    );
}

#[test]
fn cli_demo_force_safety_and_init_demo() {
    // 1. Non-demo directory with config.yaml + sample.txt must NEVER be wiped by `bn demo --force`
    //    (neither with inherited BN_HOME nor even with explicit --home).
    let real_dir = TempDir::new().unwrap();
    fs::write(real_dir.path().join("config.yaml"), "default: task\n").unwrap();
    fs::write(real_dir.path().join("sample.txt"), "precious data\n").unwrap();

    // Inherited BN_HOME without --home -> refused
    bn_cmd(&real_dir)
        .args(["demo", "--force", "--json"])
        .assert()
        .failure();
    assert_eq!(
        fs::read_to_string(real_dir.path().join("config.yaml")).unwrap(),
        "default: task\n"
    );
    assert_eq!(
        fs::read_to_string(real_dir.path().join("sample.txt")).unwrap(),
        "precious data\n"
    );

    // Explicit --home without .bn-demo marker -> ALSO refused
    #[allow(deprecated)]
    Command::cargo_bin("bn")
        .unwrap()
        .env_remove("BN_HOME")
        .env("NO_COLOR", "1")
        .args([
            "--home",
            real_dir.path().to_str().unwrap(),
            "demo",
            "--force",
            "--json",
        ])
        .assert()
        .failure();
    assert_eq!(
        fs::read_to_string(real_dir.path().join("sample.txt")).unwrap(),
        "precious data\n"
    );

    // 2. Real demo directory (contains .bn-demo marker):
    //    - Inherited BN_HOME without --home -> refused
    //    - Explicit --home -> succeeds
    let demo_dir = TempDir::new().unwrap();
    #[allow(deprecated)]
    Command::cargo_bin("bn")
        .unwrap()
        .env_remove("BN_HOME")
        .env("NO_COLOR", "1")
        .args([
            "--home",
            demo_dir.path().to_str().unwrap(),
            "demo",
            "--json",
        ])
        .assert()
        .success();
    assert!(demo_dir.path().join(".bn-demo").is_file());

    // Inherited BN_HOME only -> refused
    bn_cmd(&demo_dir)
        .args(["demo", "--force", "--json"])
        .assert()
        .failure();

    // Explicit --home on real demo -> succeeds
    #[allow(deprecated)]
    Command::cargo_bin("bn")
        .unwrap()
        .env_remove("BN_HOME")
        .env("NO_COLOR", "1")
        .args([
            "--home",
            demo_dir.path().to_str().unwrap(),
            "demo",
            "--force",
            "--json",
        ])
        .assert()
        .success();
    assert!(demo_dir.path().join(".bn-demo").is_file());

    // 3. `bn init --demo` on a fresh uninitialized home succeeds even without `--home`
    //    (both via BN_HOME and on a simulated default $HOME/.bn2).
    let fresh_bn_home = TempDir::new().unwrap();
    let res = run_json(&fresh_bn_home, &["init", "--demo", "--json"]);
    assert_eq!(res["demo"], Value::Bool(true));

    let fake_user_home = TempDir::new().unwrap();
    #[allow(deprecated)]
    let out = Command::cargo_bin("bn")
        .unwrap()
        .env_remove("BN_HOME")
        .env("HOME", fake_user_home.path())
        .env("BN_ACTOR", "test")
        .env("NO_COLOR", "1")
        .args(["init", "--demo", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(parsed["demo"], Value::Bool(true));
    assert!(fake_user_home.path().join(".bn2").join("config.yaml").is_file());
}

#[test]
fn cli_kb_tag_handles_named_flags_removals_and_rejects_unknown_flags() {
    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["init", "--json"]);
    run_json(&tmp, &["kb", "note", "findings", "--json"]);

    // Shorthand + named flag after shorthand + --json
    let res1 = run_json(
        &tmp,
        &[
            "kb",
            "tag",
            "findings",
            "+research",
            "--add-tag",
            "design",
            "--json",
        ],
    );
    let topics1: Vec<&str> = res1["entry"]["topics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let tags1: Vec<&str> = res1["entry"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(topics1, vec!["research"]);
    assert_eq!(tags1, vec!["design"]);

    // Single-dash topic removal & tag removal
    run_json(
        &tmp,
        &["kb", "tag", "findings", "+oldtopic", "#oldtag", "--json"],
    );
    let res2 = run_json(
        &tmp,
        &[
            "kb",
            "tag",
            "findings",
            "+extra",
            "-oldtopic",
            "-#oldtag",
            "--json",
        ],
    );
    let topics2: Vec<&str> = res2["entry"]["topics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let tags2: Vec<&str> = res2["entry"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(topics2.contains(&"research") && topics2.contains(&"extra"));
    assert!(!topics2.contains(&"oldtopic"));
    assert!(tags2.contains(&"design") && !tags2.contains(&"oldtag"));

    // Unknown flag MUST fail and NOT mutate topics/tags
    bn_cmd(&tmp)
        .args(["kb", "tag", "findings", "--bogus", "foo", "--json"])
        .assert()
        .failure();
    let after = run_json(&tmp, &["kb", "show", "findings", "--json"]);
    let topics_after: Vec<&str> = after["entry"]["topics"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(topics_after, topics2);
}

#[cfg(unix)]
#[test]
fn cli_sigpipe_exits_cleanly_without_rust_panic() {
    use std::os::unix::process::ExitStatusExt;

    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["demo", "--json"]);

    #[allow(deprecated)]
    let bin = assert_cmd::cargo::cargo_bin("bn");
    let mut child = std::process::Command::new(bin)
        .env("BN_HOME", tmp.path())
        .env("BN_ACTOR", "test")
        .env("NO_COLOR", "1")
        .args(["ls", "--all", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Immediately close read end so writing stdout triggers SIGPIPE.
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_ne!(
        output.status.code(),
        Some(101),
        "SIGPIPE must not panic with exit code 101; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("panicked"),
        "SIGPIPE must not emit a Rust panic on stderr: {stderr}"
    );
    assert!(
        output.status.signal() == Some(13) || output.status.success(),
        "expected SIGPIPE termination (signal 13), got status: {:?}",
        output.status
    );
}

#[cfg(unix)]
fn write_exec_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[cfg(unix)]
#[test]
fn cli_edit_record_preserves_draft_on_invalid_yaml_and_cleans_up_on_success() {
    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["init", "--json"]);
    run_json(&tmp, &["add", "Ticket", "--json"]);

    let scripts = TempDir::new().unwrap();
    let bad_editor = write_exec_script(
        scripts.path(),
        "bad-yaml.sh",
        "#!/bin/sh\nprintf 'title: [\\n' > \"$1\"\n",
    );
    let recorded_tmp = scripts.path().join("last-tmp-path.txt");
    let good_editor = write_exec_script(
        scripts.path(),
        "good-yaml.sh",
        &format!(
            "#!/bin/sh\nprintf '%s' \"$1\" > '{}'\nsed 's/title: Ticket/title: Ticket Updated/' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
            recorded_tmp.display()
        ),
    );

    // Invalid YAML fails, preserves draft, prints recovery path, leaves live item untouched
    let bad_out = bn_cmd(&tmp)
        .env("VISUAL", &bad_editor)
        .args(["edit", "Ticket", "--record"])
        .assert()
        .failure()
        .get_output()
        .stderr
        .clone();
    let stderr_str = String::from_utf8_lossy(&bad_out);
    let marker = "your unsaved draft was preserved at ";
    let start = stderr_str
        .find(marker)
        .unwrap_or_else(|| panic!("expected preserved draft path in stderr:\n{stderr_str}"));
    let rest = &stderr_str[start + marker.len()..];
    let kept_path = rest.split(')').next().unwrap().trim();
    assert!(
        Path::new(kept_path).is_file(),
        "preserved draft should exist at {kept_path}"
    );
    assert_eq!(fs::read_to_string(kept_path).unwrap(), "title: [\n");
    let _ = fs::remove_file(kept_path);

    let unchanged = run_json(&tmp, &["show", "Ticket", "--json"]);
    assert_eq!(unchanged["title"], "Ticket");

    // Valid edit updates item and cleans up temp file
    bn_cmd(&tmp)
        .env("VISUAL", &good_editor)
        .args(["edit", "Ticket", "--record"])
        .assert()
        .success();
    let updated = run_json(&tmp, &["show", "Ticket Updated", "--json"]);
    assert_eq!(updated["title"], "Ticket Updated");

    let cleaned_path = fs::read_to_string(&recorded_tmp).unwrap();
    assert!(
        !Path::new(cleaned_path.trim()).exists(),
        "valid edit must clean up temp file {cleaned_path}"
    );
}

#[cfg(unix)]
#[test]
fn cli_kb_edit_uses_tempfile_preserves_invalid_draft_and_merges_concurrent_edits() {
    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["init", "--json"]);
    run_json(
        &tmp,
        &[
            "kb",
            "note",
            "scify/plan",
            "--status",
            "todo",
            "--body",
            "# Plan\n\nOriginal unique body.\n",
            "--json",
        ],
    );

    let live_path = tmp.path().join("kb/scify/plan.md");
    let live_before = fs::read_to_string(&live_path).unwrap();

    let scripts = TempDir::new().unwrap();
    let seen_path_file = scripts.path().join("seen-kb-path.txt");
    let bad_kb_editor = write_exec_script(
        scripts.path(),
        "bad-kb.sh",
        &format!(
            "#!/bin/sh\nprintf '%s' \"$1\" > '{}'\nprintf -- '---\\nstatus: [bad\\n---\\n# Broken\\n' > \"$1\"\n",
            seen_path_file.display()
        ),
    );

    // 1. Invalid frontmatter -> fails, preserves draft, never touches live file or FTS5 index
    let bad_err = bn_cmd(&tmp)
        .env("VISUAL", &bad_kb_editor)
        .args(["kb", "edit", "scify/plan.md"])
        .assert()
        .failure()
        .get_output()
        .stderr
        .clone();
    let editor_arg = fs::read_to_string(&seen_path_file).unwrap();
    assert!(
        !Path::new(editor_arg.trim()).starts_with(tmp.path().join("kb")),
        "editor must run on a temp file, not live kb file: {editor_arg}"
    );

    let stderr_str = String::from_utf8_lossy(&bad_err);
    let marker = "your unsaved draft was preserved at ";
    let start = stderr_str
        .find(marker)
        .unwrap_or_else(|| panic!("expected preserved draft path in stderr:\n{stderr_str}"));
    let kept_path = stderr_str[start + marker.len()..]
        .split(')')
        .next()
        .unwrap()
        .trim();
    assert!(Path::new(kept_path).is_file());
    assert!(fs::read_to_string(kept_path).unwrap().contains("status: [bad"));
    let _ = fs::remove_file(kept_path);

    // Live file and FTS5 index remain untouched
    assert_eq!(fs::read_to_string(&live_path).unwrap(), live_before);
    let hits = run_json(&tmp, &["kb", "search", "Original", "--json"]);
    assert!(!hits.as_array().unwrap().is_empty());

    // 2. Concurrent frontmatter edit + body edit in `$EDITOR` merges cleanly
    #[allow(deprecated)]
    let bin = assert_cmd::cargo::cargo_bin("bn");
    let merge_tmp_file = scripts.path().join("merge-tmp-path.txt");
    let merge_editor = write_exec_script(
        scripts.path(),
        "merge-kb.sh",
        &format!(
            "#!/bin/sh\nset -e\nprintf '%s' \"$1\" > '{}'\n'{}' --home '{}' kb status scify/plan.md active --json >/dev/null\nsed 's/Original unique body./Merged editor body./' \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
            merge_tmp_file.display(),
            bin.display(),
            tmp.path().display()
        ),
    );

    bn_cmd(&tmp)
        .env("VISUAL", &merge_editor)
        .args(["kb", "edit", "scify/plan.md"])
        .assert()
        .success();

    let merged = run_json(&tmp, &["kb", "show", "scify/plan.md", "--json"]);
    assert_eq!(merged["entry"]["status"], "active");
    assert!(
        merged["entry"]["body"]
            .as_str()
            .unwrap()
            .contains("Merged editor body.")
    );
    let cleaned = fs::read_to_string(&merge_tmp_file).unwrap();
    assert!(!Path::new(cleaned.trim()).exists());
}

#[test]
fn cli_set_expect_short_rev_and_two_process_concurrency() {
    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["init", "--json"]);
    let added = run_json(
        &tmp,
        &["add", "Ticket", "--due", "2027-01-10", "--json"],
    );
    let full_rev = added["rev"].as_str().unwrap().to_string();
    let short_rev = full_rev[..7].to_string();

    // 1. `--expect <7-char short_rev>` succeeds on match
    let updated = run_json(
        &tmp,
        &["set", "Ticket", "priority=high", "--expect", &short_rev, "--json"],
    );
    assert_eq!(updated["item"]["priority"], "high");

    // Stale short_rev now fails
    bn_cmd(&tmp)
        .args(["set", "Ticket", "priority=low", "--expect", &short_rev, "--json"])
        .assert()
        .failure();

    // 2. Two-process concurrency under `.git/bn.lock`: two `due+=1d` processes -> +2d total
    #[allow(deprecated)]
    let bin = assert_cmd::cargo::cargo_bin("bn");
    let lock_path = tmp.path().join(".git/bn.lock");
    {
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        lock_file.lock_exclusive().unwrap();

        let p1 = std::process::Command::new(&bin)
            .env("BN_HOME", tmp.path())
            .env("BN_ACTOR", "worker1")
            .env("NO_COLOR", "1")
            .args(["set", "Ticket", "due+=1d", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let p2 = std::process::Command::new(&bin)
            .env("BN_HOME", tmp.path())
            .env("BN_ACTOR", "worker2")
            .env("NO_COLOR", "1")
            .args(["set", "Ticket", "due+=1d", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(120));
        lock_file.unlock().unwrap();

        let o1 = p1.wait_with_output().unwrap();
        let o2 = p2.wait_with_output().unwrap();
        assert!(
            o1.status.success(),
            "p1 failed: {}",
            String::from_utf8_lossy(&o1.stderr)
        );
        assert!(
            o2.status.success(),
            "p2 failed: {}",
            String::from_utf8_lossy(&o2.stderr)
        );
    }

    let after_due = run_json(&tmp, &["show", "Ticket", "--json"]);
    assert_eq!(after_due["due"], "2027-01-12");

    // 3. Two concurrent `bn focus Ticket --toggle` processes -> false -> true -> false
    assert_eq!(after_due["focus"], Value::Bool(false));
    {
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        lock_file.lock_exclusive().unwrap();

        let f1 = std::process::Command::new(&bin)
            .env("BN_HOME", tmp.path())
            .env("BN_ACTOR", "worker1")
            .env("NO_COLOR", "1")
            .args(["focus", "Ticket", "--toggle", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let f2 = std::process::Command::new(&bin)
            .env("BN_HOME", tmp.path())
            .env("BN_ACTOR", "worker2")
            .env("NO_COLOR", "1")
            .args(["focus", "Ticket", "--toggle", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(120));
        lock_file.unlock().unwrap();

        let o1 = f1.wait_with_output().unwrap();
        let o2 = f2.wait_with_output().unwrap();
        assert!(o1.status.success());
        assert!(o2.status.success());
    }

    let after_focus = run_json(&tmp, &["show", "Ticket", "--json"]);
    assert_eq!(after_focus["focus"], Value::Bool(false));
}

#[test]
fn cli_cal_chronological_order_and_weeks_sunday_anchor() {
    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["init", "--json"]);
    run_json(
        &tmp,
        &["add", "Late call", "--due", "2027-01-15 22:00", "--json"],
    );
    run_json(
        &tmp,
        &["add", "Morning sync", "--due", "2027-01-15 09:00", "--json"],
    );
    run_json(
        &tmp,
        &["add", "Afternoon review", "--due", "2027-01-15 13:00", "--json"],
    );

    let cal = run_json(&tmp, &["cal", "--month", "2027-01", "--json"]);
    let labels: Vec<&str> = cal["days"]["2027-01-15"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["time_label"].as_str())
        .collect();
    assert_eq!(labels, vec!["9am", "1pm", "10pm"]);

    let weeks = run_json(&tmp, &["cal", "--weeks", "1", "--json"]);
    let start = NaiveDate::parse_from_str(weeks["start"].as_str().unwrap(), "%Y-%m-%d").unwrap();
    let end = NaiveDate::parse_from_str(weeks["end"].as_str().unwrap(), "%Y-%m-%d").unwrap();
    assert_eq!(start.weekday(), Weekday::Sun);
    assert_eq!(end.weekday(), Weekday::Sat);
    assert_eq!((end - start).num_days(), 6);
}

#[test]
fn cli_open_json_is_read_only_and_undo_kb_syncs_index_and_rm_keep_file() {
    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["demo", "--json"]);

    // 1. `bn kb open <src> --json` does NOT change unread -> reading or commit to git
    let unread_list = run_json(&tmp, &["kb", "ls", "--reading", "unread", "--json"]);
    let unread_arr = unread_list.as_array().unwrap();
    assert!(!unread_arr.is_empty());
    let unread_path = unread_arr[0]["path"].as_str().unwrap().to_string();

    let hist_before = run_json(&tmp, &["history", "-n", "0", "--json"]);
    let count_before = hist_before.as_array().unwrap().len();

    let open_res = run_json(&tmp, &["kb", "open", &unread_path, "--json"]);
    assert!(open_res["target"].is_string());

    let shown = run_json(&tmp, &["kb", "show", &unread_path, "--json"]);
    assert_eq!(shown["entry"]["status"], "unread");
    let hist_after = run_json(&tmp, &["history", "-n", "0", "--json"]);
    assert_eq!(hist_after.as_array().unwrap().len(), count_before);

    // Linked task `bn open --json` is also read-only
    let linked_task = run_json(
        &tmp,
        &["add", "Read unread source", "--ref", &unread_path, "--json"],
    );
    let linked_id = linked_task["item"]["id"].as_str().unwrap().to_string();
    let count_before_task_open = run_json(&tmp, &["history", "-n", "0", "--json"])
        .as_array()
        .unwrap()
        .len();
    run_json(&tmp, &["open", &linked_id, "--json"]);
    let shown2 = run_json(&tmp, &["kb", "show", &unread_path, "--json"]);
    assert_eq!(shown2["entry"]["status"], "unread");
    assert_eq!(
        run_json(&tmp, &["history", "-n", "0", "--json"])
            .as_array()
            .unwrap()
            .len(),
        count_before_task_open
    );

    // 2. `bn undo <kb-rev>` syncs `.cache/kb.sqlite` so `bn kb ls` & search reflect the undo immediately
    run_json(
        &tmp,
        &[
            "kb",
            "note",
            "scify/undo-sync-check",
            "--body",
            "# Undo Sync Check\n\nUniqueUndoKeyword.\n",
            "--json",
        ],
    );
    let latest_kb = run_json(&tmp, &["history", "-n", "1", "--json"]);
    let kb_rev = latest_kb[0]["short_rev"].as_str().unwrap().to_string();
    assert_eq!(latest_kb[0]["plane"], "kb");

    run_json(&tmp, &["undo", &kb_rev, "--json"]);
    let after_undo_ls = run_json(&tmp, &["kb", "ls", "--json"]);
    assert!(
        !after_undo_ls
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["path"] == "scify/undo-sync-check.md"),
        "reverted KB note must immediately disappear from `bn kb ls`"
    );
    let after_undo_search = run_json(&tmp, &["kb", "search", "UniqueUndoKeyword", "--json"]);
    assert!(after_undo_search.as_array().unwrap().is_empty());

    // 3. `bn kb rm <src>` deletes managed file & keeps doctor clean; `--keep-file` preserves it
    let scratch = TempDir::new().unwrap();
    let f1 = scratch.path().join("alpha-report.txt");
    let f2 = scratch.path().join("beta-report.txt");
    fs::write(&f1, "alpha contents\n").unwrap();
    fs::write(&f2, "beta contents\n").unwrap();

    let s1 = run_json(&tmp, &["kb", "add", f1.to_str().unwrap(), "--json"]);
    let s1_path = s1["source"]["path"].as_str().unwrap().to_string();
    let s1_file = tmp
        .path()
        .join("kb")
        .join(s1["source"]["file"].as_str().unwrap());
    assert!(s1_file.is_file());

    run_json(&tmp, &["kb", "rm", &s1_path, "--json"]);
    assert!(!s1_file.exists(), "`bn kb rm` should remove unshared managed file");
    let doc_ok = run_json(&tmp, &["doctor", "--json"]);
    assert!(doc_ok["kb_problems"].as_array().unwrap().is_empty());

    let s2 = run_json(&tmp, &["kb", "add", f2.to_str().unwrap(), "--json"]);
    let s2_path = s2["source"]["path"].as_str().unwrap().to_string();
    let s2_file = tmp
        .path()
        .join("kb")
        .join(s2["source"]["file"].as_str().unwrap());
    assert!(s2_file.is_file());

    run_json(&tmp, &["kb", "rm", &s2_path, "--keep-file", "--json"]);
    assert!(
        s2_file.is_file(),
        "`bn kb rm --keep-file` must preserve managed file on disk"
    );
}

#[test]
fn cli_polish_type_validation_attach_tree_now_and_kb_note_updates() {
    let tmp = TempDir::new().unwrap();
    run_json(&tmp, &["demo", "--json"]);

    // 1. Unknown --type rejected in `bn ls` and `bn board`
    bn_cmd(&tmp)
        .args(["ls", "--type", "nonexistent", "--json"])
        .assert()
        .failure();
    bn_cmd(&tmp)
        .args(["board", "--type", "nonexistent", "--json"])
        .assert()
        .failure();

    // 2. `bn attach` missing relative path returns NotFound (not https://docs/typo.pdf)
    let t = run_json(&tmp, &["add", "Attach target", "--json"]);
    let tid = t["item"]["id"].as_str().unwrap().to_string();
    bn_cmd(&tmp)
        .args(["attach", &tid, "docs/typo.pdf", "--json"])
        .assert()
        .failure();

    // 3. `bn now --json` reports `undated_count` even when `--all` is omitted
    let now = run_json(&tmp, &["now", "--json"]);
    assert!(now["undated"].as_array().unwrap().is_empty());
    assert!(
        now["undated_count"].as_u64().unwrap() >= 1,
        "expected undated_count >= 1 in demo notebook: {now}"
    );

    // 4. `bn tree <leaf> --json` returns the leaf node (not `[]`)
    let leaf_tree = run_json(&tmp, &["tree", &tid, "--json"]);
    let arr = leaf_tree.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], tid);
    assert_eq!(arr[0]["depth"], 0);

    // 5. `bn kb note sub/plan -s scify` prepends scope, updates metadata on existing, rejects --body overwrite
    let created = run_json(
        &tmp,
        &[
            "kb",
            "note",
            "sub/plan",
            "-s",
            "scify",
            "--body",
            "# Sub Plan\n\nKeep me.\n",
            "--json",
        ],
    );
    assert_eq!(created["created"], true);
    assert_eq!(created["doc"]["path"], "scify/sub/plan.md");

    let updated = run_json(
        &tmp,
        &[
            "kb",
            "note",
            "scify/sub/plan",
            "--status",
            "active",
            "--kind",
            "plan",
            "--tag",
            "v2",
            "--json",
        ],
    );
    assert_eq!(updated["created"], false);
    assert_eq!(updated["doc"]["status"], "active");
    assert_eq!(updated["doc"]["kind"], "plan");
    assert!(
        updated["doc"]["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "v2")
    );

    // Passing --body on existing note fails instead of dropping/overwriting prose
    bn_cmd(&tmp)
        .args([
            "kb",
            "note",
            "scify/sub/plan",
            "--body",
            "# Clobber\n",
            "--json",
        ])
        .assert()
        .failure();
    let check_body = run_json(&tmp, &["kb", "show", "scify/sub/plan.md", "--json"]);
    assert!(check_body["entry"]["body"].as_str().unwrap().contains("Keep me."));

    // 6. `bn kb search -n 0` returns all matches (unlimited, never 0)
    let all_hits = run_json(&tmp, &["kb", "search", "sensor", "-n", "0", "--json"]);
    assert!(!all_hits.as_array().unwrap().is_empty());

    // 7. `bn kb ls --sources --notes` produces a clean clap conflict error
    bn_cmd(&tmp)
        .args(["kb", "ls", "--sources", "--notes"])
        .assert()
        .code(2);

    // 8. `bn done` on repeating item hitting `until` prints `Done`, NOT `(advanced)`
    let rep = run_json(
        &tmp,
        &[
            "add",
            "Final occurrence task",
            "--due",
            "2027-01-10",
            "--repeat",
            "every day until 2027-01-10",
            "--json",
        ],
    );
    let rep_id = rep["item"]["id"].as_str().unwrap().to_string();
    let done_stdout = String::from_utf8(
        bn_cmd(&tmp)
            .args(["done", &rep_id])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    assert!(
        !done_stdout.contains("advanced"),
        "repeating task at `until` should not say `(advanced)`: {done_stdout}"
    );

    // 9. `bn set --help` documents all supported fields and operators
    let set_help = String::from_utf8(
        bn_cmd(&tmp)
            .args(["set", "--help"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    for needle in ["due+=OFFSET", "when+=OFFSET", "blocked_by", "x.<key>=VALUE", "--expect"] {
        assert!(set_help.contains(needle), "set --help missing `{needle}`");
    }

    // 10. `bn history --ids` shows full 40-char commit SHA
    let hist_ids = String::from_utf8(
        bn_cmd(&tmp)
            .args(["history", "-n", "1", "--ids"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    let first_tok = hist_ids.split_whitespace().next().unwrap_or("");
    assert_eq!(first_tok.len(), 40, "expected 40-char full SHA with --ids, got `{first_tok}`");
}
