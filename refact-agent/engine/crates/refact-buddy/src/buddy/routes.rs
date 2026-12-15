//! Buddy's HTTP routes. `install()` adds them to the v1 router through `crate::wiring::http`
//! (moved from `http::routers::v1::make_v1_router`).

use axum::routing::{get, post};
use axum::Router;

use crate::app_state::AppState;
use crate::http::routers::v1::{
    buddy, buddy_companion, buddy_decisions, buddy_drafts, buddy_editorial, buddy_frontend_error,
    buddy_improvement, buddy_native_approvals, buddy_observability, buddy_operator,
    buddy_opportunities, buddy_supervision, organization,
};

/// The name Buddy's routes are registered under.
pub(crate) const ROUTES: &str = "buddy";

/// Adds Buddy's and the organization service's routes to the v1 router.
pub(crate) fn extend(router: Router<AppState>, _app_state: &AppState) -> Router<AppState> {
    router
        .merge(
            Router::new()
                .route("/organization/apply", post(organization::apply))
                .layer(axum::extract::DefaultBodyLimit::max(128 * 1024)),
        )
        .merge(buddy_core_routes())
        .merge(buddy_opportunities_routes())
        .merge(buddy_drafts_routes())
        .merge(buddy_supervision_routes())
        .merge(buddy_improvement_routes())
        .merge(buddy_operator_routes())
        .merge(buddy_decisions_routes())
        .merge(buddy_editorial_routes())
        .merge(buddy_native_work_routes())
        .merge(buddy_frontend_error_routes())
}

fn buddy_core_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/buddy/user_action",
            post(buddy::handle_v1_buddy_user_action),
        )
        .route(
            "/buddy/user_activity",
            get(buddy::handle_v1_buddy_user_activity),
        )
        .route(
            "/buddy/pulse_preview",
            get(buddy::handle_v1_buddy_pulse_preview),
        )
        .route(
            "/buddy/settings",
            post(buddy::handle_v1_buddy_settings_update),
        )
        .route("/buddy/care", post(buddy::handle_v1_buddy_care))
        .route(
            "/buddy/quest/accept",
            post(buddy::handle_v1_buddy_quest_accept),
        )
        .route(
            "/buddy/quest/dismiss",
            post(buddy::handle_v1_buddy_quest_dismiss),
        )
        .route(
            "/buddy/personality/reroll",
            post(buddy::handle_v1_buddy_personality_reroll),
        )
        .route(
            "/buddy/conversations",
            post(buddy::handle_v1_buddy_conversations_create),
        )
        .route(
            "/buddy/conversations/setup",
            post(buddy::handle_v1_buddy_conversations_create_setup),
        )
        .route(
            "/buddy/suggestions/:id/dismiss",
            post(buddy::handle_v1_buddy_suggestion_dismiss),
        )
        .route(
            "/buddy/runtime/:id/dismiss",
            post(buddy::handle_v1_buddy_runtime_dismiss),
        )
        .route(
            "/buddy/diagnostics/collect",
            post(buddy::handle_v1_buddy_diagnostics_collect),
        )
        .route(
            "/buddy/investigation-context",
            post(buddy::handle_v1_buddy_investigation_context),
        )
        .route(
            "/buddy/issues/create",
            post(buddy::handle_v1_buddy_issues_create),
        )
}

fn buddy_opportunities_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/buddy/opportunities/:id/accept",
            post(buddy_opportunities::handle_v1_buddy_opportunity_accept),
        )
        .route(
            "/buddy/opportunities/:id/dismiss",
            post(buddy_opportunities::handle_v1_buddy_opportunity_dismiss),
        )
        .route(
            "/buddy/actions/undo",
            post(buddy_opportunities::handle_v1_buddy_action_undo),
        )
        .route(
            "/buddy/rules/unmute",
            post(buddy_opportunities::handle_v1_buddy_rule_unmute),
        )
}

fn buddy_drafts_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/buddy/drafts/skill",
            post(buddy_drafts::handle_v1_buddy_draft_create_skill),
        )
        .route(
            "/buddy/drafts/command",
            post(buddy_drafts::handle_v1_buddy_draft_create_command),
        )
        .route(
            "/buddy/drafts/subagent",
            post(buddy_drafts::handle_v1_buddy_draft_create_subagent),
        )
        .route(
            "/buddy/drafts/mode",
            post(buddy_drafts::handle_v1_buddy_draft_create_mode),
        )
        .route(
            "/buddy/drafts/agents_md",
            post(buddy_drafts::handle_v1_buddy_draft_create_agents_md),
        )
        .route(
            "/buddy/drafts/defaults",
            post(buddy_drafts::handle_v1_buddy_draft_create_defaults),
        )
        .route(
            "/buddy/drafts/hook",
            post(buddy_drafts::handle_v1_buddy_draft_create_hook),
        )
        .route(
            "/buddy/drafts/pulse_report",
            post(buddy_drafts::handle_v1_buddy_draft_create_pulse_report),
        )
        .route(
            "/buddy/drafts/:id",
            get(buddy_drafts::handle_v1_buddy_draft_get)
                .delete(buddy_drafts::handle_v1_buddy_draft_delete),
        )
}

fn buddy_supervision_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/buddy/supervision/mandates",
            post(buddy_supervision::create_mandate),
        )
        .route(
            "/buddy/supervision/mandates/:id/revoke",
            post(buddy_supervision::revoke_mandate),
        )
        .route(
            "/buddy/supervision/mandates/:id/intake",
            post(buddy_supervision::intake_goal),
        )
        .route(
            "/buddy/supervision/mandates/:id/spawn",
            post(buddy_supervision::spawn_worker),
        )
        .route(
            "/buddy/supervision/mandates/:id/reconcile",
            post(buddy_supervision::reconcile),
        )
        .route(
            "/buddy/supervision/mandates/:id/routine-question",
            post(buddy_supervision::routine_question),
        )
        .route(
            "/buddy/supervision/mandates/:id/message",
            post(buddy_supervision::message_worker),
        )
        .route(
            "/buddy/supervision/mandates/:id/pause",
            post(buddy_supervision::pause_worker),
        )
        .route(
            "/buddy/supervision/mandates/:id/resume",
            post(buddy_supervision::resume_worker),
        )
        .route(
            "/buddy/supervision/mandates/:id/cancel",
            post(buddy_supervision::cancel_worker),
        )
        .route(
            "/buddy/supervision/mandates/:id/assess-candidate",
            post(buddy_supervision::assess_candidate),
        )
}

fn buddy_improvement_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/buddy/improvement/candidates",
            get(buddy_improvement::handle_list).post(buddy_improvement::handle_create),
        )
        .route(
            "/buddy/improvement/candidates/:id",
            get(buddy_improvement::handle_get),
        )
        .route(
            "/buddy/improvement/specs",
            post(buddy_improvement::handle_spec_create),
        )
        .route(
            "/buddy/improvement/candidates/:id/proofs",
            post(buddy_improvement::handle_proof),
        )
        .route(
            "/buddy/improvement/candidates/:id/spawn",
            post(buddy_improvement::handle_spawn),
        )
        .route(
            "/buddy/improvement/candidates/:id/activation-check",
            post(buddy_improvement::handle_activation_check),
        )
        .route(
            "/buddy/improvement/candidates/:id/activate",
            post(buddy_improvement::handle_activate),
        )
        .route(
            "/buddy/improvement/attempts",
            get(buddy_improvement::handle_attempts),
        )
        .route(
            "/buddy/improvement/inspect",
            post(buddy_improvement::handle_inspect),
        )
        .route(
            "/buddy/improvement/artifacts/inspect",
            post(buddy_improvement::handle_artifact_inspect),
        )
        .route(
            "/buddy/improvement/candidates/:id/evaluate",
            post(buddy_improvement::handle_evaluate),
        )
        .route(
            "/buddy/improvement/evaluations",
            get(buddy_improvement::handle_evaluations),
        )
        .route(
            "/buddy/improvement/evaluations/:id",
            get(buddy_improvement::handle_evaluation_get),
        )
        .route(
            "/buddy/improvement/evaluations/:id/cancel",
            post(buddy_improvement::handle_evaluation_cancel),
        )
}

fn buddy_operator_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/buddy/operator/reopen",
            post(buddy_operator::handle_operator_reopen),
        )
        .route(
            "/buddy/operator/pending-publications",
            post(buddy_operator::handle_pending_publications),
        )
        .route(
            "/buddy/operator/pending-publications/:id/retry",
            post(buddy_operator::handle_retry_publication),
        )
        .route(
            "/buddy/operator/legacy-drafts/:id/work",
            get(buddy_operator::handle_legacy_draft_work),
        )
        .route(
            "/buddy/work",
            get(buddy_operator::handle_v1_buddy_operator_work_list),
        )
        .route(
            "/buddy/work/actions",
            get(buddy_operator::handle_v1_buddy_operator_actions_batch),
        )
        .route(
            "/buddy/operator/diagnostics",
            get(buddy_observability::handle_summary),
        )
        .route(
            "/buddy/operator/retention/preview",
            get(buddy_observability::handle_retention_preview),
        )
        .route(
            "/buddy/operator/policy/preview",
            post(buddy_observability::handle_policy_preview),
        )
        .route(
            "/buddy/operator/policy/confirm",
            post(buddy_observability::handle_policy_confirm),
        )
        .route(
            "/buddy/actions/preview",
            post(buddy_operator::handle_resource_preview),
        )
        .route(
            "/buddy/actions/draft",
            post(buddy_operator::handle_resource_draft),
        )
        .route(
            "/buddy/actions/rights",
            post(buddy_operator::handle_resource_rights),
        )
        .route(
            "/buddy/actions/prepare",
            post(buddy_operator::handle_resource_prepare),
        )
        .route(
            "/buddy/actions/grant",
            post(buddy_operator::handle_resource_grant),
        )
        .route(
            "/buddy/actions/execute",
            post(buddy_operator::handle_resource_execute),
        )
        .route(
            "/buddy/executions/:id/recover",
            post(buddy_operator::handle_resource_recover),
        )
        .route(
            "/buddy/grants/:id/revoke",
            post(buddy_operator::handle_resource_grant_revoke),
        )
        .route(
            "/buddy/work/:id",
            get(buddy_operator::handle_v1_buddy_operator_work_get),
        )
        .route(
            "/buddy/work/:id/actions",
            get(buddy_operator::handle_v1_buddy_operator_actions),
        )
        .route(
            "/buddy/work/:id/actions/attach",
            post(buddy_operator::handle_resource_attach),
        )
        .route(
            "/buddy/work/:id/outcomes",
            get(buddy_operator::handle_v1_buddy_operator_work_outcomes),
        )
        .route(
            "/buddy/work/:id/read",
            get(buddy_operator::handle_v1_buddy_operator_read_get)
                .post(buddy_operator::handle_v1_buddy_operator_read_mark),
        )
        .route(
            "/buddy/work/:id/snooze",
            get(buddy_operator::handle_v1_buddy_operator_snooze_get)
                .post(buddy_operator::handle_v1_buddy_operator_snooze_set),
        )
        .route(
            "/buddy/work/:id/actions/:action_id/execute",
            post(buddy_operator::handle_v1_buddy_operator_action_execute),
        )
        .route(
            "/buddy/artifacts/:id",
            get(buddy_operator::handle_v1_buddy_operator_artifact_get),
        )
        .route(
            "/buddy/artifacts/:id/revisions",
            get(buddy_operator::handle_v1_buddy_operator_artifact_history),
        )
        .route(
            "/buddy/outcomes/:id",
            get(buddy_operator::handle_v1_buddy_operator_outcome_get),
        )
        .route(
            "/buddy/executions/:id",
            get(buddy_operator::handle_v1_buddy_operator_execution_get),
        )
}

fn buddy_decisions_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/buddy/companion/:source_id",
            post(buddy_companion::handle_v1_buddy_companion),
        )
        .route(
            "/buddy/approvals/:chat_id/response",
            post(buddy_native_approvals::handle_approval_response),
        )
        .route(
            "/buddy/decisions/questions/:chat_id/:tool_call_id",
            post(buddy_decisions::handle_question_answer),
        )
}

fn buddy_editorial_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/buddy/editorial/claim",
            post(buddy_editorial::handle_claim),
        )
        .route(
            "/buddy/editorial/feedback",
            post(buddy_editorial::handle_feedback),
        )
}

fn buddy_native_work_routes() -> Router<AppState> {
    Router::new()
}

fn buddy_frontend_error_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/buddy/frontend-error",
            post(buddy_frontend_error::handle_v1_buddy_frontend_error),
        )
        .layer(axum::Extension(
            buddy_frontend_error::FrontendErrorRateLimiter::new(),
        ))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use tower::ServiceExt;

    use crate::app_state::AppState;
    use crate::http::routers::v1::make_v1_router;

    async fn status(router: &Router<()>, method: &str, uri: &str) -> StatusCode {
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    /// Buddy's part of core's `v1_router_routes_each_domain_and_keeps_shared_layers`: the routes
    /// `install()` adds are served by the v1 router with its shared layers, the removed ones stay
    /// gone, and the frontend-error route keeps its rate limit.
    #[tokio::test]
    async fn installed_routes_are_served_with_the_shared_layers() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let router = make_v1_router(app.clone()).with_state(app);

        let served = status(&router, "GET", "/buddy/work/actions?ids=missing").await;
        assert_ne!(served, StatusCode::NOT_FOUND);
        assert_ne!(served, StatusCode::METHOD_NOT_ALLOWED);

        for uri in [
            "/buddy",
            "/buddy/activities",
            "/buddy/diagnostics",
            "/buddy/briefing",
            "/buddy/speech-decisions",
            "/buddy/pulse",
            "/buddy/opportunities",
            "/buddy/receipts",
            "/buddy/native-work",
            "/buddy/attention",
            "/buddy/decisions/current",
            "/buddy/approvals/current",
            "/buddy/approvals/chat/outcomes/request",
        ] {
            assert_eq!(
                status(&router, "GET", uri).await,
                StatusCode::NOT_FOUND,
                "GET {uri}"
            );
        }
        for uri in [
            "/buddy/settings",
            "/buddy/conversations",
            "/buddy/decisions/questions/chat/tool",
        ] {
            assert_eq!(
                status(&router, "GET", uri).await,
                StatusCode::METHOD_NOT_ALLOWED,
                "GET {uri}"
            );
        }

        let frontend_error_request = || {
            Request::builder()
                .method("POST")
                .uri("/buddy/frontend-error")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "192.0.2.10")
                .body(Body::from(
                    r#"{"message":"test error","stack":"","url":"test","kind":"test"}"#,
                ))
                .unwrap()
        };
        for _ in 0..60 {
            let response = router
                .clone()
                .oneshot(frontend_error_request())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let limited = router.oneshot(frontend_error_request()).await.unwrap();
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}
