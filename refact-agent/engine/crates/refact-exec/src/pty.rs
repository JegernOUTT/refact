use std::io::{Read, Write};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

pub struct PtyHandle {
    pub writer: Box<dyn Write + Send>,
    pub reader: Box<dyn Read + Send>,
    pub master: Box<dyn MasterPty + Send>,
}

#[cfg(test)]
pub fn default_pty_size() -> PtySize {
    pty_size(24, 80)
}

pub fn pty_size(rows: u16, cols: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

// On Unix, `portable_pty` creates a session and process group led by the direct child. Runtime
// cleanup signals that group, covering background jobs and normal grandchildren that remain in it.
// Descendants that create a new session are outside that group and require stronger tracking such
// as cgroups. On Windows, `portable_pty` owns the already-running spawn and cannot use
// process-wrap's suspended pre-spawn Job Object hook, so cleanup remains limited to the direct child.
pub fn spawn_pty(
    cmd: CommandBuilder,
    size: PtySize,
) -> Result<(PtyHandle, Box<dyn Child + Send>), String> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(size)
        .map_err(|error| format!("failed to open pty: {error}"))?;
    let mut child: Box<dyn Child + Send> = pair
        .slave
        .spawn_command(cmd)
        .map_err(|error| format!("failed to spawn pty command: {error}"))?;
    let reader = match pair.master.try_clone_reader() {
        Ok(reader) => reader,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("failed to clone pty reader: {error}"));
        }
    };
    let writer = match pair.master.take_writer() {
        Ok(writer) => writer,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("failed to take pty writer: {error}"));
        }
    };
    Ok((
        PtyHandle {
            writer,
            reader,
            master: pair.master,
        },
        child,
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::types::ExecSpawnRequest;
    use crate::ExecRegistry;

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_echoes_stdin_on_unix() {
        let registry = ExecRegistry::new();
        let result = registry
            .spawn(ExecSpawnRequest::background("cat").with_tty(true))
            .await
            .unwrap();
        let process_id = result.snapshot.meta.process_id.clone();

        registry.write_stdin(&process_id, "hi\n", 0).await.unwrap();

        for _ in 0..40 {
            let read = registry.read(&process_id, 0, None).await;
            if read.chunks.iter().any(|chunk| chunk.text.contains("hi")) {
                registry.kill(&process_id).await.unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let read = registry.read(&process_id, 0, None).await;
        registry.kill(&process_id).await.unwrap();
        panic!("pty output did not echo stdin: {:?}", read.chunks);
    }
}
