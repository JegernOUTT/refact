//! Private typed transport to the isolated Code Mode worker.
use std::{future::Future, path::PathBuf, time::Duration};

use refact_python_kernel::{
    client::{ClientEvent, ClientOptions, KernelClient, WorkerCommand},
    protocol::{GlobalBinding, GlobalKind, KernelCommand, KernelEvent, LimitKind, RunLimits},
    worker::ISOLATED_WORKER_ARG,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{
    inventory::{AuthorizedSkillTools, BoundTool},
    SkillToolError as Error,
};

const RUN_ID: &str = "skill";
const WORKER_RSS_BYTES: u64 = 128 * 1024 * 1024;
const INTERPRETER_MEMORY_BYTES: u64 = 32 * 1024 * 1024;

pub(super) struct PreparedCall<'a> {
    snapshot: &'a AuthorizedSkillTools,
    tool: &'a BoundTool,
    args: Value,
}

pub(super) fn prepare<'a>(
    snapshot: &'a AuthorizedSkillTools,
    id: &str,
    args: Value,
) -> Result<PreparedCall<'a>, Error> {
    let tool = snapshot.resolve(id)?;
    // The bridge also imposes its normal host call input budget before constructing Value.
    if !within_limit(&args, tool.declaration.limits.max_input_bytes as usize) {
        return Err(Error::InputLimit);
    }
    if !tool.declaration.input_schema.accepts(&args) {
        return Err(Error::InputSchema);
    }
    Ok(PreparedCall {
        snapshot,
        tool,
        args,
    })
}

impl PreparedCall<'_> {
    pub(super) fn entrypoint(&self) -> &str {
        &self.tool.declaration.entrypoint
    }

    pub(super) fn args(&self) -> &Value {
        &self.args
    }

    pub(super) async fn run<G>(
        self,
        approval: impl Future<Output = Result<G, Error>>,
        program: impl FnOnce() -> Result<PathBuf, Error>,
        cancel: &CancellationToken,
        max_result_bytes: usize,
    ) -> Result<Value, Error> {
        let active = &self.snapshot.valid_until;
        let preflight = async {
            self.snapshot.check_files().await?;
            let permit = approval.await?;
            // Waiting for approval can be arbitrarily long. Refuse reconfigured or changed
            // skills; execute only the immutable source content pinned in the snapshot.
            self.snapshot.check_files().await?;
            Ok(permit)
        };
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            _ = active.cancelled() => return Err(Error::Stale),
            permit = preflight => permit?,
        };
        let limits = self.tool.declaration.limits;
        let timeout = Duration::from_millis(u64::from(limits.timeout_ms));
        let output_limit = max_result_bytes.min(limits.max_output_bytes as usize);
        let timer = tokio::time::sleep(timeout);
        tokio::pin!(timer);
        let program = program()?;
        #[cfg(test)]
        let test_client = if program.as_os_str().is_empty() {
            Some(
                refact_python_kernel::worker::isolated_in_thread_for_tests()
                    .map_err(|_| Error::Worker)?,
            )
        } else {
            None
        };
        #[cfg(not(test))]
        let test_client = None;
        let mut client = if let Some(client) = test_client {
            client
        } else {
            KernelClient::spawn(
                WorkerCommand {
                    program,
                    args: vec![ISOLATED_WORKER_ARG.into()],
                    env: Default::default(),
                    cwd: None,
                },
                ClientOptions {
                    memory_limit_bytes: WORKER_RSS_BYTES,
                    ..Default::default()
                },
            )
            .map_err(|_| Error::Worker)?
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::Cancelled),
            _ = active.cancelled() => Err(Error::Stale),
            _ = &mut timer => Err(Error::Timeout),
            result = execute(&mut client, self.tool, self.args, output_limit) => result,
        };
        // Await terminal worker exit (also on successful completion). Dropping the client
        // on outer future abort still requests kill; the client supervisor reaps the child.
        let _ = client.kill().await;
        while !matches!(client.next_event().await, ClientEvent::Exited { .. }) {}
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if active.is_cancelled() {
            return Err(Error::Stale);
        }
        result
    }
}

async fn execute(
    client: &mut KernelClient,
    tool: &BoundTool,
    args: Value,
    output_limit: usize,
) -> Result<Value, Error> {
    if !matches!(
        client.next_event().await,
        ClientEvent::Kernel(KernelEvent::Ready { .. })
    ) {
        return Err(Error::Worker);
    }
    let input_bytes = u64::from(tool.declaration.limits.max_input_bytes);
    let output_bytes = output_limit as u64;
    client
        .send(KernelCommand::Feed {
            run_id: RUN_ID.into(),
            code: tool.source.to_string(),
            globals: vec![GlobalBinding {
                name: "ARGS".into(),
                kind: GlobalKind::Json(args),
            }],
            limits: RunLimits {
                max_memory_bytes: INTERPRETER_MEMORY_BYTES,
                max_compute_ms: u64::from(tool.declaration.limits.timeout_ms),
                max_value_nodes: refact_python_kernel::convert::result_nodes_for(output_bytes),
                max_value_bytes: output_bytes,
                max_result_nodes: refact_python_kernel::convert::result_nodes_for(input_bytes),
                max_result_bytes: input_bytes,
                ..Default::default()
            },
        })
        .await
        .map_err(|_| Error::Worker)?;
    match client.next_event().await {
        ClientEvent::Kernel(KernelEvent::Completed {
            run_id,
            value,
            truncated,
            ..
        }) if run_id == RUN_ID => {
            if truncated || !within_limit(&value, output_limit) {
                return Err(Error::OutputLimit);
            }
            if tool
                .declaration
                .output_schema
                .as_ref()
                .is_some_and(|schema| !schema.accepts(&value))
            {
                return Err(Error::OutputSchema);
            }
            Ok(value)
        }
        ClientEvent::Kernel(KernelEvent::LimitExceeded {
            run_id,
            kind,
            ..
        }) if run_id == RUN_ID => Err(match kind {
            LimitKind::Compute => Error::Timeout,
            LimitKind::Memory => Error::Memory,
            LimitKind::Output => Error::OutputLimit,
        }),
        ClientEvent::MemoryExceeded {
            ..
        } => Err(Error::Memory),
        ClientEvent::Kernel(KernelEvent::Raised {
            run_id,
            exc_type,
            ..
        }) if run_id == RUN_ID => Err(match exc_type.as_str() {
            "InvalidJsonResult" => Error::NonJson,
            "PermissionError" => Error::Denied("isolated workers cannot access the host".into()),
            "SyntaxError" => Error::Script("invalid Python"),
            // Do not echo arbitrary script error text or tracebacks into the parent run.
            _ => Error::Script("interpreter error"),
        }),
        _ => Err(Error::Worker),
    }
}

// Stop at a bounded JSON depth before using the worker's exact encoded-size counter.
fn within_limit(value: &Value, max: usize) -> bool {
    fn bounded(value: &Value, depth: usize, remaining: &mut usize) -> bool {
        let Some(budget) = remaining.checked_sub(1) else {
            return false;
        };
        if depth > refact_python_kernel::convert::MAX_DEPTH {
            return false;
        }
        *remaining = budget;
        match value {
            Value::Array(a) => a.iter().all(|v| bounded(v, depth + 1, remaining)),
            Value::Object(o) => o.values().all(|v| bounded(v, depth + 1, remaining)),
            _ => true,
        }
    }
    let mut remaining = max;
    bounded(value, 0, &mut remaining)
        && refact_python_kernel::convert::json_size(value).bytes <= max
}
