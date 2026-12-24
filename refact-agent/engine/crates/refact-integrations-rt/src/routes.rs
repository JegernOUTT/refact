//! The integration routes, contributed to core's v1 router through `refact_lsp::wiring::http`.

use axum::routing::{delete, get, post};
use axum::Router;

use crate::app_state::AppState;
use crate::http::routers::v1::chat_mcp_leases;
use crate::http::routers::v1::mcp_interactions;
use crate::http::routers::v1::v1_browser_project;

use crate::http::routers::v1::v1_integrations::{
    handle_v1_integration_get, handle_v1_integration_icon, handle_v1_integration_save,
    handle_v1_integration_delete, handle_v1_integrations_mcp_logs,
};
use crate::http::routers::v1::mcp_server_info::{
    handle_v1_mcp_server_info, handle_v1_mcp_server_reconnect,
};
use crate::http::routers::v1::mcp_marketplace::{
    handle_v1_mcp_marketplace_get, handle_v1_mcp_marketplace_install,
    handle_v1_mcp_marketplace_installed, handle_v1_mcp_marketplace_update,
    handle_v1_mcp_marketplace_uninstall, handle_v1_mcp_auto_name, handle_v1_mcp_wizard_probe,
};
use crate::http::routers::v1::mcp_marketplace_sources::{
    handle_v1_mcp_marketplace_sources_get, handle_v1_mcp_marketplace_sources_post,
    handle_v1_mcp_marketplace_sources_delete, handle_v1_mcp_marketplace_sources_configure,
};
use crate::http::routers::v1::mcp_config_sharing::{handle_v1_mcp_export, handle_v1_mcp_import};
use crate::http::routers::v1::mcp_oauth::{
    handle_v1_mcp_oauth_start, handle_v1_mcp_oauth_exchange, handle_v1_mcp_oauth_callback,
    handle_v1_mcp_oauth_logout, handle_v1_mcp_oauth_cancel,
};
use crate::http::routers::v1::mcp_interactions::{handle_v1_mcp_interactions_respond};
use crate::http::routers::v1::v1_browser::{
    handle_browser_start, handle_browser_stop, handle_browser_screenshot, handle_browser_context,
    handle_browser_context_commit, handle_browser_element_pick, handle_browser_element_pick_cancel,
    handle_browser_curl, handle_browser_eval, handle_browser_inject_css, handle_browser_remove_css,
    handle_browser_dom_snapshot, handle_browser_accessibility, handle_browser_record_animation,
    handle_browser_handoff, handle_browser_annotate_start, handle_browser_annotate_clear,
    handle_browser_action,
};

/// Adds the integration routes to the v1 router before core applies its shared layers.
pub(crate) fn extend(router: Router<AppState>, app_state: &AppState) -> Router<AppState> {
    router
        .merge(integrations_routes())
        .merge(browser_routes())
        .merge(v1_browser_project::router(app_state.clone()))
        .merge(mcp_routes())
        .merge(litellm_mcp_routes())
}

fn integrations_routes() -> Router<AppState> {
    Router::new()
        .route("/integration-get", post(handle_v1_integration_get))
        .route("/integration-save", post(handle_v1_integration_save))
        .route("/integration-delete", delete(handle_v1_integration_delete))
        .route(
            "/integration-icon/:icon_name",
            get(handle_v1_integration_icon),
        )
        .route(
            "/integrations-mcp-logs",
            post(handle_v1_integrations_mcp_logs),
        )
}

fn browser_routes() -> Router<AppState> {
    Router::new()
        .route("/browser/start", post(handle_browser_start))
        .route("/browser/stop", post(handle_browser_stop))
        .route("/browser/screenshot", post(handle_browser_screenshot))
        .route("/browser/context", post(handle_browser_context))
        .route(
            "/browser/context/commit",
            post(handle_browser_context_commit),
        )
        .route("/browser/element-pick", post(handle_browser_element_pick))
        .route(
            "/browser/element-pick/cancel",
            post(handle_browser_element_pick_cancel),
        )
        .route("/browser/curl", post(handle_browser_curl))
        .route("/browser/eval", post(handle_browser_eval))
        .route("/browser/inject-css", post(handle_browser_inject_css))
        .route("/browser/remove-css", post(handle_browser_remove_css))
        .route("/browser/dom-snapshot", post(handle_browser_dom_snapshot))
        .route("/browser/accessibility", post(handle_browser_accessibility))
        .route(
            "/browser/record-animation",
            post(handle_browser_record_animation),
        )
        .route("/browser/handoff", post(handle_browser_handoff))
        .route(
            "/browser/annotate/start",
            post(handle_browser_annotate_start),
        )
        .route(
            "/browser/annotate/clear",
            post(handle_browser_annotate_clear),
        )
        .route("/browser/action", post(handle_browser_action))
}

fn mcp_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/chats/:chat_id/mcp-leases",
            post(chat_mcp_leases::handle_v1_chat_mcp_lease_create),
        )
        .route(
            "/chats/:chat_id/mcp-leases/:lease_id/renew",
            post(chat_mcp_leases::handle_v1_chat_mcp_lease_renew),
        )
        .route(
            "/chats/:chat_id/mcp-leases/:lease_id/release",
            post(chat_mcp_leases::handle_v1_chat_mcp_lease_release),
        )
        .route("/mcp/server/detail", post(handle_v1_mcp_server_info))
        .route(
            "/mcp-server-reconnect",
            post(handle_v1_mcp_server_reconnect),
        )
        .route("/mcp/marketplace", get(handle_v1_mcp_marketplace_get))
        .route(
            "/mcp/marketplace/install",
            post(handle_v1_mcp_marketplace_install),
        )
        .route(
            "/mcp/marketplace/installed",
            get(handle_v1_mcp_marketplace_installed),
        )
        .route(
            "/mcp/marketplace/update",
            post(handle_v1_mcp_marketplace_update),
        )
        .route(
            "/mcp/marketplace/uninstall",
            post(handle_v1_mcp_marketplace_uninstall),
        )
        .route("/mcp/auto-name", post(handle_v1_mcp_auto_name))
        .route("/mcp/wizard-probe", post(handle_v1_mcp_wizard_probe))
        .route(
            "/mcp/marketplace/sources",
            get(handle_v1_mcp_marketplace_sources_get).post(handle_v1_mcp_marketplace_sources_post),
        )
        .route(
            "/mcp/marketplace/sources/:id",
            delete(handle_v1_mcp_marketplace_sources_delete),
        )
        .route(
            "/mcp/marketplace/sources/:id/configure",
            post(handle_v1_mcp_marketplace_sources_configure),
        )
        .route("/mcp/export", post(handle_v1_mcp_export))
        .route("/mcp/import", post(handle_v1_mcp_import))
        .route("/mcp/oauth/start", post(handle_v1_mcp_oauth_start))
        .route("/mcp/oauth/exchange", post(handle_v1_mcp_oauth_exchange))
        .route("/mcp/oauth/callback", get(handle_v1_mcp_oauth_callback))
        .route("/mcp/oauth/logout", post(handle_v1_mcp_oauth_logout))
        .route("/mcp/oauth/cancel", post(handle_v1_mcp_oauth_cancel))
        .route(
            "/mcp/interactions/detail",
            post(mcp_interactions::handle_v1_mcp_interaction_detail),
        )
        .route(
            "/mcp/interactions/respond",
            post(handle_v1_mcp_interactions_respond),
        )
}

fn litellm_mcp_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/providers/:name/litellm/mcp",
            get(crate::providers::litellm_mcp::handle_litellm_mcp_get),
        )
        .route(
            "/providers/:name/litellm/mcp/rescan",
            post(crate::providers::litellm_mcp::handle_litellm_mcp_rescan),
        )
        .route(
            "/providers/:name/litellm/mcp/:server_id/enable",
            post(crate::providers::litellm_mcp::handle_litellm_mcp_enable),
        )
        .route(
            "/providers/:name/litellm/mcp/:server_id/disable",
            post(crate::providers::litellm_mcp::handle_litellm_mcp_disable),
        )
}
