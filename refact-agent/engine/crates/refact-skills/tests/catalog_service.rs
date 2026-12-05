use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use refact_skills::catalog::{
    CatalogDiagnostic, CatalogProvider, ResolutionCandidate, MAX_CATALOG_BODY_BYTES,
};
use refact_skills::catalog_service::{
    CatalogClient, CatalogConfig, CatalogHttpResponse, CatalogInputError, CatalogRequest,
    CatalogTransport, ProviderState,
};
use serde_json::{json, Value};

#[derive(Default)]
struct Mock {
    calls: Mutex<Vec<(CatalogProvider, String, Option<String>)>>,
    responses:
        Mutex<HashMap<CatalogProvider, VecDeque<Result<CatalogHttpResponse, CatalogDiagnostic>>>>,
}

impl Mock {
    fn seed(
        &self,
        provider: CatalogProvider,
        responses: impl IntoIterator<Item = CatalogHttpResponse>,
    ) {
        self.responses
            .lock()
            .unwrap()
            .insert(provider, responses.into_iter().map(Ok).collect());
    }
}

impl CatalogTransport for &Mock {
    async fn get(
        &self,
        request: CatalogRequest<'_>,
    ) -> Result<CatalogHttpResponse, CatalogDiagnostic> {
        self.calls.lock().unwrap().push((
            request.provider(),
            request.url().to_string(),
            request.bearer().map(str::to_owned),
        ));
        self.responses
            .lock()
            .unwrap()
            .get_mut(&request.provider())
            .and_then(VecDeque::pop_front)
            .unwrap_or(Err(CatalogDiagnostic::TransportFailure))
    }
}

fn response(status: u16, body: Value) -> CatalogHttpResponse {
    CatalogHttpResponse {
        status,
        retry_after: None,
        body: serde_json::to_vec(&body).unwrap(),
    }
}

fn cfg(only: &[&str]) -> CatalogConfig {
    let enabled: serde_json::Map<_, _> = [
        "skills-sh",
        "clawhub",
        "skillsmp",
        "smithery",
        "agentskills-codes",
        "skillmd",
        "openai-plugins",
    ]
    .into_iter()
    .map(|id| (id.to_owned(), json!(only.contains(&id))))
    .collect();
    CatalogConfig::from_json(
        &serde_json::to_vec(&json!({"version": 1, "enabled": enabled})).unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn silent_setup_and_anonymous_partial_failure() {
    use CatalogProvider::*;
    let mock = Mock::default();
    mock.seed(ClawHub, [response(200, json!({"items":[{"ownerHandle":"owner","slug":"notes","displayName":"Notes","latestVersion":{"version":"1.2.3"}}],"nextCursor":null}))]);
    mock.seed(SkillMd, [response(502, json!("forbidden error details"))]);
    let client = CatalogClient::new(&mock);
    let result = client
        .discover(
            &cfg(&["skills-sh", "clawhub", "skillsmp", "smithery", "skillmd"]),
            None,
            None,
            |_| None,
        )
        .await
        .unwrap();
    assert_eq!(result.groups.len(), 1);
    assert!(matches!(
        result.groups[0].primary.item.resolution,
        Some(ResolutionCandidate::ClawHubVersion { .. })
    ));
    for provider in ["skills-sh", "smithery"] {
        assert_eq!(
            result
                .providers
                .iter()
                .find(|p| p.id == provider)
                .unwrap()
                .state,
            ProviderState::SetupRequired
        );
    }
    assert_eq!(
        result
            .providers
            .iter()
            .find(|p| p.id == "skillsmp")
            .unwrap()
            .state,
        ProviderState::Unsupported
    );
    assert!(result
        .providers
        .iter()
        .find(|p| p.id == "skillmd")
        .unwrap()
        .diagnostics
        .contains(&CatalogDiagnostic::HttpFailure {
            status: 502
        }));
    assert!(!serde_json::to_string(&result)
        .unwrap()
        .contains("forbidden error details"));
    let calls = mock.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.2.is_none()));
}

#[tokio::test]
async fn authorized_search_preserves_origin_and_never_caches_or_echoes_tokens() {
    use CatalogProvider::*;
    let mock = Mock::default();
    let secret = "fixture.scoped.token";
    mock.seed(
        SkillsSh,
        [
            response(200, json!({"data":[{"id":"one","name":"Safe"}]})),
            response(200, json!({"data":[{"id":"two","name":secret}]})),
            response(403, json!({"untrusted":secret})),
        ],
    );
    let client = CatalogClient::new(&mock);
    let config = CatalogConfig::default();
    let auth = |id| (id == SkillsSh).then(|| secret.to_owned());
    for i in 0..3 {
        let result = client
            .discover(&config, Some("a+b&other=1/#"), Some("skills-sh"), auth)
            .await
            .unwrap();
        assert_eq!(result.groups.len(), usize::from(i == 0));
        if i == 1 {
            assert_eq!(
                result.providers[0].diagnostics,
                [CatalogDiagnostic::InvalidResponse]
            );
        }
        if i == 2 {
            assert_eq!(result.providers[0].state, ProviderState::SetupRequired);
        }
        assert!(!serde_json::to_string(&result).unwrap().contains(secret));
    }
    let calls = mock.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    for (_, url, token) in calls.iter() {
        assert_eq!(token.as_deref(), Some(secret));
        let url = url::Url::parse(url).unwrap();
        assert_eq!(url.host_str(), Some("skills.sh"));
        assert_eq!(url.path(), "/api/v1/skills/search");
        assert_eq!(
            url.query_pairs().find(|(key, _)| key == "q").unwrap().1,
            "a+b&other=1/#"
        );
        assert!(!url.as_str().contains(secret));
    }
}

fn claw_page(id: u32, cursor: &str) -> CatalogHttpResponse {
    response(
        200,
        json!({"items":[{"ownerHandle":"fixture","slug":format!("skill-{id}"),"displayName":"Same Name"}],"nextCursor":cursor}),
    )
}

#[tokio::test]
async fn stops_cursor_cycles_and_bounds_pages_without_discarding_results() {
    let mock = Mock::default();
    let client = CatalogClient::new(&mock);
    let config = CatalogConfig::default();
    for (third, expected) in [
        ("another", CatalogDiagnostic::PaginationLimit),
        ("a & b/#", CatalogDiagnostic::InvalidPagination),
    ] {
        // Use distinct clients so a valid bounded result from one run cannot satisfy the other.
        let client = CatalogClient::new(&mock);
        mock.seed(
            CatalogProvider::ClawHub,
            [
                claw_page(1, "a & b/#"),
                claw_page(2, "b"),
                claw_page(3, third),
                claw_page(4, "unread"),
            ],
        );
        let result = client
            .discover(&config, None, Some("clawhub"), |_| None)
            .await
            .unwrap();
        assert_eq!(
            result.groups.len(),
            3,
            "same names without origin are distinct"
        );
        assert_eq!(result.providers[0].diagnostics, [expected]);
    }
    let calls = mock.calls.lock().unwrap();
    assert_eq!(calls.len(), 6);
    let next = url::Url::parse(&calls[1].1).unwrap();
    assert_eq!(
        next.query_pairs()
            .find(|(key, _)| key == "cursor")
            .unwrap()
            .1,
        "a & b/#"
    );
    drop(calls);
    assert!(matches!(
        client
            .discover(&config, Some("bad\nquery"), None, |_| None)
            .await,
        Err(CatalogInputError::InvalidQuery)
    ));
    assert!(matches!(
        client
            .discover(&config, None, Some("unlisted"), |_| None)
            .await,
        Err(CatalogInputError::UnknownProvider)
    ));
}

#[tokio::test]
async fn caches_success_distinguishes_empty_and_honors_delta_and_http_date_cooldown() {
    use CatalogProvider::*;
    let mock = Mock::default();
    let client = CatalogClient::new(&mock);
    let config = CatalogConfig::default();
    let until = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(300));
    mock.seed(
        ClawHub,
        [
            response(200, json!({"results":[]})),
            CatalogHttpResponse {
                status: 429,
                retry_after: Some(until),
                body: vec![],
            },
        ],
    );
    for query in ["empty", "empty", "throttle", "unissued", "empty"] {
        let result = client
            .discover(&config, Some(query), Some("clawhub"), |_| None)
            .await
            .unwrap();
        assert!(result.groups.is_empty());
        if query == "empty" {
            assert!(result.providers[0].diagnostics.is_empty());
        } else {
            assert!(matches!(
                result.providers[0].diagnostics.as_slice(),
                [CatalogDiagnostic::RateLimited {
                    retry_after_seconds: Some(297..=300)
                }]
            ));
        }
    }
    mock.seed(
        SkillMd,
        [CatalogHttpResponse {
            status: 429,
            retry_after: Some("123".into()),
            body: vec![],
        }],
    );
    for query in ["throttle", "unissued"] {
        let result = client
            .discover(&config, Some(query), Some("skillmd"), |_| None)
            .await
            .unwrap();
        assert_eq!(
            result.providers[0].diagnostics,
            [CatalogDiagnostic::RateLimited {
                retry_after_seconds: Some(123)
            }]
        );
    }
    assert_eq!(mock.calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn rejects_oversized_responses_and_enforces_anonymous_minute_budget() {
    let provider = CatalogProvider::SkillsMp;
    let mock = Mock::default();
    mock.seed(
        provider,
        [CatalogHttpResponse {
            status: 200,
            retry_after: None,
            body: vec![b' '; MAX_CATALOG_BODY_BYTES + 1],
        }],
    );
    let client = CatalogClient::new(&mock);
    let config = CatalogConfig::default();
    for i in 0..12 {
        let result = client
            .discover(&config, Some(&i.to_string()), Some("skillsmp"), |_| None)
            .await
            .unwrap();
        let expected = match i {
            0 => CatalogDiagnostic::ResponseTooLarge,
            1..=9 => CatalogDiagnostic::TransportFailure,
            _ => CatalogDiagnostic::RateBudgetExhausted,
        };
        assert_eq!(result.providers[0].diagnostics, [expected]);
    }
    assert_eq!(mock.calls.lock().unwrap().len(), 10);
}

#[tokio::test]
async fn groups_exact_origins_and_preserves_alternative_provenance_without_package_io() {
    let mock = Mock::default();
    let client = CatalogClient::new(&mock);
    let source = client
        .discover(
            &CatalogConfig::default(),
            Some("adobe-batch-edit-photos"),
            Some("openai-plugins"),
            |_| panic!("no auth"),
        )
        .await
        .unwrap();
    let Some(ResolutionCandidate::GitTreeSkill {
        repository,
        commit,
        path,
    }) = &source.groups[0].primary.item.resolution
    else {
        panic!("missing official locator")
    };
    assert_eq!(repository, "https://github.com/openai/plugins");
    assert_eq!(commit.len(), 40);
    assert_eq!(path, "plugins/adobe/skills/adobe-batch-edit-photos");
    let locator = format!("https://github.com/OpenAI/Plugins/tree/{commit}/{path}");
    let config = CatalogConfig::from_json(&serde_json::to_vec(&json!({"version":1,"custom":[
        {"id":"team", "label":"Team curated", "items":[{"id":"photos", "name":"Alternate name", "description":"adobe-batch-edit-photos", "github_skill_url":locator}]},
        {"id":"off", "label":"Disabled", "enabled":false, "items":[]}
    ]})).unwrap()).unwrap();
    mock.seed(CatalogProvider::SkillsMp, [response(200,json!({"success":true,"data":{"skills":[
        {"id":"third","name":"Another title","githubUrl":locator},
        {"id":"other-ref","name":"Another title","githubUrl":format!("https://github.com/openai/plugins/tree/main/{path}")}
    ],"pagination":{"page":1,"hasNext":false}}}))]);
    let result = client
        .discover(&config, Some("adobe-batch-edit-photos"), None, |_| None)
        .await
        .unwrap();
    let group = result
        .groups
        .iter()
        .find(|g| g.primary.item.external_id == "third")
        .unwrap();
    assert_eq!(group.primary.source_id, "skillsmp");
    assert_eq!(
        group
            .alternatives
            .iter()
            .map(|p| p.source_id.as_str())
            .collect::<Vec<_>>(),
        ["openai-plugins", "custom:team"]
    );
    assert!(result
        .groups
        .iter()
        .any(|g| g.primary.item.external_id == "other-ref"));
    assert!(result
        .providers
        .iter()
        .any(|p| p.id == "custom:off" && p.state == ProviderState::Disabled));
    assert!(mock
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|(_, url, _)| !url.contains("github.com")));
}

#[test]
fn custom_manifest_cannot_configure_transport_or_supply_unsafe_urls() {
    for raw in [
        r#"{"version":1,"credentials":"no"}"#,
        r#"{"version":1,"enabled":{"unknown":true}}"#,
        r#"{"version":1,"custom":[{"id":"team","label":"Team","items":[{"id":"x","name":"X","github_skill_url":"https://github.com@127.0.0.1/o/r/tree/ref/dir"}]}]}"#,
        r#"{"version":1,"custom":[{"id":"team","label":"Team","items":[{"id":"x","name":"X","github_skill_url":"https://github.com/o/r/tree/ref/../dir"}]}]}"#,
    ] {
        assert!(matches!(
            CatalogConfig::from_json(raw.as_bytes()),
            Err(CatalogDiagnostic::InvalidConfiguration)
        ));
    }
}

#[tokio::test]
async fn offline_and_exact_lookup_never_request_the_network() {
    use CatalogProvider::ClawHub;
    let mock = Mock::default();
    mock.seed(ClawHub, [response(200, json!({"results":[{"ownerHandle":"owner","slug":"notes","displayName":"Notes","version":"1.2.3"}]}))]);
    let client = CatalogClient::new(&mock);
    let config = cfg(&["clawhub"]);
    let cold = client.discover_offline(&config, "notes").await.unwrap();
    assert!(cold.groups.is_empty());
    assert!(mock.calls.lock().unwrap().is_empty());
    let online = client
        .discover(&config, Some("notes"), Some("clawhub"), |_| None)
        .await
        .unwrap();
    let id = refact_skills::search::catalog_candidates(&online)
        .next()
        .unwrap()
        .candidate_key();
    assert!(client.exact_candidate(&config, id.as_str()).is_some());
    assert!(client.exact_candidate(&cfg(&[]), id.as_str()).is_none());
    assert!(client.exact_candidate(&config, "sk1_invalid").is_none());
    let warm = client.discover_offline(&config, "notes").await.unwrap();
    assert_eq!(warm.groups.len(), 1);
    assert_eq!(mock.calls.lock().unwrap().len(), 1);
    let uncached = client
        .discover(&config, Some("unavailable"), Some("clawhub"), |_| None)
        .await
        .unwrap();
    assert!(uncached.groups.is_empty());
    assert!(uncached.providers[0]
        .diagnostics
        .contains(&CatalogDiagnostic::TransportFailure));
}
