use crate::{kernel::*, protocol::*};
use std::io::{self, Read, Write};
pub const INTERPRETER_STACK_SIZE: usize = 64 * 1024 * 1024;
struct Framed<R, W> {
    reader: R,
    writer: W,
}
impl<R: Read, W: Write> KernelIo for Framed<R, W> {
    fn emit(&mut self, e: KernelEvent) -> io::Result<()> {
        let bytes = serde_json::to_vec(&e)?;
        let mut chunks = bytes.chunks(MAX_FRAME_BYTES).peekable();
        while let Some(chunk) = chunks.next() {
            let mut header = chunk.len() as u32;
            if chunks.peek().is_some() {
                header |= MORE_EVENT_BYTES;
            }
            self.writer.write_all(&header.to_le_bytes())?;
            self.writer.write_all(chunk)?;
        }
        self.writer.flush()
    }
    fn recv(&mut self) -> io::Result<KernelCommand> {
        loop {
            match read_frame(&mut self.reader) {
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                    self.emit(KernelEvent::ProtocolError {
                        message: e.to_string(),
                    })?
                }
                result => return result,
            }
        }
    }
}
pub fn run_worker(reader: impl Read, writer: impl Write, os: Box<dyn OsBackend>) -> io::Result<()> {
    run_worker_inner(reader, writer, os, false)
}

fn run_worker_inner(
    reader: impl Read,
    writer: impl Write,
    os: Box<dyn OsBackend>,
    isolated: bool,
) -> io::Result<()> {
    let mut io = Framed {
        reader,
        writer,
    };
    io.emit(KernelEvent::Ready {
        monty_version: "1.6.0".into(),
    })?;
    let mut kernel = Kernel::with_strict_completion(os, isolated);
    loop {
        let cmd = match io.recv() {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        // An isolated worker receives exactly one expression/script feed. Do not expose
        // snapshot operations, configuration, callbacks, or an existing interpreter state.
        if isolated {
            if !matches!(&cmd, KernelCommand::Feed { globals, .. }
                if globals.len() == 1 && globals[0].name == "ARGS"
                    && matches!(&globals[0].kind, GlobalKind::Json(_)))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected one isolated feed",
                ));
            }
            kernel.handle(cmd, &mut io)?;
            return Ok(());
        }
        if !kernel.handle(cmd, &mut io)? {
            return Ok(());
        }
    }
}
pub const ISOLATED_WORKER_ARG: &str = "--isolated-python-worker";

struct DenyOs;

/// A fresh, host-denying Monty transport for engine integration tests.
#[doc(hidden)]
pub fn isolated_in_thread_for_tests() -> io::Result<crate::client::KernelClient> {
    crate::client::KernelClient::spawn_in_thread(Box::new(DenyOs), Default::default())
}
impl OsBackend for DenyOs {
    fn handle(
        &mut self,
        _: monty_types::OsFunctionCall,
    ) -> Result<monty_types::MontyObject, (String, String)> {
        Err((
            "PermissionError".into(),
            "host access is disabled for skill tools".into(),
        ))
    }
}

pub fn run_isolated_worker_stdio() -> io::Result<()> {
    std::thread::Builder::new()
        .name("isolated-python-worker".into())
        .stack_size(INTERPRETER_STACK_SIZE)
        .spawn(|| {
            run_worker_inner(
                io::stdin().lock(),
                io::stdout().lock(),
                Box::new(DenyOs),
                true,
            )
        })?
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("isolated worker thread panicked")))
}

pub fn run_worker_stdio() -> io::Result<()> {
    std::thread::Builder::new()
        .name("python-worker".into())
        .stack_size(INTERPRETER_STACK_SIZE)
        .spawn(|| {
            run_worker(
                io::stdin().lock(),
                io::stdout().lock(),
                Box::new(crate::hostfs::HostFs::default()),
            )
        })?
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("python worker thread panicked")))
}
