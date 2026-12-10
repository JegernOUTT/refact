use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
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
// answered, a DA1 request only when it directly follows it, as the host sends the pair, and only
// a request whose first byte lies within the first 16 KiB of output, wherever the reads split it.
// Nothing is written once the session winds down: the monitor begins the teardown before it stops
// the child or closes the pseudoconsole. The answered requests are taken out of the output: a
// terminal emulator shown the raw output later, such as the GUI's, would otherwise answer them a
// second time, and the host would hand that unrequested report to the shell as an F3 key press.
// All other output passes through unchanged, later queries and unanswered requests included. Unix
// ptys have no console host, so they are left alone.
pub(crate) fn answer_pseudoconsole_startup(
    output: Box<dyn Read + Send>,
    input: &Arc<Mutex<Box<dyn Write + Send>>>,
    teardown: &PtyTeardown,
    terminal_attached: bool,
) -> Box<dyn Read + Send> {
    if cfg!(windows) && !terminal_attached {
        Box::new(PseudoconsoleStartupReplies::new(
            output,
            input.clone(),
            teardown.clone(),
        ))
    } else {
        output
    }
}

const CURSOR_POSITION_REQUEST: &[u8] = b"\x1b[6n";
const CURSOR_POSITION_REPLY: &[u8] = b"\x1b[1;1R";
const DEVICE_ATTRIBUTES_REQUEST: &[u8] = b"\x1b[c";
const DEVICE_ATTRIBUTES_REPLY: &[u8] = b"\x1b[?61c";
/// The host sends its handshake before its client can write anything, so a request whose first
/// byte is this far into the output, or further, is not the host's.
const STARTUP_HANDSHAKE_WINDOW: usize = 16 * 1024;

/// Begun once the session winds down, when its child has ended or is being stopped. From then on
/// the startup replies write nothing more to the input.
#[derive(Clone, Debug, Default)]
pub(crate) struct PtyTeardown(Arc<AtomicBool>);

impl PtyTeardown {
    pub(crate) fn begin(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub(crate) fn has_begun(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// How far the output has gone through the startup handshake. The counts are the bytes of a
/// request matched so far; they are held back until they turn out to be the request or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupHandshake {
    CursorPosition(usize),
    DeviceAttributes(usize),
    Done,
}

/// A request of the handshake, and the reply a terminal gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StartupQuery {
    request: &'static [u8],
    reply: &'static [u8],
}

const CURSOR_POSITION_QUERY: StartupQuery = StartupQuery {
    request: CURSOR_POSITION_REQUEST,
    reply: CURSOR_POSITION_REPLY,
};
const DEVICE_ATTRIBUTES_QUERY: StartupQuery = StartupQuery {
    request: DEVICE_ATTRIBUTES_REQUEST,
    reply: DEVICE_ATTRIBUTES_REPLY,
};

impl StartupHandshake {
    /// The output held back because it may begin a request.
    fn held(self) -> &'static [u8] {
        match self {
            StartupHandshake::CursorPosition(matched) => &CURSOR_POSITION_REQUEST[..matched],
            StartupHandshake::DeviceAttributes(matched) => &DEVICE_ATTRIBUTES_REQUEST[..matched],
            StartupHandshake::Done => &[],
        }
    }

    /// Takes the output byte at `position` and adds to `passed` whatever is no longer held back.
    /// When the byte completes a request whose first byte lies inside the startup window, returns
    /// that query; its request is left out of the output.
    fn take(&mut self, byte: u8, position: usize, passed: &mut Vec<u8>) -> Option<StartupQuery> {
        let in_window = position < STARTUP_HANDSHAKE_WINDOW;
        match *self {
            StartupHandshake::CursorPosition(0) | StartupHandshake::DeviceAttributes(0)
                if !in_window =>
            {
                passed.push(byte);
                *self = StartupHandshake::Done;
                None
            }
            StartupHandshake::CursorPosition(matched) => {
                if byte == CURSOR_POSITION_REQUEST[matched] {
                    if matched + 1 == CURSOR_POSITION_REQUEST.len() {
                        *self = StartupHandshake::DeviceAttributes(0);
                        return Some(CURSOR_POSITION_QUERY);
                    }
                    *self = StartupHandshake::CursorPosition(matched + 1);
                    return None;
                }
                passed.extend_from_slice(self.held());
                // ESC occurs only at the start of the request, so a mismatch may begin a new one.
                if byte == CURSOR_POSITION_REQUEST[0] && in_window {
                    *self = StartupHandshake::CursorPosition(1);
                } else {
                    passed.push(byte);
                    *self = if in_window {
                        StartupHandshake::CursorPosition(0)
                    } else {
                        StartupHandshake::Done
                    };
                }
                None
            }
            StartupHandshake::DeviceAttributes(matched) => {
                if byte == DEVICE_ATTRIBUTES_REQUEST[matched] {
                    if matched + 1 == DEVICE_ATTRIBUTES_REQUEST.len() {
                        *self = StartupHandshake::Done;
                        return Some(DEVICE_ATTRIBUTES_QUERY);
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

pub(crate) struct PseudoconsoleStartupReplies {
    output: Box<dyn Read + Send>,
    /// Released once the handshake is over, so the input then lives only as long as its writers.
    input: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
    teardown: PtyTeardown,
    handshake: StartupHandshake,
    /// Output bytes taken from the pty while the handshake was open.
    seen: usize,
    /// Output taken from the pty and not yet handed on, of which `handed` bytes already were.
    passed: Vec<u8>,
    handed: usize,
}

impl PseudoconsoleStartupReplies {
    pub(crate) fn new(
        output: Box<dyn Read + Send>,
        input: Arc<Mutex<Box<dyn Write + Send>>>,
        teardown: PtyTeardown,
    ) -> Self {
        Self {
            output,
            input: Some(input),
            teardown,
            handshake: StartupHandshake::CursorPosition(0),
            seen: 0,
            passed: Vec::new(),
            handed: 0,
        }
    }

    /// Writes the reply unless the session has begun to wind down; returns whether it did.
    fn reply(&self, query: StartupQuery) -> bool {
        let Some(input) = self.input.as_ref() else {
            return false;
        };
        // The host holds its client until this answer arrives, so it goes out before the output
        // is handed on. Stdin writes take the same lock, so the two never interleave, and the
        // teardown check comes after the lock, so a reply that had to wait behind a stdin write
        // sees a teardown begun meanwhile. Teardown never waits for the input itself.
        let mut input = input.blocking_lock();
        if self.teardown.has_begun() {
            return false;
        }
        if let Err(error) = input.write_all(query.reply).and_then(|()| input.flush()) {
            tracing::warn!("failed to answer the pseudoconsole startup query: {error}");
        }
        true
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
            if self.handshake != StartupHandshake::Done && self.teardown.has_begun() {
                self.finish_handshake();
                continue;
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
                if self.handshake != StartupHandshake::Done && self.teardown.has_begun() {
                    self.finish_handshake();
                }
                if self.handshake == StartupHandshake::Done {
                    self.passed.push(byte);
                    continue;
                }
                let position = self.seen;
                self.seen += 1;
                let Some(query) = self.handshake.take(byte, position, &mut self.passed) else {
                    continue;
                };
                if !self.reply(query) {
                    // Left unanswered, the request goes on with the output.
                    self.passed.extend_from_slice(query.request);
                    self.finish_handshake();
                }
            }
            if self.handshake == StartupHandshake::Done {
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

    use super::{answer_pseudoconsole_startup, PseudoconsoleStartupReplies, PtyTeardown};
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
        startup_replies_until(pieces, input, PtyTeardown::default())
    }

    fn startup_replies_until(
        pieces: &[&[u8]],
        input: Arc<Mutex<Box<dyn Write + Send>>>,
        teardown: PtyTeardown,
    ) -> PseudoconsoleStartupReplies {
        PseudoconsoleStartupReplies::new(Box::new(Pieces::new(pieces)), input, teardown)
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

    /// Reads `stream`, split into reads of the given sizes (the rest in one), to its end.
    fn read_split(
        stream: &[u8],
        sizes: &[usize],
        input: Arc<Mutex<Box<dyn Write + Send>>>,
    ) -> Vec<u8> {
        let mut pieces = Vec::new();
        let mut rest = stream;
        for &size in sizes {
            let (piece, tail) = rest.split_at(size.min(rest.len()));
            pieces.push(piece);
            rest = tail;
        }
        pieces.push(rest);
        let sent = Sent::default();
        read_to_end(startup_replies(&pieces, input), &sent).0
    }

    #[test]
    fn pseudoconsole_cutoff_is_where_the_request_starts_however_the_reads_split() {
        for before in [
            STARTUP_HANDSHAKE_WINDOW - 2,
            STARTUP_HANDSHAKE_WINDOW - 1,
            STARTUP_HANDSHAKE_WINDOW,
            STARTUP_HANDSHAKE_WINDOW + 1,
        ] {
            let ordinary = vec![b'x'; before];
            let stream = [&ordinary[..], b"\x1b[6nafter"].concat();
            let answered = before < STARTUP_HANDSHAKE_WINDOW;
            for sizes in [
                vec![],
                vec![8191, 8192],
                vec![8192, 8191],
                vec![before + 1],
                vec![before + 2],
                vec![before - 1, 2],
            ] {
                let sent = Sent::default();
                let read = read_split(&stream, &sizes, sent.input());
                let (expected_read, expected_sent) = if answered {
                    ([&ordinary[..], b"after"].concat(), CPR.to_vec())
                } else {
                    (stream.clone(), Vec::new())
                };
                assert!(
                    read == expected_read && sent.bytes() == expected_sent,
                    "request at {before}, reads {sizes:?}: sent {:?}",
                    sent.bytes()
                );
            }
        }
    }

    #[test]
    fn pseudoconsole_request_restarting_past_the_cutoff_is_not_answered() {
        // A look-alike begins just inside the window, and the real request right after it starts
        // at the cutoff itself.
        let ordinary = vec![b'x'; STARTUP_HANDSHAKE_WINDOW - 2];
        let stream = [&ordinary[..], b"\x1b[\x1b[6nafter"].concat();
        for sizes in [vec![], vec![8191, 8192], vec![STARTUP_HANDSHAKE_WINDOW]] {
            let sent = Sent::default();
            let read = read_split(&stream, &sizes, sent.input());
            assert!(
                read == stream && sent.bytes().is_empty(),
                "reads {sizes:?}: sent {:?}",
                sent.bytes()
            );
        }
    }

    #[test]
    fn pseudoconsole_device_attributes_request_split_across_reads_is_answered() {
        let sent = Sent::default();
        let output = startup_replies(&[b"\x1b[6n\x1b", b"[", b"c\x1b[?9001h"], sent.input());
        let (read, _) = read_to_end(output, &sent);
        assert_eq!(read, b"\x1b[?9001h");
        assert_eq!(sent.bytes(), [CPR, DA1].concat());
    }

    #[test]
    fn pseudoconsole_device_attributes_request_counts_the_cutoff_too() {
        // The DA1 request directly follows the answered cursor request; only where it starts
        // decides whether it is the host's.
        for (before, answered) in [
            (STARTUP_HANDSHAKE_WINDOW - 5, true),
            (STARTUP_HANDSHAKE_WINDOW - 4, false),
        ] {
            let ordinary = vec![b'x'; before];
            let stream = [&ordinary[..], b"\x1b[6n\x1b[c"].concat();
            for sizes in [vec![], vec![before + 4], vec![before + 5], vec![before + 6]] {
                let sent = Sent::default();
                let read = read_split(&stream, &sizes, sent.input());
                let (expected_read, expected_sent) = if answered {
                    (ordinary.clone(), [CPR, DA1].concat())
                } else {
                    ([&ordinary[..], b"\x1b[c"].concat(), CPR.to_vec())
                };
                assert!(
                    read == expected_read && sent.bytes() == expected_sent,
                    "DA1 at {}, reads {sizes:?}: sent {:?}",
                    before + 4,
                    sent.bytes()
                );
            }
        }
    }

    #[test]
    fn pseudoconsole_teardown_prevents_any_reply() {
        // Begun before the request arrives: the request is not answered and goes on as output.
        let sent = Sent::default();
        let teardown = PtyTeardown::default();
        teardown.begin();
        let output = startup_replies_until(&[b"\x1b[6n\x1b[c"], sent.input(), teardown);
        let (read, _) = read_to_end(output, &sent);
        assert_eq!(read, b"\x1b[6n\x1b[c");
        assert_eq!(
            sent.bytes(),
            b"",
            "no reply may be attempted after teardown"
        );

        // Begun while the request is held back across reads.
        let sent = Sent::default();
        let teardown = PtyTeardown::default();
        let mut output =
            startup_replies_until(&[b"ab\x1b[", b"6n"], sent.input(), teardown.clone());
        let mut buffer = [0; 64];
        let count = output.read(&mut buffer).unwrap();
        assert_eq!(&buffer[..count], b"ab");
        teardown.begin();
        let (rest, _) = read_to_end(output, &sent);
        assert_eq!(rest, b"\x1b[6n");
        assert_eq!(
            sent.bytes(),
            b"",
            "no reply may be attempted after teardown"
        );
    }

    #[test]
    fn pseudoconsole_teardown_while_a_reply_waits_for_the_input_prevents_it() {
        // A stdin write holds the input; the reply waits behind it while teardown begins.
        let sent = Sent::default();
        let input = sent.input();
        let teardown = PtyTeardown::default();
        let (requested_tx, requested_rx) = std::sync::mpsc::channel();

        struct Notifying(Option<std::sync::mpsc::Sender<()>>);

        impl Read for Notifying {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let Some(requested) = self.0.take() else {
                    return Ok(0);
                };
                buffer[..4].copy_from_slice(b"\x1b[6n");
                requested.send(()).unwrap();
                Ok(4)
            }
        }

        let stdin_write = input.blocking_lock();
        let reader = std::thread::spawn({
            let input = input.clone();
            let teardown = teardown.clone();
            move || {
                let output = PseudoconsoleStartupReplies::new(
                    Box::new(Notifying(Some(requested_tx))),
                    input,
                    teardown,
                );
                read_to_end(output, &Sent::default()).0
            }
        });
        requested_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        teardown.begin();
        drop(stdin_write);
        assert_eq!(reader.join().unwrap(), b"\x1b[6n");
        assert_eq!(
            sent.bytes(),
            b"",
            "no reply may be attempted after teardown"
        );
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
            &PtyTeardown::default(),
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
            &PtyTeardown::default(),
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
