use std::path::Path;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use crate::exec::{ExecOutputChunk, ExecOutputStream, ExecProcessId, ExecRegistry, ExecStatus};
use crate::app_state::AppState;

pub(super) struct Process {
    id: ExecProcessId,
    rx: broadcast::Receiver<ExecOutputChunk>,
    exit_only: bool,
    stream: String,
}

impl Process {
    pub(super) async fn arm(
        app: &AppState,
        chat: &str,
        spec: &Value,
        workspace: Option<&Path>,
    ) -> Result<Self, String> {
        let id = spec["target"]["process_id"]
            .as_str()
            .ok_or("process source needs process_id")?;
        let exit_only = match spec["kind"].as_str() {
            Some("exit") => true,
            Some("line") => false,
            _ => return Err("Unsupported process source; choose line or exit".into()),
        };
        let stream = spec["options"]["stream"].as_str().unwrap_or("all");
        if !matches!(stream, "all" | "stdout" | "stderr" | "combined") {
            return Err("Unexpected process output stream".into());
        }
        let id = ExecProcessId(id.to_owned());
        let registry = &app.runtime.exec_registry;
        let rx = registry.subscribe_output();
        let current = registry
            .authorize_process_access(&id, chat, workspace)
            .await?;
        if current.status.is_terminal() && !exit_only {
            return Err(format!("Process {id} has already exited"));
        }
        Ok(Self {
            id,
            rx,
            exit_only,
            stream: stream.into(),
        })
    }

    pub(super) async fn run(
        self,
        registry: &ExecRegistry,
        sink: &super::Sink,
    ) -> Result<(), String> {
        let Self {
            id,
            mut rx,
            exit_only,
            stream,
        } = self;
        let done = registry.wait(&id);
        tokio::pin!(done);
        if exit_only {
            let status = done.await?.status;
            let code = match &status {
                ExecStatus::Exited {
                    exit_code,
                } => *exit_code,
                _ => None,
            };
            sink.send(json!({"summary":format!("{id}: {status:?}"),"data":{"process_id":id.as_str(),"exit_code":code,"status":status}})).await;
            return Ok(());
        }
        let mut lines = Lines::default();
        let mut timestamps = [0; 3];
        let mut remaining = None;
        loop {
            let chunk = if let Some(n) = remaining {
                if n == 0 {
                    break;
                }
                remaining = Some(n - 1);
                match rx.try_recv() {
                    Ok(item) => Ok(item),
                    Err(TryRecvError::Lagged(n)) => Err(RecvError::Lagged(n)),
                    Err(_) => break,
                }
            } else {
                tokio::select! {
                    biased;
                    status=&mut done => {status?; remaining=Some(rx.len()); continue},
                    chunk=rx.recv()=>chunk,
                }
            };
            let chunk = match chunk {
                Ok(chunk) if chunk.process_id == id => chunk,
                Ok(_) => continue,
                Err(RecvError::Lagged(n)) => {
                    lines.lose_partial_lines();
                    sink.gap(&format!("Process output lagged by {n} chunks"));
                    continue;
                }
                Err(RecvError::Closed) => break,
            };
            let index = match chunk.stream {
                ExecOutputStream::Stdout => 0,
                ExecOutputStream::Stderr => 1,
                ExecOutputStream::Combined => 2,
            };
            if stream != "all" && stream != NAMES[index] {
                continue;
            }
            timestamps[index] = chunk.timestamp_ms;
            let complete = lines.push(index, &chunk.text);
            if lines.lost != 0 {
                sink.gap(&format!(
                    "Discarded {} oversized process output lines",
                    std::mem::take(&mut lines.lost)
                ));
            }
            for line in complete {
                if !sink
                    .send(observation(&id, index, line, chunk.timestamp_ms))
                    .await
                {
                    return Ok(());
                }
            }
        }
        for (index, text) in lines.pending.into_iter().enumerate() {
            if !text.is_empty()
                && !sink
                    .send(observation(&id, index, text, timestamps[index]))
                    .await
            {
                break;
            }
        }
        Ok(())
    }
}

const NAMES: [&str; 3] = ["stdout", "stderr", "combined"];

fn observation(id: &ExecProcessId, index: usize, line: String, observed_at_ms: u64) -> Value {
    json!({"summary":line,"observed_at_ms":observed_at_ms,"data":{"process_id":id.as_str(),"stream":NAMES[index],"line":line}})
}

const LINE_BYTES: usize = 256 * 1024;

#[derive(Default)]
struct Lines {
    pending: [String; 3],
    discard: [bool; 3],
    lost: usize,
}

impl Lines {
    fn lose_partial_lines(&mut self) {
        for (pending, discard) in self.pending.iter_mut().zip(&mut self.discard) {
            if !pending.is_empty() {
                pending.clear();
                *discard = true;
            }
        }
    }

    fn push(&mut self, index: usize, text: &str) -> Vec<String> {
        let mut complete = Vec::new();
        let pending = &mut self.pending[index];
        for fragment in text.split_inclusive('\n') {
            let chunk = fragment.strip_suffix('\n').unwrap_or(fragment);
            let end = fragment.ends_with('\n');
            if !self.discard[index] && pending.len().saturating_add(chunk.len()) > LINE_BYTES {
                self.lost += 1;
                self.discard[index] = true;
                pending.clear();
            }
            if !self.discard[index] {
                pending.push_str(chunk);
                if end {
                    if pending.ends_with('\r') {
                        pending.pop();
                    }
                    complete.push(std::mem::take(pending));
                }
            }
            if end {
                self.discard[index] = false;
            }
        }
        complete
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_joins_partial_lines_across_streams() {
        let mut lines = Lines::default();
        assert!(lines.push(0, "we").is_empty());
        assert_eq!(lines.push(1, "boom\r\nerr"), ["boom"]);
        assert_eq!(lines.push(0, "lcome\n\na\nb"), ["welcome", "", "a"]);
        assert_eq!(lines.push(1, "or\n"), ["error"]);
        assert_eq!(lines.pending, ["b", "", ""]);
    }

    #[test]
    fn drops_incomplete_records_and_resynchronizes_without_joining_a_suffix() {
        let mut lines = Lines::default();
        assert!(lines.push(0, &"x".repeat(LINE_BYTES)).is_empty());
        assert!(lines.push(0, "é").is_empty());
        assert_eq!(lines.lost, 1);
        assert!(lines.pending[0].is_empty());
        assert_eq!(lines.push(1, "ok\nunfinished"), ["ok"]);
        lines.lose_partial_lines();
        assert!(lines.push(1, "tail\nerror\r").is_empty());
        assert_eq!(lines.push(0, "tail\nsecond\n"), ["second"]);
        assert_eq!(lines.push(1, "\n"), ["error"]);
    }
}
