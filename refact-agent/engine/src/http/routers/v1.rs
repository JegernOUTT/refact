//! The v1 router core assembles: the route sets whose handlers live in core (chat, trajectories,
//! tool jobs, task chats, providers) and those of the route modules other subsystems still keep in
//! core (apps, scheduler, organization, review and Buddy), every extension an upper crate
//! registers through `crate::wiring::http` — refact-server registers the rest of the engine's HTTP
//! API there (`refact_server::install()`), refact-integrations-rt the integration, browser and MCP
//! routes — and the layers they all share.
//!
//! In a real engine refact-server must be installed: without it the router has none of the
//! engine's own routes, so building it outside test mode panics (`wiring::uninstalled_fallback`).
//! Tests without it get only the routes of the crates they installed.

use axum::Router;
use axum::routing::{delete, get, post};

use crate::app_state::AppState;
use crate::chat::{
    handle_v1_chat_command_http, handle_v1_chat_cancel_queued, handle_v1_chat_reprioritize_queued,
    handle_v1_trajectories_all, handle_v1_trajectories_get, handle_v1_trajectory_path,
    handle_v1_trajectories_save,
};
use crate::http::utils::request_logging_middleware;
use crate::providers::http::{
    handle_v1_providers_list, handle_v1_defaults_update, handle_v1_openrouter_model_endpoints,
    handle_v1_provider_account_info, handle_v1_provider_add_custom_model,
    handle_v1_provider_available_models, handle_v1_provider_delete, handle_v1_provider_get,
    handle_v1_provider_health, handle_v1_provider_model_provider_update,
    handle_v1_provider_model_toggle, handle_v1_provider_oauth_callback,
    handle_v1_provider_oauth_exchange, handle_v1_provider_oauth_logout,
    handle_v1_project_defaults_update, handle_v1_provider_oauth_start,
    handle_v1_provider_remove_custom_model, handle_v1_provider_remove_custom_model_post,
    handle_v1_provider_schema, handle_v1_provider_quotas, handle_v1_provider_update,
    handle_v1_provider_usage_redeem, handle_v1_provider_usage_resets,
};
use crate::http::routers::v1::scheduler::{
    handle_v1_scheduler_cron_delete, handle_v1_scheduler_cron_get, handle_v1_scheduler_cron_patch,
    handle_v1_scheduler_cron_post, handle_v1_scheduler_cron_run,
};

mod apps;
pub mod automation_credentials;
pub mod browser_settings;
pub mod scheduler;
pub mod tool_jobs;

pub fn make_v1_router(app_state: AppState) -> Router<AppState> {
    if crate::wiring::server::hooks().is_none() {
        crate::wiring::uninstalled_fallback("server", crate::wiring::server::SERVER_NOT_INSTALLED);
    }
    let builder = Router::new()
        .merge(chat_routes())
        .merge(trajectories_routes())
        .merge(tool_jobs::router())
        .merge(task_chats_routes())
        .merge(providers_routes())
        .merge(apps_routes())
        .merge(browser_settings_routes())
        .merge(crate::review::http::router())
        .merge(scheduler_routes())
        .nest("/scheduler/credentials", automation_credentials::router());

    let builder = crate::wiring::http::apply(builder, &app_state);
    builder
        .layer(axum::middleware::from_fn(request_logging_middleware))
        .with_state(app_state)
}

fn chat_routes() -> Router<AppState> {
    Router::new()
        .route("/chats", post(crate::chat::handle_v1_create_chat))
        .route("/review-chats", post(crate::chat::handle_v1_create_review_chat))
        .route("/setup-chats/:target", post(crate::chat::handle_v1_create_setup_chat))
        .route("/chats/:chat_id/commands", post(handle_v1_chat_command_http))
        .route("/chats/:chat_id/history", get(crate::chat::ui_history::get_history))
        .route("/chats/:chat_id/history/message", get(crate::chat::ui_history::get_history_message))
        .route("/chats/:chat_id/messages/:message_id", get(crate::chat::ui_history::get_message))
        .route(
            "/chats/:chat_id/app-workspace",
            post(crate::chat::handle_v1_chat_app_workspace)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route(
            "/chats/:chat_id/queue/:client_request_id",
            delete(handle_v1_chat_cancel_queued).patch(handle_v1_chat_reprioritize_queued),
        )
}

fn task_chats_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/tasks/:task_id/planner-chats",
            post(crate::tasks::task_chats::handle_create_planner_chat),
        )
        .route(
            "/tasks/:task_id/linked-chats",
            post(crate::tasks::task_chats::handle_create_linked_chat),
        )
}

fn trajectories_routes() -> Router<AppState> {
    Router::new()
        .route("/trajectories/all", get(handle_v1_trajectories_all))
        .route(
            "/trajectories/:id",
            get(handle_v1_trajectories_get)
                .put(handle_v1_trajectories_save)
                .delete(crate::chat::trajectories::handle_v1_trajectories_remove),
        )
        .route("/trajectories/:id/path", get(handle_v1_trajectory_path))
}

fn providers_routes() -> Router<AppState> {
    Router::new()
        .route("/providers", get(handle_v1_providers_list))
        .route("/providers/quotas", get(handle_v1_provider_quotas))
        .route(
            "/providers/:name",
            get(handle_v1_provider_get)
                .post(handle_v1_provider_update)
                .delete(handle_v1_provider_delete),
        )
        .route(
            "/providers/:name/bedrock/profiles",
            get(crate::providers::bedrock_setup::profiles),
        )
        .route(
            "/providers/:name/bedrock/verify",
            post(crate::providers::bedrock_setup::verify),
        )
        .route(
            "/providers/:name/bedrock/probe",
            post(crate::providers::bedrock_setup::probe),
        )
        .route(
            "/providers/:name/bedrock/apply",
            post(crate::providers::bedrock_setup::apply),
        )
        .route("/providers/:name/schema", get(handle_v1_provider_schema))
        .route(
            "/providers/:name/available-models",
            get(handle_v1_provider_available_models),
        )
        .route(
            "/providers/:name/models/:model_id/endpoints",
            get(handle_v1_openrouter_model_endpoints),
        )
        .route(
            "/providers/:name/models/toggle",
            post(handle_v1_provider_model_toggle),
        )
        .route(
            "/providers/:name/models/provider",
            post(handle_v1_provider_model_provider_update),
        )
        .route(
            "/providers/:name/custom-models",
            post(handle_v1_provider_add_custom_model)
                .delete(handle_v1_provider_remove_custom_model),
        )
        .route(
            "/providers/:name/custom-models/remove",
            post(handle_v1_provider_remove_custom_model_post),
        )
        .route(
            "/providers/:name/account-info",
            get(handle_v1_provider_account_info),
        )
        .route("/providers/:name/health", get(handle_v1_provider_health))
        .route(
            "/providers/:name/litellm/account",
            get(crate::providers::litellm_http::get_account),
        )
        .route(
            "/providers/:name/litellm/usage",
            get(crate::providers::litellm_http::get_usage),
        )
        .route(
            "/providers/:name/usage/redeem",
            post(handle_v1_provider_usage_redeem),
        )
        .route(
            "/providers/:name/usage/resets",
            get(handle_v1_provider_usage_resets),
        )
        .route(
            "/providers/:name/oauth/start",
            post(handle_v1_provider_oauth_start),
        )
        .route(
            "/providers/:name/oauth/exchange",
            post(handle_v1_provider_oauth_exchange),
        )
        .route(
            "/providers/:name/oauth/logout",
            post(handle_v1_provider_oauth_logout),
        )
        .route(
            "/providers/:name/oauth/callback",
            get(handle_v1_provider_oauth_callback),
        )
        .route("/defaults", post(handle_v1_defaults_update))
        .route("/project-defaults", post(handle_v1_project_defaults_update))
}

fn apps_routes() -> Router<AppState> {
    Router::new()
        .route("/apps/:app_id/document", get(apps::document))
        .route(
            "/apps/commands",
            post(apps::commands).layer(axum::extract::DefaultBodyLimit::disable()),
        )
}

fn browser_settings_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/browser-settings",
            post(browser_settings::handle_v1_browser_settings_post),
        )
        .route(
            "/browser-settings/reveal-launch",
            post(browser_settings::handle_v1_browser_settings_reveal_launch),
        )
}

fn scheduler_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/scheduler/automation",
            post(scheduler::handle_v1_scheduler_automation_post),
        )
        .route(
            "/scheduler/automation/:id",
            delete(scheduler::handle_v1_scheduler_automation_delete)
                .put(scheduler::handle_v1_scheduler_automation_put),
        )
        .route(
            "/scheduler/automation/:id/control",
            post(scheduler::handle_v1_scheduler_automation_control),
        )
        .route(
            "/scheduler/cron",
            get(handle_v1_scheduler_cron_get).post(handle_v1_scheduler_cron_post),
        )
        .route(
            "/scheduler/cron/:id",
            delete(handle_v1_scheduler_cron_delete).patch(handle_v1_scheduler_cron_patch),
        )
        .route(
            "/scheduler/cron/:id/run",
            post(handle_v1_scheduler_cron_run),
        )
}
