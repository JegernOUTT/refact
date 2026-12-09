//! The Buddy service fixture shared by this crate's Buddy tests and refact-server's relocated Buddy
//! draft tests (they save through refact-server's handlers).

use tokio::sync::broadcast;

use super::actor::BuddyService;
use super::settings::BuddySettings;
use super::slot::BuddySlotExt;
use super::state::default_buddy_state;
use crate::app_state::AppState;

/// A Buddy service on a fresh temporary root, and the receiver of its events.
pub fn make_service_with_events() -> (BuddyService, broadcast::Receiver<super::events::BuddyEvent>) {
    let (tx, rx) = broadcast::channel(16);
    let svc = BuddyService::new(
        std::env::temp_dir().join(format!("buddy-test-{}", uuid::Uuid::new_v4())),
        default_buddy_state(),
        BuddySettings::default(),
        Vec::new(),
        super::runtime_queue::RuntimeQueue::new(),
        tx,
        None,
    );
    (svc, rx)
}

pub fn make_service() -> BuddyService {
    make_service_with_events().0
}

/// A test context whose app state carries a Buddy service.
pub async fn make_gcx_with_buddy() -> AppState {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let app = crate::app_state::AppState::from_gcx(gcx).await;
    let buddy_arc = app.buddy.buddy.service().clone();
    *buddy_arc.lock().await = Some(make_service());
    app
}
