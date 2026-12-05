// SK-20 wires the module into lib.rs and promotes serde_json from dev-dependencies.
#[path = "../src/catalog.rs"]
mod catalog;

use catalog::*;
use serde_json::{json, Value};

const FIXTURES: &str = include_str!("../../../../../docs/marketplace-catalog/fixtures.json");
const INVENTORY: &str = include_str!("../../../../../docs/marketplace-catalog/inventory.json");

fn normalize(
    provider: CatalogProvider,
    operation: CatalogOperation,
    requested: Option<&PageToken>,
    body: Value,
) -> CatalogPage {
    normalize_response(
        provider,
        operation,
        requested,
        DiscoveryResponse {
            status: 200,
            retry_after: None,
            body: &serde_json::to_vec(&body).unwrap(),
        },
    )
}

#[test]
fn verified_discovery_fixtures() {
    let fixtures: Value = serde_json::from_str(FIXTURES).unwrap();
    let mut tested = 0;
    for case in fixtures["cases"].as_array().unwrap() {
        if case["operation"] == "resolve"
            || matches!(
                case["provider_id"].as_str(),
                Some("skillmd" | "openai-plugins")
            )
        {
            continue;
        }
        let provider = serde_json::from_value(case["provider_id"].clone()).unwrap();
        let operation = serde_json::from_value(case["operation"].clone()).unwrap();
        let response = &case["response"];
        let request = case["request"].as_str().unwrap();
        // These are literal mock request targets; no URLs are fetched or decoded.
        let page = request.split_once('?').and_then(|(_, query)| {
            query.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                match key {
                    "cursor" => Some(PageToken::Cursor {
                        cursor: value.into(),
                    }),
                    "page" => Some(PageToken::Page {
                        page: value.parse().unwrap(),
                    }),
                    "offset" => Some(PageToken::Offset {
                        offset: value.parse().unwrap(),
                    }),
                    _ => None,
                }
            })
        });
        let retry_after =
            response["headers"]
                .as_object()
                .unwrap()
                .iter()
                .find_map(|(name, value)| {
                    if name.eq_ignore_ascii_case("retry-after") {
                        value.as_str()
                    } else {
                        None
                    }
                });
        let result = normalize_response(
            provider,
            operation,
            page.as_ref(),
            DiscoveryResponse {
                status: response["status"].as_u64().unwrap().try_into().unwrap(),
                retry_after,
                body: &serde_json::to_vec(&response["body"]).unwrap(),
            },
        );
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            case["expected"],
            "{}",
            case["id"]
        );
        tested += 1;
    }
    assert_eq!(tested, 10);
}

#[test]
fn discovery_and_package_capabilities_match_inventory() {
    let inventory: Value = serde_json::from_str(INVENTORY).unwrap();
    let mut tested = 0;
    for entry in inventory["providers"].as_array().unwrap() {
        if matches!(entry["id"].as_str(), Some("skillmd" | "openai-plugins")) {
            continue;
        }
        let provider: CatalogProvider = serde_json::from_value(entry["id"].clone()).unwrap();
        for (operation, key) in [
            (CatalogOperation::Browse, "browse"),
            (CatalogOperation::Search, "search"),
        ] {
            let access = match entry["operations"][key]["status"].as_str().unwrap() {
                "supported" => DiscoveryAccess::Anonymous,
                "provisioning-required" => DiscoveryAccess::ProvisioningRequired,
                "unsupported" => DiscoveryAccess::Unsupported,
                other => panic!("unexpected discovery status: {other}"),
            };
            assert_eq!(
                provider.discovery_access(operation),
                access,
                "{:?} {key}",
                provider
            );
        }
        let supported = entry["operations"]["resolve"]["status"] == "supported";
        assert_eq!(
            provider.package_support(),
            if supported {
                PackageSupport::CandidateLocators
            } else {
                PackageSupport::BrowsingOnly
            }
        );
        tested += 1;
    }
    assert_eq!(tested, 5);
}

#[test]
fn clawhub_preserves_source_order_and_qualified_identity_without_merging() {
    let result = normalize(
        CatalogProvider::ClawHub,
        CatalogOperation::Search,
        None,
        json!({
            "results": [
                {"slug":"notes","displayName":"Missing Owner","version":"1.2.3"},
                {"ownerHandle":"first","slug":"notes","displayName":"Same Name","version":null},
                {"ownerHandle":"first","slug":"notes","displayName":"Do Not Merge","version":"1.2.3"},
                {"ownerHandle":"second","slug":"notes","displayName":"Same Name","version":"1.2.3-beta.4+build.09"},
                {"ownerHandle":"first/notes","slug":"more","displayName":"Bad Identity","version":"1.2.3"},
                {"ownerHandle":"first","slug":"latest-only","displayName":"Floating Version","version":"latest","tags":{"latest":"9.0.0"}}
            ],
            "nextCursor": "ignore-for-bounded-search"
        }),
    );
    let identities: Vec<_> = result.items.iter().map(CatalogItem::identity).collect();
    assert_eq!(
        identities,
        vec![
            (CatalogProvider::ClawHub, "first/notes"),
            (CatalogProvider::ClawHub, "second/notes"),
            (CatalogProvider::ClawHub, "first/latest-only"),
        ]
    );
    assert_eq!(result.items[0].name, "Same Name");
    assert!(result.items[0].resolution.is_none());
    assert!(matches!(&result.items[1].resolution,
        Some(ResolutionCandidate::ClawHubVersion { owner_handle, slug, version })
        if owner_handle == "second" && slug == "notes" && version == "1.2.3-beta.4+build.09"));
    assert_eq!(result.items[2].version.as_deref(), Some("latest"));
    assert!(result.items[2].resolution.is_none());
    assert!(result.next_page.is_none());
    assert_eq!(
        result.diagnostics,
        [CatalogDiagnostic::SkippedRows {
            count: 2
        }]
    );
}

#[test]
fn only_github_tree_candidates_with_ref_and_path_leave_skillsmp() {
    let links = [
        "https://github.com/org/repo/tree/main/skills/notes",
        "https://github.com/org/repo",
        "https://github.com/org/repo/tree/main",
        "https://github.com/org/repo/blob/main/skills/notes/SKILL.md",
        "https://github.com.evil.test/org/repo/tree/main/skills/notes",
        "https://github.com@evil.test/org/repo/tree/main/skills/notes",
        "https://github.com/org/repo/tree/main/skills/../notes",
        "https://github.com/org/repo/tree/main/skills/%2Enotes",
        "https://github.com/org/repo/tree/main/skills/notes?token=untrusted",
        "https://github.com/org/repo/tree/main/skills/notes\\escape",
    ];
    let rows: Vec<_> = links
        .iter()
        .enumerate()
        .map(|(i, url)| {
            json!({
                "id": format!("opaque/{i}"),
                "name": "Unrelated Display Name",
                "description": "Line 1\nLine 2",
                "githubUrl": url,
                "skillUrl": "https://skillsmp.com/creators/notes?token=untrusted"
            })
        })
        .collect();
    let result = normalize(
        CatalogProvider::SkillsMp,
        CatalogOperation::Search,
        None,
        json!({
            "success": true,
            "data": {"skills": rows, "pagination": {"page": 1, "hasNext": false}}
        }),
    );
    assert_eq!(result.items.len(), links.len());
    assert!(result.diagnostics.is_empty());
    assert_eq!(result.items[0].external_id, "opaque/0");
    assert_eq!(
        result.items[0].description.as_deref(),
        Some("Line 1\nLine 2")
    );
    assert_eq!(
        result.items[0].resolution,
        Some(ResolutionCandidate::GitHubSkillUrl {
            url: links[0].into()
        })
    );
    assert!(result.items[1..]
        .iter()
        .all(|item| item.resolution.is_none()));
    assert!(result.items.iter().all(|item| item.catalog_url.is_none()));
}

#[test]
fn browsing_only_providers_never_promote_metadata_to_a_package() {
    let cases = [
        (
            CatalogProvider::SkillsSh,
            json!({ "data": [{
            "id":"example/notes", "name":"Notes", "url":"javascript:example", "installUrl":"https://github.com/org/repo/tree/main/skills/notes"
        }] }),
        ),
        (
            CatalogProvider::Smithery,
            json!({ "skills": [{
            "namespace":"example", "slug":"notes", "displayName":"Notes", "verified":true,
            "prompt":"not package content", "gitUrl":"https://github.com/org/repo/tree/main/skills/notes"
        }], "pagination": {"currentPage": 1, "totalPages": 1} }),
        ),
        (
            CatalogProvider::AgentSkillsCodes,
            json!({ "skills": [{
            "id":9007199254740993_u64, "name":"Notes", "slug":"../notes", "downloadUrl":"https://agentskills.codes/api/skills/download/1"
        }], "offset":0, "total":1 }),
        ),
    ];
    for (provider, body) in cases {
        let result = normalize(provider, CatalogOperation::Search, None, body);
        assert!(result.diagnostics.is_empty());
        assert_eq!(result.items.len(), 1);
        let item = &result.items[0];
        assert!(item.resolution.is_none());
        assert!(item.catalog_url.is_none());
        let expected_id = if provider == CatalogProvider::AgentSkillsCodes {
            "9007199254740993"
        } else {
            "example/notes"
        };
        assert_eq!(item.identity(), (provider, expected_id));
    }
}

#[test]
fn pagination_does_not_reissue_stale_tokens_or_advance_by_normalized_row_count() {
    let cursor = PageToken::Cursor {
        cursor: "opaque+token=/".into(),
    };
    let clawhub = |requested| {
        normalize(
            CatalogProvider::ClawHub,
            CatalogOperation::Browse,
            requested,
            json!({"items": [], "nextCursor": "opaque+token=/"}),
        )
    };
    assert_eq!(clawhub(None).next_page, Some(cursor.clone()));
    assert_eq!(
        clawhub(Some(&cursor)).diagnostics,
        [CatalogDiagnostic::InvalidPagination]
    );
    assert!(clawhub(Some(&cursor)).next_page.is_none());
    let smithery = |current| {
        normalize(
            CatalogProvider::Smithery,
            CatalogOperation::Search,
            Some(&PageToken::Page {
                page: 2,
            }),
            json!({"skills": [], "pagination": {"currentPage": current, "totalPages": 5}}),
        )
    };
    assert_eq!(
        smithery(2).next_page,
        Some(PageToken::Page {
            page: 3
        })
    );
    assert_eq!(
        smithery(1).diagnostics,
        [CatalogDiagnostic::InvalidPagination]
    );
    assert!(smithery(1).next_page.is_none());
    let rows =
        json!([{"id": 5, "name": "Notes"}, {"id": 5, "name": "Duplicate"}, {"name":"Invalid"}]);
    let agentskills = |total| {
        normalize(
            CatalogProvider::AgentSkillsCodes,
            CatalogOperation::Browse,
            Some(&PageToken::Offset {
                offset: 20,
            }),
            json!({"skills": rows, "limit": 10, "offset": 20, "total": total}),
        )
    };
    let result = agentskills(50);
    assert_eq!(result.items.len(), 1);
    assert_eq!(
        result.next_page,
        Some(PageToken::Offset {
            offset: 23
        })
    );
    assert!(agentskills(23).next_page.is_none());
    let empty = normalize(
        CatalogProvider::AgentSkillsCodes,
        CatalogOperation::Browse,
        None,
        json!({"skills": [], "limit": 10, "offset": 0, "total": 50}),
    );
    assert_eq!(empty, CatalogPage::default());
    let overflow = normalize(
        CatalogProvider::SkillsSh,
        CatalogOperation::Browse,
        Some(&PageToken::Page {
            page: u64::MAX,
        }),
        json!({"data": [], "pagination": {"page": u64::MAX, "hasMore": true}}),
    );
    assert_eq!(
        overflow,
        CatalogPage::with_diagnostic(CatalogDiagnostic::InvalidPagination)
    );
}

#[test]
fn malformed_pagination_does_not_discard_valid_items() {
    let result = normalize(
        CatalogProvider::ClawHub,
        CatalogOperation::Browse,
        None,
        json!({
            "items": [{"ownerHandle":"owner", "slug":"notes", "displayName":"Notes"}],
            "nextCursor": "A".repeat(2048)
        }),
    );
    assert_eq!(result.items.len(), 1);
    assert!(result.next_page.is_none());
    assert_eq!(result.diagnostics, [CatalogDiagnostic::InvalidPagination]);
}

#[test]
fn oversized_bodies_arrays_and_fields_are_bounded() {
    let raw = vec![b' '; MAX_CATALOG_BODY_BYTES + 1];
    let result = normalize_response(
        CatalogProvider::ClawHub,
        CatalogOperation::Search,
        None,
        DiscoveryResponse {
            status: 200,
            retry_after: None,
            body: &raw,
        },
    );
    assert_eq!(
        result,
        CatalogPage::with_diagnostic(CatalogDiagnostic::ResponseTooLarge)
    );
    let result = normalize(
        CatalogProvider::ClawHub,
        CatalogOperation::Search,
        None,
        json!({"results": vec![Value::Null; MAX_CATALOG_ROWS + 1]}),
    );
    assert_eq!(
        result,
        CatalogPage::with_diagnostic(CatalogDiagnostic::TooManyRows)
    );
    let result = normalize(
        CatalogProvider::SkillsSh,
        CatalogOperation::Search,
        None,
        json!({"data": [
            {"id": "x".repeat(1024), "name": "Skip long identity"},
            {"id": "valid/one", "name": "x".repeat(1024)},
            {"id": "valid/two", "name": "Skip\u{0000}control"},
            {"id": "valid/three", "name": "Retain row", "description": "x".repeat(4096), "url": format!("https://skills.sh/{}", vec!["a".repeat(100); 21].join("/"))}
        ]}),
    );
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].external_id, "valid/three");
    assert!(result.items[0].description.is_none());
    assert!(result.items[0].catalog_url.is_none());
    assert_eq!(
        result.diagnostics,
        [CatalogDiagnostic::SkippedRows {
            count: 3
        }]
    );
}

#[test]
fn failures_are_not_empty_successes_or_reflections_of_untrusted_body_text() {
    let page = |provider, status, body| {
        normalize_response(
            provider,
            CatalogOperation::Search,
            None,
            DiscoveryResponse {
                status,
                retry_after: None,
                body,
            },
        )
    };
    assert_eq!(
        page(CatalogProvider::ClawHub, 200, br#"{"results":[]}"#),
        CatalogPage::default()
    );
    let malformed = page(CatalogProvider::ClawHub, 200, br#"{"data":[]}"#);
    assert_eq!(
        malformed,
        CatalogPage::with_diagnostic(CatalogDiagnostic::InvalidResponse)
    );
    assert_eq!(
        page(CatalogProvider::ClawHub, 200, b"malformed synthetic JSON"),
        malformed
    );
    let failure = page(
        CatalogProvider::SkillsMp,
        200,
        br#"{"success":false,"error":{"message":"sensitive"}}"#,
    );
    assert_eq!(
        failure,
        CatalogPage::with_diagnostic(CatalogDiagnostic::ProviderFailure)
    );
    let failure = page(CatalogProvider::Smithery, 403, b"sensitive");
    assert_eq!(
        failure,
        CatalogPage::with_diagnostic(CatalogDiagnostic::ProvisioningRequired)
    );
    let failure = page(CatalogProvider::ClawHub, 403, b"sensitive");
    assert_eq!(
        failure,
        CatalogPage::with_diagnostic(CatalogDiagnostic::HttpFailure {
            status: 403
        })
    );
    let unsupported = normalize(
        CatalogProvider::SkillsMp,
        CatalogOperation::Browse,
        None,
        json!({}),
    );
    assert_eq!(
        unsupported,
        CatalogPage::with_diagnostic(CatalogDiagnostic::UnsupportedOperation)
    );
    let rate_limited = normalize_response(
        CatalogProvider::SkillsMp,
        CatalogOperation::Search,
        None,
        DiscoveryResponse {
            status: 429,
            retry_after: Some("18446744073709551616"),
            body: b"sensitive",
        },
    );
    assert_eq!(
        rate_limited,
        CatalogPage::with_diagnostic(CatalogDiagnostic::RateLimited {
            retry_after_seconds: None
        })
    );
}
