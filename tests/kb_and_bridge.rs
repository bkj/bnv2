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
    let mut vault = Vault::open(tmp.path(), "tester").unwrap();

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
    let mut vault = Vault::open(tmp.path(), "tester").unwrap();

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
    let mut vault = Vault::open(tmp.path(), "tester").unwrap();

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
