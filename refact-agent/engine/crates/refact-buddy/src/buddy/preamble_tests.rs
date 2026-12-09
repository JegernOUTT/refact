//! Core tests that need a running Buddy, whose bodies core keeps in test-support fixtures
//! (`chat::preamble_buddy_fixture`, `chat::prompts::persona_buddy_fixture`,
//! `chat::open_chat_buddy_fixture`, `event_bus::work_topics_buddy_fixture`): run here with Buddy
//! installed and, where they need one, a real Buddy service.

use std::path::PathBuf;

use refact_lsp::chat::preamble_buddy_fixture::{self as fixture, PreambleBuddy};

use crate::app_state::AppState;
use crate::buddy::slot::BuddySlotExt;

struct RealBuddy;

#[async_trait::async_trait]
impl PreambleBuddy for RealBuddy {
    async fn install(
        &self,
        app: &AppState,
        root: PathBuf,
        state: Option<refact_buddy_core::types::BuddyState>,
    ) {
        let (tx, _) = tokio::sync::broadcast::channel(16);
        *app.buddy.buddy.service().lock().await = Some(crate::buddy::actor::BuddyService::new(
            root,
            state.unwrap_or_else(refact_buddy_core::state::default_buddy_state),
            refact_buddy_core::settings::BuddySettings::default(),
            vec![],
            refact_buddy_core::runtime_queue::RuntimeQueue::new(),
            tx,
            None,
        ));
    }

    async fn hold(&self, app: &AppState) -> Box<dyn std::any::Any + Send> {
        Box::new(app.buddy.buddy.service().clone().lock_owned().await)
    }

    async fn companion(&self, app: AppState, source_id: &str) -> String {
        crate::buddy::companion::get_or_create(app, source_id)
            .await
            .unwrap()
            .chat_id
    }
}

#[tokio::test]
async fn same_named_persona_snapshots_do_not_cross_project_cache() {
    crate::install_for_tests();
    refact_lsp::chat::prompts::persona_buddy_fixture::same_named_persona_snapshots_do_not_cross_project_cache(
        &RealBuddy,
    )
    .await;
}

#[tokio::test]
async fn companion_reconciliation_does_not_resend_source_context() {
    crate::install_for_tests();
    fixture::companion_reconciliation_does_not_resend_source_context(&RealBuddy).await;
}

#[tokio::test]
async fn buddy_pulse_never_waits_for_an_index_writer() {
    crate::install_for_tests();
    fixture::buddy_pulse_never_waits_for_an_index_writer(&RealBuddy).await;
}

#[tokio::test]
async fn buddy_persona_never_waits_for_the_buddy_service() {
    crate::install_for_tests();
    fixture::buddy_persona_never_waits_for_the_buddy_service(&RealBuddy).await;
}

#[tokio::test]
async fn cold_buddy_persona_never_waits_and_a_later_send_can_render_it() {
    crate::install_for_tests();
    fixture::cold_buddy_persona_never_waits_and_a_later_send_can_render_it(&RealBuddy).await;
}

#[tokio::test]
async fn a_buddy_of_another_project_never_lends_its_persona() {
    crate::install_for_tests();
    fixture::a_buddy_of_another_project_never_lends_its_persona(&RealBuddy).await;
}

#[tokio::test]
async fn stateless_child_provider_uses_its_parent_scope_not_the_active_project() {
    crate::install_for_tests();
    fixture::stateless_child_provider_uses_its_parent_scope_not_the_active_project(&RealBuddy)
        .await;
}

#[tokio::test]
async fn a_warm_scope_serves_its_persona_without_waiting_for_the_buddy_service() {
    crate::install_for_tests();
    fixture::a_warm_scope_serves_its_persona_without_waiting_for_the_buddy_service(&RealBuddy)
        .await;
}

#[tokio::test]
async fn buddy_ledger_projection_preserves_live_writer_pin_and_rejects_competing_write() {
    crate::install_for_tests();
    refact_lsp::chat::open_chat_buddy_fixture::buddy_ledger_projection_preserves_live_writer_pin_and_rejects_competing_write().await;
}

#[tokio::test]
async fn buddy_setup_create_projects_and_reopens_its_canonical_trajectory() {
    crate::install_for_tests();
    refact_lsp::chat::open_chat_buddy_fixture::buddy_setup_create_projects_and_reopens_its_canonical_trajectory().await;
}

#[serial_test::serial(coordination_metrics, runtime_settings)]
#[tokio::test]
async fn attention_metrics_and_organization_push_mutations() {
    crate::install_for_tests();
    refact_lsp::event_bus::work_topics_buddy_fixture::attention_metrics_and_organization_push_mutations().await;
}

#[tokio::test]
async fn organization_inventory_uses_one_key_and_omits_foreign_items() {
    crate::install_for_tests();
    refact_lsp::event_bus::work_topics_buddy_fixture::organization_inventory_uses_one_key_and_omits_foreign_items().await;
}
