use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::ConnectInfo;
use axum::response::Response;
use axum::Router;
use hyper::http::header;
use hyper::{Body, Request, StatusCode};
use refact_app::daemon::{
    config::DaemonConfig, events::EventBus, server::make_router, state::DaemonState,
};
use refact_auth_core::{AccountStore, AdministrationActor, MultiUserMode};
use serde_json::{json, Value};
use tower::ServiceExt;

const ORIGIN: &str = "http://daemon.test:8488";
const REMOTE: &str = "192.0.2.44:5211";
const LOCAL: &str = "127.0.0.1:5211";
const WHOAMI: &str = "/v1/auth/whoami";
const TRANSPORT: &str = "fixture-transport";
const BASIC: &str = "Basic bGFuLXVzZXI6bGFuLXBhc3M=";

struct Daemon {
    dir: tempfile::TempDir,
    state: Arc<DaemonState>,
    store: AccountStore,
    router: Router,
}

impl Daemon {
    fn new(legacy: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = DaemonConfig {
            bind: "0.0.0.0".into(),
            ..Default::default()
        };
        if legacy {
            config.auth.enabled = true;
            config.auth.token = Some(TRANSPORT.into());
            config.auth.username = Some("lan-user".into());
            config.auth.password = Some("lan-pass".into());
        }
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some(TRANSPORT.into()),
            dir.path().to_owned(),
            8488,
        );
        let router = make_router(state.clone(), 8488);
        let store = AccountStore::new(dir.path().join("multiuser.json")).unwrap();
        Self {
            dir,
            state,
            router,
            store,
        }
    }

    async fn send(
        &self,
        peer: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "daemon.test:8488")
            .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        for &(name, value) in headers {
            builder = builder.header(name, value);
        }
        self.router
            .clone()
            .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    async fn get(&self, path: &str, headers: &[(&str, &str)]) -> Response {
        self.send(REMOTE, "GET", path, headers, "").await
    }
}

async fn json_response(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn legacy_owner_and_ide_compatibility_across_live_mode_changes() {
    let daemon = Daemon::new(true);
    let before = daemon.get(WHOAMI, &[]).await;
    assert_eq!(before.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        before.headers()[header::WWW_AUTHENTICATE],
        r#"Basic realm="Refact daemon""#
    );
    let credentials = ["Bearer fixture-transport", BASIC];
    for credential in credentials {
        let who = json_response(daemon.get(WHOAMI, &[("authorization", credential)]).await).await;
        assert_eq!(
            who,
            json!({
                "mode":"off", "caller":{"kind":"owner","account":null},
                "projectId":null, "setupAllowed":false, "workspaceSyncAllowed":false,
            })
        );
    }
    let account = daemon
        .store
        .bootstrap_first_admin("admin", "fixture-admin")
        .unwrap();
    for credential in credentials {
        let who = json_response(
            daemon
                .get("/daemon/v1/auth/whoami", &[("authorization", credential)])
                .await,
        )
        .await;
        assert_eq!(who["mode"], "on");
        assert_eq!(who["caller"]["kind"], "owner");
        assert_eq!(who["caller"]["account"]["id"], account.id().as_str());
        assert_eq!(who["projectId"], Value::Null);
    }
    for origin in ["vscode-webview://8a40-bfaa-1111", "http://refactai"] {
        let who = json_response(
            daemon
                .send(LOCAL, "GET", WHOAMI, &[("origin", origin)], "")
                .await,
        )
        .await;
        assert_eq!(who["caller"]["kind"], "owner");
    }
    for (peer, headers) in [
        (LOCAL, vec![("x-forwarded-for", "192.0.2.2")]),
        (LOCAL, vec![("forwarded", "for=192.0.2.2")]),
        (
            REMOTE,
            vec![
                ("x-refact-multiuser-caller", "owner"),
                ("x-refact-worker-forward", "fake"),
            ],
        ),
    ] {
        let who = json_response(daemon.send(peer, "GET", WHOAMI, &headers, "").await).await;
        assert_eq!(who["caller"], json!({"kind":"unauthenticated"}));
        let denied = daemon
            .send(peer, "GET", "/daemon/v1/logs", &headers, "")
            .await;
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        assert!(!denied.headers().contains_key(header::WWW_AUTHENTICATE));
        let body = hyper::body::to_bytes(denied.into_body()).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"code":"unauthorized"})
        );
    }
    let disabled = daemon
        .send(
            REMOTE,
            "POST",
            "/v1/auth/disable",
            &[("authorization", BASIC), ("origin", ORIGIN)],
            "",
        )
        .await;
    assert_eq!(disabled.status(), StatusCode::NO_CONTENT);
    assert_eq!(daemon.store.state().unwrap().mode(), MultiUserMode::Off);
    assert_eq!(
        daemon.get(WHOAMI, &[]).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn dashboard_form_login_scopes_admin_and_prevents_unsafe_lan_disable() {
    let daemon = Daemon::new(false);
    let owner = daemon
        .store
        .bootstrap_first_admin("admin", "fixture-admin")
        .unwrap();
    let transport = [("authorization", "Bearer fixture-transport")];
    let who = json_response(daemon.get(WHOAMI, &transport).await).await;
    assert_eq!(who["caller"]["kind"], "owner");
    let dashboard = daemon.get("/", &[]).await;
    assert_eq!(dashboard.headers()["referrer-policy"], "same-origin");
    assert_eq!(
        daemon.get(WHOAMI, &[]).await.headers()["referrer-policy"],
        "no-referrer"
    );
    let login = "username=admin&password=fixture-admin";
    let form = ("content-type", "application/x-www-form-urlencoded");
    for headers in [vec![form], vec![form, ("origin", "http://other.test")]] {
        let denied = daemon
            .send(REMOTE, "POST", "/v1/auth/login", &headers, login)
            .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert!(!denied.headers().contains_key(header::SET_COOKIE));
    }
    let signed = daemon
        .send(
            REMOTE,
            "POST",
            "/v1/auth/login",
            &[form, ("origin", ORIGIN)],
            login,
        )
        .await;
    assert_eq!(signed.status(), StatusCode::SEE_OTHER);
    assert_eq!(signed.headers()[header::LOCATION], "/");
    let cookie = signed.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    assert!(cookie.starts_with("refact_session="));
    let session = [("cookie", cookie)];
    let who = json_response(daemon.get(WHOAMI, &session).await).await;
    assert_eq!(who["caller"]["kind"], "account");
    assert_eq!(who["caller"]["account"]["role"], "admin");
    let users = json_response(daemon.get("/v1/users", &session).await).await;
    assert_eq!(users["accounts"][0]["id"], owner.id().as_str());
    assert_eq!(users["accounts"][0]["access"], Value::Null);
    std::fs::create_dir_all(daemon.dir.path().join("logs")).unwrap();
    std::fs::write(
        daemon.dir.path().join("logs/daemon.log"),
        "healthy\nfixture-transport\n#/join/example\n/v1/shared/example\n",
    )
    .unwrap();
    let logs = daemon.get("/daemon/v1/logs", &session).await;
    assert_eq!(logs.status(), StatusCode::OK);
    assert_eq!(
        hyper::body::to_bytes(logs.into_body()).await.unwrap(),
        "healthy\n[redacted]\n[redacted]\n[redacted]\n"
    );
    for path in [
        "/daemon/v1/shutdown",
        "/daemon/v1/restart",
        "/daemon/v1/settings",
        "/daemon/v1/host",
        "/daemon/v1/runtime/select",
        "/daemon/v1/update/install",
        "/daemon/v1/projects/open",
        "/daemon/v1/auth/disable",
        "/v1/auth/disable",
    ] {
        let result = daemon
            .send(
                REMOTE,
                "POST",
                path,
                &[
                    ("origin", ORIGIN),
                    ("cookie", cookie),
                    ("x-refact-multiuser-disable", "allowed"),
                ],
                "",
            )
            .await;
        assert_eq!(result.status(), StatusCode::FORBIDDEN, "{path}");
    }
    assert!(!daemon.state.is_shutting_down());
    assert_eq!(daemon.store.state().unwrap().mode(), MultiUserMode::On);
    let logout = daemon
        .send(
            REMOTE,
            "POST",
            "/v1/auth/logout",
            &[("cookie", cookie), ("origin", ORIGIN)],
            "",
        )
        .await;
    assert_eq!(logout.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        daemon.get("/v1/users", &session).await.status(),
        StatusCode::UNAUTHORIZED
    );
    daemon
        .store
        .set_mode(AdministrationActor::VerifiedHostOwner, MultiUserMode::Off)
        .unwrap();
    for headers in [&[][..], &transport[..]] {
        assert_eq!(
            daemon.get("/daemon/v1/logs", headers).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        daemon
            .send(
                LOCAL,
                "GET",
                "/daemon/v1/logs",
                &[("x-forwarded-for", "192.0.2.44")],
                ""
            )
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
}
