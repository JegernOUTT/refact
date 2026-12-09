//! Core's checkout process-approval test
//! (`refact_lsp::tools::tool_process::checkout_fixture`), run here with Buddy's native approval
//! surface: the approval snapshot and the approval route.

use refact_lsp::tools::tool_process::checkout_fixture::{self, NativeApprovals};
use serde_json::Value;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::http::routers::v1::buddy_native_approvals::{
    handle_approval_response, NativeApprovalRequest,
};

struct BuddyApprovals;

#[async_trait::async_trait]
impl NativeApprovals for BuddyApprovals {
    async fn snapshot(&self, app: &AppState) -> Value {
        crate::http::routers::v1::buddy_decisions::native_snapshot(
            app,
            refact_runtime_api::event_bus::Topic::BuddyApprovals,
        )
        .await
    }

    async fn respond(
        &self,
        app: AppState,
        chat_id: String,
        request: Value,
    ) -> Result<hyper::Response<hyper::Body>, ScratchError> {
        let request: NativeApprovalRequest = serde_json::from_value(request).unwrap();
        handle_approval_response(
            axum::extract::State(app),
            axum::extract::Path(chat_id),
            axum::Json(request),
        )
        .await
    }
}

#[tokio::test]
async fn command_checkout_process_confirmation_approval_and_spawn_preserve_child_cwd() {
    crate::install_for_tests();
    checkout_fixture::command_checkout_process_confirmation_approval_and_spawn_preserve_child_cwd(
        &BuddyApprovals,
    )
    .await;
}
