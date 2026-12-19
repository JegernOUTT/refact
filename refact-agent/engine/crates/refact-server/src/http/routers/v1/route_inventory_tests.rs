use std::collections::BTreeSet;

use axum::body::Body;
use axum::extract::MatchedPath;
use axum::http::{header, Method, Request, StatusCode};
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::Router;
use refact_runtime_api::caller::{Account, AccountId, AccountRole, Caller, MultiUserMode};
use refact_runtime_api::event_bus::topic_access::AccessClass;
use refact_runtime_api::route_access::role_policy::{
    decide_route_access, ItemDecision, PathDecision, RoleDecision, ScopeEvidence, ScopeKind,
};
use refact_runtime_api::route_access::{
    route_access_class, RouteMethod, ANONYMOUS_UI_ROUTES, IMPLICIT_METHODS,
    PROVIDER_MANAGEMENT_ROUTES, ROUTE_CLASSES, UNCLASSIFIED_ROOT_ROUTES,
};
use tower::ServiceExt;

use crate::app_state::AppState;

const PROBE_HEADER: &str = "x-route-inventory-probe";
const V1: &str = "/v1";

const ROUTE_METHODS: [RouteMethod; 8] = [
    RouteMethod::Get,
    RouteMethod::Head,
    RouteMethod::Post,
    RouteMethod::Put,
    RouteMethod::Patch,
    RouteMethod::Delete,
    RouteMethod::Options,
    RouteMethod::Trace,
];

type Pair = (String, String);

#[derive(Debug, Default, PartialEq, Eq)]
struct Gaps {
    unclassified: BTreeSet<Pair>,
    stale: BTreeSet<Pair>,
}

fn http_method(method: RouteMethod) -> Method {
    match method {
        RouteMethod::Get => Method::GET,
        RouteMethod::Head => Method::HEAD,
        RouteMethod::Post => Method::POST,
        RouteMethod::Put => Method::PUT,
        RouteMethod::Patch => Method::PATCH,
        RouteMethod::Delete => Method::DELETE,
        RouteMethod::Options => Method::OPTIONS,
        RouteMethod::Trace => Method::TRACE,
    }
}

fn route_method(method: &str) -> RouteMethod {
    *ROUTE_METHODS
        .iter()
        .find(|&&candidate| http_method(candidate).as_str() == method)
        .unwrap_or_else(|| panic!("unexpected method {method}"))
}

fn pair(method: RouteMethod, template: &str) -> Pair {
    (http_method(method).to_string(), template.to_string())
}

async fn probe(request: Request<Body>, _next: Next<Body>) -> Response {
    let matched = request
        .extensions()
        .get::<MatchedPath>()
        .expect("the probe must run on a matched route")
        .as_str();
    (StatusCode::NO_CONTENT, [(PROBE_HEADER, matched)]).into_response()
}

fn declared_templates(router: &Router) -> Vec<String> {
    let debug = format!("{router:?}");
    let path_router = debug
        .split_once("path_router: PathRouter {")
        .and_then(|(_, rest)| rest.split_once("fallback_router:"))
        .map(|(section, _)| section)
        .expect("router debug output has a path router before its fallback router");
    let paths = path_router
        .split_once("node: Node { paths: {")
        .and_then(|(_, rest)| rest.split_once('}'))
        .map(|(paths, _)| paths)
        .expect("path router lists its paths");
    paths
        .split(", RouteId(")
        .map(|entry| {
            let (_, quoted) = entry
                .split_once("): \"")
                .unwrap_or_else(|| panic!("unexpected path entry {entry:?}"));
            let template = quoted
                .strip_suffix('"')
                .unwrap_or_else(|| panic!("unexpected path entry {entry:?}"));
            assert!(!template.contains(['"', '\\']), "{template}");
            template.to_string()
        })
        .collect()
}

fn concrete_uri(template: &str) -> String {
    template
        .split('/')
        .map(|segment| {
            if segment.starts_with(':') {
                "route-probe".to_string()
            } else if segment.starts_with('*') {
                "route-probe/tail".to_string()
            } else {
                segment.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn mounted_routes(router: Router) -> BTreeSet<Pair> {
    let templates = declared_templates(&router);
    assert!(!templates.is_empty());
    let mut router = router.route_layer(from_fn(probe));
    let mut mounted = BTreeSet::new();
    for template in templates {
        let uri = concrete_uri(&template);
        let before = mounted.len();
        for method in ROUTE_METHODS {
            let response = (&mut router)
                .oneshot(
                    Request::builder()
                        .method(http_method(method))
                        .uri(&uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let matched = response
                .headers()
                .get(PROBE_HEADER)
                .unwrap_or_else(|| panic!("{method:?} {uri} did not reach the route probe"));
            assert_eq!(matched.to_str().unwrap(), template, "{method:?} {uri}");
            assert_eq!(
                response.status(),
                StatusCode::NO_CONTENT,
                "{method:?} {uri}"
            );
            if !response.headers().contains_key(header::ALLOW) {
                assert!(
                    mounted.insert(pair(method, &template)),
                    "{method:?} {template}"
                );
            }
        }
        assert!(
            mounted.len() > before,
            "no registered method for {template}"
        );
    }
    mounted
}

fn inventoried() -> BTreeSet<Pair> {
    let v1 = PROVIDER_MANAGEMENT_ROUTES
        .iter()
        .copied()
        .chain(
            ROUTE_CLASSES
                .iter()
                .map(|&(method, template, _)| (method, template)),
        )
        .map(|(method, template)| (method, format!("{V1}{template}")));
    let root = ANONYMOUS_UI_ROUTES
        .iter()
        .chain(UNCLASSIFIED_ROOT_ROUTES.iter())
        .map(|&(method, template)| (method, template.to_string()));
    let mut pairs = BTreeSet::new();
    for (method, template) in v1.chain(root) {
        assert!(
            pairs.insert(pair(method, &template)),
            "{method:?} {template}"
        );
        for &(implicit, served_by) in &IMPLICIT_METHODS {
            if served_by == method {
                assert!(
                    pairs.insert(pair(implicit, &template)),
                    "{implicit:?} {template}"
                );
            }
        }
    }
    pairs
}

fn coverage_gaps(mounted: &BTreeSet<Pair>) -> Gaps {
    let inventoried = inventoried();
    Gaps {
        unclassified: mounted.difference(&inventoried).cloned().collect(),
        stale: inventoried.difference(mounted).cloned().collect(),
    }
}

fn mounted_v1_class(method: &str, template: &str) -> Option<AccessClass> {
    let relative = template
        .strip_prefix(V1)
        .unwrap_or_else(|| panic!("{template} is not under {V1}"));
    route_access_class(route_method(method), relative)
}

async fn engine_router() -> Router {
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    assert_eq!(
        crate::wiring::http::registered()
            .into_iter()
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["refact-server", "refact-features", "integrations", "buddy"])
    );
    crate::http::routers::make_refact_http_server(app)
}

fn account(role: AccountRole) -> Caller {
    Caller::Account(Account {
        id: AccountId::new("route-inventory-account").unwrap(),
        role,
    })
}

fn decide(
    caller: &Caller,
    method: &str,
    template: &str,
    scope: Option<&ScopeEvidence>,
) -> RoleDecision {
    let method = route_method(method);
    let relative = template.strip_prefix(V1).unwrap_or(template);
    decide_route_access(
        MultiUserMode::On,
        caller,
        Some(method),
        route_access_class(method, relative),
        scope,
    )
}

#[tokio::test]
async fn every_mounted_route_has_exactly_one_inventory_entry() {
    let mounted = mounted_routes(engine_router().await).await;
    assert!(mounted.len() > 500, "{}", mounted.len());
    assert_eq!(coverage_gaps(&mounted), Gaps::default());
    for (method, template) in &mounted {
        if template.starts_with("/v1/") {
            assert!(
                mounted_v1_class(method, template).is_some(),
                "{method} {template}"
            );
        } else {
            assert_eq!(
                route_access_class(route_method(method), template),
                None,
                "{method} {template}"
            );
        }
    }
}

#[tokio::test]
async fn routes_added_without_a_class_and_stale_entries_are_reported() {
    let router = engine_router()
        .await
        .route("/v1/route-inventory/unclassified", post(|| async {}))
        .route("/v1/files/read", patch(|| async {}));
    let gaps = coverage_gaps(&mounted_routes(router).await);
    assert_eq!(
        gaps.unclassified,
        BTreeSet::from([
            pair(RouteMethod::Post, "/v1/route-inventory/unclassified"),
            pair(RouteMethod::Patch, "/v1/files/read"),
        ])
    );
    assert!(gaps.stale.is_empty(), "{:?}", gaps.stale);
    for (method, template) in &gaps.unclassified {
        assert_eq!(mounted_v1_class(method, template), None);
        for role in [AccountRole::User, AccountRole::Admin] {
            assert_eq!(
                decide(&account(role), method, template, None),
                RoleDecision::Deny,
                "{method} {template}"
            );
        }
    }

    let partial = Router::new().route("/v1/files/read", get(|| async {}));
    let gaps = coverage_gaps(&mounted_routes(partial).await);
    assert!(gaps.unclassified.is_empty(), "{:?}", gaps.unclassified);
    assert_eq!(gaps.stale.len(), inventoried().len() - 2);
    assert!(gaps
        .stale
        .contains(&pair(RouteMethod::Post, "/v1/files/write")));
    assert!(gaps.stale.contains(&pair(RouteMethod::Get, "/index.html")));
    assert!(!gaps
        .stale
        .contains(&pair(RouteMethod::Get, "/v1/files/read")));
    assert!(!gaps
        .stale
        .contains(&pair(RouteMethod::Head, "/v1/files/read")));
}

#[tokio::test]
async fn head_is_served_and_classified_exactly_where_get_is_registered() {
    let mounted = mounted_routes(engine_router().await).await;
    let templates: BTreeSet<&String> = mounted.iter().map(|(_, template)| template).collect();
    for template in templates {
        let served = |method: RouteMethod| mounted.contains(&pair(method, template));
        assert_eq!(
            served(RouteMethod::Head),
            served(RouteMethod::Get),
            "{template}"
        );
        if template.starts_with("/v1/") && served(RouteMethod::Get) {
            assert_eq!(
                mounted_v1_class("HEAD", template),
                mounted_v1_class("GET", template),
                "{template}"
            );
        }
    }
}

#[tokio::test]
async fn mounted_terminal_routes_allow_admins_but_not_members_with_grants() {
    let mounted = mounted_routes(engine_router().await).await;
    for template in [
        "/v1/exec/spawn",
        "/v1/exec/:process_id/stdin",
        "/v1/exec/:process_id/resize",
        "/v1/exec/:process_id/kill",
    ] {
        assert!(mounted.contains(&pair(RouteMethod::Post, template)));
        for (caller, expected) in [
            (Caller::Owner, RoleDecision::Allow),
            (account(AccountRole::Admin), RoleDecision::Allow),
            (account(AccountRole::User), RoleDecision::Deny),
            (Caller::Unauthenticated, RoleDecision::Deny),
        ] {
            for scope in [None, Some(ScopeEvidence::Chat(ItemDecision::Granted))] {
                assert_eq!(
                    decide(&caller, "POST", template, scope.as_ref()),
                    expected,
                    "{caller:?} {template} {scope:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn project_browser_is_shared_with_admins_but_not_chat_grantees() {
    let mounted = mounted_routes(engine_router().await).await;
    assert!(mounted.contains(&pair(RouteMethod::Post, "/v1/browser/project/start")));
    assert!(mounted.contains(&pair(RouteMethod::Post, "/v1/browser/project/tab")));
    for (method, template) in &mounted {
        if !template.starts_with("/v1/browser/project/") {
            continue;
        }
        for (caller, expected) in [
            (Caller::Owner, RoleDecision::Allow),
            (account(AccountRole::Admin), RoleDecision::Allow),
            (account(AccountRole::User), RoleDecision::Deny),
            (Caller::Unauthenticated, RoleDecision::Deny),
        ] {
            for scope in [None, Some(ScopeEvidence::Chat(ItemDecision::Granted))] {
                assert_eq!(
                    decide(&caller, method, template, scope.as_ref()),
                    expected,
                    "{caller:?} {method} {template} {scope:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn mounted_host_routes_are_owner_only() {
    let mounted = mounted_routes(engine_router().await).await;
    let scopes = [
        None,
        Some(ScopeEvidence::Chat(ItemDecision::Granted)),
        Some(ScopeEvidence::Task(ItemDecision::Granted)),
        Some(ScopeEvidence::Workspace(PathDecision::Validated)),
        Some(ScopeEvidence::OwnList(
            AccountId::new("route-inventory-account").unwrap(),
        )),
    ];
    let host: Vec<&Pair> = mounted
        .iter()
        .filter(|(method, template)| {
            template.starts_with("/v1/")
                && mounted_v1_class(method, template) == Some(AccessClass::Host)
        })
        .collect();
    for expected in [
        pair(RouteMethod::Post, "/v1/tools-execute"),
        pair(RouteMethod::Get, "/v1/graceful-shutdown"),
        pair(RouteMethod::Head, "/v1/graceful-shutdown"),
        pair(RouteMethod::Post, "/v1/graceful-shutdown"),
        pair(RouteMethod::Post, "/v1/browser/start"),
        pair(RouteMethod::Post, "/v1/browser-settings/reveal-launch"),
        pair(RouteMethod::Post, "/v1/lsp-add-folder"),
        pair(RouteMethod::Post, "/v1/sync-files-extract-tar"),
        pair(RouteMethod::Post, "/v1/hooks/fire"),
    ] {
        assert!(host.contains(&&expected), "{expected:?}");
    }
    for (method, template) in host {
        for scope in &scopes {
            assert_eq!(
                decide(&Caller::Owner, method, template, scope.as_ref()),
                RoleDecision::Allow
            );
            for caller in [
                account(AccountRole::Admin),
                account(AccountRole::User),
                Caller::Unauthenticated,
            ] {
                assert_eq!(
                    decide(&caller, method, template, scope.as_ref()),
                    RoleDecision::Deny,
                    "{caller:?} {method} {template} {scope:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn collaboration_routes_are_mounted_only_with_their_classified_methods() {
    let mounted = mounted_routes(engine_router().await).await;
    let thread = "/v1/chats/:chat_id/collaboration";
    let inbox = "/v1/collaboration/inbox";
    let found: BTreeSet<Pair> = mounted
        .iter()
        .filter(|(_, template)| template.contains("collaboration"))
        .cloned()
        .collect();
    assert_eq!(
        found,
        BTreeSet::from([
            pair(RouteMethod::Get, thread),
            pair(RouteMethod::Head, thread),
            pair(RouteMethod::Post, thread),
            pair(RouteMethod::Get, inbox),
            pair(RouteMethod::Head, inbox),
        ])
    );
    let user = account(AccountRole::User);
    for (method, template) in &found {
        let (class, scope) = if template == thread {
            (AccessClass::Chat, ScopeKind::Chat)
        } else {
            (AccessClass::OwnList, ScopeKind::OwnList)
        };
        assert_eq!(mounted_v1_class(method, template), Some(class));
        assert_eq!(
            decide(&user, method, template, None),
            RoleDecision::RequireScope(scope),
            "{method} {template}"
        );
        assert_eq!(
            decide(&Caller::Unauthenticated, method, template, None),
            RoleDecision::Deny
        );
        assert_eq!(
            decide(&account(AccountRole::Admin), method, template, None),
            RoleDecision::Allow
        );
    }
}

#[tokio::test]
async fn representative_mounted_routes_refuse_users_outside_their_class() {
    let mounted = mounted_routes(engine_router().await).await;
    let user = account(AccountRole::User);
    let admin = account(AccountRole::Admin);
    let cases = [
        (
            "POST",
            "/v1/at-command-execute",
            None,
            RoleDecision::RequireScope(ScopeKind::Chat),
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/at-command-execute",
            Some(ScopeEvidence::Chat(ItemDecision::Refused)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/at-command-execute",
            Some(ScopeEvidence::Chat(ItemDecision::Granted)),
            RoleDecision::Allow,
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/trajectory-compress",
            Some(ScopeEvidence::Chat(ItemDecision::Granted)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/web-search-settings",
            None,
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "GET",
            "/v1/trajectories/:id",
            None,
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "GET",
            "/v1/trajectories/all",
            None,
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/knowledge/read-memory",
            None,
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "HEAD",
            "/v1/code-intel/overview",
            None,
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "GET",
            "/v1/code-intel/overview",
            None,
            RoleDecision::Allow,
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/git/push",
            Some(ScopeEvidence::Workspace(PathDecision::Validated)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "GET",
            "/v1/files/read",
            Some(ScopeEvidence::Workspace(PathDecision::Rejected)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/chats/:chat_id/commands",
            None,
            RoleDecision::RequireScope(ScopeKind::Chat),
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/chats/:chat_id/commands",
            Some(ScopeEvidence::Chat(ItemDecision::Refused)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "DELETE",
            "/v1/tasks/:task_id",
            Some(ScopeEvidence::Chat(ItemDecision::Granted)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/chats",
            None,
            RoleDecision::RequireScope(ScopeKind::Chat),
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/chats",
            Some(ScopeEvidence::Chat(ItemDecision::Refused)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/tasks",
            None,
            RoleDecision::RequireScope(ScopeKind::Task),
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/tasks",
            Some(ScopeEvidence::Task(ItemDecision::Refused)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "GET",
            "/v1/event-bus",
            None,
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "GET",
            "/v1/chats/:chat_id/collaboration",
            None,
            RoleDecision::RequireScope(ScopeKind::Chat),
            RoleDecision::Allow,
        ),
        (
            "POST",
            "/v1/chats/:chat_id/collaboration",
            Some(ScopeEvidence::Chat(ItemDecision::Refused)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "GET",
            "/v1/collaboration/inbox",
            None,
            RoleDecision::RequireScope(ScopeKind::OwnList),
            RoleDecision::Allow,
        ),
        (
            "GET",
            "/v1/collaboration/inbox",
            Some(ScopeEvidence::Chat(ItemDecision::Granted)),
            RoleDecision::Deny,
            RoleDecision::Allow,
        ),
        (
            "OPTIONS",
            "/v1/files/read",
            None,
            RoleDecision::Deny,
            RoleDecision::Deny,
        ),
    ];
    for (method, template, scope, user_expected, admin_expected) in &cases {
        let registered = mounted.contains(&(method.to_string(), template.to_string()));
        assert_eq!(registered, *method != "OPTIONS", "{method} {template}");
        assert_eq!(
            decide(&user, method, template, scope.as_ref()),
            *user_expected,
            "user {method} {template}"
        );
        assert_eq!(
            decide(&admin, method, template, scope.as_ref()),
            *admin_expected,
            "admin {method} {template}"
        );
        assert_eq!(
            decide(&Caller::Owner, method, template, scope.as_ref()),
            RoleDecision::Allow
        );
        assert_eq!(
            decide(&Caller::Unauthenticated, method, template, scope.as_ref()),
            RoleDecision::Deny
        );
    }
    for &(method, template) in ANONYMOUS_UI_ROUTES
        .iter()
        .chain(UNCLASSIFIED_ROOT_ROUTES.iter())
    {
        assert!(mounted.contains(&pair(method, template)), "{template}");
        assert_eq!(
            decide(
                &Caller::Unauthenticated,
                http_method(method).as_str(),
                template,
                None
            ),
            RoleDecision::Deny,
            "{template}"
        );
        assert_eq!(
            decide(&user, http_method(method).as_str(), template, None),
            RoleDecision::Deny,
            "{template}"
        );
    }
}
