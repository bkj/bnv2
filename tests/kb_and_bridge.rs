//! End-to-end integration tests for Plane 2 (`bn::kb::*`) and Cross-Plane Bridge (`bn::bridge::*`).

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use tempfile::TempDir;

use bn::bridge::{Bridge, ContextBundle};
use bn::kb::fetch::{self, HttpClient, HttpReply, Identified};
use bn::kb::model::{DocStatus, KbEntry, SourceKind};
use bn::kb::vault::{KbFilter, Vault};
use bn::tasks::notebook::AddParams;

#[derive(Default)]
struct MockHttpClient {
    replies: HashMap<String, Result<HttpReply, String>>,
}

impl MockHttpClient {
    fn with_reply(
        mut self,
        url: impl Into<String>,
        content_type: impl Into<String>,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        let u = url.into();
        self.replies.insert(
            u.clone(),
            Ok(HttpReply {
                url: u,
                content_type: content_type.into(),
                body: body.into(),
            }),
        );
        self
    }

    fn with_error(mut self, url: impl Into<String>, err: impl Into<String>) -> Self {
        self.replies.insert(url.into(), Err(err.into()));
        self
    }
}

impl HttpClient for MockHttpClient {
    fn get(&self, url: &str, _accept: &str) -> Result<HttpReply, String> {
        self.replies
            .get(url)
            .cloned()
            .unwrap_or_else(|| Err(format!("unmocked URL: {url}")))
    }
}

#[test]
fn source_ingestion_mock_http_dedup_abstract_fallback_and_utf8_identify_safety() {
    let tmp = TempDir::new().unwrap();
    let mut vault = Vault::create(tmp.path(), "tester").unwrap();

    // 1. UTF-8 non-ASCII input safety in `fetch::identify` (multi-byte boundaries around 4/6/7 bytes)
    for sample in [
        "é",
        "αβγ",
        "日本語",
        "🚀✨",
        "über",
        "naïve notes",
    ] {
        // Must never panic on multi-byte char boundaries
        let _ = fetch::identify(sample);
    }
    assert_eq!(
        fetch::identify("https://example.org/日本語/記事").unwrap(),
        Identified::Web("https://example.org/%E6%97%A5%E6%9C%AC%E8%AA%9E/%E8%A8%98%E4%BA%8B".into())
    );
    assert!(matches!(
        fetch::identify("10.1000/über-ñoño").unwrap(),
        Identified::Doi(ref d, _) if d == "10.1000/über-ñoño"
    ));
    assert_eq!(
        fetch::identify("./résumé-2026.pdf").unwrap(),
        Identified::LocalFile(PathBuf::from("./résumé-2026.pdf"))
    );

    // 2. Mock HTTP client: arXiv Atom XML + failing PDF download (exercises abstract fallback!) + Web HTML
    let arxiv_atom = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>http://arxiv.org/abs/2503.14159v1</id>
    <published>2025-03-18T17:00:00Z</published>
    <title>Legible Sensor Placement via Regularized Submodular Maximization</title>
    <summary>UniqueAbstractTokenCELF99 demonstrates spatial contiguity guarantees for submodular placement.</summary>
    <author><name>Maya Ortiz</name></author>
    <author><name>David Chen</name></author>
    <link title="pdf" href="https://arxiv.org/pdf/2503.14159v1.pdf" rel="related" type="application/pdf"/>
  </entry>
</feed>"#;

    let web_html = r#"<!DOCTYPE html>
<html>
  <head>
    <title>Eval-Driven Research Loops</title>
    <meta name="author" content="Victor Lin">
  </head>
  <body>
    <article>
      <h1>Eval-Driven Research Loops</h1>
      <p>UniqueWebTokenHarbor77 keeps iteration loops under ninety seconds on a laptop.</p>
    </article>
  </body>
</html>"#;

    let mock = MockHttpClient::default()
        .with_reply(
            "https://export.arxiv.org/api/query?id_list=2503.14159",
            "application/atom+xml; charset=utf-8",
            arxiv_atom.as_bytes().to_vec(),
        )
        .with_error(
            "https://arxiv.org/pdf/2503.14159v1.pdf",
            "HTTP 503 PDF temporarily unavailable",
        )
        .with_reply(
            "https://example.org/blog/eval-loops",
            "text/html; charset=utf-8",
            web_html.as_bytes().to_vec(),
        );

    // Add arXiv paper -> PDF fails, so extracted text falls back cleanly to Atom abstract!
    let arxiv_out = vault
        .add_source_input(
            "2503.14159",
            &mock,
            &["scify/legibility".into()],
            &["key-paper".into()],
            None,
            false,
            false,
        )
        .unwrap();
    assert!(!arxiv_out.deduplicated);
    assert_eq!(arxiv_out.source.kind, SourceKind::Paper);
    assert_eq!(
        arxiv_out.source.title,
        "Legible Sensor Placement via Regularized Submodular Maximization"
    );
    assert_eq!(arxiv_out.source.year, Some(2025));
    assert!(
        arxiv_out.warning.is_some(),
        "failed PDF fetch should surface a non-fatal warning"
    );
    let cached_abstract = vault
        .extracted_text(&arxiv_out.source.slug)
        .expect("abstract fallback should populate .cache/text/<slug>.md");
    assert!(cached_abstract.contains("UniqueAbstractTokenCELF99"));

    // Add personal reading notes to the source, then re-add the same arXiv URL to test lossless dedup
    vault
        .update_entry_body(
            &arxiv_out.source.path,
            "## Personal Reading Notes\n\nTheorem 3.1 proves tight 1 - 1/e bound.\n",
        )
        .unwrap();

    let dedup_out = vault
        .add_source_input(
            "https://arxiv.org/abs/2503.14159",
            &mock,
            &["ml/submodular".into()],
            &["must-read".into()],
            None,
            false,
            false,
        )
        .unwrap();
    assert!(dedup_out.deduplicated);
    assert_eq!(dedup_out.source.path, arxiv_out.source.path);
    assert!(
        dedup_out
            .source
            .topics
            .contains(&"scify/legibility".to_string())
    );
    assert!(
        dedup_out
            .source
            .topics
            .contains(&"ml/submodular".to_string())
    );
    assert!(dedup_out.source.tags.contains(&"key-paper".to_string()));
    assert!(dedup_out.source.tags.contains(&"must-read".to_string()));
    assert!(
        dedup_out.source.body.contains("Theorem 3.1 proves tight"),
        "user prose must be preserved byte-for-byte on deduplication"
    );

    // Add web HTML article via mock client
    let web_out = vault
        .add_source_input(
            "https://example.org/blog/eval-loops",
            &mock,
            &["scify/legibility".into()],
            &["evals".into()],
            None,
            false,
            false,
        )
        .unwrap();
    assert!(!web_out.deduplicated);
    assert_eq!(web_out.source.kind, SourceKind::Web);
    assert_eq!(web_out.source.title, "Eval-Driven Research Loops");
    assert!(
        vault
            .extracted_text(&web_out.source.slug)
            .unwrap_or_default()
            .contains("UniqueWebTokenHarbor77")
    );

    // Add local file source
    let ext_dir = TempDir::new().unwrap();
    let local_file = ext_dir.path().join("harbor-checklist.txt");
    fs::write(
        &local_file,
        "UniqueLocalFileToken42: warehouse telemetry ingestion checklist.\n",
    )
    .unwrap();

    let local_out = vault
        .add_source_input(
            local_file.to_str().unwrap(),
            &mock,
            &["bizdev/harbor".into()],
            &["ops".into()],
            Some("Harbor Telemetry Checklist"),
            false,
            false,
        )
        .unwrap();
    assert!(!local_out.deduplicated);
    assert_eq!(local_out.source.kind, SourceKind::File);
    assert_eq!(local_out.source.title, "Harbor Telemetry Checklist");
    assert!(
        vault
            .extracted_text(&local_out.source.slug)
            .unwrap_or_default()
            .contains("UniqueLocalFileToken42")
    );
}

#[test]
fn plain_notes_vs_active_work_docs_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let mut vault = Vault::create(tmp.path(), "tester").unwrap();

    // 1. Plain evergreen note (`status: None`)
    let plain = vault
        .create_note(
            "scify/spatial-priors.md",
            None,
            None,
            None,
            None,
            &[],
            &["evergreen".into()],
            Some("# Spatial Priors\n\nOperators reason in contiguous corridors.\n"),
        )
        .unwrap();
    assert_eq!(plain.status, None);
    assert_eq!(plain.scope, "scify");

    // 2. Active work doc cycling through `todo` -> `active` -> `waiting` -> `done` -> `archived` -> `none`
    //    (plus verifying backward-compatible legacy aliases: planned, pending, parked).
    let work_doc = vault
        .create_note(
            "scify/legibility/ablation-plan.md",
            None,
            Some(DocStatus::Todo),
            Some("experiment"),
            Some("~/code/scify"),
            &[],
            &["ml".into()],
            Some("# Ablation Plan\n\nRun 50 seeds across anisotropic noise levels.\n"),
        )
        .unwrap();
    assert_eq!(work_doc.status, Some(DocStatus::Todo));

    for (status_str, expected_enum, should_be_live) in [
        ("todo", DocStatus::Todo, true),
        ("planned", DocStatus::Todo, true),
        ("active", DocStatus::Active, true),
        ("waiting", DocStatus::Waiting, true),
        ("pending", DocStatus::Waiting, true),
        ("done", DocStatus::Done, false),
        ("archived", DocStatus::Archived, false),
        ("parked", DocStatus::Archived, false),
    ] {
        let updated = vault.set_status(&work_doc.path, status_str).unwrap();
        match updated {
            KbEntry::Doc(d) => {
                assert_eq!(d.status, Some(expected_enum));
                assert_eq!(d.status.unwrap().is_live(), should_be_live);
                assert!(d.body.contains("Run 50 seeds across anisotropic noise levels."));
            }
            other => panic!("expected Doc, got {other:?}"),
        }

        let live_docs = vault
            .list_entries(&KbFilter {
                active_only: true,
                ..KbFilter::default()
            })
            .unwrap();
        let in_active_list = live_docs.iter().any(|e| e.path() == work_doc.path);
        assert_eq!(
            in_active_list, should_be_live,
            "active_only mismatch for status {status_str}"
        );
        assert!(
            !live_docs.iter().any(|e| e.path() == plain.path),
            "plain evergreen note should never appear in active_only filter"
        );
    }

    // Clear status back to plain note (`status: None`) while preserving body losslessly
    let cleared = vault.set_status(&work_doc.path, "none").unwrap();
    match cleared {
        KbEntry::Doc(d) => {
            assert_eq!(d.status, None);
            assert!(d.body.contains("Run 50 seeds across anisotropic noise levels."));
        }
        other => panic!("expected Doc, got {other:?}"),
    }
}

#[test]
fn incremental_sync_fts5_full_text_toggle_and_wikilink_resolution() {
    let tmp = TempDir::new().unwrap();
    let mut vault = Vault::create(tmp.path(), "tester").unwrap();

    // Add a source whose extracted full text contains a unique token absent from personal notes
    let src = vault
        .add_source_from_fetched(
            fetch::FetchedSource {
                kind: SourceKind::Paper,
                source: "2503.14159".into(),
                title: "Submodular Grid Optimization".into(),
                authors: vec!["Ortiz, Maya".into()],
                year: Some(2025),
                arxiv: Some("2503.14159".into()),
                extracted_text: Some(
                    "ExtractedOnlyTokenLazyHeap55 speeds up marginal gain evaluation.".into(),
                ),
                ..fetch::FetchedSource::default()
            },
            &["scify/legibility".into()],
            &[],
            None,
            false,
        )
        .unwrap();
    vault
        .update_entry_body(
            &src.source.path,
            "PersonalNoteTokenCorridor22 summarizes operator trust.\n",
        )
        .unwrap();

    // FTS5 `include_full_text = true` vs `false`
    let hits_with_ft = vault
        .search("ExtractedOnlyTokenLazyHeap55", None, None, true, 10)
        .unwrap();
    assert_eq!(hits_with_ft.len(), 1);
    assert_eq!(hits_with_ft[0].path, src.source.path);
    assert!(hits_with_ft[0].matched_full_text);

    let hits_without_ft = vault
        .search("ExtractedOnlyTokenLazyHeap55", None, None, false, 10)
        .unwrap();
    assert!(
        hits_without_ft.is_empty(),
        "extracted full text must be excluded when include_full_text = false"
    );

    let personal_hits = vault
        .search("PersonalNoteTokenCorridor22", None, None, false, 10)
        .unwrap();
    assert_eq!(personal_hits.len(), 1);
    assert!(!personal_hits[0].matched_full_text);

    // Scope-index wikilinks (`[[scify/legibility]]`) and multi-word title wikilinks
    vault
        .create_note(
            "scify/legibility/index.md",
            None,
            Some(DocStatus::Active),
            Some("thread"),
            None,
            &[],
            &[],
            Some("# Legibility Thread Overview\n\nCore scope overview.\n"),
        )
        .unwrap();

    vault
        .create_note(
            "scify/legibility/noise-analysis.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Non Isotropic Sensor Noise\n\nDetailed covariance breakdown.\n"),
        )
        .unwrap();

    vault
        .create_note(
            "scify/quarterly-synthesis.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some(
                "# Quarterly Synthesis\n\n\
                 Connects [[scify/legibility]] with [[Non Isotropic Sensor Noise]].\n",
            ),
        )
        .unwrap();

    let outgoing = vault
        .outgoing_links("scify/quarterly-synthesis.md")
        .unwrap();
    assert_eq!(outgoing.len(), 2);
    let resolved_paths: Vec<Option<&str>> = outgoing
        .iter()
        .map(|(_, entry)| entry.as_ref().map(KbEntry::path))
        .collect();
    assert!(resolved_paths.contains(&Some("scify/legibility/index.md")));
    assert!(resolved_paths.contains(&Some("scify/legibility/noise-analysis.md")));

    let idx_backlinks = vault.backlinks("scify/legibility/index.md").unwrap();
    assert!(
        idx_backlinks
            .iter()
            .any(|e| e.path() == "scify/quarterly-synthesis.md")
    );
    let title_backlinks = vault
        .backlinks("scify/legibility/noise-analysis.md")
        .unwrap();
    assert!(
        title_backlinks
            .iter()
            .any(|e| e.path() == "scify/quarterly-synthesis.md")
    );
    assert!(
        vault.doctor().unwrap().is_empty(),
        "both scope-index and multi-word title wikilinks must pass doctor with zero broken links"
    );

    // Incremental `sync_index` picking up external edits & new files dropped directly on disk
    let noise_abs = vault.abs_path("scify/legibility/noise-analysis.md").unwrap();
    let mut raw_noise = fs::read_to_string(&noise_abs).unwrap();
    raw_noise.push_str("\nExternalDiskEditToken9001 added via vim outside bn.\n");
    fs::write(&noise_abs, raw_noise).unwrap();

    let external_new_abs = vault.kb_dir().join("scify/legibility/external-drop.md");
    fs::write(
        &external_new_abs,
        "# Dropped Note\n\nBrandNewExternalFileToken404.\n",
    )
    .unwrap();

    let changed = vault.sync_index().unwrap();
    assert!(changed >= 2, "expected >= 2 synced files, got {changed}");

    assert_eq!(
        vault
            .search("ExternalDiskEditToken9001", None, None, false, 10)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        vault
            .search("BrandNewExternalFileToken404", None, None, false, 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn bridge_spawn_tasks_move_kb_entry_context_briefing_and_doctor() {
    let tmp = TempDir::new().unwrap();
    let mut bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();

    // Populate KB scope `scify` and nested `scify/legibility`
    let ortiz = bridge
        .vault_mut()
        .add_source_from_fetched(
            fetch::FetchedSource {
                kind: SourceKind::Paper,
                source: "2503.14159".into(),
                title: "Legible Sensor Placement".into(),
                authors: vec!["Ortiz, Maya".into()],
                year: Some(2025),
                url: Some("https://arxiv.org/abs/2503.14159".into()),
                arxiv: Some("2503.14159".into()),
                extracted_text: Some("Lazy CELF greedy sensor optimization.".into()),
                ..fetch::FetchedSource::default()
            },
            &["scify/legibility".into()],
            &["key-paper".into()],
            None,
            false,
        )
        .unwrap();

    bridge
        .vault_mut()
        .create_note(
            "scify/legibility/index.md",
            None,
            Some(DocStatus::Active),
            Some("thread"),
            Some("~/code/scify-legibility"),
            &[],
            &[],
            Some(&format!(
                "# Legibility Thread\n\nBuilds on [[{}]] and tracks [[scify/legibility/ablation]].\n",
                ortiz.source.slug
            )),
        )
        .unwrap();

    bridge
        .vault_mut()
        .create_note(
            "scify/legibility/ablation.md",
            None,
            Some(DocStatus::Active),
            Some("experiment"),
            None,
            &[],
            &[],
            Some("# Greedy Ablation\n\nComparing 50 seeds on coastal grid.\n"),
        )
        .unwrap();

    bridge
        .vault_mut()
        .create_note(
            "scify/roadmap.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Scify Roadmap\n\nQ3 milestones.\n"),
        )
        .unwrap();

    // Populate Plane 1 hierarchy claiming `scify` and `scify/legibility`
    let research = bridge
        .notebook()
        .add(AddParams {
            title: "Research".into(),
            item_type: Some("area".into()),
            ..AddParams::default()
        })
        .unwrap();
    let scify_proj = bridge
        .notebook()
        .add(AddParams {
            title: "Scify".into(),
            item_type: Some("project".into()),
            parent: Some(research.id.clone()),
            kb_ref: Some("scify".into()),
            ..AddParams::default()
        })
        .unwrap();
    let legibility_ms = bridge
        .notebook()
        .add(AddParams {
            title: "Legibility Milestone".into(),
            item_type: Some("milestone".into()),
            parent: Some(scify_proj.id.clone()),
            kb_ref: Some("scify/legibility".into()),
            ..AddParams::default()
        })
        .unwrap();

    // 1. `Bridge::spawn_task` nearest-scope parent resolution
    let spawned_deep = bridge
        .spawn_task(
            "scify/legibility/ablation.md",
            "Run 50-seed noise sweep !high *",
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        spawned_deep.parent.as_deref(),
        Some(legibility_ms.id.as_str()),
        "deepest ancestor container claiming scify/legibility should win"
    );
    assert_eq!(
        spawned_deep.kb_ref.as_deref(),
        Some("scify/legibility/ablation.md")
    );
    assert!(spawned_deep.focus);

    let spawned_top_scope = bridge
        .spawn_task("scify/roadmap.md", "Review Q3 compute budget", None, None, None)
        .unwrap();
    assert_eq!(
        spawned_top_scope.parent.as_deref(),
        Some(scify_proj.id.as_str()),
        "scify/roadmap.md should walk up to Scify project claiming `scify`"
    );

    // 2. Live `Bridge::tasks_for_scope`
    let done_task = bridge
        .spawn_task(
            "scify/legibility/ablation.md",
            "Prepare coastal dataset",
            None,
            None,
            None,
        )
        .unwrap();
    bridge
        .notebook()
        .finish(&done_task.id, Some("Done"), None, false)
        .unwrap();

    let live_legibility_tasks = bridge.tasks_for_scope("scify/legibility", false).unwrap();
    assert!(
        live_legibility_tasks
            .iter()
            .any(|t| t.id == spawned_deep.id)
    );
    assert!(
        !live_legibility_tasks.iter().any(|t| t.id == done_task.id),
        "closed task must be excluded when include_closed = false"
    );
    let all_legibility_tasks = bridge.tasks_for_scope("scify/legibility", true).unwrap();
    assert!(all_legibility_tasks.iter().any(|t| t.id == done_task.id));

    // 3. `Bridge::move_kb_entry` rewrites BOTH KB `[[wikilinks]]` AND Plane 1 `Item.kb_ref`
    let (mv_report, updated_tasks) = bridge
        .move_kb_entry(
            "scify/legibility/ablation.md",
            "scify/legibility/celf-ablation.md",
        )
        .unwrap();
    assert_eq!(mv_report.old_path, "scify/legibility/ablation.md");
    assert_eq!(mv_report.new_path, "scify/legibility/celf-ablation.md");
    assert!(
        mv_report
            .updated_files
            .contains(&"scify/legibility/index.md".to_string()),
        "index.md wikilink should be rewritten: {:?}",
        mv_report.updated_files
    );

    let index_entry = bridge
        .vault_mut()
        .get_entry("scify/legibility/index.md")
        .unwrap();
    assert!(
        index_entry
            .body()
            .contains("[[scify/legibility/celf-ablation]]"),
        "updated body: {}",
        index_entry.body()
    );

    assert!(updated_tasks.contains(&spawned_deep.id));
    assert_eq!(
        bridge
            .notebook()
            .get(&spawned_deep.id)
            .unwrap()
            .kb_ref
            .as_deref(),
        Some("scify/legibility/celf-ablation.md")
    );

    // 4. `Bridge::context` JSON + Markdown briefing
    let ctx = bridge.context("scify/legibility").unwrap();
    assert_eq!(ctx.scope, "scify/legibility");
    assert_eq!(ctx.repo.as_deref(), Some("~/code/scify-legibility"));
    assert!(ctx.overview.is_some());
    assert!(
        ctx.active_docs
            .iter()
            .any(|d| d.path == "scify/legibility/celf-ablation.md")
    );
    assert!(ctx.sources.iter().any(|s| s.source.slug == ortiz.source.slug));
    assert!(ctx.tasks.iter().any(|t| t.id == spawned_deep.id));

    let ctx_json = serde_json::to_string(&ctx).unwrap();
    let roundtrip: ContextBundle = serde_json::from_str(&ctx_json).unwrap();
    assert_eq!(roundtrip.scope, "scify/legibility");

    let md = ctx.to_markdown();
    assert!(md.contains("# Scope: `scify/legibility`"));
    assert!(md.contains("## Scope Overview"));
    assert!(md.contains("## Active Work Docs"));
    assert!(md.contains("## Live Tasks (Plane 1)"));
    assert!(md.contains("## Sources"));

    // Healthy state passes `Bridge::doctor` cleanly
    assert!(bridge.doctor().unwrap().is_clean());

    // 5. `Bridge::doctor` catches stale `kb_ref`, broken `[[wikilinks]]`, and orphan source files
    let stale_task = bridge
        .notebook()
        .add(AddParams {
            title: "Task pointing at deleted doc".into(),
            kb_ref: Some("scify/nonexistent-ghost.md".into()),
            ..AddParams::default()
        })
        .unwrap();

    bridge
        .vault_mut()
        .create_note(
            "scify/broken-links.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Broken Links\n\nDangling pointer to [[missing-target-doc-xyz]].\n"),
        )
        .unwrap();

    let orphan_file = bridge.vault().files_dir().join("unreferenced-orphan.pdf");
    fs::write(&orphan_file, b"%PDF-1.4 fake orphan bytes").unwrap();

    let report = bridge.doctor().unwrap();
    assert!(!report.is_clean());
    assert!(
        report
            .bridge_problems
            .iter()
            .any(|p| p.task_id == stale_task.id && p.kb_ref == "scify/nonexistent-ghost.md"),
        "expected stale kb_ref in bridge_problems, got: {:?}",
        report.bridge_problems
    );
    assert!(
        report
            .kb_problems
            .iter()
            .any(|p| p.message.contains("broken wikilink [[missing-target-doc-xyz]]")),
        "expected broken wikilink in kb_problems, got: {:?}",
        report.kb_problems
    );
    assert!(
        report
            .kb_problems
            .iter()
            .any(|p| p.path.as_deref() == Some("sources/files/unreferenced-orphan.pdf")
                && p.message.contains("orphan file")),
        "expected orphan file in kb_problems, got: {:?}",
        report.kb_problems
    );
}

// ============================================================================
// Focused Plane 2 & Bridge Hardening Regression Tests
// ============================================================================

#[test]
fn regression_retry_delete_draft_does_not_delete_draft_final_or_hide_dangling_task() {
    let tmp = TempDir::new().unwrap();
    let mut bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();

    bridge
        .vault_mut()
        .create_note("draft.md", None, None, None, None, &[], &[], Some("# Draft\n"))
        .unwrap();
    bridge
        .vault_mut()
        .create_note(
            "draft-final.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Draft Final\n"),
        )
        .unwrap();
    let task = bridge
        .spawn_task("draft.md", "Review draft", None, None, None)
        .unwrap();
    assert_eq!(task.kb_ref.as_deref(), Some("draft.md"));

    // First delete removes draft.md cleanly.
    let deleted = bridge.vault_mut().delete_entry("draft.md").unwrap();
    assert_eq!(deleted.path(), "draft.md");

    // Retrying the exact same delete MUST fail with NotFound and NEVER touch draft-final.md!
    let retry = bridge.vault_mut().delete_entry("draft.md");
    assert!(
        matches!(retry, Err(bn::BnError::NotFound(_))),
        "expected NotFound on retry delete, got: {retry:?}"
    );
    assert!(
        bridge.vault().abs_path("draft-final.md").unwrap().is_file(),
        "draft-final.md must survive retried delete of draft.md"
    );

    // Doctor must catch the dangling `draft.md` ref on the task, and draft-final must NOT adopt it.
    let report = bridge.doctor().unwrap();
    assert!(
        report
            .bridge_problems
            .iter()
            .any(|p| p.task_id == task.id && p.kb_ref == "draft.md"),
        "expected doctor to flag stale draft.md ref, got: {:?}",
        report.bridge_problems
    );
    let final_tasks = bridge.tasks_for_scope("draft-final", false).unwrap();
    assert!(
        final_tasks.is_empty(),
        "dangling draft.md task must not appear under draft-final.md: {final_tasks:?}"
    );
}

#[test]
fn regression_move_and_readd_same_slug_does_not_overwrite_managed_source_file() {
    let tmp = TempDir::new().unwrap();
    let mut vault = Vault::create(tmp.path(), "tester").unwrap();
    let scratch = TempDir::new().unwrap();
    let report_path = scratch.path().join("report.txt");
    let mock = MockHttpClient::default();

    // Import version 1
    fs::write(&report_path, "version 1\n").unwrap();
    let v1 = vault
        .add_source_input(
            report_path.to_str().unwrap(),
            &mock,
            &[],
            &[],
            None,
            false,
            false,
        )
        .unwrap();
    assert_eq!(v1.source.path, "sources/report.md");

    // Rename sources/report -> sources/report-v1 (should also rename managed artifact & update file:)
    let mv = vault
        .move_entry("sources/report", "sources/report-v1")
        .unwrap();
    assert_eq!(mv.new_path, "sources/report-v1.md");
    let v1_after_mv = match mv.entry {
        KbEntry::Source(s) => s,
        _ => panic!("expected Source"),
    };
    assert_eq!(
        v1_after_mv.file.as_deref(),
        Some("sources/files/report-v1.txt")
    );

    // Import version 2 with the exact same filename `report.txt`
    fs::write(&report_path, "version 2\n").unwrap();
    let v2 = vault
        .add_source_input(
            report_path.to_str().unwrap(),
            &mock,
            &[],
            &[],
            None,
            false,
            false,
        )
        .unwrap();
    assert!(!v2.deduplicated);

    // Verify BOTH managed files exist with their exact distinct bytes and doctor passes!
    let v1_bytes = fs::read(vault.kb_dir().join(v1_after_mv.file.as_ref().unwrap())).unwrap();
    let v2_bytes = fs::read(vault.kb_dir().join(v2.source.file.as_ref().unwrap())).unwrap();
    assert_eq!(v1_bytes, b"version 1\n");
    assert_eq!(v2_bytes, b"version 2\n");
    assert!(
        vault.doctor().unwrap().is_empty(),
        "doctor should pass after move + re-import"
    );

    // Also test delete with keep_file = true + re-import different bytes never clobbers retained file!
    vault
        .delete_entry_with_options(&v2.source.path, true)
        .unwrap();
    let retained_path = vault.kb_dir().join(v2.source.file.as_ref().unwrap());
    assert!(retained_path.is_file());
    fs::write(&report_path, "version 3\n").unwrap();
    let v3 = vault
        .add_source_input(
            report_path.to_str().unwrap(),
            &mock,
            &[],
            &[],
            None,
            false,
            false,
        )
        .unwrap();
    assert_eq!(fs::read(&retained_path).unwrap(), b"version 2\n");
    assert_eq!(
        fs::read(vault.kb_dir().join(v3.source.file.as_ref().unwrap())).unwrap(),
        b"version 3\n"
    );

    // Corrupting a managed file on disk is caught by Vault::doctor sha256 verification!
    let v1_file_abs = vault.kb_dir().join(v1_after_mv.file.as_ref().unwrap());
    fs::write(&v1_file_abs, b"tampered bytes\n").unwrap();
    let problems = vault.doctor().unwrap();
    assert!(
        problems.iter().any(|p| p.path.as_deref() == Some("sources/report-v1.md")
            && p.message.contains("sha256 mismatch")),
        "expected sha256 mismatch in doctor, got: {problems:?}"
    );
}

#[test]
fn regression_vault_open_on_uninitialized_dir_fails_without_creating_files() {
    let tmp = TempDir::new().unwrap();
    let never_init = tmp.path().join("never-initialized");

    let err = Vault::open(&never_init, "tester");
    assert!(
        matches!(err, Err(bn::BnError::NotFound(_))),
        "expected NotFound on uninitialized dir, got: {}",
        match err {
            Ok(_) => "Ok(Vault)".to_string(),
            Err(e) => format!("Err({e})"),
        }
    );
    assert!(
        !never_init.exists(),
        "Vault::open must NOT create directory, .git, kb/, or .gitignore"
    );

    // Even if an empty directory already exists, Vault::open must not pollute it.
    let empty_dir = tmp.path().join("empty-existing");
    fs::create_dir_all(&empty_dir).unwrap();
    assert!(matches!(
        Vault::open(&empty_dir, "tester"),
        Err(bn::BnError::NotFound(_))
    ));
    assert!(!empty_dir.join(".git").exists());
    assert!(!empty_dir.join("kb").exists());
    assert!(!empty_dir.join(".gitignore").exists());
    assert!(!empty_dir.join(".cache").exists());
}

#[test]
fn regression_delete_detached_head_safe_and_hand_edits_settled_before_delete() {
    let tmp = TempDir::new().unwrap();
    let mut vault = Vault::create(tmp.path(), "tester").unwrap();

    vault
        .create_note(
            "journal.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Journal\n\nInitial line.\n"),
        )
        .unwrap();

    // 1. Hand-edit `journal.md` directly on disk and drop an untracked hand-created note.
    let journal_abs = vault.abs_path("journal.md").unwrap();
    fs::write(
        &journal_abs,
        "# Journal\n\nInitial line.\n\nUncommitted hand paragraph.\n",
    )
    .unwrap();
    let hand_new_abs = vault.kb_dir().join("scratch-hand.md");
    fs::write(&hand_new_abs, "# Scratch\n\nUntracked prose.\n").unwrap();

    // Delete `journal.md` -> hand edits MUST be settled into an "Edited by hand" commit first!
    vault.delete_entry("journal.md").unwrap();
    let commits = vault.history().log(None, None, None, Some(5)).unwrap();
    assert_eq!(commits[0].plane, "kb");
    assert!(commits[0].summary.contains("Deleted KB entry"));
    assert_eq!(commits[1].plane, "kb");
    assert_eq!(commits[1].op, "hand");
    assert_eq!(commits[1].summary, "Edited by hand");

    // Verify the blob right before deletion contains the hand-edited paragraph!
    let (before_blob, after_blob) = commits[0].paths.get("kb/journal.md").unwrap();
    assert!(after_blob.is_none());
    let sha = before_blob.as_ref().unwrap().clone();
    let blobs = vault.history().blobs(&[sha.clone()]).unwrap();
    let recovered = String::from_utf8(blobs.get(&sha).unwrap().clone()).unwrap();
    assert!(
        recovered.contains("Uncommitted hand paragraph."),
        "hand edit must be recoverable before deletion: {recovered}"
    );

    // Deleting the hand-created file also has a recoverable prior revision!
    vault.delete_entry("scratch-hand.md").unwrap();
    let commits2 = vault.history().log(None, None, None, Some(3)).unwrap();
    let (hand_before, _) = commits2[0].paths.get("kb/scratch-hand.md").unwrap();
    assert!(
        hand_before.is_some(),
        "hand-created file must have a recoverable blob before deletion"
    );

    // 2. Detach HEAD and attempt delete -> MUST fail with Git error WITHOUT unlinking the file!
    vault
        .create_note(
            "keep-on-detach.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Keep\n"),
        )
        .unwrap();
    vault
        .history()
        .git(&["checkout", "--detach", "HEAD"], None, &[0])
        .unwrap();

    let err = vault.delete_entry("keep-on-detach.md");
    assert!(
        matches!(err, Err(bn::BnError::Git(_))),
        "expected Git error on detached HEAD, got: {err:?}"
    );
    assert!(
        vault.abs_path("keep-on-detach.md").unwrap().is_file(),
        "file must NOT be unlinked when detached HEAD preflight fails"
    );
    let pending = vault.history().pending().unwrap();
    assert!(
        pending.is_empty(),
        "working tree must remain clean after failed detached-HEAD delete: {pending:?}"
    );
}

#[test]
fn regression_update_entry_body_checked_and_index_generation_detect_concurrent_writer() {
    let tmp = TempDir::new().unwrap();
    let mut vault_a = Vault::create(tmp.path(), "alice").unwrap();
    vault_a
        .create_note(
            "shared.md",
            None,
            Some(DocStatus::Todo),
            None,
            None,
            &[],
            &[],
            Some("# Shared\n\nHello\n"),
        )
        .unwrap();

    let gen1 = vault_a.index_generation().unwrap();
    let loaded = vault_a.get_entry("shared.md").unwrap();
    let seen_body = loaded.body().to_string();

    // Second Vault instance on the same home updates the body (and syncs SQLite!).
    let mut vault_b = Vault::open(tmp.path(), "bob").unwrap();
    vault_b
        .update_entry_body("shared.md", "# Shared\n\nExternal version\n")
        .unwrap();

    // First vault's index_generation MUST change even though vault_b already synced SQLite!
    let gen2 = vault_a.index_generation().unwrap();
    assert_ne!(
        gen1, gen2,
        "index_generation must reflect external writes made by another Vault instance"
    );

    // Checked save with stale expected_body MUST fail with Conflict and keep Bob's edit intact!
    let conflict = vault_a.update_entry_body_checked(
        "shared.md",
        Some(&seen_body),
        "# Shared\n\n!Hello\n",
    );
    assert!(
        matches!(conflict, Err(bn::BnError::Conflict(_))),
        "expected Conflict on concurrent body modification, got: {conflict:?}"
    );
    assert!(
        vault_a
            .get_entry("shared.md")
            .unwrap()
            .body()
            .contains("External version")
    );

    // Unrelated frontmatter-only change by Bob does NOT conflict with Alice's body save!
    let fresh_body = vault_a.get_entry("shared.md").unwrap().body().to_string();
    vault_b.set_status("shared.md", "active").unwrap();
    let saved = vault_a
        .update_entry_body_checked("shared.md", Some(&fresh_body), "# Shared\n\nMerged clean\n")
        .unwrap();
    match saved {
        KbEntry::Doc(d) => {
            assert_eq!(d.status, Some(DocStatus::Active));
            assert!(d.body.contains("Merged clean"));
        }
        _ => panic!("expected Doc"),
    }
}

#[test]
fn regression_kb_index_open_under_begin_immediate_contention_does_not_delete_db() {
    use std::os::unix::fs::MetadataExt;

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join(".cache/kb.sqlite");

    // Initialize healthy WAL database via KbIndex::open.
    {
        let mut idx = bn::kb::index::KbIndex::open(&db_path).unwrap();
        let entry = KbEntry::Doc(bn::kb::model::Doc {
            path: "alpha.md".into(),
            slug: "alpha".into(),
            title: "Alpha".into(),
            scope: String::new(),
            topics: vec![],
            kind: None,
            status: None,
            repo: None,
            tags: vec![],
            updated: "2026-12-31T00:00:00Z".into(),
            extra: std::collections::BTreeMap::new(),
            body: "Hello contention test".into(),
        });
        idx.upsert(&bn::kb::index::IndexedEntry {
            entry: &entry,
            links: &[],
            extracted_text: "",
            mtime_ns: 1,
            file_size: 20,
        })
        .unwrap();
    }

    let ino_before = fs::metadata(&db_path).unwrap().ino();

    // Hold a live BEGIN IMMEDIATE write transaction on a second connection.
    let blocker = rusqlite::Connection::open(&db_path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

    // Opening KbIndex while BEGIN IMMEDIATE is held MUST succeed without deleting the DB file!
    let reader = bn::kb::index::KbIndex::open(&db_path).unwrap();
    let ino_after = fs::metadata(&db_path).unwrap().ino();
    assert_eq!(
        ino_before, ino_after,
        "KbIndex::open must NOT delete or recreate .cache/kb.sqlite under BEGIN IMMEDIATE contention"
    );
    assert_eq!(reader.all_paths().unwrap(), vec!["alpha.md".to_string()]);

    // Commit a write on blocker and verify reader sees the updated database!
    blocker
        .execute(
            "INSERT INTO entries (path, slug, entry_type, title, kind, status, scope, repo, url, doi, arxiv, file_ref, updated, mtime_ns, file_size, body)
             VALUES ('beta.md', 'beta', 'doc', 'Beta', '', NULL, '', NULL, NULL, NULL, NULL, NULL, '2026-12-31', 2, 10, 'Beta body')",
            [],
        )
        .unwrap();
    blocker.execute_batch("COMMIT;").unwrap();
    assert_eq!(
        reader.all_paths().unwrap(),
        vec!["alpha.md".to_string(), "beta.md".to_string()]
    );
}

#[test]
fn regression_bridge_scope_not_hijacked_and_context_collects_overview_citations_deduped() {
    let tmp = TempDir::new().unwrap();
    let mut bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();

    // 1. Scope `ml` without `ml/index.md` vs unrelated `# HTML Guide` containing "ml" substring.
    bridge
        .vault_mut()
        .create_note(
            "ml/submodular/bounds.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Submodular Bounds\n"),
        )
        .unwrap();
    bridge
        .vault_mut()
        .create_note(
            "scify/html-guide.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# HTML Guide\n"),
        )
        .unwrap();

    let ml_ctx = bridge.context("ml").unwrap();
    assert_eq!(ml_ctx.scope, "ml");
    assert!(
        ml_ctx.target.is_none(),
        "scope `ml` must not be hijacked by `# HTML Guide`: {:?}",
        ml_ctx.target
    );

    let ml_task = bridge
        .spawn_task("ml", "Check submodular proof", None, None, None)
        .unwrap();
    assert_eq!(ml_task.kb_ref.as_deref(), Some("ml"));

    // 2. Scope `launch` without `launch/index.md` vs top-level `launch-report.md` slug prefix.
    bridge
        .vault_mut()
        .create_note(
            "launch/timeline.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Launch Timeline\n"),
        )
        .unwrap();
    bridge
        .vault_mut()
        .create_note(
            "launch-report.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Launch Report\n"),
        )
        .unwrap();
    let launch_proj = bridge
        .notebook()
        .add(AddParams {
            title: "Launch".into(),
            item_type: Some("project".into()),
            kb_ref: Some("launch".into()),
            ..AddParams::default()
        })
        .unwrap();

    let launch_ctx = bridge.context("launch").unwrap();
    assert_eq!(launch_ctx.scope, "launch");
    assert!(
        launch_ctx.target.is_none(),
        "scope `launch` must not be hijacked by `launch-report.md`"
    );

    let launch_task = bridge
        .spawn_task("launch", "Review dates", None, None, None)
        .unwrap();
    assert_eq!(launch_task.kb_ref.as_deref(), Some("launch"));
    assert_eq!(launch_task.parent.as_deref(), Some(launch_proj.id.as_str()));

    // 3. Overview `<scope>/index.md` citing an untagged source (even twice!) includes it ONCE in context.
    let paper = bridge
        .vault_mut()
        .add_source_from_fetched(
            fetch::FetchedSource {
                kind: SourceKind::File,
                title: "Sensor Paper".into(),
                raw_bytes: Some(b"Sensor paper body text.\n".to_vec()),
                raw_ext: Some("txt".into()),
                extracted_text: Some("Sensor paper extracted text.".into()),
                ..Default::default()
            },
            &[], // untagged!
            &[],
            None,
            false,
        )
        .unwrap();
    bridge
        .vault_mut()
        .create_note(
            "lab/index.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some(&format!(
                "# Lab Overview\n\nSee [[{}]] and also [[{}|second mention]].\n",
                paper.source.slug, paper.source.path
            )),
        )
        .unwrap();

    let lab_ctx = bridge.context("lab").unwrap();
    assert_eq!(lab_ctx.scope, "lab");
    assert!(lab_ctx.overview.is_some());
    assert_eq!(
        lab_ctx.sources.len(),
        1,
        "overview-cited source should appear exactly once (deduplicated): {:?}",
        lab_ctx.sources
    );
    assert_eq!(lab_ctx.sources[0].source.path, paper.source.path);
    assert!(lab_ctx.sources[0].extracted_text_path.is_some());
    let md = lab_ctx.to_markdown();
    assert!(md.contains("Sensor Paper"));
    assert!(md.contains("Extracted text:"));
}

#[test]
fn regression_move_kb_entry_exact_pre_move_matching_prevalidation_and_scope_alias() {
    let tmp = TempDir::new().unwrap();
    let mut bridge = Bridge::create(tmp.path(), Some("tester".into())).unwrap();

    // 1. Moving `sources/budget.md` must NEVER hijack a task pointing at `budget.md`!
    bridge
        .vault_mut()
        .create_note(
            "budget.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Household Budget\n"),
        )
        .unwrap();
    let scratch = TempDir::new().unwrap();
    let budget_txt = scratch.path().join("budget.txt");
    fs::write(&budget_txt, "market forecasts\n").unwrap();
    let mock = MockHttpClient::default();
    let src = bridge
        .vault_mut()
        .add_source_input(
            budget_txt.to_str().unwrap(),
            &mock,
            &[],
            &[],
            None,
            false,
            false,
        )
        .unwrap();
    assert_eq!(src.source.path, "sources/budget.md");

    let note_task = bridge
        .spawn_task("budget.md", "Plan holidays", None, None, None)
        .unwrap();
    let src_task = bridge
        .spawn_task("sources/budget.md", "Read forecast", None, None, None)
        .unwrap();

    let (_rep, updated_ids) = bridge
        .move_kb_entry("sources/budget", "sources/outlook")
        .unwrap();
    assert_eq!(updated_ids, vec![src_task.id.clone()]);
    assert_eq!(
        bridge.notebook().get(&note_task.id).unwrap().kb_ref.as_deref(),
        Some("budget.md"),
        "task pointing at budget.md must NOT be hijacked when moving sources/budget.md"
    );
    assert_eq!(
        bridge.notebook().get(&src_task.id).unwrap().kb_ref.as_deref(),
        Some("sources/outlook.md")
    );

    // 2. Moving `<old_scope>/index.md` that empties `<old_scope>` rewrites BOTH wikilinks & task refs!
    bridge
        .vault_mut()
        .create_note(
            "oldscope/index.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Old Scope\n"),
        )
        .unwrap();
    bridge
        .vault_mut()
        .create_note(
            "hub.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Hub\n\nSee [[oldscope]].\n"),
        )
        .unwrap();
    let scope_proj = bridge
        .notebook()
        .add(AddParams {
            title: "Old Scope Project".into(),
            item_type: Some("project".into()),
            kb_ref: Some("oldscope".into()),
            ..AddParams::default()
        })
        .unwrap();

    let (scope_mv, scope_updated) = bridge
        .move_kb_entry("oldscope/index.md", "newscope/index.md")
        .unwrap();
    assert!(scope_mv.updated_files.contains(&"hub.md".to_string()));
    assert!(
        bridge
            .vault_mut()
            .get_entry("hub.md")
            .unwrap()
            .body()
            .contains("[[newscope]]")
    );
    assert_eq!(scope_updated, vec![scope_proj.id.clone()]);
    assert_eq!(
        bridge
            .notebook()
            .get(&scope_proj.id)
            .unwrap()
            .kb_ref
            .as_deref(),
        Some("newscope")
    );
    assert!(bridge.doctor().unwrap().is_clean());

    // 3. Broken `config.yaml` fails BEFORE mutating the vault!
    bridge
        .vault_mut()
        .create_note("team/old.md", None, None, None, None, &[], &[], Some("# Team Old\n"))
        .unwrap();
    let config_path = tmp.path().join("config.yaml");
    let orig_config = fs::read_to_string(&config_path).unwrap();
    fs::write(&config_path, "types: [\n").unwrap();

    let failed = bridge.move_kb_entry("team/old.md", "team/new.md");
    assert!(
        failed.is_err(),
        "move_kb_entry must fail when config.yaml is corrupt"
    );
    assert!(
        bridge.vault().abs_path("team/old.md").unwrap().is_file(),
        "vault must NOT be mutated when Plane 1 pre-validation fails"
    );
    assert!(!bridge.vault().abs_path("team/new.md").unwrap().exists());
    fs::write(&config_path, orig_config).unwrap();
}

#[test]
fn regression_relative_link_canonicalizes_and_retry_repairs_missing_file() {
    let tmp = TempDir::new().unwrap();
    let mut vault = Vault::create(tmp.path(), "tester").unwrap();
    let mock = MockHttpClient::default();

    // Create a local file in a TempDir and construct a relative path from current_dir to it.
    let cwd = std::env::current_dir().unwrap();
    let rel_temp = TempDir::new().unwrap();
    let orig_file = rel_temp.path().join("original.txt");
    fs::write(&orig_file, "UniqueLinkedPayload777\n").unwrap();
    let canon_cwd = fs::canonicalize(&cwd).unwrap();
    let canon_orig = fs::canonicalize(&orig_file).unwrap();
    let up_count = canon_cwd
        .components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count();
    let mut rel_path = PathBuf::new();
    for _ in 0..up_count {
        rel_path.push("..");
    }
    for comp in canon_orig.components() {
        if let std::path::Component::Normal(seg) = comp {
            rel_path.push(seg);
        }
    }
    assert!(rel_path.is_relative());
    assert!(rel_path.is_file());
    let rel_str = rel_path.to_string_lossy().into_owned();

    let added = vault
        .add_source_input(&rel_str, &mock, &["scify".into()], &[], None, true, false)
        .unwrap();
    let stored_file = added.source.file.as_deref().unwrap();
    assert!(
        PathBuf::from(stored_file).is_absolute(),
        "relative --link path must be canonicalized to absolute path, got: {stored_file}"
    );
    assert!(
        vault.doctor().unwrap().is_empty(),
        "canonicalized --link source must pass doctor"
    );

    // Add personal prose notes, then move the linked file to a new path so the old link breaks.
    vault
        .update_entry_body(&added.source.path, "## My Notes\n\nKeep this prose.\n")
        .unwrap();
    let moved_file = rel_temp.path().join("moved-original.txt");
    fs::rename(&orig_file, &moved_file).unwrap();
    assert!(
        !vault.doctor().unwrap().is_empty(),
        "doctor should report missing linked file before retry"
    );

    // Retry adding the moved file with --link -> deduplicates by hash AND repairs `file:`!
    let repaired = vault
        .add_source_input(
            moved_file.to_str().unwrap(),
            &mock,
            &[],
            &[],
            None,
            true,
            false,
        )
        .unwrap();
    assert!(repaired.deduplicated);
    assert_eq!(repaired.source.path, added.source.path);
    assert_eq!(
        repaired.source.file.as_deref(),
        Some(fs::canonicalize(&moved_file).unwrap().to_str().unwrap())
    );
    assert!(
        repaired.source.body.contains("Keep this prose."),
        "user prose must be preserved on relink repair"
    );
    assert!(
        vault.doctor().unwrap().is_empty(),
        "doctor must pass cleanly after relink repair"
    );

    // Also test retrying an unfetched arXiv paper with PDF bytes repairs file + hash + extracted text.
    let stub = vault
        .add_source_input("2504.00042", &mock, &["ml".into()], &[], None, false, true)
        .unwrap();
    assert!(stub.source.file.is_none());
    assert!(stub.source.hash.is_none());
    vault
        .update_entry_body(&stub.source.path, "Personal arXiv commentary.\n")
        .unwrap();

    let fetched_with_pdf = fetch::FetchedSource {
        kind: SourceKind::Paper,
        source: "2504.00042".into(),
        title: "Fetched Paper".into(),
        arxiv: Some("2504.00042".into()),
        raw_bytes: Some(b"%PDF-1.4\nrepaired-pdf-bytes".to_vec()),
        raw_ext: Some("pdf".into()),
        extracted_text: Some("Repaired extracted PDF text.".into()),
        ..Default::default()
    };
    let repaired_arxiv = vault
        .add_source_from_fetched(fetched_with_pdf, &[], &[], None, false)
        .unwrap();
    assert!(repaired_arxiv.deduplicated);
    assert!(repaired_arxiv.source.file.is_some());
    assert!(repaired_arxiv.source.hash.is_some());
    assert!(
        repaired_arxiv
            .source
            .body
            .contains("Personal arXiv commentary.")
    );
    assert!(
        vault
            .extracted_text(&repaired_arxiv.source.slug)
            .unwrap()
            .contains("Repaired extracted PDF text.")
    );
    assert!(vault.doctor().unwrap().is_empty());
}

#[test]
fn regression_arxiv_atom_preserves_xml_entities_and_identify_rejects_typo_path_as_url() {
    let atom_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
  <entry>
    <id>http://arxiv.org/abs/2505.12345v1</id>
    <published>2025-05-01T00:00:00Z</published>
    <title>Graphs &amp; Bounds: x &lt; y &gt; 0 &#8212; Part &#x31;</title>
    <summary>Proves A &amp; B under &quot;tight&quot; &apos;bounds&apos; with x &lt; 1.</summary>
    <author><name>O&apos;Connor &amp; Co.</name></author>
    <arxiv:journal_ref>ICML &amp; Friends</arxiv:journal_ref>
  </entry>
</feed>"#;

    let mock = MockHttpClient::default()
        .with_reply(
            "https://export.arxiv.org/api/query?id_list=2505.12345",
            "application/atom+xml; charset=utf-8",
            atom_xml.as_bytes().to_vec(),
        )
        .with_error(
            "https://arxiv.org/pdf/2505.12345.pdf",
            "HTTP 404",
        );

    let res = fetch::fetch_with("2505.12345", None, &mock).unwrap();
    assert_eq!(res.title, "Graphs & Bounds: x < y > 0 — Part 1");
    assert_eq!(res.authors, vec!["O'Connor & Co."]);
    assert_eq!(res.venue.as_deref(), Some("ICML & Friends"));
    assert_eq!(
        res.abstract_text.as_deref(),
        Some("Proves A & B under \"tight\" 'bounds' with x < 1.")
    );

    // Non-existent relative path `notes/typo.pdf` must NOT be treated as `https://notes/typo.pdf`!
    let identified = fetch::identify("notes/typo.pdf").unwrap();
    assert_eq!(
        identified,
        Identified::LocalFile(PathBuf::from("notes/typo.pdf"))
    );
    // Real bare domain with `.` before `/` still resolves as URL!
    assert_eq!(
        fetch::identify("example.org/papers/demo.pdf").unwrap(),
        Identified::PdfUrl("https://example.org/papers/demo.pdf".into())
    );
}

#[test]
fn regression_symlink_escape_scope_prepend_nfd_search_and_wikilinks_with_spaces_or_slashes() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let outside_file = outside.path().join("secret.md");
    fs::write(&outside_file, "# Secret\n").unwrap();

    let mut vault = Vault::create(tmp.path(), "tester").unwrap();

    // 1. Symlink escape outside kb/ is rejected by abs_path
    symlink(outside.path(), vault.kb_dir().join("sym")).unwrap();
    assert!(matches!(
        vault.abs_path("sym/secret.md"),
        Err(bn::BnError::Invalid(_))
    ));
    assert!(matches!(
        vault.abs_path("sym/new-escape.md"),
        Err(bn::BnError::Invalid(_))
    ));
    fs::remove_file(vault.kb_dir().join("sym")).unwrap();

    // 2. `create_note` prepends `--scope` even when path contains `/` unless already prefixed
    let nested = vault
        .create_note(
            "legibility/plan.md",
            Some("scify"),
            None,
            None,
            None,
            &[],
            &[],
            Some("# Legibility Plan\n"),
        )
        .unwrap();
    assert_eq!(nested.path, "scify/legibility/plan.md");

    let already_prefixed = vault
        .create_note(
            "scify/legibility/other.md",
            Some("scify"),
            None,
            None,
            None,
            &[],
            &[],
            Some("# Other\n"),
        )
        .unwrap();
    assert_eq!(already_prefixed.path, "scify/legibility/other.md");

    // 3. FTS5 search handles macOS NFD combining marks (`re\u{0301}sume\u{0301}`)
    vault
        .create_note(
            "career/cv.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Résumé Draft\n\nUpdated résumé milestones.\n"),
        )
        .unwrap();
    let nfd_hits = vault
        .search("re\u{0301}sume\u{0301}", None, None, false, 10)
        .unwrap();
    assert_eq!(nfd_hits.len(), 1);
    assert_eq!(nfd_hits[0].path, "career/cv.md");

    // 4. Wikilinks to paths with spaces and titles containing `/` resolve cleanly without broken links
    let spaced_abs = vault.kb_dir().join("scify/My Note.md");
    fs::create_dir_all(spaced_abs.parent().unwrap()).unwrap();
    fs::write(&spaced_abs, "# Phase 1 / Phase 2\n\nBody.\n").unwrap();
    vault
        .create_note(
            "scify/linker.md",
            None,
            None,
            None,
            None,
            &[],
            &[],
            Some("# Linker\n\nSee [[scify/My Note]] and [[Phase 1 / Phase 2]].\n"),
        )
        .unwrap();
    let problems = vault.doctor().unwrap();
    assert!(
        problems.is_empty(),
        "wikilinks with spaces and `/` in titles must resolve cleanly, got: {problems:?}"
    );
}
