use std::path::Path;

use refact_skills::catalog::{CatalogDiagnostic, CatalogProvider};
use refact_skills::catalog_service::{
    CatalogClient, CatalogConfig, CatalogHttpResponse, CatalogRequest, CatalogTransport,
};
use refact_skills::search::{
    catalog_candidates, installed_candidates, search_skills, SearchCandidate, SearchKind,
    SearchScope, SearchSource, VerifiedPackDigest, MAX_ALTERNATE_SOURCES, MAX_SEARCH_QUERY_BYTES,
    MAX_SEARCH_RESULTS,
};
use refact_skills::{resolve_skills, CommandSource, SkillRoot, SkillRoots};
use serde_json::json;

fn write_skill(root: &Path, id: &str, content: &str) {
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), content).unwrap();
}

#[tokio::test]
async fn searches_scoped_winners_without_using_or_exposing_instruction_bodies() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("private-project");
    let user = tmp.path().join("private-user");
    let claude = tmp.path().join("private-claude");
    write_skill(
        &project,
        "clip-notes",
        "---\nname: clip-notes\ndescription: Summarize clips\n---\nsecret-instructions",
    );
    write_skill(
        &user,
        "clip-notes",
        "---\nname: clip-notes\ndescription: shadowkeyword\n---\nShadowed",
    );
    write_skill(
        &project,
        "invalid-notes",
        "---\nname: wrong-id\ndescription: notes\n---\nInvalid",
    );
    write_skill(
        &project,
        "hidden-notes",
        "---\nname: hidden-notes\ndescription: notes\ndisable-model-invocation: true\n---\nHidden",
    );
    write_skill(
        &user,
        "manual-notes",
        "---\nname: manual-notes\ndescription: notes\nuser-invocable: false\n---\nHidden",
    );
    write_skill(
        &claude,
        "plain-notes",
        "secret-fallback-instructions\nMore content",
    );
    let resolution = resolve_skills(&SkillRoots(vec![
        SkillRoot::new(user, CommandSource::GlobalAgents),
        SkillRoot::new(claude, CommandSource::GlobalClaude),
        SkillRoot::new(project.clone(), CommandSource::ProjectAgents(project)),
    ]))
    .await;
    assert_eq!(
        resolution.winners["plain-notes"].full.index.description,
        "secret-fallback-instructions"
    );
    let search =
        |query: &str, limit| search_skills(query, installed_candidates(&resolution), limit);
    let results = search("CLIP notes", 20);
    assert_eq!(
        results.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
        ["clip-notes", "plain-notes"]
    );
    assert_eq!(results[0].primary.kind, SearchKind::Installed);
    assert_eq!(results[0].primary.scope, SearchScope::Project);
    assert_eq!(results[0].primary.source, SearchSource::Agents);
    assert_eq!(results[0].description.as_deref(), Some("Summarize clips"));
    assert_eq!(results[1].primary.scope, SearchScope::User);
    assert_eq!(results[1].primary.source, SearchSource::Claude);
    assert_eq!(results[1].description, None);
    assert!(results.iter().all(|r| r.alternatives.is_empty()));
    assert_eq!(
        search("Summarize", 1)[0].primary.candidate_key,
        results[0].primary.candidate_key
    );
    assert_eq!(search("CLIP notes", 1), results[..1]);
    for query in [
        "shadowkeyword",
        "secret",
        "",
        " -- ",
        &"n".repeat(MAX_SEARCH_QUERY_BYTES + 1),
    ] {
        assert!(
            search(query, 20).is_empty(),
            "unexpected result for {query:?}"
        );
    }
    assert!(search("notes", 0).is_empty());
    let json = serde_json::to_string(&results).unwrap();
    for forbidden in ["secret", "private-project", "SKILL.md", "raw_content"] {
        assert!(!json.contains(forbidden));
    }
}

const LOCATOR: &str = "https://github.com/example/private-repo/tree/main/private-pack";

struct SearchTransport;

impl CatalogTransport for SearchTransport {
    async fn get(
        &self,
        request: CatalogRequest<'_>,
    ) -> Result<CatalogHttpResponse, CatalogDiagnostic> {
        assert_eq!(request.provider(), CatalogProvider::SkillsMp);
        assert_eq!(request.url().host_str(), Some("skillsmp.com"));
        assert!(request.bearer().is_none());
        Ok(CatalogHttpResponse {
            status: 200,
            retry_after: None,
            body: serde_json::to_vec(&json!({"success":true,"data":{
                "skills":[
                    {"id":"remote-a", "name":"Field Notes", "description":"Summaries", "githubUrl":LOCATOR, "instructions":"hidden-remote-instructions"},
                    {"id":"remote-b", "name":"Field Notes", "githubUrl":"https://github.com/example/private-repo/tree/other/private-pack"},
                    {"id":"remote-c", "name":"Field Notes", "url":"https://skillsmp.com/notes"}
                ],
                "pagination":{"page":1,"hasNext":false}
            }})).unwrap(),
        })
    }
}

#[tokio::test]
async fn searches_normalized_catalog_groups_but_only_verified_equality_adds_provenance() {
    let config = CatalogConfig::from_json(&serde_json::to_vec(&json!({
        "version": 1,
        "enabled":{"skills-sh":false,"clawhub":false,"smithery":false,"agentskills-codes":false,"skillmd":false,"openai-plugins":false},
        "custom":[{"id":"docs", "label":"Docs", "items":[
            {"id":"a", "name":"Unrelated Alias", "description":"Field Notes alias", "github_skill_url":LOCATOR}
        ]}]
    })).unwrap()).unwrap();
    let catalog = CatalogClient::new(SearchTransport)
        .discover(&config, Some("field notes"), None, |_| None)
        .await
        .unwrap();
    assert_eq!(catalog.groups.len(), 3);
    let group = catalog
        .groups
        .iter()
        .find(|g| !g.alternatives.is_empty())
        .unwrap();
    assert_eq!(group.primary.source_id, "skillsmp");
    assert_eq!(group.alternatives[0].source_id, "custom:docs");
    let candidates: Vec<_> = catalog_candidates(&catalog).collect();
    let leads = search_skills("field notes", candidates.iter().copied(), 20);
    assert_eq!(leads.len(), 4);
    assert!(leads
        .iter()
        .all(|r| r.primary.kind == SearchKind::DiscoveryLead
            && r.primary.scope == SearchScope::Catalog
            && r.alternatives.is_empty()));
    assert_eq!(
        leads,
        search_skills("field notes", candidates.iter().rev().copied(), 20)
    );
    assert!(!serde_json::to_string(&leads)
        .unwrap()
        .contains("private-pack"));
    assert!(!serde_json::to_string(&leads)
        .unwrap()
        .contains("hidden-remote-instructions"));

    let canonical = SearchCandidate::catalog(&group.primary);
    let alternate = SearchCandidate::catalog(&group.alternatives[0]);
    assert_ne!(canonical.candidate_key(), alternate.candidate_key());
    let digest = VerifiedPackDigest::from_verified_sha256([42; 32]);
    let verified_keys = [canonical.candidate_key(), alternate.candidate_key()];
    let verified = candidates.iter().copied().map(|candidate| {
        if verified_keys.contains(&candidate.candidate_key()) {
            candidate.with_verified_pack(digest)
        } else {
            candidate
        }
    });
    let results = search_skills("field notes", verified, 1);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].primary.kind, SearchKind::VerifiedPack);
    assert_eq!(results[0].primary.candidate_key, canonical.candidate_key());
    assert_eq!(results[0].alternatives.len(), 1);
    assert_eq!(
        results[0].alternatives[0].candidate_key,
        alternate.candidate_key()
    );
    assert_eq!(
        results[0].alternatives[0].source,
        SearchSource::Catalog {
            provider: CatalogProvider::Custom,
            source_id: "custom:docs".into()
        }
    );
    let results = search_skills(
        "Summaries",
        [
            alternate.with_verified_pack(digest),
            canonical.with_verified_pack(digest),
        ],
        20,
    );
    assert_eq!(
        results[0].alternatives.len(),
        1,
        "a verified alternate need not match text"
    );
    let distinct = search_skills(
        "field notes",
        [
            canonical.with_verified_pack(digest),
            alternate.with_verified_pack(VerifiedPackDigest::from_verified_sha256([12; 32])),
        ],
        20,
    );
    assert_eq!(
        distinct.len(),
        2,
        "identical locator with different verified bytes"
    );
    assert!(distinct.iter().all(|r| r.alternatives.is_empty()));

    // Local installation on its own isn't evidence of equivalence to a web hit.
    let tmp = tempfile::tempdir().unwrap();
    write_skill(
        tmp.path(),
        "field-notes",
        "---\nname: field-notes\ndescription: Local notes\n---\nLocal body",
    );
    let resolution = resolve_skills(&SkillRoots(vec![SkillRoot::new(
        tmp.path().to_owned(),
        CommandSource::GlobalRefact,
    )]))
    .await;
    let local = installed_candidates(&resolution).next().unwrap();
    let unverified_local = search_skills(
        "field notes",
        [local, canonical.with_verified_pack(digest)],
        20,
    );
    assert_eq!(unverified_local.len(), 2);
    assert_eq!(unverified_local[0].primary.kind, SearchKind::Installed);
    let verified_local = search_skills(
        "field notes",
        [
            local.with_verified_pack(digest),
            canonical.with_verified_pack(digest),
        ],
        20,
    );
    assert_eq!(verified_local.len(), 1);
    assert_eq!(verified_local[0].primary.kind, SearchKind::Installed);
    assert_eq!(
        verified_local[0].alternatives[0].kind,
        SearchKind::VerifiedPack
    );
}

#[test]
fn caps_ranked_results_metadata_and_alternate_provenance() {
    use refact_skills::catalog::{CatalogItem, CatalogKind};
    use refact_skills::catalog_service::CatalogHit;

    let hits = (0..(MAX_SEARCH_RESULTS + 10))
        .map(|i| CatalogHit {
            source_id: "skillmd".into(),
            item: CatalogItem {
                provider_id: CatalogProvider::SkillMd,
                external_id: format!("owner/notes-{i:02}"),
                kind: CatalogKind::Skill,
                name: format!("Notes {i:02}"),
                description: Some(format!("x{}", "é".repeat(512))),
                version: None,
                catalog_url: None,
                resolution: None,
            },
        })
        .collect::<Vec<_>>();
    let results = search_skills(
        "notes",
        hits.iter().rev().map(SearchCandidate::catalog),
        usize::MAX,
    );
    assert_eq!(results.len(), MAX_SEARCH_RESULTS);
    assert_eq!(results[0].name, "Notes 00");
    assert_eq!(results[0].description.as_ref().unwrap().len(), 511);
    let digest = VerifiedPackDigest::from_verified_sha256([9; 32]);
    let results = search_skills(
        "notes",
        hits.iter()
            .map(|hit| SearchCandidate::catalog(hit).with_verified_pack(digest)),
        usize::MAX,
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].alternatives.len(), MAX_ALTERNATE_SOURCES);
}
