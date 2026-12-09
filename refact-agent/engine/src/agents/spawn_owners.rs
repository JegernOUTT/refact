//! The tasks background-agent launches own, drained at shutdown. Moved down from `agents::spawn`
//! (now in `refact-agents-rt`): subchat, Buddy and `background_tasks` register and drain them too.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[derive(Default)]
struct SpawnOwners {
    closing: bool,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    cancellations: Vec<std::sync::Weak<AtomicBool>>,
}
static SPAWN_OWNERS: std::sync::OnceLock<std::sync::Mutex<SpawnOwners>> =
    std::sync::OnceLock::new();

pub fn track_spawn_owner(
    task: impl std::future::Future<Output = ()> + Send + 'static,
    cleanup: bool,
) -> Result<(), String> {
    let mut owners = SPAWN_OWNERS
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| "spawn owner unavailable")?;
    owners.tasks.retain(|task| !task.is_finished());
    if !cleanup && (owners.closing || owners.tasks.len() >= 64) {
        return Err("spawn owner shutdown or capacity reached".into());
    }
    owners.tasks.push(tokio::spawn(task));
    Ok(())
}

pub fn track_cancellable_spawn_owner(
    task: impl std::future::Future<Output = ()> + Send + 'static,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let mut owners = SPAWN_OWNERS
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| "spawn owner unavailable")?;
    owners.tasks.retain(|task| !task.is_finished());
    owners.cancellations.retain(|flag| flag.strong_count() > 0);
    if owners.closing || owners.tasks.len() >= 64 {
        return Err("spawn owner shutdown or capacity reached".into());
    }
    owners.cancellations.push(Arc::downgrade(cancel));
    owners.tasks.push(tokio::spawn(task));
    Ok(())
}

/// Drain and join every owned spawn task.
///
/// `close_admission` permanently refuses all later spawn-owner registration and
/// must therefore be set only when the process is actually shutting down.
/// `BackgroundTasksHolder::abort` is also used to *recycle* a holder at runtime
/// during runtime reconfiguration, and latching this process-global gate there would make every
/// later supervised spawn fail with "spawn owner shutdown or capacity reached"
/// for the remaining life of the process.
pub async fn drain_spawn_owners(close_admission: bool) {
    loop {
        let tasks = {
            let mut owners = SPAWN_OWNERS.get_or_init(Default::default).lock().unwrap();
            owners.closing = owners.closing || close_admission;
            for cancel in owners
                .cancellations
                .drain(..)
                .filter_map(|flag| flag.upgrade())
            {
                cancel.store(true, std::sync::atomic::Ordering::Release);
            }
            std::mem::take(&mut owners.tasks)
        };
        if tasks.is_empty() {
            break;
        }
        for task in tasks {
            let _ = task.await;
        }
    }
}
