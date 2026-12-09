//! Process-wide cache of the workspace slash-command catalog (moved from
//! `http::routers::v1::at_commands`).

use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::app_state::AppState;
use crate::ext::config_dirs::get_ext_dirs;
use crate::ext::slash_commands::{load_slash_commands, SlashCommand};
use crate::integrations::mcp::mcp_prompts::mcp_prompts_as_slash_commands;

const SLASH_CACHE_TTL: Duration = Duration::from_secs(5);

struct SlashCacheEntry {
    commands: Vec<SlashCommand>,
    loaded_at: Instant,
    generation: u64,
}

static SLASH_CACHE: OnceLock<tokio::sync::RwLock<Option<SlashCacheEntry>>> = OnceLock::new();

pub async fn invalidate_slash_cache() {
    if let Some(lock) = SLASH_CACHE.get() {
        *lock.write().await = None;
    }
}

pub(crate) async fn load_cached_slash_commands(app: AppState) -> Vec<SlashCommand> {
    let current_gen = app
        .integrations
        .ext_cache_generation
        .load(Ordering::Relaxed);
    let lock = SLASH_CACHE.get_or_init(|| tokio::sync::RwLock::new(None));
    {
        let read = lock.read().await;
        if let Some(entry) = &*read {
            if entry.loaded_at.elapsed() < SLASH_CACHE_TTL && entry.generation == current_gen {
                return entry.commands.clone();
            }
        }
    }
    let ext_dirs = get_ext_dirs(app.clone()).await;
    let mut commands = load_slash_commands(&ext_dirs).await;
    let mcp_commands = mcp_prompts_as_slash_commands(app.gcx.clone()).await;
    commands.extend(mcp_commands);
    let mut write = lock.write().await;
    *write = Some(SlashCacheEntry {
        commands: commands.clone(),
        loaded_at: Instant::now(),
        generation: current_gen,
    });
    commands
}
