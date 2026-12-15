use std::collections::HashMap;
use std::convert::Infallible;
use std::future::{ready, Future, Ready};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use process_wrap::tokio::{KillOnDrop, TokioCommandWrap};
#[cfg(windows)]
use process_wrap::tokio::JobObject;
#[cfg(unix)]
use process_wrap::tokio::ProcessGroup;
use refact_core::provider_types::CredentialSpec;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio::time::Instant;

const OUTPUT_LIMIT: usize = 16 * 1024;
const SAFE_ENV: &[&str] = &[
    "HOME",
    "PATH",
    "TMPDIR",
    "TMP",
    "TEMP",
    "USER",
    "LOGNAME",
    "SystemRoot",
    "ComSpec",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "USERNAME",
];

#[derive(Debug)]
pub enum CheckedCredentialError<E> {
    Admission(E),
    Credential(String),
}

impl CheckedCredentialError<Infallible> {
    fn into_legacy(self) -> String {
        match self {
            Self::Admission(never) => match never {},
            Self::Credential(message) => message,
        }
    }
}

fn allow_legacy() -> Ready<Result<(), Infallible>> {
    ready(Ok(()))
}

/// The committed value is read without the flight lock, so a refresh command in
/// flight never holds back a credential that is still reusable.
#[derive(Default)]
struct CacheEntry {
    committed: StdMutex<Option<(String, Instant)>>,
    flight: Mutex<Option<tokio::task::AbortHandle>>,
    scheduled_refresh: AtomicUsize,
}

impl CacheEntry {
    /// The committed value when `can_reuse` accepts it, or, for ordinary resolution,
    /// while the scheduled refresh is replacing it: command credentials carry no expiry
    /// and the refresh interval is only a cadence.
    fn reusable(
        &self,
        can_reuse: impl Fn(&str, Instant) -> bool,
        while_refreshing: bool,
    ) -> Option<String> {
        let refreshing = while_refreshing && self.scheduled_refresh.load(Ordering::Acquire) > 0;
        let committed = self
            .committed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        committed
            .as_ref()
            .filter(|(value, created)| refreshing || can_reuse(value, *created))
            .map(|(value, _)| value.clone())
    }

    fn committed_at(&self) -> Option<Instant> {
        let committed = self
            .committed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        committed.as_ref().map(|(_, created)| *created)
    }

    fn commit(&self, value: String, created: Instant) {
        *self
            .committed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some((value, created));
    }
}

impl Drop for CacheEntry {
    fn drop(&mut self) {
        if let Some(task) = self.flight.get_mut().take() {
            task.abort();
        }
    }
}

type CacheKey = (String, CredentialSpec);
type SharedEntry = Arc<CacheEntry>;

fn cache() -> &'static StdMutex<HashMap<CacheKey, SharedEntry>> {
    static CACHE: OnceLock<StdMutex<HashMap<CacheKey, SharedEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn cache_entry(provider_id: &str, spec: &CredentialSpec) -> Result<SharedEntry, String> {
    let key = (provider_id.to_string(), spec.clone());
    let mut entries = cache()
        .lock()
        .map_err(|_| "credential cache unavailable".to_string())?;
    entries.retain(|(id, cached_spec), _| id != provider_id || cached_spec == spec);
    Ok(entries
        .entry(key)
        .or_insert_with(|| Arc::new(CacheEntry::default()))
        .clone())
}

fn owns_entry(provider_id: &str, spec: &CredentialSpec, shared: &SharedEntry) -> bool {
    cache().lock().is_ok_and(|entries| {
        entries
            .get(&(provider_id.to_string(), spec.clone()))
            .is_some_and(|current| Arc::ptr_eq(current, shared))
    })
}

pub async fn resolve(
    provider_id: &str,
    spec: &CredentialSpec,
    force_refresh: bool,
) -> Result<String, String> {
    resolve_checked(provider_id, spec, force_refresh, allow_legacy)
        .await
        .map_err(CheckedCredentialError::into_legacy)
}

pub async fn resolve_checked<E, F>(
    provider_id: &str,
    spec: &CredentialSpec,
    force_refresh: bool,
    check: impl FnMut() -> F,
) -> Result<String, CheckedCredentialError<E>>
where
    F: Future<Output = Result<(), E>>,
{
    spec.validate()
        .map_err(CheckedCredentialError::Credential)?;
    let requested_at = Instant::now();
    resolve_with_checks(
        provider_id,
        spec,
        |_, created| {
            if force_refresh {
                created >= requested_at
            } else {
                created.elapsed() < Duration::from_millis(spec.refresh_interval_ms())
            }
        },
        !force_refresh,
        check,
    )
    .await
}

pub async fn refresh_after_rejection(
    provider_id: &str,
    spec: &CredentialSpec,
    rejected_value: &str,
) -> Result<String, String> {
    refresh_after_rejection_checked(provider_id, spec, rejected_value, allow_legacy)
        .await
        .map_err(CheckedCredentialError::into_legacy)
}

pub async fn refresh_after_rejection_checked<E, F>(
    provider_id: &str,
    spec: &CredentialSpec,
    rejected_value: &str,
    check: impl FnMut() -> F,
) -> Result<String, CheckedCredentialError<E>>
where
    F: Future<Output = Result<(), E>>,
{
    spec.validate()
        .map_err(CheckedCredentialError::Credential)?;
    resolve_with_checks(
        provider_id,
        spec,
        |value, _| value != rejected_value,
        false,
        check,
    )
    .await
}

/// Marks a scheduled refresh as pending or in flight for as long as it lives.
struct ScheduledRefresh<'a>(&'a CacheEntry);

impl<'a> ScheduledRefresh<'a> {
    fn announce(entry: &'a CacheEntry) -> Self {
        entry.scheduled_refresh.fetch_add(1, Ordering::AcqRel);
        Self(entry)
    }
}

impl Drop for ScheduledRefresh<'_> {
    fn drop(&mut self) {
        self.0.scheduled_refresh.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn resolve_with_checks<E, F>(
    provider_id: &str,
    spec: &CredentialSpec,
    can_reuse: impl Fn(&str, Instant) -> bool,
    while_refreshing: bool,
    mut check: impl FnMut() -> F,
) -> Result<String, CheckedCredentialError<E>>
where
    F: Future<Output = Result<(), E>>,
{
    let shared = cache_entry(provider_id, spec).map_err(CheckedCredentialError::Credential)?;
    if let Some(value) = shared.reusable(&can_reuse, while_refreshing) {
        check().await.map_err(CheckedCredentialError::Admission)?;
        return Ok(value);
    }
    let mut flight = shared.flight.lock().await;
    check().await.map_err(CheckedCredentialError::Admission)?;
    if let Some(value) = shared.reusable(&can_reuse, false) {
        return Ok(value);
    }
    let process = prepare_command(spec);
    check().await.map_err(CheckedCredentialError::Admission)?;
    let value = execute(process, spec.timeout_ms())
        .await
        .map_err(CheckedCredentialError::Credential)?;
    let created = Instant::now();
    shared.commit(value.clone(), created);
    if let Some(task) = flight.take() {
        task.abort();
    }
    let provider_id = provider_id.to_string();
    let spec = spec.clone();
    let refresh_interval = Duration::from_millis(spec.refresh_interval_ms());
    let margin = (refresh_interval / 10).min(Duration::from_secs(30));
    if !margin.is_zero() {
        let deadline = tokio::time::Instant::now() + refresh_interval - margin;
        let weak = Arc::downgrade(&shared);
        *flight = Some(
            tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                // Announced before the flight is taken: a caller that finds the flight
                // held by this refresh always sees it and reuses the committed value.
                let _scheduled = ScheduledRefresh::announce(&shared);
                let _flight = shared.flight.lock().await;
                #[cfg(all(test, unix))]
                tests::park_scheduled_refresh(&provider_id).await;
                if shared.committed_at() != Some(created) {
                    return;
                }
                let Ok(value) = execute(prepare_command(&spec), spec.timeout_ms()).await else {
                    return;
                };
                if owns_entry(&provider_id, &spec, &shared) {
                    shared.commit(value, Instant::now());
                }
            })
            .abort_handle(),
        );
    }
    Ok(value)
}

pub fn invalidate(provider_id: &str) {
    if let Ok(mut entries) = cache().lock() {
        entries.retain(|(id, _), _| id != provider_id);
    }
}

fn prepare_command(spec: &CredentialSpec) -> TokioCommandWrap {
    let CredentialSpec::Command {
        command,
        args,
        cwd,
        env_passthrough,
        ..
    } = spec;

    let mut command_process = tokio::process::Command::new(command);
    command_process
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    if let Some(cwd) = cwd {
        command_process.current_dir(cwd);
    }
    for (name, value) in std::env::vars_os() {
        let name_text = name.to_string_lossy();
        let safe_env = if cfg!(windows) {
            SAFE_ENV
                .iter()
                .any(|safe| name_text.eq_ignore_ascii_case(safe))
        } else {
            SAFE_ENV.iter().any(|safe| name_text == *safe)
        };
        if safe_env
            || env_passthrough
                .iter()
                .any(|pattern| wildcard_match(pattern, &name_text))
        {
            command_process.env(name, value);
        }
    }

    let mut process = TokioCommandWrap::from(command_process);
    process.wrap(KillOnDrop);
    #[cfg(unix)]
    process.wrap(ProcessGroup::leader());
    #[cfg(windows)]
    process.wrap(JobObject);
    process
}

async fn execute(mut process: TokioCommandWrap, timeout_ms: u64) -> Result<String, String> {
    let mut child = process
        .spawn()
        .map_err(|_| "credential command could not be started".to_string())?;
    let stdout = child
        .stdout()
        .take()
        .ok_or_else(|| "credential command output unavailable".to_string())?;
    let stderr = child
        .stderr()
        .take()
        .ok_or_else(|| "credential command output unavailable".to_string())?;
    let execution = async {
        let wait = async {
            Box::into_pin(child.wait())
                .await
                .map_err(|_| "credential command failed while waiting".to_string())
        };
        tokio::try_join!(wait, read_capped(stdout), read_capped(stderr))
    };
    let (status, stdout, stderr) =
        match tokio::time::timeout(Duration::from_millis(timeout_ms), execution).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                let _ = Box::into_pin(child.kill()).await;
                return Err(error);
            }
            Err(_) => {
                let _ = Box::into_pin(child.kill()).await;
                return Err("credential command timed out".to_string());
            }
        };
    if stdout.len() > OUTPUT_LIMIT {
        return Err("credential command stdout exceeded the size limit".to_string());
    }
    if stderr.len() > OUTPUT_LIMIT {
        return Err("credential command stderr exceeded the size limit".to_string());
    }
    if !status.success() {
        return Err("credential command exited unsuccessfully".to_string());
    }
    let value = String::from_utf8(stdout)
        .map_err(|_| "credential command stdout was not valid UTF-8".to_string())?;
    let value = value.trim();
    if value.is_empty() {
        return Err("credential command returned an empty credential".to_string());
    }
    Ok(value.to_string())
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(OUTPUT_LIMIT + 1);
    let mut chunk = [0u8; 4096];
    loop {
        let count = reader
            .read(&mut chunk)
            .await
            .map_err(|_| "credential command output could not be read".to_string())?;
        if count == 0 {
            break;
        }
        if bytes.len() <= OUTPUT_LIMIT {
            let remaining = OUTPUT_LIMIT + 1 - bytes.len();
            bytes.extend_from_slice(&chunk[..count.min(remaining)]);
        }
    }
    Ok(bytes)
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == value;
    }
    let mut remainder = value;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if index == 0 && !pattern.starts_with('*') {
            let Some(next) = remainder.strip_prefix(part) else {
                return false;
            };
            remainder = next;
        } else if let Some(position) = remainder.find(part) {
            remainder = &remainder[position + part.len()..];
        } else {
            return false;
        }
    }
    pattern.ends_with('*') || remainder.is_empty()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::future::poll_fn;
    use std::task::Poll;

    use refact_core::provider_types::{
        DEFAULT_CREDENTIAL_REFRESH_INTERVAL_MS, DEFAULT_CREDENTIAL_TIMEOUT_MS,
    };

    fn shell_spec(script: &str) -> CredentialSpec {
        CredentialSpec::Command {
            command: "sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            timeout_ms: DEFAULT_CREDENTIAL_TIMEOUT_MS,
            refresh_interval_ms: DEFAULT_CREDENTIAL_REFRESH_INTERVAL_MS,
            cwd: None,
            env_passthrough: Vec::new(),
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum AdmissionDenial {
        Conflict,
        Cancelled,
    }

    fn marker_spec(dir: &tempfile::TempDir) -> CredentialSpec {
        let mut spec = shell_spec("printf started > marker && printf token");
        let CredentialSpec::Command {
            cwd, ..
        } = &mut spec;
        *cwd = Some(dir.path().to_str().unwrap().to_owned());
        spec
    }

    #[tokio::test]
    async fn caches_and_force_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("count");
        let script = format!(
            "n=$(cat '{}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{}'; echo $n",
            count.display(),
            count.display()
        );
        let spec = shell_spec(&script);
        assert_eq!(resolve("cache", &spec, false).await.unwrap(), "1");
        assert_eq!(resolve("cache", &spec, false).await.unwrap(), "1");
        assert_eq!(resolve("cache", &spec, true).await.unwrap(), "2");
    }

    #[tokio::test]
    async fn concurrent_rejection_refreshes_are_singleflight() {
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("refresh-count");
        let script = format!(
            "n=$(cat '{}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{}'; echo $n",
            count.display(),
            count.display()
        );
        let spec = Arc::new(shell_spec(&script));
        assert_eq!(resolve("refresh", &spec, false).await.unwrap(), "1");
        let first = tokio::spawn({
            let spec = spec.clone();
            async move { refresh_after_rejection("refresh", &spec, "1").await }
        });
        let second = tokio::spawn({
            let spec = spec.clone();
            async move { refresh_after_rejection("refresh", &spec, "1").await }
        });
        assert_eq!(first.await.unwrap().unwrap(), "2");
        assert_eq!(second.await.unwrap().unwrap(), "2");
    }

    #[tokio::test]
    async fn checked_commands_recheck_authority_after_singleflight_wait() {
        for refresh in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("marker");
            let spec = marker_spec(&dir);
            let provider_id = if refresh {
                "checked-refresh"
            } else {
                "checked-resolve"
            };
            if refresh {
                assert_eq!(resolve(provider_id, &spec, false).await.unwrap(), "token");
                std::fs::remove_file(&marker).unwrap();
            }

            let entry = cache_entry(provider_id, &spec).unwrap();
            let holder = entry.flight.lock().await;
            let authority = Cell::new(Ok(()));
            let checks = Cell::new(0);
            let run_checked = || async {
                let check = || {
                    checks.set(checks.get() + 1);
                    ready(authority.get())
                };
                if refresh {
                    refresh_after_rejection_checked(provider_id, &spec, "token", check).await
                } else {
                    resolve_checked(provider_id, &spec, false, check).await
                }
            };

            let waiting = run_checked();
            tokio::pin!(waiting);
            poll_fn(|cx| {
                assert!(waiting.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            assert_eq!(checks.get(), 0);
            let denial = if refresh {
                AdmissionDenial::Cancelled
            } else {
                AdmissionDenial::Conflict
            };
            authority.set(Err(denial));
            drop(holder);
            match waiting.await {
                Err(CheckedCredentialError::Admission(actual)) => assert_eq!(actual, denial),
                other => panic!("expected typed admission denial, got {other:?}"),
            }
            assert_eq!(checks.get(), 1);
            assert!(!marker.exists());

            authority.set(Ok(()));
            assert_eq!(run_checked().await.unwrap(), "token");
            assert_eq!(checks.get(), 3);
            std::fs::remove_file(&marker).unwrap();

            let value = if refresh {
                refresh_after_rejection(provider_id, &spec, "token").await
            } else {
                resolve(provider_id, &spec, true).await
            };
            assert_eq!(value.unwrap(), "token");
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), "started");
        }
    }

    #[tokio::test]
    async fn checked_command_can_be_refused_at_the_spawn_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let spec = marker_spec(&dir);
        let checks = Cell::new(0);
        let result = resolve_checked("checked-spawn", &spec, false, || {
            let count = checks.get() + 1;
            checks.set(count);
            ready(if count == 1 {
                Ok(())
            } else {
                Err(AdmissionDenial::Conflict)
            })
        })
        .await;
        assert!(matches!(
            result,
            Err(CheckedCredentialError::Admission(AdmissionDenial::Conflict))
        ));
        assert_eq!(checks.get(), 2);
        assert!(!dir.path().join("marker").exists());
    }

    #[tokio::test]
    async fn checked_resolution_does_not_return_a_cached_value_after_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let spec = marker_spec(&dir);
        let provider_id = "checked-cache-hit";
        assert_eq!(resolve(provider_id, &spec, false).await.unwrap(), "token");
        let deny = || ready(Err(AdmissionDenial::Conflict));
        assert!(matches!(
            resolve_checked(provider_id, &spec, false, deny).await,
            Err(CheckedCredentialError::Admission(AdmissionDenial::Conflict))
        ));
        assert!(matches!(
            refresh_after_rejection_checked(provider_id, &spec, "different-token", deny).await,
            Err(CheckedCredentialError::Admission(AdmissionDenial::Conflict))
        ));
    }

    #[tokio::test]
    async fn reports_timeout_nonzero_empty_and_oversized_without_output() {
        let mut timeout = shell_spec("sleep 1; echo secret");
        let CredentialSpec::Command {
            timeout_ms, ..
        } = &mut timeout;
        *timeout_ms = 100;
        assert!(resolve("timeout", &timeout, false)
            .await
            .unwrap_err()
            .contains("timed out"));
        assert!(
            resolve("nonzero", &shell_spec("echo secret >&2; exit 2"), false)
                .await
                .unwrap_err()
                .contains("unsuccessfully")
        );
        assert!(resolve("empty", &shell_spec("printf '  '"), false)
            .await
            .unwrap_err()
            .contains("empty"));
        assert!(resolve("non-utf8", &shell_spec("printf '\\377'"), false)
            .await
            .unwrap_err()
            .contains("UTF-8"));
        let error = resolve("large", &shell_spec("head -c 20000 /dev/zero"), false)
            .await
            .unwrap_err();
        assert!(error.contains("size limit"));
        assert!(!error.contains("secret"));
        assert!(resolve(
            "large-err",
            &shell_spec("head -c 20000 /dev/zero >&2"),
            false
        )
        .await
        .unwrap_err()
        .contains("stderr"));
    }

    #[tokio::test]
    async fn scrubs_environment_and_allows_explicit_passthrough() {
        std::env::set_var("REFACT_CREDENTIAL_TEST_SECRET", "visible");
        let scrubbed = shell_spec("printf ${REFACT_CREDENTIAL_TEST_SECRET:-scrubbed}");
        assert_eq!(
            resolve("env-a", &scrubbed, false).await.unwrap(),
            "scrubbed"
        );
        let mut passed = scrubbed;
        let CredentialSpec::Command {
            env_passthrough, ..
        } = &mut passed;
        env_passthrough.push("REFACT_CREDENTIAL_TEST_*".to_string());
        assert_eq!(resolve("env-b", &passed, false).await.unwrap(), "visible");
        std::env::remove_var("REFACT_CREDENTIAL_TEST_SECRET");
    }

    fn fifo(path: &std::path::Path) {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn scheduled_refresh_does_not_hold_back_a_reusable_credential() {
        // A live blocking task keeps the paused clock from auto-advancing while
        // the real credential commands run.
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let inhibitor = tokio::task::spawn_blocking(move || {
            let _ = held.recv();
        });
        let dir = tempfile::tempdir().unwrap();
        let (started, gate) = (dir.path().join("started"), dir.path().join("gate"));
        fifo(&started);
        fifo(&gate);
        let mut spec = shell_spec(
            "n=$(cat count 2>/dev/null || echo 0); n=$((n+1)); echo $n > count; \
             if [ $n -gt 1 ]; then echo > started; read _ < gate; fi; printf token-$n",
        );
        let CredentialSpec::Command {
            cwd, ..
        } = &mut spec;
        *cwd = Some(dir.path().to_str().unwrap().to_owned());
        let provider_id = "scheduled-refresh";
        assert_eq!(resolve(provider_id, &spec, false).await.unwrap(), "token-1");

        tokio::time::advance(Duration::from_millis(spec.refresh_interval_ms())).await;
        tokio::task::spawn_blocking(move || std::fs::read(started))
            .await
            .unwrap()
            .unwrap();
        // The committed value is past its reuse interval on the paused clock; it stays
        // usable while the scheduled refresh replaces it.
        let reuse = resolve(provider_id, &spec, false);
        tokio::pin!(reuse);
        let reused = poll_fn(|cx| Poll::Ready(reuse.as_mut().poll(cx))).await;
        assert!(
            matches!(&reused, Poll::Ready(Ok(value)) if value == "token-1"),
            "a reusable credential must not wait for the scheduled refresh command"
        );

        tokio::task::spawn_blocking(move || std::fs::write(gate, b"\n"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            refresh_after_rejection(provider_id, &spec, "token-1")
                .await
                .unwrap(),
            "token-2"
        );
        let count = std::fs::read_to_string(dir.path().join("count")).unwrap();
        assert_eq!(count.trim(), "2");
        drop(hold);
        inhibitor.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn scheduled_refresh_publishes_only_while_its_spec_owns_the_entry() {
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let inhibitor = tokio::task::spawn_blocking(move || {
            let _ = held.recv();
        });
        let dir = tempfile::tempdir().unwrap();
        let (started, gate) = (dir.path().join("started"), dir.path().join("gate"));
        fifo(&started);
        fifo(&gate);
        let mut spec = shell_spec(
            "n=$(cat count 2>/dev/null || echo 0); n=$((n+1)); echo $n > count; \
             if [ $n -gt 1 ]; then echo > started; read _ < gate; fi; printf token-$n",
        );
        let CredentialSpec::Command {
            cwd, ..
        } = &mut spec;
        *cwd = Some(dir.path().to_str().unwrap().to_owned());
        let provider_id = "scheduled-owner";
        assert_eq!(resolve(provider_id, &spec, false).await.unwrap(), "token-1");
        let replaced = cache_entry(provider_id, &spec).unwrap();

        tokio::time::advance(Duration::from_millis(spec.refresh_interval_ms())).await;
        tokio::task::spawn_blocking(move || std::fs::read(started))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            resolve(provider_id, &shell_spec("printf replacement"), false)
                .await
                .unwrap(),
            "replacement"
        );
        tokio::task::spawn_blocking(move || std::fs::write(gate, b"\n"))
            .await
            .unwrap()
            .unwrap();
        drop(replaced.flight.lock().await);
        let count = std::fs::read_to_string(dir.path().join("count")).unwrap();
        assert_eq!(count.trim(), "2");
        assert_eq!(
            replaced.reusable(|_, _| true, false).as_deref(),
            Some("token-1")
        );
        drop(hold);
        inhibitor.await.unwrap();
    }

    type ParkedRefresh = (String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

    static PARKED_REFRESH: StdMutex<Option<ParkedRefresh>> = StdMutex::new(None);

    /// Parks the scheduled refresh of `provider_id` once it holds the flight lock.
    pub(super) async fn park_scheduled_refresh(provider_id: &str) {
        let hook = PARKED_REFRESH
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(id, ..)| id == provider_id)
            .map(|(_, parked, release)| (parked.clone(), release.clone()));
        if let Some((parked, release)) = hook {
            parked.notify_one();
            release.notified().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_scheduled_refresh_holding_its_flight_never_holds_back_a_reusable_credential() {
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let inhibitor = tokio::task::spawn_blocking(move || {
            let _ = held.recv();
        });
        let dir = tempfile::tempdir().unwrap();
        let mut spec = shell_spec(
            "n=$(cat count 2>/dev/null || echo 0); n=$((n+1)); echo $n > count; printf token-$n",
        );
        let CredentialSpec::Command {
            cwd, ..
        } = &mut spec;
        *cwd = Some(dir.path().to_str().unwrap().to_owned());
        let provider_id = "scheduled-flight-parked";
        let (parked, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *PARKED_REFRESH.lock().unwrap() =
            Some((provider_id.to_owned(), parked.clone(), release.clone()));
        assert_eq!(resolve(provider_id, &spec, false).await.unwrap(), "token-1");

        tokio::time::advance(Duration::from_millis(spec.refresh_interval_ms())).await;
        // The scheduled refresh now holds the flight lock and has not run its command.
        parked.notified().await;
        let reuse = resolve(provider_id, &spec, false);
        tokio::pin!(reuse);
        let reused = poll_fn(|cx| Poll::Ready(reuse.as_mut().poll(cx))).await;
        assert!(
            matches!(&reused, Poll::Ready(Ok(value)) if value == "token-1"),
            "a caller must not queue behind a scheduled refresh that holds the flight"
        );

        release.notify_one();
        assert_eq!(
            refresh_after_rejection(provider_id, &spec, "token-1")
                .await
                .unwrap(),
            "token-2"
        );
        PARKED_REFRESH.lock().unwrap().take();
        drop(hold);
        inhibitor.await.unwrap();
    }

    #[test]
    fn wildcard_patterns_are_anchored() {
        assert!(wildcard_match("AWS_*", "AWS_PROFILE"));
        assert!(wildcard_match("*_TOKEN", "MY_TOKEN"));
        assert!(!wildcard_match("AWS_*", "X_AWS_PROFILE"));
    }
}
