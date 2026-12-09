use super::*;
use crate::daemon::engine_update::{self, PreparedEngine};
use crate::daemon::update_preview::UpdateSource;

pub(super) fn routes() -> Router<RouteState> {
    Router::new()
        .route("/daemon/v1/update/engine", get(engine_selection))
        .route("/daemon/v1/update/engine/prepare", post(engine_prepare))
        .route("/daemon/v1/update/engine/confirm", post(engine_confirm))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepare {
    source: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    approval: uuid::Uuid,
}

fn access(state: &DaemonState, request: &Request<Body>) -> Result<(), Response> {
    if !crate::daemon::auth::peer_is_loopback(request) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "engine installation requires a loopback peer",
        ));
    }
    if !buddy_user_authorized(state, request.headers()) {
        return Err(error(
            StatusCode::UNAUTHORIZED,
            "engine installation requires native-user authentication",
        ));
    }
    let headers = request.headers();
    let host = headers.get("host").and_then(|host| host.to_str().ok());
    let loopback = headers.get_all("host").iter().count() == 1
        && host
            .and_then(|host| host.parse::<axum::http::uri::Authority>().ok())
            .is_some_and(|authority| {
                let host = authority.host().trim_matches(['[', ']']);
                host.eq_ignore_ascii_case("localhost")
                    || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            });
    let same_origin = headers.get("origin").is_none_or(|origin| {
        origin.to_str().ok().and_then(|origin| {
            origin
                .strip_prefix("http://")
                .or_else(|| origin.strip_prefix("https://"))
        }) == host
    });
    if !loopback || !same_origin || !crate::daemon::auth::protected_origin_allowed(headers) {
        return Err(error(
            StatusCode::FORBIDDEN,
            "engine installation requires a same-origin loopback host",
        ));
    }
    Ok(())
}

async fn engine_selection(
    State((state, _)): State<RouteState>,
    request: Request<Body>,
) -> Response {
    if let Err(response) = access(&state, &request) {
        return response;
    }
    match engine_update::selected(&state.daemon_dir) {
        Ok(selection) => Json(json!({"daemon_version": state.version, "engine": selection.map(|(_, selected)| selected)})).into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}

async fn engine_prepare(State((state, _)): State<RouteState>, request: Request<Body>) -> Response {
    if let Err(response) =
        access(&state, &request).and_then(|_| mutation_headers(request.headers()))
    {
        return response;
    }
    let body = match bounded_json::<Prepare>(request.into_body()).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Ok(mut pending) = state.engine_update.try_lock() else {
        return error(
            StatusCode::CONFLICT,
            "engine install or prepare already in progress",
        );
    };
    pending.clear();
    let source = match UpdateSource::try_from(body.source) {
        Ok(UpdateSource::Local(path)) if !path.is_absolute() => {
            return error(
                StatusCode::BAD_REQUEST,
                "use an absolute path to the local build",
            )
        }
        Ok(source) => source,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let prepared = match PreparedEngine::prepare(source).await {
        Ok(prepared) => prepared,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e),
    };
    let candidate = prepared.preview();
    let reason = if !candidate.host_available() {
        Some("candidate is unavailable for this host")
    } else if !crate::daemon::runtime_coordinator::directory_security_supported() {
        Some("secure engine storage is unavailable on this platform")
    } else if std::env::var_os("REFACT_DAEMON_WORKER_CMD").is_some() {
        Some("an unmanaged worker command is configured")
    } else {
        None
    };
    let approval = reason.is_none().then(|| pending.prepare(prepared));
    Json(
        json!({"candidate": candidate, "approval": approval, "blocked": reason,
        "daemon_version": state.version, "requires_stopped_workers": true}),
    )
    .into_response()
}

async fn engine_confirm(State((state, _)): State<RouteState>, request: Request<Body>) -> Response {
    if let Err(response) =
        access(&state, &request).and_then(|_| mutation_headers(request.headers()))
    {
        return response;
    }
    let body = match bounded_json::<Confirm>(request.into_body()).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Ok(mut pending) = state.engine_update.try_lock() else {
        return error(
            StatusCode::CONFLICT,
            "engine install or prepare already in progress",
        );
    };
    if let Err(e) = check_idle(&state).await {
        return error(StatusCode::CONFLICT, e);
    }
    let prepared = match pending.take(body.approval) {
        Ok(prepared) => prepared,
        Err(e) => return error(StatusCode::CONFLICT, e),
    };
    let staged = match prepared.stage(&state.daemon_dir).await {
        Ok(staged) => staged,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e),
    };
    let _execution = refact_buddy::buddy::resource_execution::execution_gate()
        .lock()
        .await;
    let update = state.update_state.lock().await;
    if state.is_shutting_down() || update_phase_active(&update.phase) {
        return error(StatusCode::CONFLICT, "daemon update/shutdown active");
    }
    let _fence = match state.supervisor.installation_drained().await {
        Ok(fence) => fence,
        Err(e) => return error(StatusCode::CONFLICT, e),
    };
    match staged.publish(&state.daemon_dir) {
        Ok(selection) => {
            state.event_bus.changed();
            Json(json!({"installed": true, "daemon_version": state.version, "engine": selection}))
                .into_response()
        }
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}
