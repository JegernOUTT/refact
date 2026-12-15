//! Live output uses a bounded ring. Final reads replay original chunks from private
//! spill storage; PTY byte cursors use a separate unnormalized stream.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::spill::{SpillTarget, SpillWriter};
use crate::types::{
    current_timestamp_ms, ExecOutputChunk, ExecOutputStream, ExecProcessId, ExecReadResult,
};

pub const DEFAULT_MAX_BYTES: usize = 512 * 1024;
pub const DEFAULT_SPILL_THRESHOLD_BYTES: usize = 256 * 1024;

fn truncate_to_char_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The human-readable log has no stream or sequence information. Keep a private,
/// per-process replay journal so cursor reads can recover evicted chunks too.
pub(crate) struct ExecReplay {
    target: Result<SpillTarget, String>,
    pending: String,
    writer: Option<SpillWriter>,
    error: Option<String>,
    len: u64,
    // Sparse checkpoints for paged historical reads, bounded even for long-lived jobs.
    checkpoints: VecDeque<(u64, u64)>,
}

pub(crate) struct ReplayRange {
    path: Option<PathBuf>,
    pending: Vec<u8>,
    offset: u64,
    len: u64,
    end_seq: u64,
}

impl ExecReplay {
    pub(crate) fn new(chat_id: &str, root: Option<&std::path::Path>) -> Self {
        let id = ExecProcessId(format!("replay-{}", uuid::Uuid::new_v4()));
        let target = match root {
            Some(root) => Ok(SpillTarget::with_root(root.to_owned(), chat_id, &id)),
            None => SpillTarget::new(chat_id, &id),
        };
        Self {
            target,
            pending: String::new(),
            writer: None,
            error: None,
            len: 0,
            checkpoints: VecDeque::new(),
        }
    }

    pub(crate) fn fail(&mut self, error: String) {
        if self.error.is_none() {
            self.error = Some(format!("failed to capture process output: {error}"));
        }
    }

    pub(crate) async fn append(&mut self, chunk: &ExecOutputChunk) {
        match serde_json::to_string(chunk) {
            Ok(mut line) => {
                line.push('\n');
                let offset = self.len;
                self.append_text(&line).await;
                if self.error.is_none()
                    && self.checkpoints.back().map_or(true, |&(seq, pos)| {
                        chunk.seq - seq >= 64
                            || offset - pos >= DEFAULT_SPILL_THRESHOLD_BYTES as u64
                    })
                {
                    if self.checkpoints.len() == 256 {
                        self.checkpoints.pop_front();
                    }
                    self.checkpoints.push_back((chunk.seq, offset));
                }
            }
            Err(error) => self.fail(error.to_string()),
        }
    }

    pub(crate) async fn append_text(&mut self, text: &str) {
        if self.error.is_none() {
            self.error = Some("process capture interrupted".into());
            match self.write(text).await {
                Ok(()) => {
                    self.len += text.len() as u64;
                    self.error = None;
                }
                Err(error) => {
                    self.error = Some(format!("failed to capture process output: {error}"))
                }
            }
        }
    }

    async fn write(&mut self, text: &str) -> Result<(), String> {
        self.pending.push_str(text);
        if self.writer.is_none() {
            if self.pending.len() <= DEFAULT_SPILL_THRESHOLD_BYTES {
                return Ok(());
            }
            let target = self.target.as_ref().map_err(Clone::clone)?;
            self.writer = Some(SpillWriter::create(target).await?);
        }
        if let Some(writer) = &mut self.writer {
            writer.write_line(&self.pending).await?;
            self.pending.clear();
        }
        Ok(())
    }

    pub(crate) async fn read_combined_since(
        &self,
        process_id: &ExecProcessId,
        offset: u64,
        max_bytes: Option<usize>,
    ) -> Result<ExecRawRead, String> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        let floor = self
            .len
            .saturating_sub(max_bytes.unwrap_or(usize::MAX) as u64);
        let start = offset.min(self.len).max(floor);
        let base = start.saturating_sub(3);
        let bytes = if let Some(writer) = &self.writer {
            let mut file = tokio::fs::File::open(writer.path())
                .await
                .map_err(|e| e.to_string())?;
            file.seek(std::io::SeekFrom::Start(base))
                .await
                .map_err(|e| e.to_string())?;
            let mut bytes = Vec::new();
            file.take(self.len - base)
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| e.to_string())?;
            if bytes.len() as u64 != self.len - base {
                return Err("incomplete PTY capture".into());
            }
            bytes
        } else {
            self.pending.as_bytes()[base as usize..].to_vec()
        };
        let mut index = (start - base) as usize;
        while index > 0 && index < bytes.len() && bytes[index] & 0xc0 == 0x80 {
            index -= 1;
        }
        if base + (index as u64) < floor {
            index = (floor - base) as usize;
            while index < bytes.len() && bytes[index] & 0xc0 == 0x80 {
                index += 1;
            }
        }
        Ok(ExecRawRead {
            process_id: process_id.clone(),
            start_offset: base + index as u64,
            new_offset: self.len,
            text: String::from_utf8(bytes[index..].to_vec()).map_err(|e| e.to_string())?,
        })
    }

    pub(crate) fn snapshot_range(
        &self,
        read: &mut ExecReadResult,
        limit: Option<usize>,
        last_truncated_seq: Option<u64>,
    ) -> Result<Option<ReplayRange>, String> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if !read.is_truncated {
            return Ok(None);
        }
        let end_seq = read
            .since_seq
            .saturating_add(limit.unwrap_or(usize::MAX) as u64)
            .min(read.latest_seq);
        // Ring counters cover the process lifetime, not the requested range. A
        // retained chunk can itself be clipped, even when its sequence is present.
        if read.since_seq >= end_seq
            || (read.since_seq >= read.dropped_chunks
                && !last_truncated_seq.is_some_and(|seq| seq >= read.since_seq))
        {
            mark_complete(read);
            return Ok(None);
        }
        let offset = self
            .checkpoints
            .iter()
            .rev()
            .find(|&&(seq, _)| seq <= read.since_seq)
            .map_or(0, |&(_, pos)| pos);
        Ok(Some(ReplayRange {
            path: self.writer.as_ref().map(|writer| writer.path().clone()),
            pending: self.pending.as_bytes().to_vec(),
            offset,
            len: self.len,
            end_seq,
        }))
    }
}

impl ReplayRange {
    pub(crate) async fn read(self, read: &mut ExecReadResult) -> Result<(), String> {
        use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncSeekExt, BufReader};
        let source: Box<dyn AsyncRead + Send + Unpin + '_> = match self.path {
            Some(path) => {
                let mut file = tokio::fs::File::open(path)
                    .await
                    .map_err(|e| format!("failed to open process capture: {e}"))?;
                file.seek(std::io::SeekFrom::Start(self.offset))
                    .await
                    .map_err(|e| format!("failed to seek process capture: {e}"))?;
                Box::new(file.take(self.len - self.offset))
            }
            None => Box::new(&self.pending[self.offset as usize..]),
        };
        let mut lines = BufReader::new(source).lines();
        read.chunks.clear();
        read.next_seq = read.since_seq;
        while read.next_seq < self.end_seq {
            let line = lines
                .next_line()
                .await
                .map_err(|e| format!("failed to read process capture: {e}"))?
                .ok_or("incomplete process capture")?;
            let chunk: ExecOutputChunk =
                serde_json::from_str(&line).map_err(|e| format!("invalid process capture: {e}"))?;
            if chunk.seq < read.since_seq {
                continue;
            }
            if chunk.process_id != read.process_id || chunk.seq != read.next_seq {
                return Err("inconsistent process capture".into());
            }
            read.next_seq += 1;
            read.chunks.push(chunk);
        }
        mark_complete(read);
        Ok(())
    }
}

fn mark_complete(read: &mut ExecReadResult) {
    read.is_truncated = false;
    read.dropped_bytes = 0;
    read.dropped_chunks = 0;
    read.truncated_chunks = 0;
    read.chunk_count = read.chunks.len();
    read.current_bytes = read.chunks.iter().map(|chunk| chunk.text.len()).sum();
}

impl Drop for ExecReplay {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            let path = writer.path().clone();
            drop(writer);
            if let Err(error) = std::fs::remove_file(&path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("failed to remove process capture: {error}");
                }
            }
        }
    }
}

pub struct ExecTranscript {
    process_id: ExecProcessId,
    chunks: VecDeque<ExecOutputChunk>,
    next_seq: u64,
    total_bytes_appended: usize,
    total_lines_appended: u64,
    dropped_chunks: u64,
    dropped_bytes: usize,
    truncated_chunks: u64,
    last_truncated_seq: Option<u64>,
    current_bytes: usize,
    max_bytes: usize,
    spill_threshold_bytes: usize,
    spill: Option<Arc<Mutex<SpillState>>>,
    disk_log_path: Option<PathBuf>,
    last_spill_error: Option<String>,
    pre_spill_buffer: String,
    spill_started: bool,
}

struct SpillState {
    target: SpillTarget,
    writer: Option<SpillWriter>,
    disabled: bool,
}

#[derive(Clone)]
pub(crate) struct SpillAppend {
    state: Arc<Mutex<SpillState>>,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRawOutput {
    pub process_id: ExecProcessId,
    pub stdout: String,
    pub stderr: String,
    pub stdout_captured_bytes: usize,
    pub stderr_captured_bytes: usize,
    pub stdout_elided_bytes: usize,
    pub stderr_elided_bytes: usize,
    pub stdout_max_bytes: usize,
    pub stderr_max_bytes: usize,
}

impl ExecRawOutput {
    pub fn is_truncated(&self) -> bool {
        self.stdout_elided_bytes > 0 || self.stderr_elided_bytes > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRawRead {
    pub process_id: ExecProcessId,
    pub start_offset: u64,
    pub new_offset: u64,
    pub text: String,
}

impl ExecTranscript {
    fn normalize_max_bytes(max_bytes: usize) -> usize {
        max_bytes.max(1)
    }

    pub fn new(process_id: ExecProcessId, max_bytes: usize) -> Self {
        Self::new_with_spill(process_id, max_bytes, None, DEFAULT_SPILL_THRESHOLD_BYTES)
    }

    pub fn new_with_spill(
        process_id: ExecProcessId,
        max_bytes: usize,
        chat_id: Option<String>,
        spill_threshold_bytes: usize,
    ) -> Self {
        Self::new_with_spill_root(process_id, max_bytes, chat_id, spill_threshold_bytes, None)
    }

    /// Like [`Self::new_with_spill`], with spill logs under `spill_root` instead of the user's
    /// cache directory when it is set.
    pub fn new_with_spill_root(
        process_id: ExecProcessId,
        max_bytes: usize,
        chat_id: Option<String>,
        spill_threshold_bytes: usize,
        spill_root: Option<&std::path::Path>,
    ) -> Self {
        let spill = chat_id.as_deref().and_then(|chat_id| {
            spill_root
                .map(|root| {
                    Ok(SpillTarget::with_root(
                        root.to_path_buf(),
                        chat_id,
                        &process_id,
                    ))
                })
                .unwrap_or_else(|| SpillTarget::new(chat_id, &process_id))
                .map(|target| {
                    Arc::new(Mutex::new(SpillState {
                        target,
                        writer: None,
                        disabled: false,
                    }))
                })
                .map_err(|error| tracing::warn!("exec spill disabled for {process_id}: {error}"))
                .ok()
        });
        Self {
            process_id,
            chunks: VecDeque::new(),
            next_seq: 0,
            total_bytes_appended: 0,
            total_lines_appended: 0,
            dropped_chunks: 0,
            dropped_bytes: 0,
            truncated_chunks: 0,
            last_truncated_seq: None,
            current_bytes: 0,
            max_bytes: Self::normalize_max_bytes(max_bytes),
            spill_threshold_bytes,
            spill,
            disk_log_path: None,
            last_spill_error: None,
            pre_spill_buffer: String::new(),
            spill_started: false,
        }
    }

    pub fn append(&mut self, stream: ExecOutputStream, text: String) -> u64 {
        self.append_chunk_to_ring(stream, text).seq
    }

    pub(crate) fn append_chunk(
        &mut self,
        stream: ExecOutputStream,
        text: String,
    ) -> (ExecOutputChunk, Option<SpillAppend>) {
        let spill_append = self.prepare_spill_append(&text);
        (self.append_chunk_to_ring(stream, text), spill_append)
    }

    fn append_chunk_to_ring(&mut self, stream: ExecOutputStream, text: String) -> ExecOutputChunk {
        let seq = self.next_seq;
        if text.is_empty() {
            return ExecOutputChunk {
                process_id: self.process_id.clone(),
                seq,
                stream,
                text,
                timestamp_ms: current_timestamp_ms(),
            };
        }
        self.next_seq += 1;

        let line_count = text.lines().count().max(1) as u64;
        self.total_bytes_appended += text.len();
        self.total_lines_appended += line_count;

        let (final_text, was_truncated) = if text.len() > self.max_bytes {
            let truncated = truncate_to_char_boundary(&text, self.max_bytes).to_string();
            (truncated, true)
        } else {
            (text, false)
        };

        if was_truncated {
            self.truncated_chunks += 1;
            self.last_truncated_seq = Some(seq);
        }

        let chunk_bytes = final_text.len();

        while !self.chunks.is_empty() && self.current_bytes + chunk_bytes > self.max_bytes {
            if let Some(evicted) = self.chunks.pop_front() {
                self.current_bytes -= evicted.text.len();
                self.dropped_chunks += 1;
                self.dropped_bytes += evicted.text.len();
            }
        }

        self.current_bytes += chunk_bytes;
        let chunk = ExecOutputChunk {
            process_id: self.process_id.clone(),
            seq,
            stream,
            text: final_text,
            timestamp_ms: current_timestamp_ms(),
        };
        self.chunks.push_back(chunk.clone());
        chunk
    }

    fn prepare_spill_append(&mut self, text: &str) -> Option<SpillAppend> {
        if text.is_empty() {
            return None;
        }
        let state = self.spill.as_ref()?.clone();
        if !self.spill_started
            && self.total_bytes_appended.saturating_add(text.len()) <= self.spill_threshold_bytes
        {
            self.pre_spill_buffer.push_str(text);
            return None;
        }
        self.spill_started = true;
        let mut full_text = std::mem::take(&mut self.pre_spill_buffer);
        full_text.push_str(text);
        Some(SpillAppend {
            state,
            text: full_text,
        })
    }

    pub(crate) fn record_spill_result(&mut self, result: &Result<PathBuf, String>) {
        match result {
            Ok(path) => {
                self.disk_log_path = Some(path.clone());
                self.last_spill_error = None;
            }
            Err(error) => {
                self.last_spill_error.get_or_insert_with(|| error.clone());
            }
        }
    }

    pub fn read_since(&self, since_seq: u64) -> Vec<&ExecOutputChunk> {
        self.chunks.iter().filter(|c| c.seq >= since_seq).collect()
    }

    pub fn read(&self, since_seq: u64, limit: Option<usize>) -> ExecReadResult {
        let start = since_seq
            .saturating_sub(self.dropped_chunks)
            .min(self.chunks.len() as u64) as usize;
        let chunks = self
            .chunks
            .range(start..)
            .take(limit.unwrap_or(usize::MAX))
            .cloned()
            .collect::<Vec<_>>();
        let next_seq = chunks
            .last()
            .map(|chunk| chunk.seq + 1)
            .unwrap_or(since_seq);
        ExecReadResult {
            process_id: self.process_id.clone(),
            found: true,
            since_seq,
            next_seq,
            latest_seq: self.next_seq,
            chunks,
            total_bytes_appended: self.total_bytes_appended,
            total_lines_appended: self.total_lines_appended,
            dropped_chunks: self.dropped_chunks,
            dropped_bytes: self.dropped_bytes,
            truncated_chunks: self.truncated_chunks,
            current_bytes: self.current_bytes,
            max_bytes: self.max_bytes,
            chunk_count: self.chunks.len(),
            is_truncated: self.is_truncated(),
            disk_log_path: self.disk_log_path.clone(),
        }
    }

    pub fn process_id(&self) -> &ExecProcessId {
        &self.process_id
    }

    pub fn total_bytes_appended(&self) -> usize {
        self.total_bytes_appended
    }

    pub fn total_lines_appended(&self) -> u64 {
        self.total_lines_appended
    }

    pub fn dropped_chunks(&self) -> u64 {
        self.dropped_chunks
    }

    pub fn dropped_bytes(&self) -> usize {
        self.dropped_bytes
    }

    pub(crate) fn last_truncated_seq(&self) -> Option<u64> {
        self.last_truncated_seq
    }

    pub fn truncated_chunks(&self) -> u64 {
        self.truncated_chunks
    }

    pub fn is_truncated(&self) -> bool {
        self.dropped_chunks > 0 || self.truncated_chunks > 0
    }

    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    pub fn disk_log_path(&self) -> Option<&PathBuf> {
        self.disk_log_path.as_ref()
    }

    pub fn last_spill_error(&self) -> Option<&str> {
        self.last_spill_error.as_deref()
    }

    #[doc(hidden)]
    pub(crate) fn set_spill_target_for_test(&mut self, target: SpillTarget) {
        self.spill = Some(Arc::new(Mutex::new(SpillState {
            target,
            writer: None,
            disabled: false,
        })));
    }
}

impl SpillAppend {
    pub(crate) async fn write(self) -> Result<PathBuf, String> {
        let mut state = self.state.lock_owned().await;
        if state.disabled {
            return Err("exec spill disabled after previous failure".to_string());
        }
        if state.writer.is_none() {
            let target = state.target.clone();
            state = create_spill_writer(state, target).await?;
        }
        let Some(writer) = state.writer.as_mut() else {
            state.disabled = true;
            return Err("exec spill writer unavailable".to_string());
        };
        if let Err(error) = writer.write_line(&self.text).await {
            state.disabled = true;
            return Err(error);
        }
        Ok(writer.path().clone())
    }
}

async fn create_spill_writer(
    mut state: OwnedMutexGuard<SpillState>,
    target: SpillTarget,
) -> Result<OwnedMutexGuard<SpillState>, String> {
    match SpillWriter::create(&target).await {
        Ok(writer) => {
            state.writer = Some(writer);
            Ok(state)
        }
        Err(error) => {
            state.disabled = true;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spill::SpillTarget;

    fn make_transcript(max_bytes: usize) -> ExecTranscript {
        ExecTranscript::new(ExecProcessId("exec_test".to_string()), max_bytes)
    }

    #[tokio::test]
    async fn intact_suffix_and_idle_poll_do_not_touch_evicted_history() {
        let mut ring = make_transcript(8);
        let mut replay = ExecReplay::new("test", None);
        for text in ["old", "clipped-original", "tail"] {
            let (chunk, _) = ring.append_chunk(ExecOutputStream::Stdout, text.into());
            replay
                .append(&ExecOutputChunk {
                    text: text.into(),
                    ..chunk
                })
                .await;
            if text == "clipped-original" {
                let mut page = ring.read(1, Some(1));
                let range = replay
                    .snapshot_range(&mut page, Some(1), ring.last_truncated_seq())
                    .unwrap()
                    .unwrap();
                range.read(&mut page).await.unwrap();
                assert_eq!(page.chunks[0].text, text);
            }
        }
        // No journal snapshot (or JSON parsing) is needed for these polls.
        for since in [2, 3] {
            let mut page = ring.read(since, None);
            assert!(page.is_truncated);
            assert!(replay
                .snapshot_range(&mut page, None, ring.last_truncated_seq())
                .unwrap()
                .is_none());
            assert!(!page.is_truncated);
            assert_eq!(page.next_seq, 3);
            assert_eq!(
                page.chunks.first().map(|c| c.text.as_str()),
                (since == 2).then_some("tail")
            );
        }
        replay.fail("capture stopped".into());
        assert!(replay
            .snapshot_range(&mut ring.read(2, None), None, ring.last_truncated_seq())
            .is_err());
    }

    #[test]
    fn test_append_preserves_stream_identity() {
        let mut t = make_transcript(4096);
        t.append(ExecOutputStream::Stdout, "out1".to_string());
        t.append(ExecOutputStream::Stderr, "err1".to_string());
        t.append(ExecOutputStream::Combined, "combined".to_string());

        let chunks = t.read_since(0);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].stream, ExecOutputStream::Stdout);
        assert_eq!(chunks[1].stream, ExecOutputStream::Stderr);
        assert_eq!(chunks[2].stream, ExecOutputStream::Combined);
    }

    #[test]
    fn test_read_since_cursor_partial() {
        let mut t = make_transcript(4096);
        t.append(ExecOutputStream::Stdout, "a".to_string());
        t.append(ExecOutputStream::Stdout, "b".to_string());
        t.append(ExecOutputStream::Stdout, "c".to_string());

        let from_second = t.read_since(1);
        assert_eq!(from_second.len(), 2);
        assert_eq!(from_second[0].text, "b");
        assert_eq!(from_second[1].text, "c");
    }

    #[test]
    fn test_read_result_limit_and_cursor() {
        let mut t = make_transcript(4096);
        t.append(ExecOutputStream::Stdout, "a".to_string());
        t.append(ExecOutputStream::Stdout, "b".to_string());
        t.append(ExecOutputStream::Stdout, "c".to_string());

        let result = t.read(0, Some(2));
        assert!(result.found);
        assert_eq!(result.chunks.len(), 2);
        assert_eq!(result.next_seq, 2);
        assert_eq!(result.latest_seq, 3);
        assert_eq!(result.chunk_count, 3);
    }

    #[test]
    fn test_byte_limit_eviction() {
        let mut t = make_transcript(20);
        t.append(ExecOutputStream::Stdout, "12345678".to_string());
        t.append(ExecOutputStream::Stdout, "abcdefgh".to_string());
        assert!(!t.is_truncated(), "no eviction yet");

        t.append(ExecOutputStream::Stdout, "XXXXXXXXX".to_string());

        assert!(t.is_truncated(), "should have evicted chunks");
        assert!(t.dropped_chunks() > 0);
        assert!(t.dropped_bytes() > 0);
    }

    #[test]
    fn test_long_chunk_truncation() {
        let max = 20;
        let mut t = make_transcript(max);
        let long_text = "a".repeat(100);
        t.append(ExecOutputStream::Stdout, long_text);

        assert_eq!(t.truncated_chunks(), 1);
        assert!(t.is_truncated());
        assert_eq!(t.chunk_count(), 1);
        assert!(t.current_bytes() <= max);
    }

    #[test]
    fn test_long_chunk_with_multibyte_utf8_truncation() {
        let max = 5;
        let mut t = make_transcript(max);
        let text = "αβγδε".to_string();
        t.append(ExecOutputStream::Stdout, text);

        let chunks = t.read_since(0);
        assert_eq!(chunks.len(), 1);
        let chunk_bytes = chunks[0].text.len();
        assert!(
            chunk_bytes <= max,
            "chunk bytes ({chunk_bytes}) should be <= max ({max})"
        );
        assert!(
            std::str::from_utf8(chunks[0].text.as_bytes()).is_ok(),
            "text must be valid UTF-8"
        );
    }

    #[test]
    fn test_empty_appends_do_not_store_chunks() {
        let mut t = make_transcript(4096);
        for _ in 0..10_000 {
            t.append(ExecOutputStream::Stdout, "".to_string());
        }

        assert_eq!(t.chunk_count(), 0);
        assert_eq!(t.current_bytes(), 0);
        assert_eq!(t.next_seq(), 0);
        assert!(t.read_since(0).is_empty());
    }

    #[tokio::test]
    async fn spill_failure_retains_in_memory_transcript() {
        let temp = tempfile::tempdir().unwrap();
        let blocker = temp.path().join("not-a-dir");
        std::fs::write(&blocker, "block").unwrap();
        let target = SpillTarget::with_root(
            blocker,
            "chat-a",
            &ExecProcessId("exec_spill_fail".to_string()),
        );
        let mut t = ExecTranscript::new_with_spill(
            ExecProcessId("exec_spill_fail".to_string()),
            4096,
            Some("chat-a".to_string()),
            1,
        );
        t.set_spill_target_for_test(target);

        let (chunk, spill_append) =
            t.append_chunk(ExecOutputStream::Stdout, "retained output".to_string());
        let result = spill_append.expect("spill append").write().await;
        t.record_spill_result(&result);

        assert!(result.is_err());
        assert_eq!(chunk.seq, 0);
        assert_eq!(t.read(0, None).chunks, vec![chunk]);
        assert!(t.last_spill_error().is_some());
        assert!(t.disk_log_path().is_none());
    }

    #[tokio::test]
    async fn spill_backfills_even_if_ring_evicted_before_threshold() {
        let temp = tempfile::tempdir().unwrap();
        let process_id = ExecProcessId("exec_backfill_ring".to_string());
        let target = SpillTarget::with_root(temp.path().to_path_buf(), "chat-br", &process_id);
        let mut t =
            ExecTranscript::new_with_spill(process_id.clone(), 12, Some("chat-br".to_string()), 25);
        t.set_spill_target_for_test(target);

        let (_c, sa) = t.append_chunk(ExecOutputStream::Stdout, "chunk_one".to_string());
        assert!(sa.is_none());
        let (_c, sa) = t.append_chunk(ExecOutputStream::Stdout, "chunk_two".to_string());
        assert!(sa.is_none());
        let (_c, sa) = t.append_chunk(ExecOutputStream::Stdout, "big_chunk".to_string());
        let result = sa
            .expect("spill fires when threshold crossed")
            .write()
            .await;
        t.record_spill_result(&result);
        assert!(result.is_ok());

        let persisted = std::fs::read_to_string(t.disk_log_path().unwrap()).unwrap();
        assert_eq!(persisted, "chunk_onechunk_twobig_chunk");
        assert!(t.dropped_chunks() > 0, "ring must have evicted chunks");
    }

    #[tokio::test]
    async fn spill_backfill_happens_once() {
        let temp = tempfile::tempdir().unwrap();
        let process_id = ExecProcessId("exec_backfill_once".to_string());
        let target = SpillTarget::with_root(temp.path().to_path_buf(), "chat-bo", &process_id);
        let mut t =
            ExecTranscript::new_with_spill(process_id.clone(), 12, Some("chat-bo".to_string()), 25);
        t.set_spill_target_for_test(target);

        let (_c, sa) = t.append_chunk(ExecOutputStream::Stdout, "chunk_one".to_string());
        assert!(sa.is_none());
        let (_c, sa) = t.append_chunk(ExecOutputStream::Stdout, "chunk_two".to_string());
        assert!(sa.is_none());
        let (_c, sa) = t.append_chunk(ExecOutputStream::Stdout, "big_chunk".to_string());
        let result = sa.expect("first threshold crossing").write().await;
        t.record_spill_result(&result);
        assert!(result.is_ok());

        let (_c, sa) = t.append_chunk(ExecOutputStream::Stdout, "extra".to_string());
        let result = sa.expect("subsequent chunk also spills").write().await;
        t.record_spill_result(&result);
        assert!(result.is_ok());

        let persisted = std::fs::read_to_string(t.disk_log_path().unwrap()).unwrap();
        assert_eq!(persisted, "chunk_onechunk_twobig_chunkextra");
        assert_eq!(
            persisted.matches("chunk_one").count(),
            1,
            "pre-threshold content must not be duplicated"
        );
    }

    #[tokio::test]
    async fn combined_raw_preserves_crlf_and_escape_bytes() {
        let id = ExecProcessId("exec_raw".into());
        let mut capture = ExecReplay::new("chat", None);
        capture.append_text("a\r\n\x1b[31mred\x1b[0m\r\n").await;

        let read = capture.read_combined_since(&id, 0, None).await.unwrap();
        assert_eq!(read.text, "a\r\n\x1b[31mred\x1b[0m\r\n");
        assert_eq!(read.start_offset, 0);
        assert_eq!(read.new_offset, read.text.len() as u64);
    }

    #[tokio::test]
    async fn combined_raw_offset_clamps_to_char_boundary() {
        let id = ExecProcessId("exec_raw".into());
        let mut capture = ExecReplay::new("chat", None);
        capture.append_text("α\r\n").await;

        let mid_char = capture.read_combined_since(&id, 1, None).await.unwrap();
        assert_eq!(mid_char.start_offset, 0);
        assert_eq!(mid_char.text, "α\r\n");

        let beyond = capture.read_combined_since(&id, 100, None).await.unwrap();
        assert_eq!(beyond.text, "");
        assert_eq!(beyond.new_offset, "α\r\n".len() as u64);
    }

    #[tokio::test]
    async fn combined_raw_tail_cap_skips_forward_on_char_boundary() {
        let id = ExecProcessId("exec_raw".into());
        let mut capture = ExecReplay::new("chat", None);
        capture.append_text("xβtail").await;

        let read = capture.read_combined_since(&id, 0, Some(5)).await.unwrap();
        assert_eq!(read.text, "tail");
        assert_eq!(read.start_offset, "xβ".len() as u64);
        assert_eq!(read.new_offset, "xβtail".len() as u64);
    }

    #[tokio::test]
    async fn combined_raw_tail_cap_never_starts_before_cursor() {
        let id = ExecProcessId("exec_raw".into());
        let mut capture = ExecReplay::new("chat", None);
        capture.append_text("0123456789").await;

        let read = capture.read_combined_since(&id, 8, Some(4)).await.unwrap();
        assert_eq!(read.start_offset, 8);
        assert_eq!(read.text, "89");
    }

    #[tokio::test]
    async fn raw_cursor_reads_across_the_private_spill_boundary() {
        let root = tempfile::tempdir().unwrap();
        let id = ExecProcessId("exec_raw".into());
        let mut capture = ExecReplay::new("chat", Some(root.path()));
        capture
            .append_text(&"x".repeat(DEFAULT_SPILL_THRESHOLD_BYTES))
            .await;
        capture.append_text("λtail").await;
        let offset = DEFAULT_SPILL_THRESHOLD_BYTES as u64 + 1;
        let read = capture
            .read_combined_since(&id, offset, None)
            .await
            .unwrap();
        assert_eq!(read.start_offset, offset - 1);
        assert_eq!(read.text, "λtail");
        assert_eq!(
            capture
                .read_combined_since(&id, 0, Some(5))
                .await
                .unwrap()
                .text,
            "tail"
        );
    }
}
