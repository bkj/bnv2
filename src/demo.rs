//! Realistic demo notebook generator (`bn demo`).
//!
//! Creates a complete Two-Plane sample notebook populated with:
//! - Plane 1: Areas (Research, Biz Dev, Back Office), Projects, Milestones, Meetings,
//!   Repeating tasks, `blocked_by` dependencies, Focus items, Calendar events, Notes,
//!   and tasks linked directly to Plane 2 KB scopes/docs.
//! - Plane 2: Scopes (`scify`, `scify/legibility`, `bizdev/harbor`), active work documents
//!   (`planned`, `active`, `pending`), evergreen notes, and sources (arXiv papers with
//!   synthetic extracted full text, a web article, and an X/Twitter post) connected by
//!   `[[wikilinks]]`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use chrono::{Duration, Local};

use crate::bridge::Bridge;
use crate::error::Result;
use crate::kb::fetch::FetchedSource;
use crate::kb::model::{DocStatus, ReadingStatus, SourceKind};
use crate::kb::vault::SourceMetaPatch;
use crate::tasks::history::FileContent;
use crate::tasks::model::{Priority, State};
use crate::tasks::notebook::AddParams;

/// Marker file written in demo notebook roots so `bn demo --force` only overwrites demo homes.
pub const DEMO_MARKER: &str = ".bn-demo";

fn sv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

/// Populate a fresh demo notebook at `home` (fails if `home` already contains a notebook).
pub fn create_demo(home: impl AsRef<Path>, actor: Option<String>) -> Result<Bridge> {
    let mut bridge = Bridge::create(home.as_ref(), actor)?;
    write_demo_marker(&bridge)?;
    let today = Local::now().date_naive();
    let fmt = |offset: i64| (today + Duration::days(offset)).format("%Y-%m-%d").to_string();

    // =========================================================================
    // Plane 2: Knowledge Base (Sources first so notes link exact generated slugs)
    // =========================================================================

    let ortiz = bridge.vault_mut().add_source_from_fetched(
        FetchedSource {
            kind: SourceKind::Paper,
            source: "2503.14159".into(),
            title: "Legible Sensor Placement via Regularized Submodular Maximization".into(),
            authors: vec!["Ortiz, Maya".into(), "Chen, David".into()],
            year: Some(2025),
            venue: Some("ICML 2025".into()),
            url: Some("https://arxiv.org/abs/2503.14159".into()),
            arxiv: Some("2503.14159".into()),
            extracted_text: Some(
                "Abstract: We study submodular sensor placement under human interpretability constraints.\n\
                 By introducing a spatial contiguity regularizer into the monotone submodular objective,\n\
                 we retain a (1 - 1/e - eps) approximation guarantee via lazy CELF greedy selection.\n\
                 Experiments on coastal monitoring grids show 38% faster operator comprehension."
                    .into(),
            ),
            ..FetchedSource::default()
        },
        &sv(&["scify/legibility", "ml/submodular"]),
        &sv(&["key-paper"]),
        None,
        false,
    )?;
    bridge.vault_mut().update_source_meta(
        &ortiz.source.path,
        SourceMetaPatch {
            reading_status: Some(ReadingStatus::Read),
            ..SourceMetaPatch::default()
        },
    )?;

    let kessler = bridge.vault_mut().add_source_from_fetched(
        FetchedSource {
            kind: SourceKind::Paper,
            source: "2411.08821".into(),
            title: "Human Priors and Operator Trust in Sparse Spatial Monitoring".into(),
            authors: vec!["Kessler, Hannah".into(), "Patel, Rohan".into()],
            year: Some(2024),
            venue: Some("NeurIPS 2024".into()),
            url: Some("https://arxiv.org/abs/2411.08821".into()),
            arxiv: Some("2411.08821".into()),
            extracted_text: Some(
                "Abstract: Empirical study of 48 domain operators evaluating sparse sensor layouts.\n\
                 Operators strongly favor clustered corridors over scattered optimal points and\n\
                 show better calibration when explanations reference contiguous regions."
                    .into(),
            ),
            ..FetchedSource::default()
        },
        &sv(&["scify/legibility"]),
        &sv(&["human-factors"]),
        None,
        false,
    )?;
    bridge.vault_mut().update_source_meta(
        &kessler.source.path,
        SourceMetaPatch {
            reading_status: Some(ReadingStatus::Reading),
            ..SourceMetaPatch::default()
        },
    )?;

    let lin = bridge.vault_mut().add_source_from_fetched(
        FetchedSource {
            kind: SourceKind::Web,
            source: "https://example.org/blog/eval-driven-research".into(),
            title: "Field Notes on Eval-Driven Research Loops".into(),
            authors: vec!["Lin, Victor".into()],
            year: Some(2025),
            url: Some("https://example.org/blog/eval-driven-research".into()),
            extracted_text: Some(
                "Tight eval harnesses turn vague research intuition into fast weekly iteration.\n\
                 Keep the eval script small enough to run in under 90 seconds on a laptop."
                    .into(),
            ),
            ..FetchedSource::default()
        },
        &sv(&["scify/legibility"]),
        &sv(&["evals"]),
        None,
        false,
    )?;

    // Unfiled unread tweet so the Unread lens has an unfiled source ready to triage.
    let _tweet = bridge.vault_mut().add_source_from_fetched(
        FetchedSource {
            kind: SourceKind::Tweet,
            source: "https://x.com/researcher/status/1900000000000000001".into(),
            title: "Thread on fast lazy-greedy implementations in Rust".into(),
            authors: vec!["@ml_systems".into()],
            year: Some(2025),
            url: Some("https://x.com/researcher/status/1900000000000000001".into()),
            extracted_text: Some(
                "Binary heap + marginal gain caching cuts submodular optimization wall time by 5x."
                    .into(),
            ),
            ..FetchedSource::default()
        },
        &[],
        &sv(&["rust"]),
        None,
        false,
    )?;

    // Local archived file source so both `file` kind and `archived` reading status are demonstrated.
    let spec_file = bridge.vault_mut().add_source_from_fetched(
        FetchedSource {
            kind: SourceKind::File,
            source: "harbor-telemetry-schema.txt".into(),
            title: "Harbor Warehouse Telemetry Schema Spec".into(),
            authors: vec!["Harbor Infra".into()],
            year: Some(2025),
            raw_bytes: Some(
                b"Warehouse Telemetry Feed v2\nfields: timestamp, site_id, sku_velocity, dock_queue\n"
                    .to_vec(),
            ),
            raw_ext: Some("txt".into()),
            extracted_text: Some(
                "Warehouse Telemetry Feed v2: daily CSV + webhook schema covering 3 coastal depots."
                    .into(),
            ),
            ..FetchedSource::default()
        },
        &sv(&["bizdev/harbor"]),
        &sv(&["spec"]),
        None,
        false,
    )?;
    bridge.vault_mut().update_source_meta(
        &spec_file.source.path,
        SourceMetaPatch {
            reading_status: Some(ReadingStatus::Archived),
            ..SourceMetaPatch::default()
        },
    )?;

    let ortiz_slug = &ortiz.source.slug;
    let kessler_slug = &kessler.source.slug;
    let lin_slug = &lin.source.slug;

    // --- Scope: scify & scify/legibility ---
    bridge.vault_mut().create_note(
        "scify/index.md",
        None,
        Some(DocStatus::Active),
        Some("project"),
        Some("~/code/scify"),
        &[],
        &sv(&["research"]),
        Some(
            "# Scify Research Program\n\n\
             Building interpretable, verifiable sensor-placement and decision systems.\n\n\
             ## Active Threads\n\n\
             - [[scify/legibility/index|Legibility & Submodular Placement]] — main focus this quarter.\n\
             - [[scify/legibility/greedy-experiment|Greedy vs Lazy Sensor Placement Experiment]]\n",
        ),
    )?;

    bridge.vault_mut().create_note(
        "scify/legibility/index.md",
        None,
        Some(DocStatus::Active),
        Some("thread"),
        Some("~/code/scify-legibility"),
        &[],
        &sv(&["submodular", "interpretability"]),
        Some(&format!(
            "# Legibility Thread\n\n\
             **Core question:** Can we pick sensor layouts that stay near-optimal under submodular\n\
             objectives while remaining human-legible to field operators?\n\n\
             ## Key Literature\n\n\
             - [[{ortiz_slug}|Ortiz & Chen (2025)]] establishes the 1-1/e bound.\n\
             - [[{kessler_slug}|Kessler et al. (2024)]] measures operator trust under sparsity.\n\
             - [[{lin_slug}|Eval-driven research loop notes]]\n\n\
             ## Current Work\n\n\
             - [[scify/legibility/greedy-experiment]] — running 50-seed ablation.\n\
             - [[scify/legibility/eval-harness]] — planned human-eval scoring rubric.\n"
        )),
    )?;

    bridge.vault_mut().create_note(
        "scify/legibility/greedy-experiment.md",
        None,
        Some(DocStatus::Active),
        Some("experiment"),
        Some("~/code/scify-legibility"),
        &[],
        &sv(&["ml", "ablation"]),
        Some(&format!(
            "# Greedy vs Lazy Sensor Placement\n\n\
             ## Setup\n\n\
             Compare standard greedy, lazy CELF, and entropy-regularized greedy on the 64-node\n\
             synthetic coastal grid from [[{ortiz_slug}]].\n\n\
             ## Observations so far\n\n\
             - Lazy CELF gives a **4.2x speedup** with identical objective values.\n\
             - Adding a spatial contiguity penalty (`lambda = 0.15`) cuts operator explanation time\n\
               by ~35% while losing only 2.1% mutual information.\n\n\
             ## Open Questions\n\n\
             - Does the contiguity penalty hold up when sensor noise is non-isotropic?\n\
             - Need to check against [[{kessler_slug}]] calibration metrics.\n"
        )),
    )?;

    bridge.vault_mut().create_note(
        "scify/legibility/eval-harness.md",
        None,
        Some(DocStatus::Todo),
        Some("plan"),
        Some("~/code/scify-legibility"),
        &[],
        &sv(&["evals"]),
        Some(&format!(
            "# Human Legibility Eval Harness\n\n\
             Design a lightweight 15-minute operator quiz comparing raw optimal placements\n\
             against regularized placements from [[scify/legibility/greedy-experiment]].\n\n\
             - [ ] Sample 12 representative grids\n\
             - [ ] Record time-to-first-diagnosis and confidence calibration\n\
             - [ ] Compare against baseline in [[{kessler_slug}]]\n"
        )),
    )?;

    bridge.vault_mut().create_note(
        "scify/legibility/synthesis-notes.md",
        None,
        None,
        None,
        None,
        &[],
        &sv(&["synthesis"]),
        Some(&format!(
            "# Notes on Spatial Priors\n\n\
             Evergreen synthesis note (no status — just accumulated understanding).\n\n\
             Key insight across [[{ortiz_slug}]] and [[{kessler_slug}]]:\n\
             operators rarely inspect raw covariance matrices; they reason in *corridors* and *clusters*.\n\
             Penalizing disconnected sensor islands aligns optimization geometry with human mental models.\n"
        )),
    )?;

    bridge.vault_mut().create_note(
        "scify/legibility/coastal-dataset-prep.md",
        None,
        Some(DocStatus::Done),
        Some("experiment"),
        Some("~/code/scify-legibility"),
        &[],
        &sv(&["dataset"]),
        Some(
            "# 64-Node Coastal Benchmark Dataset\n\n\
             Completed preprocessing and checksum verification for the 64-node coastal sensor grid.\n\
             Used as the shared input to [[scify/legibility/greedy-experiment]].\n",
        ),
    )?;

    bridge.vault_mut().create_note(
        "scify/graph-neural-baseline.md",
        None,
        Some(DocStatus::Archived),
        Some("thread"),
        None,
        &[],
        &sv(&["gnn"]),
        Some(
            "# Graph Neural Placement Baseline\n\n\
             Archived for now — submodular lazy greedy is far more legible and hits 98% of oracle.\n\
             Revisit only if non-monotone objectives become necessary.\n",
        ),
    )?;

    // --- Scope: bizdev/harbor ---
    bridge.vault_mut().create_note(
        "bizdev/harbor/pilot-brief.md",
        None,
        Some(DocStatus::Waiting),
        Some("brief"),
        None,
        &[],
        &sv(&["pilot", "enterprise"]),
        Some(
            "# Harbor Logistics Pilot Brief\n\n\
             Waiting on security questionnaire sign-off from Harbor's infra lead.\n\n\
             ## Scope of 6-Week Pilot\n\n\
             - 3 warehouse telemetry feeds ingested daily\n\
             - Weekly executive forecast readout\n\
             - Success criterion: < 8% MAPE on 14-day demand spikes\n",
        ),
    )?;

    // =========================================================================
    // Plane 1: Execution Tree (Areas, Projects, Tasks, Events, Repeats, Links)
    // =========================================================================

    // Area 1: Research
    let research = bridge.notebook().add(AddParams {
        title: "Research".into(),
        item_type: Some("area".into()),
        color: Some("blue".into()),
        ..AddParams::default()
    })?;

    let scify_proj = bridge.notebook().add(AddParams {
        title: "Scify".into(),
        item_type: Some("project".into()),
        parent: Some(research.id.clone()),
        kb_ref: Some("scify".into()),
        description: Some(
            "Core research program — interpretable sensor placement & legibility.".into(),
        ),
        ..AddParams::default()
    })?;

    let focus_thread = bridge.notebook().add(AddParams {
        title: "Focus on legibility thread".into(),
        item_type: Some("task".into()),
        parent: Some(scify_proj.id.clone()),
        state: Some(State::Active),
        status: Some("active".into()),
        priority: Some(Priority::High),
        focus: Some(true),
        due: Some(fmt(2)),
        tags: vec!["deep-work".into()],
        kb_ref: Some("scify/legibility/index.md".into()),
        description: Some(
            "Block morning hours for greedy ablation runs and Kessler paper notes.".into(),
        ),
        ..AddParams::default()
    })?;
    bridge.notebook().add_note(
        &focus_thread.id,
        "Initial CELF implementation matches naive greedy to 1e-9.",
    )?;

    let baseline_task = bridge.notebook().add(AddParams {
        title: "Run 50-seed non-isotropic noise ablation".into(),
        item_type: Some("task".into()),
        parent: Some(scify_proj.id.clone()),
        priority: Some(Priority::High),
        due: Some(fmt(1)),
        tags: vec!["ml".into()],
        kb_ref: Some("scify/legibility/greedy-experiment.md".into()),
        ..AddParams::default()
    })?;

    bridge.notebook().add(AddParams {
        title: "Draft human legibility quiz rubric".into(),
        item_type: Some("task".into()),
        parent: Some(scify_proj.id.clone()),
        due: Some(fmt(5)),
        blocked_by: vec![baseline_task.id.clone()],
        tags: vec!["evals".into()],
        kb_ref: Some("scify/legibility/eval-harness.md".into()),
        ..AddParams::default()
    })?;

    bridge.notebook().add(AddParams {
        title: "Finish reading Kessler et al. (2024)".into(),
        item_type: Some("task".into()),
        parent: Some(scify_proj.id.clone()),
        due: Some(fmt(0)),
        tags: vec!["reading".into()],
        kb_ref: Some(kessler.source.path.clone()),
        ..AddParams::default()
    })?;

    bridge.notebook().add(AddParams {
        title: "ICML workshop abstract deadline".into(),
        item_type: Some("milestone".into()),
        parent: Some(scify_proj.id.clone()),
        due: Some(fmt(14)),
        kb_ref: Some("scify/index.md".into()),
        ..AddParams::default()
    })?;

    // Area 2: Biz Dev
    let bizdev = bridge.notebook().add(AddParams {
        title: "Biz Dev".into(),
        item_type: Some("area".into()),
        color: Some("green".into()),
        ..AddParams::default()
    })?;

    let harbor = bridge.notebook().add(AddParams {
        title: "Harbor Logistics Pilot".into(),
        item_type: Some("project".into()),
        parent: Some(bizdev.id.clone()),
        kb_ref: Some("bizdev/harbor/pilot-brief.md".into()),
        ..AddParams::default()
    })?;

    bridge.notebook().add(AddParams {
        title: "Follow up on Harbor security questionnaire".into(),
        item_type: Some("task".into()),
        parent: Some(harbor.id.clone()),
        status: Some("waiting".into()),
        due: Some(fmt(0)),
        focus: Some(true),
        kb_ref: Some("bizdev/harbor/pilot-brief.md".into()),
        ..AddParams::default()
    })?;

    bridge.notebook().add(AddParams {
        title: "Pilot kickoff call with Harbor infra team".into(),
        item_type: Some("event".into()),
        parent: Some(harbor.id.clone()),
        start: Some(format!("{} 14:00", fmt(3))),
        end: Some(format!("{} 15:00", fmt(3))),
        kb_ref: Some("bizdev/harbor/pilot-brief.md".into()),
        ..AddParams::default()
    })?;

    // Area 3: Back Office
    let ops = bridge.notebook().add(AddParams {
        title: "Back Office".into(),
        item_type: Some("area".into()),
        color: Some("amber".into()),
        ..AddParams::default()
    })?;

    bridge.notebook().add(AddParams {
        title: "Review quarterly cloud invoice".into(),
        item_type: Some("task".into()),
        parent: Some(ops.id.clone()),
        due: Some(fmt(-1)), // Intentionally overdue so Overdue bucket shines!
        priority: Some(Priority::High),
        tags: vec!["finance".into()],
        ..AddParams::default()
    })?;

    bridge.notebook().add(AddParams {
        title: "Weekly payroll & cashflow check".into(),
        item_type: Some("task".into()),
        parent: Some(ops.id.clone()),
        due: Some(fmt(4)),
        repeat: Some("every week".into()),
        tags: vec!["ops".into()],
        ..AddParams::default()
    })?;

    bridge.notebook().add(AddParams {
        title: "Renew domain certificates".into(),
        item_type: Some("task".into()),
        parent: Some(ops.id.clone()),
        due: Some(fmt(10)),
        tags: vec!["infra".into()],
        ..AddParams::default()
    })?;

    // Low-priority undated task so both `↓` priority and the `No date` bucket are shown.
    bridge.notebook().add(AddParams {
        title: "Clean up old S3 scratch buckets".into(),
        item_type: Some("task".into()),
        parent: Some(ops.id.clone()),
        priority: Some(Priority::Low),
        tags: vec!["ops".into()],
        ..AddParams::default()
    })?;

    // Subtask under a task to demonstrate organic task -> subtask nesting.
    bridge.notebook().add(AddParams {
        title: "Export variance plots for appendix".into(),
        item_type: Some("task".into()),
        parent: Some(baseline_task.id.clone()),
        due: Some(fmt(2)),
        kb_ref: Some("scify/legibility/greedy-experiment.md".into()),
        ..AddParams::default()
    })?;

    // One completed task so `✓` done, show-closed toggle, & progress bars are demonstrable.
    let done_task = bridge.notebook().add(AddParams {
        title: "Set up 64-node coastal benchmark dataset".into(),
        item_type: Some("task".into()),
        parent: Some(scify_proj.id.clone()),
        kb_ref: Some("scify/legibility/coastal-dataset-prep.md".into()),
        ..AddParams::default()
    })?;
    bridge.notebook().finish(
        &done_task.id,
        Some("Verified checksums on all 64 nodes."),
        None,
        false,
    )?;

    // One dropped task so `×` dropped is demonstrable with `bn tree -a` / TUI `a`.
    let dropped_task = bridge.notebook().add(AddParams {
        title: "Explore legacy SOAP telemetry connector".into(),
        item_type: Some("task".into()),
        parent: Some(harbor.id.clone()),
        kb_ref: Some("bizdev/harbor/pilot-brief.md".into()),
        ..AddParams::default()
    })?;
    bridge.notebook().finish(
        &dropped_task.id,
        Some("Superseded by REST webhook feed."),
        None,
        true,
    )?;

    Ok(bridge)
}

fn write_demo_marker(bridge: &Bridge) -> Result<()> {
    let home = bridge.notebook().home();
    let gitignore_path = home.join(".gitignore");
    let existing = fs::read_to_string(&gitignore_path).unwrap_or_default();
    if !existing.lines().any(|l| l.trim() == DEMO_MARKER) {
        let mut updated = existing;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(DEMO_MARKER);
        updated.push('\n');
        fs::write(&gitignore_path, updated.as_bytes())?;
        let mut files = BTreeMap::new();
        files.insert(".gitignore".to_string(), FileContent::Path(gitignore_path));
        bridge.notebook().history().commit(
            "Marked demo notebook",
            bridge.notebook().actor(),
            "init",
            "tasks",
            None,
            &files,
        )?;
    }
    fs::write(home.join(DEMO_MARKER), b"bn-demo\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kb::model::KbEntry;
    use crate::kb::vault::KbFilter;
    use std::collections::HashSet;
    use tempfile::TempDir;

    #[test]
    fn demo_creates_healthy_two_plane_notebook() {
        let tmp = TempDir::new().unwrap();
        let mut bridge = create_demo(tmp.path(), Some("demo".into())).unwrap();

        let snap = bridge.notebook().snapshot().unwrap();
        assert!(snap.items().len() >= 17);
        let agenda = snap.agenda();
        assert!(!agenda.focus.is_empty());
        assert!(!agenda.overdue.is_empty());
        assert!(!agenda.undated.is_empty());

        // Verify all 5 default types, all 5 states, all 3 priorities, blocked, focus, and repeat.
        let types: HashSet<&str> = snap.items().iter().map(|i| i.item_type.as_str()).collect();
        for expected in ["area", "project", "milestone", "task", "event"] {
            assert!(types.contains(expected), "demo missing type `{expected}`");
        }
        let states: HashSet<State> = snap.items().iter().map(|i| snap.state(i)).collect();
        for expected in State::ALL {
            assert!(states.contains(&expected), "demo missing state `{expected}`");
        }
        let prios: HashSet<Priority> = snap.items().iter().map(|i| i.priority).collect();
        for expected in Priority::ALL {
            assert!(prios.contains(&expected), "demo missing priority `{expected:?}`");
        }
        assert!(snap.items().iter().any(|i| snap.is_blocked(i)));
        assert!(snap.items().iter().any(|i| i.repeat.is_some()));

        // Verify all KB doc statuses (+ plain note), source kinds, and reading statuses.
        let entries = bridge.vault_mut().list_entries(&KbFilter::default()).unwrap();
        let mut doc_statuses = HashSet::new();
        let mut has_plain_note = false;
        let mut src_kinds = HashSet::new();
        let mut read_statuses = HashSet::new();
        for e in &entries {
            match e {
                KbEntry::Doc(d) => match d.status {
                    Some(st) => {
                        doc_statuses.insert(st);
                    }
                    None => has_plain_note = true,
                },
                KbEntry::Source(s) => {
                    src_kinds.insert(s.kind);
                    read_statuses.insert(s.status);
                }
            }
        }
        assert!(has_plain_note, "demo missing plain note");
        for expected in DocStatus::ALL {
            assert!(doc_statuses.contains(&expected), "demo missing doc status `{expected}`");
        }
        for expected in [SourceKind::Paper, SourceKind::Web, SourceKind::Tweet, SourceKind::File] {
            assert!(src_kinds.contains(&expected), "demo missing source kind `{expected}`");
        }
        for expected in ReadingStatus::ALL {
            assert!(read_statuses.contains(&expected), "demo missing reading status `{expected}`");
        }

        let scopes = bridge.vault_mut().scopes().unwrap();
        assert!(scopes.iter().any(|s| s.scope == "scify/legibility"));
        assert!(scopes.iter().any(|s| s.scope == "bizdev/harbor"));

        let ctx = bridge.context("scify/legibility").unwrap();
        assert!(!ctx.sources.is_empty());
        assert!(!ctx.tasks.is_empty());

        let report = bridge.doctor().unwrap();
        assert!(
            report.is_clean(),
            "demo notebook should pass doctor cleanly: {report:?}"
        );
        assert!(
            tmp.path().join(DEMO_MARKER).is_file(),
            "demo notebook should contain {DEMO_MARKER} marker"
        );
        assert!(
            bridge.notebook().history().pending().unwrap().is_empty(),
            "demo notebook git working tree should be completely clean"
        );
    }
}
