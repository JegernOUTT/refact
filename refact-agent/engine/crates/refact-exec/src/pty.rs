use std::io::{Read, Write};
use std::sync::Arc;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use tokio::sync::Mutex;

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

// `portable_pty` creates every Windows pseudoconsole with `PSEUDOCONSOLE_INHERIT_CURSOR` and has no
// option to leave it out, so the console host opens the session by asking the terminal where the
// cursor is (DSR CPR, `ESC [ 6 n`) and holds its client until the answer arrives on the input
// pipe. Hosts older than microsoft/terminal#17574 (July 2024) wait for it without a timeout, so
// left unanswered the client never runs, never writes and never exits. Current hosts follow the
// request with a primary device attributes request (DA1, `ESC [ c`) and wait up to a second for
// that answer. The output reader answers this handshake as a terminal would: nothing is on screen
// yet, so the cursor is at the origin, and no optional features are claimed.
//
// Nothing else is answered. The client is held until the handshake is over, so the first CPR
// request on the pipe is the host's own; the host answers its clients' later queries itself, and
// reads a cursor report it did not ask for as an F3 key press. So only that first request is
// answered, and a DA1 request only when it directly follows it, as the host sends the pair. The
// output itself passes through untouched. Unix ptys have no console host, so they are left alone.
pub(crate) fn answer_pseudoconsole_startup(
    output: Box<dyn Read + Send>,
    input: &Arc<Mutex<Box<dyn Write + Send>>>,
) -> Box<dyn Read + Send> {
    if cfg!(windows) {
        Box::new(PseudoconsoleStartupReplies {
            output,
            input: Some(input.clone()),
            handshake: StartupHandshake::CursorPosition(0),
        })
    } else {
        output
    }
}

const CURSOR_POSITION_REQUEST: &[u8] = b"\x1b[6n";
const CURSOR_POSITION_REPLY: &[u8] = b"\x1b[1;1R";
const DEVICE_ATTRIBUTES_REQUEST: &[u8] = b"\x1b[c";
const DEVICE_ATTRIBUTES_REPLY: &[u8] = b"\x1b[?61c";

/// How far the output has gone through the startup handshake: the counts are the bytes of the
/// request matched so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupHandshake {
    CursorPosition(usize),
    DeviceAttributes(usize),
    Done,
}

impl StartupHandshake {
    /// Moves past one byte of output and returns the reply the byte completes a request for.
    fn advance(&mut self, byte: u8) -> Option<&'static [u8]> {
        match *self {
            StartupHandshake::CursorPosition(matched) => {
                if byte == CURSOR_POSITION_REQUEST[matched] {
                    if matched + 1 == CURSOR_POSITION_REQUEST.len() {
                        *self = StartupHandshake::DeviceAttributes(0);
                        return Some(CURSOR_POSITION_REPLY);
                    }
                    *self = StartupHandshake::CursorPosition(matched + 1);
                } else {
                    // ESC occurs only at the start of the request, so a mismatch resumes there.
                    let restart = usize::from(byte == CURSOR_POSITION_REQUEST[0]);
                    *self = StartupHandshake::CursorPosition(restart);
                }
                None
            }
            StartupHandshake::DeviceAttributes(matched) => {
                if byte != DEVICE_ATTRIBUTES_REQUEST[matched] {
                    *self = StartupHandshake::Done;
                    return None;
                }
                if matched + 1 == DEVICE_ATTRIBUTES_REQUEST.len() {
                    *self = StartupHandshake::Done;
                    return Some(DEVICE_ATTRIBUTES_REPLY);
                }
                *self = StartupHandshake::DeviceAttributes(matched + 1);
                None
            }
            StartupHandshake::Done => None,
        }
    }
}

struct PseudoconsoleStartupReplies {
    output: Box<dyn Read + Send>,
    /// Released once the handshake is over, so the input then lives only as long as its writers.
    input: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
    handshake: StartupHandshake,
}

impl Read for PseudoconsoleStartupReplies {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.output.read(buffer)?;
        for &byte in &buffer[..read] {
            let Some(input) = self.input.as_ref() else {
                break;
            };
            if let Some(reply) = self.handshake.advance(byte) {
                // The host holds its client until this answer arrives, so it goes out before the
                // output is passed on. Stdin writes take the same lock, so they never interleave.
                let mut input = input.blocking_lock();
                if let Err(error) = input.write_all(reply).and_then(|()| input.flush()) {
                    tracing::warn!("failed to answer the pseudoconsole startup query: {error}");
                }
            }
            if self.handshake == StartupHandshake::Done {
                self.input = None;
            }
        }
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::Mutex;

    use super::{answer_pseudoconsole_startup, PseudoconsoleStartupReplies, StartupHandshake};
    use crate::types::ExecSpawnRequest;
    use crate::ExecRegistry;

    const CPR: &[u8] = b"\x1b[1;1R";
    const DA1: &[u8] = b"\x1b[?61c";

    /// Pty output that arrives in the given pieces, one per read.
    struct Pieces(VecDeque<&'static [u8]>);

    impl Read for Pieces {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let Some(piece) = self.0.pop_front() else {
                return Ok(0);
            };
            buffer[..piece.len()].copy_from_slice(piece);
            Ok(piece.len())
        }
    }

    /// The pty input, recording what was written to it.
    #[derive(Clone, Default)]
    struct Sent(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Sent {
        fn input(&self) -> Arc<Mutex<Box<dyn Write + Send>>> {
            Arc::new(Mutex::new(Box::new(self.clone())))
        }

        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Write for Sent {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Reads `output` to its end: everything read, and what the input held after each read.
    fn read_to_end(mut output: impl Read, sent: &Sent) -> (Vec<u8>, Vec<Vec<u8>>) {
        let mut read = Vec::new();
        let mut sent_after_each_read = Vec::new();
        let mut buffer = [0; 64];
        loop {
            let count = output.read(&mut buffer).unwrap();
            if count == 0 {
                return (read, sent_after_each_read);
            }
            read.extend_from_slice(&buffer[..count]);
            sent_after_each_read.push(sent.bytes());
        }
    }

    fn startup_replies(
        pieces: &[&'static [u8]],
        input: Arc<Mutex<Box<dyn Write + Send>>>,
    ) -> PseudoconsoleStartupReplies {
        PseudoconsoleStartupReplies {
            output: Box::new(Pieces(pieces.iter().copied().collect())),
            input: Some(input),
            handshake: StartupHandshake::CursorPosition(0),
        }
    }

    #[test]
    fn pseudoconsole_handshake_is_answered_once_when_each_request_completes() {
        // A current console host sends both requests in one write; here they are split across
        // reads, and the same requests come again later, as a client's own queries would.
        let pieces: [&[u8]; 4] = [
            b"\x1b[?25l\x1b",
            b"[6",
            b"n\x1b[c\x1b[?1004h\x1b[?9001h",
            b"hello \x1b[6n \x1b[c",
        ];
        let sent = Sent::default();
        let (read, sent_after_each_read) =
            read_to_end(startup_replies(&pieces, sent.input()), &sent);
        assert_eq!(read, pieces.concat(), "the output passes through untouched");
        let handshake = [CPR, DA1].concat();
        assert_eq!(
            sent_after_each_read,
            [Vec::new(), Vec::new(), handshake.clone(), handshake]
        );
    }

    #[test]
    fn pseudoconsole_device_attributes_are_answered_only_right_after_the_cursor_request() {
        // A console host before microsoft/terminal#17574 sends no DA1 request: the next sequence
        // ends the handshake, and a later DA1 request is a client's, which the host answers.
        let sent = Sent::default();
        let output = startup_replies(&[b"\x1b[6n", b"\x1b[?9001h", b"\x1b[c"], sent.input());
        let (_, sent_after_each_read) = read_to_end(output, &sent);
        assert_eq!(sent_after_each_read, [CPR, CPR, CPR]);
    }

    #[test]
    fn pseudoconsole_input_is_released_once_the_handshake_is_over() {
        // From then on the input lives only as long as the stdin writers, as without the replies.
        let sent = Sent::default();
        let input = sent.input();
        let mut output = startup_replies(&[b"\x1b[6n", b"\x1b[?9001h"], input.clone());
        let mut buffer = [0; 64];
        output.read(&mut buffer).unwrap();
        assert_eq!(
            Arc::strong_count(&input),
            2,
            "a DA1 request may still follow"
        );
        output.read(&mut buffer).unwrap();
        assert_eq!(Arc::strong_count(&input), 1);
        assert_eq!(sent.bytes(), CPR);
    }

    #[test]
    fn pseudoconsole_cursor_request_look_alikes_are_not_answered() {
        let sent = Sent::default();
        let output = startup_replies(
            &[
                b"\x1b[16n\x1b[6;1H\x1b[?6n\x1b[0c\x1b[6",
                b"x",
                b"\x1b\x1b[6n",
            ],
            sent.input(),
        );
        let (_, sent_after_each_read) = read_to_end(output, &sent);
        assert_eq!(sent_after_each_read, [&b""[..], b"", CPR]);
    }

    #[test]
    fn pseudoconsole_reply_failure_keeps_the_output_flowing() {
        struct Closed;

        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let input: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(Closed)));
        let mut output = startup_replies(&[b"\x1b[6nafter"], input);
        let mut buffer = [0; 64];
        let count = output.read(&mut buffer).unwrap();
        assert_eq!(&buffer[..count], b"\x1b[6nafter");
    }

    #[test]
    fn only_windows_pty_output_answers_the_pseudoconsole_handshake() {
        let sent = Sent::default();
        let output = answer_pseudoconsole_startup(
            Box::new(Pieces(VecDeque::from([&b"\x1b[6n\x1b[c"[..]]))),
            &sent.input(),
        );
        let (read, _) = read_to_end(output, &sent);
        assert_eq!(read, b"\x1b[6n\x1b[c");
        let expected = if cfg!(windows) {
            [CPR, DA1].concat()
        } else {
            Vec::new()
        };
        assert_eq!(sent.bytes(), expected);
    }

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
