use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, OriginalUri, State};
use axum::http::{Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::{Extension, Router};
use refact_integrations_rt::http::routers::v1::mcp_oauth::WorkerCallbacks;
use refact_lsp::host::auth_tokens::{bearer_token_from_headers, token_matches};
use refact_lsp::host::worker_forward::worker_forward_token_from_env;
use refact_lsp::http::multiuser::forwarded_caller;

use super::Listener;
use crate::app_state::AppState;
use crate::global_context::CommandLine;

pub(in crate::http) struct Worker {
    listener: Listener,
    router: Router,
}

pub(in crate::http) async fn prepare(
    app: AppState,
    router: Router,
    port: u16,
) -> Result<Worker, String> {
    let cmd = app.runtime.cmdline;
    let marker = worker_forward_token_from_env().ok_or("missing worker forwarding secret")?;
    if cmd.project_id.is_empty() || cmd.daemon_auth_token.as_deref().is_none_or(str::is_empty) {
        return Err("missing worker project or daemon credential".into());
    }
    let path = refact_lsp::host::paths::multiuser_config_path()
        .map_err(|e| format!("resolve worker TLS directory: {e}"))?;
    let dir = path.parent().ok_or("missing worker TLS directory")?;
    let listener = Listener::internal(port, dir).await?;
    Ok(Worker {
        listener,
        router: worker_router(router, cmd, marker),
    })
}

impl Worker {
    pub(in crate::http) async fn serve(
        self,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), String> {
        self.listener.serve_internal(self.router, stop).await
    }
}

fn worker_router(router: Router, cmd: Arc<CommandLine>, marker: &'static str) -> Router {
    router
        .layer(Extension(WorkerCallbacks::default()))
        .layer(middleware::from_fn_with_state((cmd, marker), authorize))
}

async fn authorize(
    State((cmd, marker)): State<(Arc<CommandLine>, &'static str)>,
    OriginalUri(uri): OriginalUri,
    request: Request<Body>,
    next: Next<Body>,
) -> Result<Response, StatusCode> {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0)
        .filter(|addr| addr.ip().is_loopback())
        .ok_or(StatusCode::FORBIDDEN)?;
    let headers = request.headers();
    let caller = forwarded_caller(headers, Some(peer), &cmd.project_id, Some(marker))?;
    let method = request.method();
    let allowed = match uri.path() {
        "/v1/event-bus" | "/v1/event-bus/control" | "/v1/event-bus/ack" => {
            let expected = if uri.path() == "/v1/event-bus" {
                Method::GET
            } else {
                Method::POST
            };
            caller.is_none()
                && method == expected
                && bearer_token_from_headers(headers)
                    .is_some_and(crate::event_bus::broker_authorized)
        }
        "/v1/hooks/fire" | "/v1/graceful-shutdown" => {
            caller.is_none()
                && method == Method::POST
                && bearer_token_from_headers(headers)
                    .zip(cmd.daemon_auth_token.as_deref())
                    .is_some_and(|(token, expected)| token_matches(token, expected))
        }
        path => caller.is_some() && path.starts_with("/v1/"),
    };
    if !allowed {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::AUTHORIZATION;
    use axum::routing::any;
    use refact_lsp::host::worker_forward::WORKER_FORWARD_HEADER;
    use tower::ServiceExt;

    use crate::event_bus::TEST_BROKER_SECRET;

    fn worker() -> Router {
        refact_lsp::event_bus_core::install_test_broker_secret();
        let mut cmd = CommandLine::from_iter_safe(["worker-test"]).unwrap();
        cmd.project_id = "project".into();
        cmd.daemon_auth_token = Some("daemon".into());
        let v1 = Router::new().route("/*path", any(|| async { StatusCode::NO_CONTENT }));
        worker_router(Router::new().nest("/v1", v1), Arc::new(cmd), "launch")
    }

    fn request(method: &str, path: &str) -> axum::http::request::Builder {
        Request::builder()
            .method(method)
            .uri(path)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))))
    }

    fn forward(method: &str, path: &str, project: &str) -> axum::http::request::Builder {
        request(method, path)
            .header(WORKER_FORWARD_HEADER, "launch")
            .header("x-refact-project-id", project)
            .header("x-refact-multiuser-caller", "owner")
    }

    async fn status(worker: &Router, request: axum::http::request::Builder) -> StatusCode {
        worker
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn only_the_bound_proxy_can_reach_project_routes() {
        let worker = worker();
        for (method, path) in [
            ("GET", "/v1/ping"),
            ("POST", "/v1/access/check"),
            ("POST", "/v1/mcp/oauth/start"),
        ] {
            let proxy = || forward(method, path, "project");
            assert_eq!(status(&worker, proxy()).await, StatusCode::NO_CONTENT);
            assert_eq!(
                status(&worker, proxy().header(AUTHORIZATION, "Bearer daemon")).await,
                StatusCode::NO_CONTENT
            );
            for rejected in [
                request(method, path),
                request(method, path).header(AUTHORIZATION, "Bearer daemon"),
                request(method, path).header(AUTHORIZATION, format!("Bearer {TEST_BROKER_SECRET}")),
                request(method, path).header(WORKER_FORWARD_HEADER, "launch"),
                request(method, path)
                    .header("x-refact-project-id", "project")
                    .header("x-refact-multiuser-caller", "owner")
                    .header(WORKER_FORWARD_HEADER, "forged"),
                forward(method, path, "other"),
                proxy().header(WORKER_FORWARD_HEADER, "forged"),
                proxy().extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 1], 1234)))),
            ] {
                assert_eq!(
                    status(&worker, rejected).await,
                    StatusCode::FORBIDDEN,
                    "{path}"
                );
            }
        }
    }

    #[tokio::test]
    async fn broker_and_daemon_credentials_are_not_interchangeable() {
        let worker = worker();
        for (method, path, expected) in [
            ("GET", "/v1/event-bus", TEST_BROKER_SECRET),
            ("POST", "/v1/event-bus/control", TEST_BROKER_SECRET),
            ("POST", "/v1/event-bus/ack", TEST_BROKER_SECRET),
            ("POST", "/v1/hooks/fire", "daemon"),
            ("POST", "/v1/graceful-shutdown", "daemon"),
        ] {
            let auth = format!("Bearer {expected}");
            let wrong = if expected == "daemon" {
                TEST_BROKER_SECRET
            } else {
                "daemon"
            };
            assert_eq!(
                status(
                    &worker,
                    request(method, path).header(AUTHORIZATION, auth.as_str())
                )
                .await,
                StatusCode::NO_CONTENT,
                "{path}"
            );
            for rejected in [
                request(method, path),
                request(method, path).header(AUTHORIZATION, format!("Bearer {wrong}")),
                request(method, path)
                    .header(AUTHORIZATION, auth.as_str())
                    .header(AUTHORIZATION, auth.as_str()),
                request("HEAD", path).header(AUTHORIZATION, auth.as_str()),
                forward(method, path, "project"),
            ] {
                assert_eq!(
                    status(&worker, rejected).await,
                    StatusCode::FORBIDDEN,
                    "{path}"
                );
            }
        }
        assert_eq!(
            status(
                &worker,
                request("GET", "/v1/graceful-shutdown").header(AUTHORIZATION, "Bearer daemon")
            )
            .await,
            StatusCode::FORBIDDEN
        );
    }
}
