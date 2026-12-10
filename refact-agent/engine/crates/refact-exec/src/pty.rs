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
// that answer.
//
// A terminal attached from the start, as the GUI's is to interactive sessions, answers these
// itself, from where its cursor really is, so its output is left alone. Every other pty process
// has no terminal to answer, so the output reader answers the handshake as one would: nothing is
// on screen yet, so the cursor is at the origin, and no optional features are claimed.
//
// Nothing else is answered. The client is held until the handshake is over, so the first CPR
// request on the pipe is the host's own; the host answers its clients' later queries itself, and
// reads a cursor report it did not ask for as an F3 key press. So only that first request is
// answered, a DA1 request only when it directly follows it, as the host sends the pair, and none
// past the start of the output. The answered requests are taken out of the output: a terminal
// emulator shown the raw output later, such as the GUI's, would otherwise answer them a second
// time, and the host would hand that unrequested report to the shell as an F3 key press. All other
// output passes through unchanged, later queries included. Unix ptys have no console host, so
// they are left alone.
pub(crate) fn answer_pseudoconsole_startup(
    output: Box<dyn Read + Send>,
    input: &Arc<Mutex<Box<dyn Write + Send>>>,
    terminal_attached: bool,
) -> Box<dyn Read + Send> {
    if cfg!(windows) && !terminal_attached {
        Box::new(PseudoconsoleStartupReplies::new(output, input.clone()))
    } else {
        output
    }
}

const CURSOR_POSITION_REQUEST: &[u8] = b"\x1b[6n";
const CURSOR_POSITION_REPLY: &[u8] = b"\x1b[1;1R";
const DEVICE_ATTRIBUTES_REQUEST: &[u8] = b"\x1b[c";
const DEVICE_ATTRIBUTES_REPLY: &[u8] = b"\x1b[?61c";
/// The host sends its handshake before its client can write anything, so output past this much
/// holds no handshake to answer.
const STARTUP_HANDSHAKE_WINDOW: usize = 16 * 1024;

/// How far the output has gone through the startup handshake. The counts are the bytes of a
/// request matched so far; they are held back until they turn out to be the request or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupHandshake {
    CursorPosition(usize),
    DeviceAttributes(usize),
    Done,
}

impl StartupHandshake {
    /// The output held back because it may begin a request.
    fn held(self) -> &'static [u8] {
        match self {
            StartupHandshake::CursorPosition(matched) => &CURSOR_POSITION_REQUEST[..matched],
            StartupHandshake::DeviceAttributes(matched) => &DEVICE_ATTRIBUTES_REQUEST[..matched],
            StartupHandshake::Done => &[],
        }
    }

    /// Takes one byte of output and adds to `passed` whatever is no longer held back. When the
    /// byte completes a request, returns its reply; the request is left out of the output.
    fn take(&mut self, byte: u8, passed: &mut Vec<u8>) -> Option<&'static [u8]> {
        match *self {
            StartupHandshake::CursorPosition(matched) => {
                if byte == CURSOR_POSITION_REQUEST[matched] {
                    if matched + 1 == CURSOR_POSITION_REQUEST.len() {
                        *self = StartupHandshake::DeviceAttributes(0);
                        return Some(CURSOR_POSITION_REPLY);
                    }
                    *self = StartupHandshake::CursorPosition(matched + 1);
                    return None;
                }
                passed.extend_from_slice(self.held());
                // ESC occurs only at the start of the request, so a mismatch resumes there.
                if byte == CURSOR_POSITION_REQUEST[0] {
                    *self = StartupHandshake::CursorPosition(1);
                } else {
                    passed.push(byte);
                    *self = StartupHandshake::CursorPosition(0);
                }
                None
            }
            StartupHandshake::DeviceAttributes(matched) => {
                if byte == DEVICE_ATTRIBUTES_REQUEST[matched] {
                    if matched + 1 == DEVICE_ATTRIBUTES_REQUEST.len() {
                        *self = StartupHandshake::Done;
                        return Some(DEVICE_ATTRIBUTES_REPLY);
                    }
                    *self = StartupHandshake::DeviceAttributes(matched + 1);
                    return None;
                }
                passed.extend_from_slice(self.held());
                passed.push(byte);
                *self = StartupHandshake::Done;
                None
            }
            StartupHandshake::Done => {
                passed.push(byte);
                None
            }
        }
    }
}

struct PseudoconsoleStartupReplies {
    output: Box<dyn Read + Send>,
    /// Released once the handshake is over, so the input then lives only as long as its writers.
    input: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
    handshake: StartupHandshake,
    /// Output bytes taken from the pty while the handshake was open.
    seen: usize,
    /// Output taken from the pty and not yet handed on, of which `handed` bytes already were.
    passed: Vec<u8>,
    handed: usize,
}

impl PseudoconsoleStartupReplies {
    fn new(output: Box<dyn Read + Send>, input: Arc<Mutex<Box<dyn Write + Send>>>) -> Self {
        Self {
            output,
            input: Some(input),
            handshake: StartupHandshake::CursorPosition(0),
            seen: 0,
            passed: Vec::new(),
            handed: 0,
        }
    }

    fn reply(&self, reply: &[u8]) {
        let Some(input) = self.input.as_ref() else {
            return;
        };
        // The host holds its client until this answer arrives, so it goes out before the output
        // is handed on. Stdin writes take the same lock, so the two never interleave.
        let mut input = input.blocking_lock();
        if let Err(error) = input.write_all(reply).and_then(|()| input.flush()) {
            tracing::warn!("failed to answer the pseudoconsole startup query: {error}");
        }
    }

    /// Ends the handshake: what is still held back is ordinary output after all.
    fn finish_handshake(&mut self) {
        self.passed.extend_from_slice(self.handshake.held());
        self.handshake = StartupHandshake::Done;
        self.input = None;
    }
}

impl Read for PseudoconsoleStartupReplies {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            if self.handed < self.passed.len() {
                let count = buffer.len().min(self.passed.len() - self.handed);
                buffer[..count].copy_from_slice(&self.passed[self.handed..self.handed + count]);
                self.handed += count;
                if self.handed == self.passed.len() {
                    self.passed.clear();
                    self.handed = 0;
                }
                return Ok(count);
            }
            if self.handshake == StartupHandshake::Done {
                return self.output.read(buffer);
            }
            let read = self.output.read(buffer)?;
            if read == 0 {
                self.finish_handshake();
                if self.passed.is_empty() {
                    return Ok(0);
                }
                continue;
            }
            for &byte in &buffer[..read] {
                if let Some(reply) = self.handshake.take(byte, &mut self.passed) {
                    self.reply(reply);
                }
            }
            self.seen += read;
            let unanswered = matches!(self.handshake, StartupHandshake::CursorPosition(_));
            if self.handshake == StartupHandshake::Done
                || (unanswered && self.seen >= STARTUP_HANDSHAKE_WINDOW)
            {
                self.finish_handshake();
            }
            // Everything read may be held back or answered, so then read on rather than report
            // an end of output.
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::Mutex;

    use super::{answer_pseudoconsole_startup, PseudoconsoleStartupReplies};
    use super::STARTUP_HANDSHAKE_WINDOW;
    use crate::types::ExecSpawnRequest;
    use crate::ExecRegistry;

    const CPR: &[u8] = b"\x1b[1;1R";
    const DA1: &[u8] = b"\x1b[?61c";

    /// Pty output that arrives in the given pieces, at most one per read.
    struct Pieces(VecDeque<Vec<u8>>);

    impl Pieces {
        fn new(pieces: &[&[u8]]) -> Self {
            Self(pieces.iter().map(|piece| piece.to_vec()).collect())
        }
    }

    impl Read for Pieces {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let Some(mut piece) = self.0.pop_front() else {
                return Ok(0);
            };
            let count = piece.len().min(buffer.len());
            buffer[..count].copy_from_slice(&piece[..count]);
            if count < piece.len() {
                self.0.push_front(piece.split_off(count));
            }
            Ok(count)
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
        pieces: &[&[u8]],
        input: Arc<Mutex<Box<dyn Write + Send>>>,
    ) -> PseudoconsoleStartupReplies {
        PseudoconsoleStartupReplies::new(Box::new(Pieces::new(pieces)), input)
    }

    #[test]
    fn pseudoconsole_handshake_is_answered_once_and_taken_out_of_the_output() {
        // A current console host sends both requests in one write; here they are split across
        // reads, and the same requests come again later, as a client's own queries would.
        let sent = Sent::default();
        let output = startup_replies(
            &[
                b"\x1b[?25l\x1b",
                b"[6",
                b"n\x1b[c\x1b[?1004h\x1b[?9001h",
                b"hello \x1b[6n \x1b[c",
            ],
            sent.input(),
        );
        let (read, sent_after_each_read) = read_to_end(output, &sent);
        assert_eq!(read, b"\x1b[?25l\x1b[?1004h\x1b[?9001hhello \x1b[6n \x1b[c");
        let handshake = [CPR, DA1].concat();
        assert_eq!(
            sent_after_each_read,
            [Vec::new(), handshake.clone(), handshake]
        );
    }

    #[test]
    fn pseudoconsole_device_attributes_are_answered_only_right_after_the_cursor_request() {
        // A console host before microsoft/terminal#17574 sends no DA1 request: the next sequence
        // ends the handshake, and a later DA1 request is a client's, which the host answers.
        let sent = Sent::default();
        let output = startup_replies(&[b"\x1b[6n", b"\x1b[?9001h", b"\x1b[c"], sent.input());
        let (read, sent_after_each_read) = read_to_end(output, &sent);
        assert_eq!(read, b"\x1b[?9001h\x1b[c");
        assert_eq!(sent_after_each_read, [CPR, CPR]);
    }

    #[test]
    fn pseudoconsole_request_look_alikes_pass_through_unanswered() {
        let sent = Sent::default();
        let output = startup_replies(
            &[
                b"\x1b[16n\x1b[6;1H\x1b[?6n\x1b[0c\x1b[6",
                b"x",
                b"\x1b\x1b[6n",
            ],
            sent.input(),
        );
        let (read, sent_after_each_read) = read_to_end(output, &sent);
        assert_eq!(read, b"\x1b[16n\x1b[6;1H\x1b[?6n\x1b[0c\x1b[6x\x1b");
        assert_eq!(sent_after_each_read, [&b""[..], b"", CPR]);
    }

    #[test]
    fn pseudoconsole_output_held_back_at_its_end_is_handed_on() {
        let sent = Sent::default();
        let output = startup_replies(&[b"text\x1b[6"], sent.input());
        let (read, _) = read_to_end(output, &sent);
        assert_eq!(read, b"text\x1b[6");
        assert_eq!(sent.bytes(), b"");
    }

    #[test]
    fn pseudoconsole_handshake_is_only_looked_for_at_the_start_of_the_output() {
        let sent = Sent::default();
        let early = vec![b'x'; STARTUP_HANDSHAKE_WINDOW];
        let output = startup_replies(&[&early, b"\x1b[6n"], sent.input());
        let (read, _) = read_to_end(output, &sent);
        assert_eq!(read, [&early[..], b"\x1b[6n"].concat());
        assert_eq!(sent.bytes(), b"");
    }

    #[test]
    fn pseudoconsole_input_is_released_once_the_handshake_is_over() {
        // From then on the input lives only as long as the stdin writers, as without the replies.
        let sent = Sent::default();
        let input = sent.input();
        let mut output = startup_replies(&[b"ab\x1b[6n", b"\x1b[?9001h"], input.clone());
        let mut buffer = [0; 64];
        assert_eq!(output.read(&mut buffer).unwrap(), 2);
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
        assert_eq!(&buffer[..count], b"after");
    }

    #[test]
    fn pseudoconsole_handshake_is_left_to_an_attached_terminal() {
        let sent = Sent::default();
        let output = answer_pseudoconsole_startup(
            Box::new(Pieces::new(&[b"\x1b[6n\x1b[c"])),
            &sent.input(),
            true,
        );
        let (read, _) = read_to_end(output, &sent);
        assert_eq!(read, b"\x1b[6n\x1b[c");
        assert_eq!(sent.bytes(), b"");
    }

    #[test]
    fn only_windows_pty_output_answers_the_pseudoconsole_handshake() {
        let sent = Sent::default();
        let output = answer_pseudoconsole_startup(
            Box::new(Pieces::new(&[b"\x1b[6n\x1b[c"])),
            &sent.input(),
            false,
        );
        let (read, _) = read_to_end(output, &sent);
        if cfg!(windows) {
            assert_eq!(read, b"");
            assert_eq!(sent.bytes(), [CPR, DA1].concat());
        } else {
            assert_eq!(read, b"\x1b[6n\x1b[c");
            assert_eq!(sent.bytes(), b"");
        }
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
