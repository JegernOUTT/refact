#![recursion_limit = "256"]

use std::io::Write;
use std::env;
use std::panic;
use std::time::Duration;

use files_correction::canonical_path;
use integrations::running_integrations;
use tokio::task::JoinHandle;
use tracing::{info, Level};
use tracing_appender;
use backtrace;
use tracing_subscriber::prelude::__tracing_subscriber_SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

use crate::background_tasks::start_background_tasks;
use crate::lsp::spawn_lsp_task;
use crate::yaml_configs::create_configs::yaml_configs_for_startup;
use crate::yaml_configs::customization_registry::get_project_registry;

#[global_allocator]
static GLOBAL_ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

// mods roughly sorted by dependency ↓

pub use refact_agentic;
pub use refact_agents_core;
pub use refact_at_web;
pub use refact_browser;
pub use refact_buddy_core;
pub use refact_caps_core;
pub use refact_context_api;
pub use refact_exec;
pub use refact_file_edit_core;
pub use refact_files;
pub use refact_pricing_core;
pub use refact_runtime_api;
pub use refact_scope_utils;
pub use refact_self_update;
pub use refact_tasks;
pub use refact_chat_api;
pub use refact_chat_history;
pub use refact_core;
pub use refact_ext;
pub use refact_yaml_configs;
pub use refact_worktrees;
pub use refact_core::custom_error;
pub use refact_integrations;
pub use refact_scratchpads;
pub use refact_tool_api;
pub use refact_voice;
pub mod fuzzy_search;

pub mod agents;
pub mod app_state;
pub mod apps;
pub mod background_tasks;
pub mod browser_settings;
pub mod buddy;
pub mod cache_maintenance;
pub mod caps;
pub mod client_state;
pub mod host;
pub mod daemon_auth;
pub mod daemon_link;
pub mod event_bus;
pub mod event_bus_core;
pub mod global_context;
pub mod indexing_utils;
pub mod json_utils;
pub mod knowledge;
pub mod nicer_logs;
pub mod version;
pub mod yaml_configs;

pub mod at_commands;
pub mod coordination;
pub mod file_activity;
pub mod file_filter;
pub mod file_index;
pub mod files_blocklist;
pub mod files_correction;
pub mod files_in_jsonl;
pub mod files_in_workspace;
pub mod indexing_routing;
pub mod organization;

pub mod codegraph;
pub mod postprocessing;
pub mod review;
pub mod runtime_config;
pub mod scheduler;
pub mod scratchpad_abstract;
pub mod scratchpads;
pub mod self_exec;
pub mod self_update;
pub mod subchat;
pub mod supervision;
#[cfg(test)]
mod subchat_retry_tests;
pub mod tokens;
pub mod tool_jobs;
pub mod tools;
pub mod test_mode;
pub mod web_search_settings;
pub mod wiring;

pub mod llm;
pub use refact_postprocessing;
pub use refact_providers;
pub mod attention;
pub mod attention_delivery;
#[cfg(test)]
mod attention_leave_tests;
#[cfg(test)]
mod attention_timeout_tests;
pub mod providers;
pub mod questions;
pub mod runtime_settings;
pub mod worktrees;

pub mod call_validation;
pub mod chat;
pub mod http;
pub mod lsp;

pub mod agentic;
pub mod constants;
pub mod exec;
pub mod ext;
pub mod files_correction_cache;
pub mod git;
pub mod integrations;
pub mod knowledge_graph;
pub mod knowledge_index;
pub mod memories;
pub mod privacy;
pub mod stats;
pub mod tasks;
pub mod trajectory_memos;
pub mod voice;

#[cfg(any(test, feature = "test-support"))]
pub mod test_paths;

#[cfg(any(test, feature = "bench", feature = "test-support"))]
pub mod test_tmp;

const EXEC_SHUTDOWN_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

pub fn workspace_lease_info_for(
    cmdline: &global_context::CommandLine,
) -> crate::host::lock::WorkspaceLeaseInfo {
    let command = if cmdline.project_id.is_empty() {
        "refact-lsp"
    } else {
        "refact worker"
    };
    crate::host::lock::WorkspaceLeaseInfo::for_current_process(
        cmdline.http_port,
        cmdline.lsp_port,
        command,
    )
}

fn acquire_startup_workspace_leases(
    cache_dir: &std::path::Path,
    cmdline: &global_context::CommandLine,
) -> crate::host::lock::WorkspaceLeaseSet {
    if cmdline.workspace_folder.is_empty() {
        return crate::host::lock::WorkspaceLeaseSet::default();
    }
    let roots = crate::host::lock::normalize_workspace_roots(
        cache_dir,
        &[canonical_path(cmdline.workspace_folder.clone())],
    );
    match crate::host::lock::acquire_workspace_leases(&roots, &workspace_lease_info_for(cmdline)) {
        Ok(leases) => leases,
        Err(error) => {
            if cmdline.allow_shared_workspace {
                eprintln!("{error}");
                eprintln!(
                    "continuing anyway because --allow-shared-workspace was passed; both engines \
                     will index and write the same workspace state"
                );
                return crate::host::lock::WorkspaceLeaseSet::default();
            }
            eprintln!("{error}");
            eprintln!(
                "refusing to start a second engine for the same workspace; stop the other engine \
                 or pass --allow-shared-workspace to override"
            );
            let code = if cmdline.project_id.is_empty() {
                1
            } else {
                crate::host::lock::WORKSPACE_BUSY_EXIT_CODE
            };
            std::process::exit(code);
        }
    }
}

pub async fn run_foreground_workspace() -> Result<(), String> {
    wiring::require_installed()?;
    let root = std::env::current_dir().map_err(|e| format!("read current directory: {e}"))?;
    let home = home::home_dir().ok_or("cannot identify the current user home directory")?;
    let root = crate::privacy::resolve_submitted_workspace_root(&home.join(".cache/refact"), &root)?;
    let mut cmdline = global_context::CommandLine::from_iter_safe(["refact-lsp"])
        .map_err(|e| e.to_string())?;
    cmdline.workspace_folder = root.to_str().ok_or("workspace path is not UTF-8")?.to_owned();
    cmdline.daemon_auth_token = None;
    cmdline.mcp_oauth_callback_url = None;
    run_engine(cmdline, true).await
}

pub async fn run_with_cmdline(cmdline: global_context::CommandLine) {
    if let Err(error) = run_engine(cmdline, false).await {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

async fn run_engine(cmdline: global_context::CommandLine, foreground_workspace: bool) -> Result<(), String> {
    // Before anything touches the user's directories: an engine without its Python tool
    // runtime or its builtin tools must not start.
    wiring::require_installed()?;
    chat::perf_diagnostics::initialize_from_environment();

    unsafe {
        // Disabling owner validation in Git can theoretically allow code execution, but libgit2 doesn't run
        // executables, so the original risk doesn't apply. Repos in locations like CARGO_HOME would otherwise
        // be blocked, plus several more common cases in Windows. IDEs like VSCode and JetBrains already
        // prompt for trust when adding folders, so we disable the check.
        let _ = git2::opts::set_verify_owner_validation(false);
    }

    let cpu_num = std::thread::available_parallelism().unwrap().get();
    rayon::ThreadPoolBuilder::new()
        .num_threads(std::cmp::max(1, cpu_num / 2))
        .build_global()
        .unwrap();
    let home_dir = canonical_path(
        home::home_dir()
            .ok_or(())
            .expect("failed to find home dir")
            .to_string_lossy()
            .to_string(),
    );
    let cache_dir = home_dir.join(".cache").join("refact");
    let config_dir = home_dir.join(".config").join("refact");
    tokio::fs::create_dir_all(&cache_dir)
        .await
        .expect("failed to create cache dir");
    tokio::fs::create_dir_all(&config_dir)
        .await
        .expect("failed to create cache dir");
    let lease_cache_dir = cache_dir.clone();
    let lease_cmdline = cmdline.clone();
    let workspace_leases = tokio::task::spawn_blocking(move || {
        acquire_startup_workspace_leases(&lease_cache_dir, &lease_cmdline)
    })
    .await
    .expect("startup workspace lease acquisition task panicked");
    let mut writer_is_stderr = false;
    let (logs_writer, _guard) = if cmdline.logs_stderr {
        writer_is_stderr = true;
        tracing_appender::non_blocking(std::io::stderr())
    } else if !cmdline.logs_to_file.as_os_str().is_empty() {
        crate::host::logging::non_blocking_bounded_log_writer(&cmdline.logs_to_file)
    } else {
        let _ = write!(std::io::stderr(), "This rust binary keeps logs as files, rotated daily. Try\ntail -f {}/logs/\nor use --logs-stderr for debugging. Any errors will duplicate here in stderr.\n\n", cache_dir.display());
        tracing_appender::non_blocking(
            tracing_appender::rolling::RollingFileAppender::builder()
                .rotation(tracing_appender::rolling::Rotation::DAILY)
                .filename_prefix("rustbinary")
                .max_log_files(30)
                .build(cache_dir.join("logs"))
                .unwrap(),
        )
    };
    let my_layer = nicer_logs::CustomLayer::new(
        logs_writer.clone(),
        writer_is_stderr,
        if crate::host::logging::rust_log_is_set() {
            Level::TRACE
        } else if cmdline.verbose {
            Level::DEBUG
        } else {
            Level::INFO
        },
        Level::ERROR,
        cmdline.lsp_stdin_stdout == 0,
    )
    .with_filter(crate::host::logging::log_env_filter_with_default_level(
        if cmdline.verbose { "debug" } else { "info" },
    ));
    let _tracing = tracing_subscriber::registry().with(my_layer).init();

    panic::set_hook(Box::new(|panic_info| {
        let backtrace = backtrace::Backtrace::new();
        tracing::error!("Panic occurred: {:?}\n{:?}", panic_info, backtrace);
    }));

    match global_context::migrate_to_config_folder(&config_dir, &cache_dir).await {
        Ok(_) => {}
        Err(err) => {
            tracing::error!(
                "failed to migrate config files from .cache to .config: {:?}",
                err
            );
        }
    }

    {
        let build_info = crate::http::routers::info::get_build_info();
        for (k, v) in build_info {
            info!("{:>20} {}", k, v);
        }
        info!("cache dir: {}", cache_dir.display());
        for (arg_n, arg_v) in env::args_os().enumerate() {
            info!("cmdline[{}]: {:?}", arg_n, arg_v.to_string_lossy());
        }
    }

    let byok_config_path = match yaml_configs_for_startup(&config_dir, &cache_dir, &cmdline).await {
        Ok(path) => path,
        Err(error) => {
            eprintln!("Refusing to start: {error}");
            tracing::error!("Refusing to start: {error}");
            std::process::exit(1);
        }
    };
    if cmdline.only_create_yaml_configs {
        println!("{}", byok_config_path);
        std::process::exit(0);
    }

    let (gcx, ask_shutdown_receiver) = match global_context::create_global_context(
        cache_dir.clone(),
        config_dir.clone(),
        cmdline.clone(),
    ).await {
        Ok(context) => context,
        Err(error) => {
            tracing::error!(%error, "Refusing to start");
            eprintln!("Refusing to start: {error}");
            drop(workspace_leases);
            std::process::exit(1);
        }
    };
    *gcx.workspace_leases.lock().unwrap() = workspace_leases;

    if let Err(error) = crate::privacy::initialize_privacy(gcx.clone()).await {
        eprintln!("Refusing to start: {error}");
        std::process::exit(1);
    }

    if cmdline.print_customization {
        if let Some(registry) = get_project_registry(gcx.clone()).await {
            for e in registry.errors.iter() {
                eprintln!("{}: {}", e.file_path, e.error);
            }
            println!("{}", serde_json::to_string_pretty(&registry).unwrap());
        } else {
            eprintln!("Failed to load project registry");
        }
        std::process::exit(0);
    }

    // Buddy starts in background tasks below, so startup import runtime events are best-effort.
    // The persisted last_report is picked up by Buddy pulse after initialization.
    let _ = ext::competitor_import::run_global_import(
        crate::app_state::AppState::from_gcx(gcx.clone()).await,
    )
    .await;

    crate::codegraph::cg_highlev::codegraph_init(gcx.clone()).await;

    // Start or connect to mcp servers
    let _ = running_integrations::load_integrations(gcx.clone(), &["**/*".to_string()]).await;

    let mut background_tasks = start_background_tasks(gcx.clone(), &config_dir).await;

    let should_start_http = foreground_workspace || cmdline.http_port != 0;
    let should_start_lsp = (cmdline.lsp_port == 0 && cmdline.lsp_stdin_stdout == 1)
        || (cmdline.lsp_port != 0 && cmdline.lsp_stdin_stdout == 0);

    let mut main_handle: Option<JoinHandle<()>> = None;
    let mut http_handle = None;
    if should_start_http {
        event_bus::start(&gcx).await;
        http_handle = Some(http::start_server(gcx.clone(), ask_shutdown_receiver, foreground_workspace));
    }
    if should_start_lsp {
        if http_handle.is_none() {
            // FIXME: this ignores crate::global_context::block_until_signal , important because now we have a database to corrupt
            main_handle = spawn_lsp_task(gcx.clone(), cmdline.clone()).await;
        } else {
            background_tasks.push_back(spawn_lsp_task(gcx.clone(), cmdline.clone()).await.unwrap())
        }
    }
    let http_result = match http_handle {
        Some(handle) => match handle.await {
            Ok(result) => result,
            Err(error) => Err(format!("HTTP server task failed: {error}")),
        },
        None => Ok(()),
    };
    if let Some(handle) = main_handle {
        let _ = handle.await;
    }

    gcx.tool_jobs.scopes.begin_shutdown();
    if let Err(error) = gcx.review_readiness.shutdown().await {
        tracing::warn!("review readiness shutdown failed: {error}");
    }
    gcx.tool_jobs.shutdown().await;
    chat::verifier::shutdown_card_verifiers(gcx.clone()).await;
    if let Err(error) =
        chat::close_all_chat_sessions(crate::app_state::AppState::from_gcx(gcx.clone()).await).await
    {
        tracing::error!("chat shutdown could not establish tool effect quiescence: {error}");
    }
    if let Err(error) = gcx.trajectory_index_coordinator.flush_all().await {
        tracing::warn!("trajectory index coordinator shutdown flush failed: {error}");
    }
    gcx.goal_report_archives.shutdown().await;
    background_tasks.abort().await;
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    let (_, named_cleanup) = tokio::join!(
        integrations::browser_runtime::project_browser::shutdown_project_runtimes(&app),
        integrations::browser_runtime::named_sessions::shutdown_named_sessions(&app),
    );
    if let Err(error) = named_cleanup {
        tracing::error!("named browser shutdown cleanup unconfirmed: {error}");
    }
    gcx.git_operations_abort_flag
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let exec_cleanup = gcx
        .exec_registry
        .cleanup_shutdown(EXEC_SHUTDOWN_CLEANUP_TIMEOUT)
        .await;
    if exec_cleanup.removed_count > 0 {
        info!(
            "exec shutdown cleanup removed {} records, stopped {} runtime processes and {} children, failed runtime/child {}/{}, timed out runtime/child {}/{}",
            exec_cleanup.removed_count,
            exec_cleanup.runtime_stopped_count,
            exec_cleanup.child_stopped_count,
            exec_cleanup.runtime_failed_count,
            exec_cleanup.child_failed_count,
            exec_cleanup.runtime_timed_out_count,
            exec_cleanup.child_timed_out_count
        );
    }
    integrations::sessions::stop_sessions(gcx.clone()).await;
    info!("bb\n");
    http_result
}

pub mod python_tool;
