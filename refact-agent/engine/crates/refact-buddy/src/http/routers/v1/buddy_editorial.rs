use crate::buddy::slot::BuddySlotExt;
use axum::{
    extract::State,
    http::{header, HeaderMap},
    Json,
};
use serde::{Deserialize, Serialize};
use refact_buddy_core::operator_types::{ProjectIdentity, WorkerIdentity};
use crate::{app_state::AppState, custom_error::ScratchError};
use crate::buddy::{
    editorial::{self, Counters, Feedback, Surface},
    operator_runtime::{self, OperatorCapability},
    outcome_runtime::OutcomeRuntime,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedbackRequest {
    pub project: ProjectIdentity,
    pub worker: WorkerIdentity,
    pub speech_id: String,
    pub feedback: Feedback,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimRequest {
    pub project: ProjectIdentity,
    pub worker: WorkerIdentity,
    pub speech_id: String,
    pub surface: Surface,
}
#[derive(Serialize)]
pub struct ClaimResponse {
    pub claimed: bool,
    pub permission_granted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}
#[derive(Serialize)]
pub struct FeedbackResponse {
    pub recorded: bool,
    pub permission_granted: bool,
}

fn error(status: hyper::StatusCode, message: &str) -> ScratchError {
    ScratchError::new(status, message.into())
}
fn authorize(app: &AppState, headers: &HeaderMap) -> Result<(), ScratchError> {
    operator_runtime::authenticated_operator_request(app, headers)
        .map(|_| ())
        .map_err(|_| {
            error(
                hyper::StatusCode::UNAUTHORIZED,
                "authenticated operator request required",
            )
        })
}
fn validate_binding(
    expected_project: &ProjectIdentity,
    expected_worker: &WorkerIdentity,
    project: &ProjectIdentity,
    worker: &WorkerIdentity,
) -> Result<(), ScratchError> {
    if project != expected_project || worker != expected_worker {
        return Err(error(
            hyper::StatusCode::CONFLICT,
            "editorial project or worker changed; refresh context",
        ));
    }
    Ok(())
}

fn validate_id(id: &str) -> Result<(), ScratchError> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
    {
        return Err(error(
            hyper::StatusCode::BAD_REQUEST,
            "invalid speech identity",
        ));
    }
    Ok(())
}

pub async fn handle_feedback(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<FeedbackRequest>,
) -> Result<Json<FeedbackResponse>, ScratchError> {
    authorize(&app, &headers)?;
    validate_id(&request.speech_id)?;
    let runtime = operator_runtime::runtime(&app, OperatorCapability::Editorial)
        .await
        .map_err(|_| {
            error(
                hyper::StatusCode::SERVICE_UNAVAILABLE,
                "editorial capability unavailable",
            )
        })?;
    validate_binding(
        &runtime.project(),
        &runtime.worker(),
        &request.project,
        &request.worker,
    )?;
    runtime
        .with_store(move |store| {
            editorial::with_state(store, |state| {
                state.feedback(
                    &request.speech_id,
                    request.feedback,
                    chrono::Utc::now().timestamp(),
                )
            })
        })
        .await
        .map_err(|_| {
            error(
                hyper::StatusCode::CONFLICT,
                "delivered speech unavailable; refresh before feedback",
            )
        })?;
    Ok(Json(FeedbackResponse {
        recorded: true,
        permission_granted: false,
    }))
}

async fn current_panel_text(
    app: &AppState,
    runtime: &OutcomeRuntime,
    speech_id: &str,
) -> Option<String> {
    let raw_roots = crate::files_correction::get_raw_project_dirs(app.gcx.clone()).await;
    let roots =
        crate::files_correction::project_dirs_for_unscoped_paths(&app.gcx.cache_dir, &raw_roots);
    let project = runtime.project();
    let root = std::path::Path::new(&project.canonical_root);
    if !matches!(
        operator_runtime::bound_project_root(root, &roots),
        operator_runtime::BuddyRootScope::Bound(_)
    ) {
        return None;
    }
    let buddy = app.buddy.buddy.service().lock().await;
    let service = buddy.as_ref()?;
    if service.project_root != root
        || !service
            .operator_features
            .allows(OperatorCapability::Editorial)
        || runtime.is_closed()
        || !service
            .outcome_runtime
            .as_ref()
            .is_some_and(|installed| installed.same_owner(runtime))
    {
        return None;
    }
    let workspace = app.gcx.documents_state.workspace_folders.lock().ok()?;
    if *workspace != raw_roots {
        return None;
    }
    let speech = service.active_speech.as_ref()?;
    if !speech.editorial_delivery_required
        || speech.id != speech_id
        || speech.text.trim().is_empty()
    {
        return None;
    }
    if !speech.persistent && speech.ttl_seconds > 0 {
        let created = chrono::DateTime::parse_from_rfc3339(&speech.created_at)
            .ok()?
            .timestamp_millis();
        let ttl_ms = i64::try_from(speech.ttl_seconds.saturating_mul(1000)).unwrap_or(i64::MAX);
        if chrono::Utc::now().timestamp_millis() >= created.saturating_add(ttl_ms) {
            return None;
        }
    }
    Some(speech.text.clone())
}

pub async fn handle_claim(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ClaimRequest>,
) -> Result<([(header::HeaderName, &'static str); 1], Json<ClaimResponse>), ScratchError> {
    authorize(&app, &headers)?;
    validate_id(&request.speech_id)?;
    if request.surface == Surface::Avatar {
        return Err(error(
            hyper::StatusCode::FORBIDDEN,
            "avatar editorial activation awaits human quality review",
        ));
    }
    let runtime = operator_runtime::runtime(&app, OperatorCapability::Editorial)
        .await
        .map_err(|_| {
            error(
                hyper::StatusCode::SERVICE_UNAVAILABLE,
                "editorial capability unavailable",
            )
        })?;
    validate_binding(
        &runtime.project(),
        &runtime.worker(),
        &request.project,
        &request.worker,
    )?;
    let panel = request.surface == Surface::Panel;
    let speech_id = request.speech_id.clone();
    let candidate = if panel {
        current_panel_text(&app, &runtime, &speech_id).await
    } else {
        None
    };
    if panel && candidate.is_none() {
        return Ok(claim_response(false, None));
    }
    let claimed = runtime
        .with_store(move |store| {
            editorial::with_state(store, |state| {
                state.claim(
                    &request.speech_id,
                    request.surface,
                    chrono::Utc::now().timestamp(),
                )
            })
        })
        .await
        .map_err(|_| {
            error(
                hyper::StatusCode::CONFLICT,
                "published speech unavailable; refresh before delivery",
            )
        })?;
    let text = if panel && claimed {
        current_panel_text(&app, &runtime, &speech_id)
            .await
            .filter(|text| candidate.as_ref() == Some(text))
    } else {
        None
    };
    Ok(claim_response(claimed && (!panel || text.is_some()), text))
}

fn claim_response(
    claimed: bool,
    text: Option<String>,
) -> ([(header::HeaderName, &'static str); 1], Json<ClaimResponse>) {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(ClaimResponse {
            claimed,
            permission_granted: false,
            text,
        }),
    )
}

/// What the `buddy.editorial` projection publishes as `metrics`: the counters the
/// retired metrics read served, only on an authenticated operator transport.
pub(crate) async fn editorial_metrics(app: &AppState) -> Option<Counters> {
    operator_runtime::bus_operator_identity(app)?;
    let runtime = operator_runtime::runtime(app, OperatorCapability::Editorial)
        .await
        .ok()?;
    runtime.read(|store| editorial::snapshot(store)).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture_project() -> ProjectIdentity {
        ProjectIdentity {
            project_id: "p".into(),
            canonical_root: "/fixture".into(),
        }
    }
    fn fixture_worker() -> WorkerIdentity {
        WorkerIdentity {
            worker_id: "worker".into(),
            engine_instance_id: "engine".into(),
            epoch: 1,
        }
    }
    #[test]
    fn binding_rejects_other_project_root_and_engine_epoch() {
        let project = fixture_project();
        let worker = fixture_worker();
        assert!(validate_binding(&project, &worker, &project, &worker).is_ok());
        let mut other = project.clone();
        other.project_id = "other".into();
        assert!(validate_binding(&project, &worker, &other, &worker).is_err());
        other = project.clone();
        other.canonical_root = "/other".into();
        assert!(validate_binding(&project, &worker, &other, &worker).is_err());
        let mut restarted = worker.clone();
        restarted.engine_instance_id = "restarted".into();
        assert!(validate_binding(&project, &worker, &project, &restarted).is_err());
        restarted = worker.clone();
        restarted.worker_id = "other".into();
        assert!(validate_binding(&project, &worker, &project, &restarted).is_err());
    }

    #[test]
    fn feedback_body_cannot_carry_text_authority_or_identity() {
        let valid = serde_json::json!({"project": fixture_project(), "worker": fixture_worker(), "speech_id":"s", "feedback":"useful"});
        assert!(serde_json::from_value::<FeedbackRequest>(valid.clone()).is_ok());
        for field in ["text", "principal", "permission", "project", "settings"] {
            let mut body = valid.clone();
            body[field] = serde_json::json!("injected");
            assert!(serde_json::from_value::<FeedbackRequest>(body).is_err());
        }
        assert!(serde_json::from_value::<FeedbackRequest>(
            serde_json::json!({"speech_id":"s", "feedback":"approve"})
        )
        .is_err());
        assert!(validate_id("token=private").is_err());
    }
    #[tokio::test]
    async fn authenticated_claim_rejects_stale_binding_without_consuming_delivery() {
        use axum::{body::Body, http::Request};
        use crate::buddy::{actor::BuddyService, types::BuddySpeechItem};
        use hyper::StatusCode;
        use serde_json::{json, Value};
        use tower::ServiceExt;

        const PRIVATE: &str = "SYNTHETIC_WINNING_PANEL_TEXT";
        const TOKEN: &str = "fixture-secret";
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let project = ProjectIdentity {
            project_id: "fixture".into(),
            canonical_root: root.to_string_lossy().into_owned(),
        };
        let worker = fixture_worker();
        let runtime = OutcomeRuntime::open(&root, project.clone(), worker.clone()).unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            root.join("cache"),
            root.join("config"),
        )
        .await;
        std::sync::Arc::get_mut(&mut gcx)
            .unwrap()
            .cmdline
            .daemon_auth_token = Some(TOKEN.into());
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let app = AppState::from_gcx(gcx).await;
        let (tx, _) = tokio::sync::broadcast::channel(16);
        let mut service = BuddyService::new(
            root.clone(),
            crate::buddy::state::default_buddy_state(),
            Default::default(),
            vec![],
            crate::buddy::runtime_queue::RuntimeQueue::new(),
            tx,
            None,
        );
        service.operator_features.storage = true;
        service.operator_features.editorial = true;
        service.outcome_runtime = Some(runtime.clone());
        let active = |id: &str, editorial: bool| -> BuddySpeechItem {
            serde_json::from_value(json!({
                "id": id, "text": PRIVATE, "editorial_delivery_required": editorial,
                "created_at": chrono::Utc::now().to_rfc3339(), "ttl_seconds": 90,
            }))
            .unwrap()
        };
        service.active_speech = Some(active("fixture-speech", true));
        *app.buddy.buddy.service().lock().await = Some(service);
        runtime
            .with_store(|store| {
                editorial::with_state(store, |state| {
                    let now = chrono::Utc::now().timestamp();
                    for (id, at) in [
                        ("expired", now - 600),
                        ("fixture-speech", now),
                        ("notify", now),
                    ] {
                        let candidate = editorial::Candidate::new("win", id, id, at);
                        assert_eq!(
                            state.reserve(candidate.clone(), at),
                            editorial::Decision::Eligible
                        );
                        state.publish(&candidate.id, id, at)?;
                    }
                    Ok(())
                })
            })
            .await
            .unwrap();
        let router = super::super::make_v1_router(app.clone()).with_state(app.clone());
        let claim = |token: Option<&'static str>,
                     requested_project: ProjectIdentity,
                     requested_worker: WorkerIdentity,
                     speech_id: &'static str,
                     surface: Surface| {
            let router = router.clone();
            async move {
                let mut request = Request::post("/buddy/editorial/claim")
                    .header("content-type", "application/json");
                if let Some(token) = token {
                    request = request.header("authorization", format!("Bearer {token}"));
                }
                let response = router
                    .oneshot(
                        request
                            .body(Body::from(
                                json!({
                                    "project": requested_project, "worker": requested_worker,
                                    "speech_id": speech_id, "surface": surface,
                                })
                                .to_string(),
                            ))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let no_store = response
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .is_some_and(|value| value == "no-store");
                let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap(),
                    no_store,
                )
            }
        };
        let assert_denied = |result: (StatusCode, Value, bool), status: StatusCode| {
            assert_eq!(result.0, status);
            assert!(result.1.get("text").is_none());
            assert!(!result.1.to_string().contains(PRIVATE));
            assert_ne!(result.1["claimed"], true);
            if status == StatusCode::OK {
                assert_eq!(
                    result.1,
                    json!({"claimed":false,"permission_granted":false})
                );
                assert!(result.2);
            }
        };
        for token in [None, Some("wrong-token")] {
            assert_denied(
                claim(
                    token,
                    project.clone(),
                    worker.clone(),
                    "fixture-speech",
                    Surface::Panel,
                )
                .await,
                StatusCode::UNAUTHORIZED,
            );
        }
        assert_denied(
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "fixture-speech",
                Surface::Avatar,
            )
            .await,
            StatusCode::FORBIDDEN,
        );
        let mut foreign = project.clone();
        foreign.project_id = "foreign".into();
        assert_denied(
            claim(
                Some(TOKEN),
                foreign,
                worker.clone(),
                "fixture-speech",
                Surface::Panel,
            )
            .await,
            StatusCode::CONFLICT,
        );
        let mut foreign_root = project.clone();
        foreign_root.canonical_root.push_str("-foreign");
        assert_denied(
            claim(
                Some(TOKEN),
                foreign_root,
                worker.clone(),
                "fixture-speech",
                Surface::Panel,
            )
            .await,
            StatusCode::CONFLICT,
        );
        let mut stale = worker.clone();
        stale.epoch += 1;
        assert_denied(
            claim(
                Some(TOKEN),
                project.clone(),
                stale,
                "fixture-speech",
                Surface::Panel,
            )
            .await,
            StatusCode::CONFLICT,
        );
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = Vec::new();
        assert_denied(
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "fixture-speech",
                Surface::Panel,
            )
            .await,
            StatusCode::SERVICE_UNAVAILABLE,
        );
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
        app.buddy
            .buddy
            .service()
            .lock()
            .await
            .as_mut()
            .unwrap()
            .operator_features
            .editorial = false;
        assert_denied(
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "fixture-speech",
                Surface::Panel,
            )
            .await,
            StatusCode::SERVICE_UNAVAILABLE,
        );
        app.buddy
            .buddy
            .service()
            .lock()
            .await
            .as_mut()
            .unwrap()
            .operator_features
            .editorial = true;
        let set_active = |speech| {
            let buddy = app.buddy.buddy.service().clone();
            async move {
                buddy.lock().await.as_mut().unwrap().active_speech = Some(speech);
            }
        };
        set_active(active("newer-speech", true)).await;
        assert_denied(
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "fixture-speech",
                Surface::Panel,
            )
            .await,
            StatusCode::OK,
        );
        set_active(active("fixture-speech", false)).await;
        assert_denied(
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "fixture-speech",
                Surface::Panel,
            )
            .await,
            StatusCode::OK,
        );
        let mut expired_active = active("fixture-speech", true);
        expired_active.created_at =
            (chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        set_active(expired_active).await;
        assert_denied(
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "fixture-speech",
                Surface::Panel,
            )
            .await,
            StatusCode::OK,
        );
        set_active(active("expired", true)).await;
        assert_denied(
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "expired",
                Surface::Panel,
            )
            .await,
            StatusCode::OK,
        );
        set_active(active("missing", true)).await;
        assert_denied(
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "missing",
                Surface::Panel,
            )
            .await,
            StatusCode::CONFLICT,
        );
        let notify = claim(
            Some(TOKEN),
            project.clone(),
            worker.clone(),
            "notify",
            Surface::Notification,
        )
        .await;
        assert_eq!(notify.0, StatusCode::OK);
        assert_eq!(notify.1, json!({"claimed":true,"permission_granted":false}));
        set_active(active("fixture-speech", true)).await;
        let (first, second) = tokio::join!(
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "fixture-speech",
                Surface::Panel
            ),
            claim(
                Some(TOKEN),
                project.clone(),
                worker.clone(),
                "fixture-speech",
                Surface::Panel
            ),
        );
        let (winning, duplicate) = if first.1["claimed"] == true {
            (first, second)
        } else {
            (second, first)
        };
        assert_eq!(
            winning,
            (
                StatusCode::OK,
                json!({"claimed":true, "permission_granted":false, "text":PRIVATE}),
                true
            )
        );
        assert_denied(duplicate, StatusCode::OK);
        assert_denied(
            claim(
                Some(TOKEN),
                project,
                worker,
                "fixture-speech",
                Surface::Notification,
            )
            .await,
            StatusCode::OK,
        );
        runtime.shutdown().await;
    }
}
