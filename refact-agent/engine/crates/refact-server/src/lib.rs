//! The engine's HTTP server, split out of `refact-lsp` so it compiles in its own rustc session:
//! the HTTP API handlers and their routes, the server start and its mDNS advertisement, the
//! event-bus topic producers, the LSP server and the engine entry points ([`run_with_cmdline`],
//! [`run_foreground_workspace`]).
//!
//! Core keeps the router assembly (`refact_lsp::http::routers`), the event bus's hub and key
//! validation, the route modules and topics other subsystems still own, and the state all of them
//! work on. [`install`] connects the two through `refact_lsp::wiring` (`http` for the routes,
//! `server` for the event bus); every binary calls it before starting the engine and
//! [`run_engine`] refuses to start without it.

#![recursion_limit = "256"]

use std::env;
use std::io::Write;
use std::panic;
use std::time::Duration;

use files_correction::canonical_path;
use tokio::task::JoinHandle;
use tracing::{info, Level};
use tracing_subscriber::prelude::__tracing_subscriber_SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

use crate::background_tasks::start_background_tasks;
use crate::lsp::spawn_lsp_task;
use crate::yaml_configs::create_configs::yaml_configs_for_startup;
use crate::yaml_configs::customization_registry::get_project_registry;

// The moved code keeps its `crate::...` paths into core through these re-exports.
pub(crate) use refact_lsp::{
    agentic, agents, app_state, at_commands, background_tasks, call_validation, caps, chat,
    client_state, codegraph, constants, coordination, custom_error, daemon_auth, daemon_link,
    event_bus_core, exec, ext, file_activity, file_filter, file_index, files_blocklist,
    files_correction, files_in_workspace, git, host, indexing_utils, knowledge, knowledge_graph,
    llm, memories, nicer_logs, postprocessing, privacy, providers, python_tool, runtime_settings,
    scratchpads, settings_files, stats, tasks, tokens, tool_jobs, tools, version,
    web_search_settings, wiring, workspace_roots, worktrees, yaml_configs,
};
#[cfg(test)]
pub(crate) use refact_lsp::{attention, test_paths, test_tmp};
// The integrations, which the server reaches through `refact_lsp::wiring::integrations`; only the
// relocated tests name them directly.
#[cfg(test)]
pub(crate) use refact_integrations_rt::integrations;

#[cfg(not(test))]
pub(crate) use refact_lsp::global_context;

/// Core's global context. In this crate's tests its gcx fixtures also install this crate and the
/// builtin tools, which the routes and the tool catalogs these tests drive need.
#[cfg(test)]
pub(crate) mod global_context {
    pub(crate) use refact_lsp::global_context::*;

    pub(crate) mod tests {
        use std::path::PathBuf;
        use std::sync::Arc;

        pub(crate) use refact_lsp::global_context::tests::*;

        pub(crate) async fn make_test_gcx() -> Arc<super::GlobalContext> {
            crate::install_for_tests();
            refact_lsp::global_context::tests::make_test_gcx().await
        }

        pub(crate) async fn make_test_gcx_with_dirs(
            cache_dir: PathBuf,
            config_dir: PathBuf,
        ) -> Arc<super::GlobalContext> {
            crate::install_for_tests();
            refact_lsp::global_context::tests::make_test_gcx_with_dirs(cache_dir, config_dir).await
        }
    }
}

pub mod event_bus;
pub mod http;
pub mod lsp;
#[cfg(test)]
mod relocated_tests;

struct Server;

#[async_trait::async_trait]
impl refact_lsp::wiring::server::ServerHooks for Server {
    async fn start_event_bus(&self, gcx: &std::sync::Arc<global_context::GlobalContext>) {
        event_bus::start(gcx).await;
    }

    fn validate_topic(
        &self,
        key: &refact_runtime_api::event_bus::TopicKey,
    ) -> Result<(), refact_runtime_api::event_bus::ErrorCode> {
        event_bus::state_topics::validate_server_topic(key)
    }
}

/// Installs the server into core: its HTTP routes (`refact_lsp::wiring::http`) and its event-bus
/// half (`refact_lsp::wiring::server`). Call it before starting the engine (every `refact-app`
/// binary does); calling it again does nothing.
pub fn install() {
    refact_lsp::wiring::http::register("refact-server", http::routers::v1::routes);
    refact_lsp::wiring::server::install(&Server);
}

/// What the engines in this crate's tests need: the server, the builtin tools, without which core
/// cannot build a tool catalog, the integrations runtime, the background-agent runtime, review,
/// apps and the scheduler, Buddy and the test broker secret core's own tests get without asking.
#[cfg(test)]
pub(crate) fn install_for_tests() {
    install();
    refact_tools::install();
    refact_integrations_rt::install();
    refact_agents_rt::install();
    refact_features::install();
    refact_buddy::install();
    refact_lsp::event_bus_core::install_test_broker_secret();
}

const EXEC_SHUTDOWN_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
// A process boundary only: live scope changes still require confirmed quiescence.
const ENGINE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

async fn with_shutdown_deadline<T>(
    shutdown: &tokio_util::sync::CancellationToken,
    timeout: Duration,
    lifecycle: impl std::future::Future<Output = T>,
) -> Result<T, String> {
    tokio::pin!(lifecycle);
    tokio::select! {
        biased;
        result = &mut lifecycle => return Ok(result),
        _ = shutdown.cancelled() => {},
    }
    tokio::time::timeout(timeout, lifecycle).await.map_err(|_| {
        format!("Refact shutdown timed out after {}s; exiting with cleanup unconfirmed. Some subprocesses may still be running and chat changes may not have been saved.", timeout.as_secs())
    })
}

pub fn workspace_lease_info_for(
    cmdline: &global_context::CommandLine,
) -> crate::host::lock::WorkspaceLeaseInfo {
    let command = if cmdline.project_id.is_empty() {
        "refact-lsp"
    } else {
        "refact worker"
    };
    crate::host::lock::WorkspaceLeaseInfo::for_current_process(
        cmdline.local_http_port(),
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

/// Settles discussion-thread runs an earlier engine left unfinished in the projects this engine
/// serves now. Runs a live engine still owns are the runner's to leave alone. A failure is
/// logged and leaves those runs as they were: it never stops the engine, and a project without
/// collaboration data has nothing to settle.
pub(crate) async fn recover_collaboration_runs(app: &crate::app_state::AppState, origin: &str) {
    #[cfg(test)]
    if let Ok(origins) = RECOVERY_ORIGINS.try_with(Clone::clone) {
        origins.lock().unwrap().push(origin.to_owned());
        return;
    }
    match chat::collaboration::runner::recover(app).await {
        Ok(0) => {}
        Ok(settled) => info!("{origin}: settled {settled} interrupted discussion-thread runs"),
        Err(error) => tracing::error!("{origin}: discussion-thread run recovery failed: {error}"),
    }
}

// Records which engine events would recover thread runs, in place of the runner, so the
// wiring can be tested without a collaboration store.
#[cfg(test)]
tokio::task_local! {
    pub(crate) static RECOVERY_ORIGINS: std::sync::Arc<std::sync::Mutex<Vec<String>>>;
}

pub async fn run_foreground_workspace() -> Result<(), String> {
    wiring::require_installed()?;
    let root = std::env::current_dir().map_err(|e| format!("read current directory: {e}"))?;
    let home = home::home_dir().ok_or("cannot identify the current user home directory")?;
    let root =
        crate::privacy::resolve_submitted_workspace_root(&home.join(".cache/refact"), &root)?;
    let mut cmdline =
        global_context::CommandLine::from_iter_safe(["refact-lsp"]).map_err(|e| e.to_string())?;
    cmdline.workspace_folder = root
        .to_str()
        .ok_or("workspace path is not UTF-8")?
        .to_owned();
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

/// Runs the engine until it shuts down; refuses to start unless every subsystem is installed.
pub async fn run_engine(
    cmdline: global_context::CommandLine,
    foreground_workspace: bool,
) -> Result<(), String> {
    // Before anything touches the user's directories: an engine without its Python tool
    // runtime, its builtin tools, its integrations runtime, review, apps and the scheduler, Buddy
    // or this server must not start.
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
    )
    .await
    {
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

    with_shutdown_deadline(
        &gcx.shutdown,
        ENGINE_SHUTDOWN_TIMEOUT,
        serve_engine(
            gcx.clone(),
            ask_shutdown_receiver,
            cmdline,
            foreground_workspace,
        ),
    )
    .await?
}

async fn serve_engine(
    gcx: std::sync::Arc<global_context::GlobalContext>,
    ask_shutdown_receiver: std::sync::mpsc::Receiver<String>,
    cmdline: global_context::CommandLine,
    foreground_workspace: bool,
) -> Result<(), String> {
    // Buddy starts in background tasks below, so startup import runtime events are best-effort.
    // The persisted last_report is picked up by Buddy pulse after initialization.
    let _ = ext::competitor_import::run_global_import(
        crate::app_state::AppState::from_gcx(gcx.clone()).await,
    )
    .await;

    crate::codegraph::cg_highlev::codegraph_init(gcx.clone()).await;

    // Start or connect to mcp servers
    let _ = wiring::integrations::load_integrations(gcx.clone(), &["**/*".to_string()]).await;

    // Before anything that could start or resume work, and only for the project this engine was
    // started on: it holds that workspace's lease (or shares it on purpose). An IDE's roots arrive
    // later and are recovered as the LSP accepts them.
    if !cmdline.workspace_folder.is_empty() {
        recover_collaboration_runs(
            &crate::app_state::AppState::from_gcx(gcx.clone()).await,
            "startup",
        )
        .await;
    }

    let mut background_tasks = start_background_tasks(gcx.clone()).await;

    let should_start_http = foreground_workspace || http::requested(&cmdline);
    let should_start_lsp = (cmdline.lsp_port == 0 && cmdline.lsp_stdin_stdout == 1)
        || (cmdline.lsp_port != 0 && cmdline.lsp_stdin_stdout == 0);

    let mut main_handle: Option<JoinHandle<()>> = None;
    let mut http_handle = None;
    if should_start_http {
        refact_lsp::event_bus::start(&gcx).await;
        http_handle = Some(http::start_server(
            gcx.clone(),
            ask_shutdown_receiver,
            foreground_workspace,
        ));
    }
    if should_start_lsp {
        if http_handle.is_none() {
            // FIXME: this ignores crate::global_context::block_until_signal , important because now we have a database to corrupt
            main_handle = spawn_lsp_task(gcx.clone(), cmdline.clone()).await;
        } else {
            background_tasks.push_back(spawn_lsp_task(gcx.clone(), cmdline.clone()).await.unwrap())
        }
    }
    let mut shutdown_result = match http_handle {
        Some(handle) => match handle.await {
            Ok(result) => result,
            Err(error) => Err(format!("HTTP server task failed: {error}")),
        },
        None => Ok(()),
    };
    if let Some(handle) = main_handle {
        let _ = handle.await;
    }

    gcx.request_shutdown();
    gcx.tool_jobs.scopes.begin_shutdown();
    // Nothing serves new Asks now; stop the running thread forks (bounded by the runner) before
    // tool jobs and chat sessions are drained under them.
    chat::collaboration::runner::shutdown_all(
        &crate::app_state::AppState::from_gcx(gcx.clone()).await,
    )
    .await;
    if let Err(error) = wiring::features::shutdown_review_readiness(gcx.clone()).await {
        tracing::warn!("review readiness shutdown failed: {error}");
        shutdown_result =
            shutdown_result.and(Err(format!("review readiness shutdown failed: {error}")));
    }
    gcx.tool_jobs.shutdown().await;
    chat::verifier::shutdown_card_verifiers(gcx.clone()).await;
    if let Err(error) =
        chat::close_all_chat_sessions(crate::app_state::AppState::from_gcx(gcx.clone()).await).await
    {
        tracing::error!("chat shutdown could not establish tool effect quiescence: {error}");
        shutdown_result = shutdown_result.and(Err(format!(
            "chat shutdown could not establish tool effect quiescence: {error}"
        )));
    }
    if let Err(error) = gcx.trajectory_index_coordinator.flush_all().await {
        tracing::warn!("trajectory index coordinator shutdown flush failed: {error}");
        shutdown_result = shutdown_result.and(Err(format!(
            "trajectory index coordinator shutdown flush failed: {error}"
        )));
    }
    gcx.goal_report_archives.shutdown().await;
    background_tasks.abort().await;
    let app = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    if let Err(error) = wiring::integrations::shutdown_browsers(&app).await {
        tracing::error!("named browser shutdown cleanup unconfirmed: {error}");
        shutdown_result = shutdown_result.and(Err(format!(
            "named browser shutdown cleanup unconfirmed: {error}"
        )));
    }
    gcx.git_operations_abort_flag
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let exec_cleanup = gcx
        .exec_registry
        .cleanup_shutdown(EXEC_SHUTDOWN_CLEANUP_TIMEOUT)
        .await;
    let exec_unconfirmed = exec_cleanup.runtime_failed_count > 0
        || exec_cleanup.child_failed_count > 0
        || exec_cleanup.runtime_timed_out_count > 0
        || exec_cleanup.child_timed_out_count > 0;
    if exec_unconfirmed {
        shutdown_result = shutdown_result.and(Err("exec shutdown cleanup unconfirmed".into()));
    }
    if exec_cleanup.removed_count > 0 || exec_unconfirmed {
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
    wiring::integrations::stop_sessions(gcx.clone()).await;
    if shutdown_result.is_ok() {
        info!("clean shutdown");
    }
    shutdown_result
}

#[cfg(test)]
mod shutdown_deadline {
    mod tests {
        use super::super::with_shutdown_deadline;
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        #[tokio::test(start_paused = true)]
        async fn deadline_starts_at_shutdown_and_allows_a_clean_drain() {
            let shutdown = CancellationToken::new();
            let (done, finished) = tokio::sync::oneshot::channel();
            let timeout = Duration::from_secs(30);
            let lifecycle = tokio::spawn({
                let shutdown = shutdown.clone();
                async move { with_shutdown_deadline(&shutdown, timeout, finished).await }
            });
            tokio::time::sleep(timeout * 2).await;
            assert!(
                !lifecycle.is_finished(),
                "running engines must not time out"
            );
            shutdown.cancel();
            tokio::time::sleep(timeout / 2).await;
            done.send("drained").unwrap();
            assert_eq!(lifecycle.await.unwrap().unwrap().unwrap(), "drained");
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn orphaned_pty_output_bounds_shutdown_without_settling_the_lease() {
            use crate::exec::{
                types::ExecLifecycleGuard, ExecEnvPolicy, ExecRegistry, ExecSpawnRequest,
                ExecStatus,
            };
            use crate::tool_jobs::{ExecutionLease, ScopeCoordinator, ScopeKey};
            use std::sync::{atomic::AtomicBool, Arc, Mutex};

            struct Guard(Mutex<Option<ExecutionLease>>);
            impl std::fmt::Debug for Guard {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("PTY execution guard")
                }
            }
            impl ExecLifecycleGuard for Guard {
                fn settle(&self) {
                    self.0.lock().unwrap().take();
                }
            }

            let temp = tempfile::tempdir().unwrap();
            let ready = temp.path().join("ready");
            let release = temp.path().join("release");
            let scopes = Arc::new(ScopeCoordinator::default());
            let lease = scopes
                .acquire(
                    &[ScopeKey::Chat {
                        project: temp.path().to_path_buf(),
                        chat_id: "pty-test".into(),
                    }],
                    Arc::new(AtomicBool::new(false)),
                )
                .unwrap();
            let guard = Arc::new(Guard(Mutex::new(Some(lease))));
            let registry = ExecRegistry::new();
            let mut request = ExecSpawnRequest::background("PTY holder")
                .with_argv(vec![
                    "/bin/bash".into(), "--noprofile".into(), "--norc".into(), "-c".into(),
                    r#"trap '' HUP; /usr/bin/setsid /bin/bash --noprofile --norc -c 'echo ready > "$1"; for ((i=0;i<500;i++)); do [ -f "$2" ] && exit 0; /bin/sleep .02; done' holder "$1" "$2" & wait"#.into(),
                    "parent".into(), ready.to_str().unwrap().into(), release.to_str().unwrap().into(),
                ])
                .with_env_policy(ExecEnvPolicy::Exact)
                .with_tty(true);
            request.execution_guard = Some(guard.clone());
            let id = registry
                .spawn(request)
                .await
                .unwrap()
                .snapshot
                .meta
                .process_id;
            let probe = tokio::time::timeout(Duration::from_secs(5), async {
                while !ready.is_file() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let status = registry.kill(&id).await.unwrap().status;
                let shutdown = CancellationToken::new();
                shutdown.cancel();
                let result = with_shutdown_deadline(
                    &shutdown,
                    Duration::from_millis(100),
                    scopes.drain_shutdown(),
                )
                .await;
                (status, result, guard.0.lock().unwrap().is_some())
            })
            .await;
            std::fs::write(release, "exit").unwrap();
            tokio::time::timeout(Duration::from_secs(3), scopes.drain_shutdown())
                .await
                .expect("real PTY EOF releases the lease")
                .unwrap();
            registry.cleanup_shutdown(Duration::from_secs(1)).await;

            let (status, result, kept_lease) = probe.expect("PTY shutdown probe must finish");
            assert_eq!(status, ExecStatus::Killed);
            assert!(result.unwrap_err().contains("cleanup unconfirmed"));
            assert!(
                kept_lease,
                "an unresolved execution must not be reported as settled"
            );
        }
    }
}
