use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll, Wake, Waker};
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::{Body, HttpBody};
use axum::http::{header, Request, StatusCode};
use axum::response::{sse::Event, Response, Sse};
use axum::routing::{any, get};
use axum::{Extension, Json};
use futures::{stream, StreamExt};
use refact_lsp::http::multiuser::PairedDevice;
use tower::ServiceExt;

use crate::host::auth_tokens::browser_origin::TrustedTransport;
use super::*;

const HOST: &str = "host.local:8443";
const ORIGIN: &str = "https://host.local:8443";
const CLAIM: &str = "/_refact/pair/claim";
const EXCHANGE: &str = "/_refact/pair/exchange";

fn router(pairing: &Pairing) -> Router {
    let inner = Router::new()
        .route(
            "/",
            any(|request: Request<Body>| async move {
                let id = request
                    .extensions()
                    .get::<PairedDevice>()
                    .map(|d| d.0.clone());
                let cookies: Vec<_> = request
                    .headers()
                    .get_all(header::COOKIE)
                    .iter()
                    .map(|h| h.to_str().unwrap())
                    .collect();
                Json(json!({"id":id, "cookies":cookies}))
            }),
        )
        .route(
            "/events",
            get(|_: Extension<PairedDevice>| async {
                Sse::new(
                    stream::iter([Ok::<_, Infallible>(Event::default().data("ready"))])
                        .chain(stream::pending()),
                )
            }),
        );
    pairing.wrap(inner)
}

fn post(path: &str, data: &Value) -> Request<Body> {
    Request::post(path)
        .extension(TrustedTransport::Https)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

fn with_cookie(path: &str, cookie: &str) -> Request<Body> {
    Request::get(path)
        .extension(TrustedTransport::Https)
        .header(header::HOST, HOST)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap()
}

async fn send(app: &Router, request: Request<Body>, status: StatusCode) -> Response {
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
    assert!(!response
        .headers()
        .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    if status != StatusCode::OK {
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
    response
}

async fn body(response: Response) -> Value {
    serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap()).unwrap()
}

async fn invite(pairing: &Pairing) -> Value {
    let invite = pairing.invite(ORIGIN).await.unwrap();
    let token = invite["url"]
        .as_str()
        .unwrap()
        .strip_prefix("https://host.local:8443/_refact/pair#")
        .unwrap();
    assert_eq!(token.len(), 32);
    json!({"token":token,"name":"Personal phone"})
}

fn proof(claim: &Value) -> Value {
    json!({"id":claim["id"],"secret":claim["secret"]})
}

async fn approve(pairing: &Pairing, app: &Router) -> Value {
    let data = invite(pairing).await;
    let claim = body(send(app, post(CLAIM, &data), StatusCode::OK).await).await;
    pairing
        .decide(claim["id"].as_str().unwrap(), claim["code"].as_str())
        .await
        .unwrap();
    claim
}

async fn exchange(app: &Router, claim: &Value) -> String {
    exchange_for(app, claim, "daemon").await
}

async fn exchange_for(app: &Router, claim: &Value, scope: &str) -> String {
    let response = send(app, post(EXCHANGE, &proof(claim)), StatusCode::OK).await;
    let value = &response.headers()[header::SET_COOKIE];
    assert!(value.is_sensitive());
    let cookie = value.to_str().unwrap();
    assert!(cookie.starts_with(&format!("__Host-refact-device-{scope}=")));
    for attr in ["Secure", "HttpOnly", "Path=/", "SameSite=Strict"] {
        assert_eq!(cookie.split("; ").filter(|a| *a == attr).count(), 1);
    }
    assert!(!cookie.contains("Domain="));
    let credential = cookie.split_once(';').unwrap().0.to_owned();
    assert_eq!(body(response).await, json!({"paired":true}));
    credential
}

#[tokio::test]
async fn invitation_is_bound_to_https_origin_and_unique_browser_proof() {
    let dir = tempfile::tempdir().unwrap();
    let pairing = Pairing::new(dir.path().into(), "daemon");
    let app = router(&pairing);
    let data = invite(&pairing).await;
    let response = send(&app, with_cookie("/_refact/pair", ""), StatusCode::OK).await;
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert!(response.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("frame-ancestors 'none'"));
    let mut plain = post(CLAIM, &data);
    plain.extensions_mut().remove::<TrustedTransport>();
    send(&app, plain, StatusCode::FORBIDDEN).await;
    let mut missing = post(CLAIM, &data);
    missing.headers_mut().remove(header::ORIGIN);
    send(&app, missing, StatusCode::FORBIDDEN).await;
    for (name, value) in [
        ("origin", "https://other.local"),
        ("x-forwarded-for", "127.0.0.1"),
        ("forwarded", "proto=https"),
    ] {
        let mut req = post(CLAIM, &data);
        req.headers_mut().insert(name, value.parse().unwrap());
        send(&app, req, StatusCode::FORBIDDEN).await;
    }
    let mut alias = post(CLAIM, &data);
    alias
        .headers_mut()
        .insert(header::HOST, "other.local".parse().unwrap());
    alias
        .headers_mut()
        .insert(header::ORIGIN, "https://other.local".parse().unwrap());
    send(&app, alias, StatusCode::FORBIDDEN).await;
    let oversized = json!({"token":"a".repeat(2000), "name":"Phone"});
    send(&app, post(CLAIM, &oversized), StatusCode::BAD_REQUEST).await;
    let bad_name = json!({"token":data["token"],"name":"<script>"});
    send(&app, post(CLAIM, &bad_name), StatusCode::FORBIDDEN).await;
    let response = send(&app, post(CLAIM, &data), StatusCode::OK).await;
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let claim = body(response).await;
    send(&app, post(CLAIM, &data), StatusCode::FORBIDDEN).await;
    let id = claim["id"].as_str().unwrap();
    let code = claim["code"].as_str().unwrap();
    assert!(code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()));
    assert!(claim["secret"].as_str().is_some_and(|s| s.len() == 32));
    assert_ne!(claim["secret"], data["token"]);
    let (devices, pending) = pairing.snapshot().await.unwrap();
    assert_eq!(devices, json!([]));
    assert_eq!(
        pending,
        json!([{"name":"Personal phone","id":id,"code":code,"expires_at_ms":claim["expires_at_ms"]}])
    );
    assert!(pairing.decide(id, Some("wrong")).await.is_err());
    let waiting = send(&app, post(EXCHANGE, &proof(&claim)), StatusCode::ACCEPTED).await;
    assert_eq!(body(waiting).await, json!({"pending":true}));
    pairing.decide(id, Some(code)).await.unwrap();
    assert!(pairing.decide(id, Some(code)).await.is_err());
    let (devices, pending) = pairing.snapshot().await.unwrap();
    assert_eq!(pending, json!([]));
    assert_eq!(devices[0]["id"], id);
    assert!(devices[0]["last_seen_ms"].is_null());
    for secret in [&claim["code"], &data["token"]] {
        let guess = json!({"id":id, "secret":secret});
        send(&app, post(EXCHANGE, &guess), StatusCode::FORBIDDEN).await;
    }
    let cookie = exchange(&app, &claim).await;
    send(&app, post(EXCHANGE, &proof(&claim)), StatusCode::FORBIDDEN).await;
    let file = std::fs::read_to_string(dir.path().join("devices-daemon.json")).unwrap();
    for secret in [
        data["token"].as_str().unwrap(),
        claim["secret"].as_str().unwrap(),
        cookie.split_once('=').unwrap().1,
    ] {
        assert!(!file.contains(secret));
    }
}

#[tokio::test(start_paused = true)]
async fn expiry_rejection_and_listener_reconfiguration_invalidate_each_stage() {
    let dir = tempfile::tempdir().unwrap();
    let pairing = Pairing::new(dir.path().into(), "daemon");
    let app = router(&pairing);
    let approved = approve(&pairing, &app).await;
    let data = invite(&pairing).await;
    let pending = body(send(&app, post(CLAIM, &data), StatusCode::OK).await).await;
    let fresh = invite(&pairing).await;
    tokio::time::advance(TTL).await;
    assert_eq!(pairing.snapshot().await.unwrap(), (json!([]), json!([])));
    send(&app, post(CLAIM, &fresh), StatusCode::FORBIDDEN).await;
    assert!(pairing
        .decide(pending["id"].as_str().unwrap(), pending["code"].as_str())
        .await
        .is_err());
    send(
        &app,
        post(EXCHANGE, &proof(&approved)),
        StatusCode::FORBIDDEN,
    )
    .await;
    let data = invite(&pairing).await;
    let rejected = body(send(&app, post(CLAIM, &data), StatusCode::OK).await).await;
    pairing
        .decide(rejected["id"].as_str().unwrap(), None)
        .await
        .unwrap();
    send(
        &app,
        post(EXCHANGE, &proof(&rejected)),
        StatusCode::FORBIDDEN,
    )
    .await;
    let revoked = approve(&pairing, &app).await;
    pairing
        .revoke(revoked["id"].as_str().unwrap())
        .await
        .unwrap();
    send(
        &app,
        post(EXCHANGE, &proof(&revoked)),
        StatusCode::FORBIDDEN,
    )
    .await;
    let approved = approve(&pairing, &app).await;
    let fresh = invite(&pairing).await;
    pairing.cancel_pending().await;
    send(&app, post(CLAIM, &fresh), StatusCode::FORBIDDEN).await;
    send(
        &app,
        post(EXCHANGE, &proof(&approved)),
        StatusCode::FORBIDDEN,
    )
    .await;
}

#[tokio::test]
async fn only_one_scoped_cookie_on_native_tls_grants_owner_and_none_reach_workers() {
    let dir = tempfile::tempdir().unwrap();
    let paired = Pairing::new(dir.path().into(), "daemon");
    let app = router(&paired);
    let claim = approve(&paired, &app).await;
    let cookie = exchange(&app, &claim).await;
    let restarted = Pairing::new(dir.path().into(), "daemon");
    let app = router(&restarted);
    let mut request = with_cookie("/", &format!("refact_session=account; {cookie}"));
    request.headers_mut().append(
        header::COOKIE,
        "__Host-refact-device-other=secret; theme=dark"
            .parse()
            .unwrap(),
    );
    let result = body(send(&app, request, StatusCode::OK).await).await;
    assert_eq!(
        result,
        json!({"id":claim["id"],"cookies":["refact_session=account; theme=dark"]})
    );
    assert!(restarted.snapshot().await.unwrap().0[0]["last_seen_ms"].is_number());
    let empty = json!({"id":null,"cookies":[]});
    let mut plain = with_cookie("/", &cookie);
    plain.extensions_mut().remove::<TrustedTransport>();
    plain.extensions_mut().insert(PairedDevice("spoof".into()));
    let mut forwarded = with_cookie("/", &cookie);
    forwarded
        .headers_mut()
        .insert("via", "proxy".parse().unwrap());
    let mut ambiguous = with_cookie("/", &cookie);
    ambiguous
        .headers_mut()
        .append(header::COOKIE, cookie.parse().unwrap());
    let mut unsafe_method = with_cookie("/", &cookie);
    *unsafe_method.method_mut() = axum::http::Method::POST;
    for request in [
        plain,
        forwarded,
        ambiguous,
        unsafe_method,
        with_cookie("/", "__Host-refact-device-daemon=bad"),
    ] {
        assert_eq!(body(send(&app, request, StatusCode::OK).await).await, empty);
    }
    let other = router(&Pairing::new(dir.path().into(), "standalone-abc"));
    assert_eq!(
        body(send(&other, with_cookie("/", &cookie), StatusCode::OK).await).await,
        empty
    );
    let renamed = cookie.replace("-daemon=", "-standalone-abc=");
    assert_eq!(
        body(send(&other, with_cookie("/", &renamed), StatusCode::OK).await).await,
        empty
    );
}

#[tokio::test]
async fn revocation_from_a_second_process_ends_an_idle_stream() {
    let dir = tempfile::tempdir().unwrap();
    let pairing = Pairing::new(dir.path().into(), "standalone-shared");
    let app = router(&pairing);
    let claim = approve(&pairing, &app).await;
    let cookie = exchange_for(&app, &claim, "standalone-shared").await;
    let mut body = send(&app, with_cookie("/events", &cookie), StatusCode::OK)
        .await
        .into_body();
    assert!(body.data().await.unwrap().unwrap().starts_with(b"data:"));
    let other = Pairing::new(dir.path().into(), "standalone-shared");
    other.revoke(claim["id"].as_str().unwrap()).await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    assert!(tokio::time::timeout(Duration::from_secs(10), body.data())
        .await
        .unwrap()
        .is_none());
}

struct Woken(AtomicBool);
impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn revoke_wakes_idle_sse_and_only_invalidates_that_device() {
    let dir = tempfile::tempdir().unwrap();
    let pairing = Pairing::new(dir.path().into(), "daemon");
    let app = router(&pairing);
    let first = approve(&pairing, &app).await;
    let cookie = exchange(&app, &first).await;
    let second = approve(&pairing, &app).await;
    let other = exchange(&app, &second).await;
    let mut sse = send(&app, with_cookie("/events", &cookie), StatusCode::OK)
        .await
        .into_body();
    let ready = tokio::time::timeout(Duration::from_secs(5), sse.data())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(std::str::from_utf8(&ready).unwrap().contains("ready"));
    let woken = Arc::new(Woken(AtomicBool::new(false)));
    let waker = Waker::from(woken.clone());
    assert!(Pin::new(&mut sse)
        .poll_data(&mut Context::from_waker(&waker))
        .is_pending());
    assert!(!woken.0.load(Ordering::SeqCst));
    pairing.revoke(first["id"].as_str().unwrap()).await.unwrap();
    assert!(woken.0.load(Ordering::SeqCst));
    assert!(matches!(
        Pin::new(&mut sse).poll_data(&mut Context::from_waker(&waker)),
        Poll::Ready(None)
    ));
    let app = router(&Pairing::new(dir.path().into(), "daemon"));
    assert!(
        body(send(&app, with_cookie("/", &cookie), StatusCode::OK).await).await["id"].is_null()
    );
    assert_eq!(
        body(send(&app, with_cookie("/", &other), StatusCode::OK).await).await["id"],
        second["id"]
    );
}

#[tokio::test]
async fn disabled_status_does_not_initialize_tls_and_damaged_storage_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("absent");
    let disabled = Pairing::new(missing.clone(), "daemon");
    assert_eq!(disabled.snapshot().await.unwrap(), (json!([]), json!([])));
    assert!(disabled.revoke("none").await.is_err());
    assert!(!missing.exists());

    let pairing = Pairing::new(dir.path().into(), "daemon");
    let app = router(&pairing);
    let approved = approve(&pairing, &app).await;
    let cookie = exchange(&app, &approved).await;
    let path = dir.path().join("devices-daemon.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        send(
            &app,
            with_cookie("/", &cookie),
            StatusCode::SERVICE_UNAVAILABLE,
        )
        .await;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::write(&path, b"damaged").unwrap();
    assert!(pairing.snapshot().await.is_err());
    assert!(pairing.invite(ORIGIN).await.is_err());
    send(
        &app,
        with_cookie("/", &cookie),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_eq!(std::fs::read(path).unwrap(), b"damaged");
}

#[tokio::test]
async fn outstanding_slots_are_bounded_and_concurrent_exchange_mints_only_one_cookie() {
    let dir = tempfile::tempdir().unwrap();
    let pairing = Pairing::new(dir.path().into(), "daemon");
    let app = router(&pairing);
    let claim = approve(&pairing, &app).await;
    for _ in 1..MAX_PENDING {
        invite(&pairing).await;
    }
    assert!(pairing.invite(ORIGIN).await.is_err());
    let request = || app.clone().oneshot(post(EXCHANGE, &proof(&claim)));
    let (a, b) = tokio::join!(request(), request());
    let mut responses = [a.unwrap(), b.unwrap()];
    responses.sort_by_key(|response| response.status());
    assert_eq!(responses[0].status(), StatusCode::OK);
    assert!(responses[0].headers().contains_key(header::SET_COOKIE));
    assert_eq!(responses[1].status(), StatusCode::FORBIDDEN);
    assert!(!responses[1].headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        pairing
            .snapshot()
            .await
            .unwrap()
            .0
            .as_array()
            .unwrap()
            .len(),
        1
    );
    invite(&pairing).await;
}
