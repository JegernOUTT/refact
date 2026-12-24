use std::collections::{HashMap, HashSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use refact_core::recovery::{RecoveryRecord, RecoveryState};
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::Mutex as AMutex;
use uuid::Uuid;

use crate::chat::trajectories::{
    TrajectoryData, TrajectoryListCandidate, TrajectoryMeta, calculate_line_changes_from_messages,
    calculate_task_progress_from_messages, calculate_token_totals_from_messages,
    trajectory_metadata_is_displayable_chat, trajectory_meta_title,
};
use crate::chat::types::{TrajectorySourceIdentity, WorktreeMeta};
use crate::chat::perf_diagnostics::{self, PerfComponent, PerfOutcome};

pub const TRAJECTORY_INDEX_SCHEMA_VERSION: u32 = 1;
const RECOVERY_PROJECTION_VERSION: u32 = 1;
pub const TRAJECTORY_INDEX_FILE: &str = "index.json";
pub const TRAJECTORY_INDEX_JOURNAL_FILE: &str = "index.journal.jsonl";
pub const TRAJECTORY_INDEX_JOURNAL_SCHEMA_VERSION: u32 = 1;
pub const TRAJECTORY_INDEX_COORDINATOR_ENV: &str = "REFACT_TRAJECTORY_INDEX_COORDINATOR";
pub const TRAJECTORY_INDEX_LOCK_ORDER: &str =
    "release_global_and_session_locks_before_trajectory_index_io";

const MAX_CACHED_TRAJECTORY_DIRECTORIES: usize = 4096;
#[cfg(not(test))]
const DIRECTORY_GENERATION_TTL: Duration = Duration::from_millis(500);
const JOURNAL_CHECKPOINT_MAX_BYTES: u64 = 4 * 1024 * 1024;
const JOURNAL_CHECKPOINT_MAX_AGE: Duration = Duration::from_secs(5 * 60);
const JOURNAL_IDLE_CHECKPOINT_DELAY: Duration = Duration::from_secs(30);
pub const TRAJECTORY_INDEX_TMP_SWEEP_MAX_AGE: Duration = Duration::from_secs(10 * 60);

fn default_directory_generation_ttl() -> Duration {
    #[cfg(test)]
    {
        Duration::ZERO
    }
    #[cfg(not(test))]
    {
        DIRECTORY_GENERATION_TTL
    }
}

static TRAJECTORY_INDEX_CACHE_ACCESS_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_trajectory_index_cache_access_stamp() -> u64 {
    TRAJECTORY_INDEX_CACHE_ACCESS_COUNTER.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum TrajectoryIndexListingCaller {
    ChatApi,
    Sidebar,
    ChatPathLookup,
    StaleEntryCleanup,
    AllTrajectoriesMetadata,
    TaskTrajectoryApi,
    TaskPlannerIdAllocation,
    TaskAgentMonitor,
}

impl TrajectoryIndexListingCaller {
    const ALL: [Self; 8] = [
        Self::ChatApi,
        Self::Sidebar,
        Self::ChatPathLookup,
        Self::StaleEntryCleanup,
        Self::AllTrajectoriesMetadata,
        Self::TaskTrajectoryApi,
        Self::TaskPlannerIdAllocation,
        Self::TaskAgentMonitor,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatApi => "chat_api",
            Self::Sidebar => "sidebar",
            Self::ChatPathLookup => "chat_path_lookup",
            Self::StaleEntryCleanup => "stale_entry_cleanup",
            Self::AllTrajectoriesMetadata => "all_trajectories_metadata",
            Self::TaskTrajectoryApi => "task_trajectory_api",
            Self::TaskPlannerIdAllocation => "task_planner_id_allocation",
            Self::TaskAgentMonitor => "task_agent_monitor",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrajectoryIndexListingCounters {
    pub calls_by_caller: Vec<(&'static str, u64)>,
    pub cache_hits: u64,
    pub index_reads: u64,
    pub directory_scans: u64,
    pub generation_checks: u64,
    pub directory_evictions: u64,
    pub journal_appends: u64,
    pub checkpoint_writes: u64,
}

struct TrajectoryIndexListingCounterState {
    calls_by_caller: [AtomicU64; TrajectoryIndexListingCaller::ALL.len()],
    cache_hits: AtomicU64,
    index_reads: AtomicU64,
    directory_scans: AtomicU64,
    generation_checks: AtomicU64,
    directory_evictions: AtomicU64,
    journal_appends: AtomicU64,
    checkpoint_writes: AtomicU64,
}

impl TrajectoryIndexListingCounterState {
    fn new() -> Self {
        Self {
            calls_by_caller: std::array::from_fn(|_| AtomicU64::new(0)),
            cache_hits: AtomicU64::new(0),
            index_reads: AtomicU64::new(0),
            directory_scans: AtomicU64::new(0),
            generation_checks: AtomicU64::new(0),
            directory_evictions: AtomicU64::new(0),
            journal_appends: AtomicU64::new(0),
            checkpoint_writes: AtomicU64::new(0),
        }
    }

    fn record_listing_caller(&self, caller: TrajectoryIndexListingCaller) {
        self.calls_by_caller[caller as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn record_listing_cache_hit(&self) {
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    fn record_index_read(&self) {
        self.index_reads.fetch_add(1, Ordering::Relaxed);
    }

    fn record_directory_scan(&self) {
        self.directory_scans.fetch_add(1, Ordering::Relaxed);
    }

    fn record_generation_check(&self) {
        self.generation_checks.fetch_add(1, Ordering::Relaxed);
    }

    fn record_directory_eviction(&self) {
        self.directory_evictions.fetch_add(1, Ordering::Relaxed);
    }

    fn record_journal_append(&self) {
        self.journal_appends.fetch_add(1, Ordering::Relaxed);
    }

    fn record_checkpoint_write(&self) {
        self.checkpoint_writes.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> TrajectoryIndexListingCounters {
        TrajectoryIndexListingCounters {
            calls_by_caller: TrajectoryIndexListingCaller::ALL
                .iter()
                .map(|caller| {
                    (
                        caller.as_str(),
                        self.calls_by_caller[*caller as usize].load(Ordering::Relaxed),
                    )
                })
                .collect(),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            index_reads: self.index_reads.load(Ordering::Relaxed),
            directory_scans: self.directory_scans.load(Ordering::Relaxed),
            generation_checks: self.generation_checks.load(Ordering::Relaxed),
            directory_evictions: self.directory_evictions.load(Ordering::Relaxed),
            journal_appends: self.journal_appends.load(Ordering::Relaxed),
            checkpoint_writes: self.checkpoint_writes.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    fn reset(&self) {
        for counter in &self.calls_by_caller {
            counter.store(0, Ordering::Relaxed);
        }
        self.cache_hits.store(0, Ordering::Relaxed);
        self.index_reads.store(0, Ordering::Relaxed);
        self.directory_scans.store(0, Ordering::Relaxed);
        self.generation_checks.store(0, Ordering::Relaxed);
        self.directory_evictions.store(0, Ordering::Relaxed);
        self.journal_appends.store(0, Ordering::Relaxed);
        self.checkpoint_writes.store(0, Ordering::Relaxed);
    }
}

static TRAJECTORY_INDEX_LISTING_COUNTERS: std::sync::OnceLock<TrajectoryIndexListingCounterState> =
    std::sync::OnceLock::new();

#[derive(Clone)]
enum TrajectoryIndexListingCounterScope {
    Global,
    #[cfg(test)]
    Local(Arc<TrajectoryIndexListingCounterState>),
}

static GLOBAL_TRAJECTORY_INDEX_LISTING_COUNTER_SCOPE: TrajectoryIndexListingCounterScope =
    TrajectoryIndexListingCounterScope::Global;

fn listing_counters() -> &'static TrajectoryIndexListingCounterState {
    TRAJECTORY_INDEX_LISTING_COUNTERS.get_or_init(TrajectoryIndexListingCounterState::new)
}

impl TrajectoryIndexListingCounterScope {
    fn state(&self) -> &TrajectoryIndexListingCounterState {
        match self {
            Self::Global => listing_counters(),
            #[cfg(test)]
            Self::Local(counters) => counters,
        }
    }

    fn record_listing_caller(&self, caller: TrajectoryIndexListingCaller) {
        self.state().record_listing_caller(caller);
    }

    fn record_listing_cache_hit(&self) {
        self.state().record_listing_cache_hit();
    }

    fn record_index_read(&self) {
        self.state().record_index_read();
    }

    fn record_directory_scan(&self) {
        self.state().record_directory_scan();
    }

    fn record_generation_check(&self) {
        self.state().record_generation_check();
    }

    fn record_directory_eviction(&self) {
        self.state().record_directory_eviction();
    }

    fn record_journal_append(&self) {
        self.state().record_journal_append();
    }

    fn record_checkpoint_write(&self) {
        self.state().record_checkpoint_write();
    }

    #[cfg(test)]
    fn local() -> Self {
        Self::Local(Arc::new(TrajectoryIndexListingCounterState::new()))
    }

    #[cfg(test)]
    fn snapshot(&self) -> TrajectoryIndexListingCounters {
        self.state().snapshot()
    }

    #[cfg(test)]
    fn reset(&self) {
        self.state().reset();
    }
}

pub fn trajectory_index_listing_counters() -> TrajectoryIndexListingCounters {
    listing_counters().snapshot()
}

pub fn trajectory_index_coordinator_rollout_enabled() -> bool {
    trajectory_index_coordinator_rollout_enabled_for(
        std::env::var(TRAJECTORY_INDEX_COORDINATOR_ENV)
            .ok()
            .as_deref()
            .or_else(|| {
                crate::runtime_settings::current()
                    .trajectory_index_coordinator_enabled
                    .then_some("1")
            }),
    )
}

pub(crate) fn trajectory_index_coordinator_rollout_enabled_for(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim();
        value == "1"
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("yes")
            || value.eq_ignore_ascii_case("on")
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TrajectoryIndex {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub entries: Vec<TrajectoryIndexEntry>,
    #[serde(default)]
    pub skipped_files: Vec<TrajectoryIndexSkippedFile>,
    #[serde(default)]
    pub applied_seq: u64,
    // Read provenance is process-local: never recursively serialize old snapshots.
    #[serde(skip)]
    baseline: Option<Arc<TrajectoryIndex>>,
    #[serde(skip)]
    needs_compaction: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WorkReferenceState {
    Unresolved,
    SourceBound,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkReference {
    pub version: u32,
    pub state: WorkReferenceState,
    pub source_sha256: Option<[u8; 32]>,
    pub revision: u64,
}

// Extensions must never make the surrounding legacy index unreadable.
fn deserialize_work_reference<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<WorkReference>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.map(|value| {
        serde_json::from_value(value).unwrap_or(WorkReference {
            version: 0,
            state: WorkReferenceState::Unknown,
            source_sha256: None,
            revision: 0,
        })
    }))
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CompactWorkMetadata {
    pub records: [(); 0],
    pub provenance_complete: bool,
    pub source_revision: u64,
    pub measured_tokens: Option<u64>,
    #[serde(skip)]
    needs_compaction: bool,
}

fn inline_records_present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    struct Records;
    impl<'de> serde::de::Visitor<'de> for Records {
        type Value = bool;
        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an array of legacy records")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<bool, A::Error> {
            let mut present = false;
            while sequence.next_element::<serde::de::IgnoredAny>()?.is_some() {
                present = true;
            }
            Ok(present)
        }
    }
    deserializer.deserialize_seq(Records)
}

impl<'de> Deserialize<'de> for CompactWorkMetadata {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(deserialize_with = "inline_records_present")]
            records: bool,
            provenance_complete: bool,
            source_revision: u64,
            measured_tokens: Option<u64>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let needs_compaction = wire.provenance_complete || wire.records;
        Ok(Self {
            records: [],
            provenance_complete: false,
            source_revision: wire.source_revision,
            measured_tokens: wire.measured_tokens,
            needs_compaction,
        })
    }
}

impl TrajectoryIndexEntry {
    fn compact_work(&mut self) -> bool {
        if self.work.is_none() {
            self.work = Some(CompactWorkMetadata {
                records: [],
                provenance_complete: false,
                source_revision: 0,
                measured_tokens: None,
                needs_compaction: true,
            });
        }
        let migrated = self.work.as_ref().is_some_and(|w| w.needs_compaction);
        if migrated {
            self.work_ref = Some(WorkReference {
                version: 1,
                state: WorkReferenceState::Unresolved,
                source_sha256: None,
                revision: self.work.as_ref().map_or(0, |w| w.source_revision),
            });
        }
        migrated
    }
}

pub fn source_sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrajectoryIndexSkippedFile {
    pub file_name: String,
    pub file_len: u64,
    pub file_modified_unix_ms: i64,
}

fn recovery_projection_is_legacy(version: &u32) -> bool {
    *version == 0
}

fn recovery_projection_is_valid(error: &bool) -> bool {
    !*error
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrajectoryIndexEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_state: Option<RecoveryState>,
    #[serde(default, skip_serializing_if = "recovery_projection_is_legacy")]
    pub recovery_projection_version: u32,
    #[serde(default, skip_serializing_if = "recovery_projection_is_valid")]
    pub recovery_projection_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<CompactWorkMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "deserialize_work_reference")]
    pub work_ref: Option<WorkReference>,
    pub file_name: String,
    #[serde(default)]
    pub source: TrajectoryIndexSource,
    pub created_at: String,
    pub updated_at: String,
    pub title: String,
    pub model: String,
    pub mode: String,
    pub message_count: usize,
    /// Absent in an entry of an older engine, and in the journal until the entry is hydrated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unused: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<refact_chat_api::ChatAuthor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<refact_chat_api::ChatOwnerId>,
    #[serde(default)]
    pub is_title_generated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeMeta>,
    #[serde(default)]
    pub total_lines_added: i64,
    #[serde(default)]
    pub total_lines_removed: i64,
    #[serde(default)]
    pub tasks_total: i32,
    #[serde(default)]
    pub tasks_done: i32,
    #[serde(default)]
    pub tasks_failed: i32,
    #[serde(default)]
    pub total_prompt_tokens: u64,
    #[serde(default)]
    pub total_completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub total_cache_read_tokens: u64,
    #[serde(default)]
    pub total_cache_creation_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost_usd: Option<f64>,
    #[serde(default)]
    pub displayable_chat: bool,
    #[serde(default)]
    pub waiting_for_card_ids: Vec<String>,
    #[serde(default)]
    pub file_len: u64,
    #[serde(default)]
    pub file_modified_unix_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrajectoryIndexSource {
    Normal,
    Task {
        task_id: String,
        role: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        card_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        planner_chat_id: Option<String>,
    },
    Buddy,
}

impl Default for TrajectoryIndexSource {
    fn default() -> Self {
        Self::Normal
    }
}

impl From<&TrajectorySourceIdentity> for TrajectoryIndexSource {
    fn from(value: &TrajectorySourceIdentity) -> Self {
        match value {
            TrajectorySourceIdentity::Normal => Self::Normal,
            TrajectorySourceIdentity::Buddy => Self::Buddy,
            TrajectorySourceIdentity::Task {
                task_id,
                role,
                agent_id,
                card_id,
                planner_chat_id,
            } => Self::Task {
                task_id: task_id.clone(),
                role: role.clone(),
                agent_id: agent_id.clone(),
                card_id: card_id.clone(),
                planner_chat_id: planner_chat_id.clone(),
            },
        }
    }
}

impl From<&TrajectoryIndexSource> for TrajectorySourceIdentity {
    fn from(value: &TrajectoryIndexSource) -> Self {
        match value {
            TrajectoryIndexSource::Normal => Self::Normal,
            TrajectoryIndexSource::Buddy => Self::Buddy,
            TrajectoryIndexSource::Task {
                task_id,
                role,
                agent_id,
                card_id,
                planner_chat_id,
            } => Self::Task {
                task_id: task_id.clone(),
                role: role.clone(),
                agent_id: agent_id.clone(),
                card_id: card_id.clone(),
                planner_chat_id: planner_chat_id.clone(),
            },
        }
    }
}

fn default_schema_version() -> u32 {
    TRAJECTORY_INDEX_SCHEMA_VERSION
}

fn default_journal_schema_version() -> u32 {
    TRAJECTORY_INDEX_JOURNAL_SCHEMA_VERSION
}

pub fn trajectory_index_journal_path(dir: &Path) -> PathBuf {
    dir.join(TRAJECTORY_INDEX_JOURNAL_FILE)
}

static TRAJECTORY_INDEX_WRITER_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn trajectory_index_writer_id() -> &'static str {
    TRAJECTORY_INDEX_WRITER_ID.get_or_init(|| Uuid::new_v4().to_string())
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct TrajectoryIndexJournalPayload {
    seq: u64,
    writer_id: String,
    ts_ms: i64,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    upserts: Vec<TrajectoryIndexEntry>,
    #[serde(default)]
    removes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    skipped: Option<Vec<TrajectoryIndexSkippedFile>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct TrajectoryIndexJournalRecord {
    #[serde(default = "default_journal_schema_version")]
    schema: u32,
    #[serde(flatten)]
    payload: TrajectoryIndexJournalPayload,
    checksum: u32,
}

fn journal_payload_checksum(payload: &TrajectoryIndexJournalPayload) -> Result<u32, String> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|error| format!("Failed to serialize trajectory index journal batch: {error}"))?;
    Ok(crc32(&bytes))
}

fn encode_journal_record(mut payload: TrajectoryIndexJournalPayload) -> Result<Vec<u8>, String> {
    // Old readers checksum their reserialized typed payload, dropping unknown fields.
    // Keep journal entries byte-compatible; replay lazily resolves absent references.
    for entry in &mut payload.upserts {
        entry.work_ref = None;
        entry.recovery_state = None;
        entry.recovery_projection_version = 0;
        entry.recovery_projection_error = false;
        entry.unused = None;
    }
    let checksum = journal_payload_checksum(&payload)?;
    let record = TrajectoryIndexJournalRecord {
        schema: TRAJECTORY_INDEX_JOURNAL_SCHEMA_VERSION,
        payload,
        checksum,
    };
    let mut line = serde_json::to_vec(&record)
        .map_err(|error| format!("Failed to serialize trajectory index journal record: {error}"))?;
    line.push(b'\n');
    Ok(line)
}

struct JournalScan {
    records: Vec<TrajectoryIndexJournalPayload>,
    consumed: u64,
}

#[derive(Debug)]
struct IndexReadError {
    reason: perf_diagnostics::PerfComponent,
    message: String,
}

impl From<IndexReadError> for String {
    fn from(error: IndexReadError) -> Self {
        error.message
    }
}

fn scan_trajectory_index_journal(bytes: &[u8]) -> Result<JournalScan, String> {
    scan_trajectory_index_journal_typed(bytes).map_err(Into::into)
}

fn scan_trajectory_index_journal_typed(bytes: &[u8]) -> Result<JournalScan, IndexReadError> {
    let mut records = Vec::new();
    let mut consumed = 0u64;
    for chunk in bytes.split_inclusive(|byte| *byte == b'\n') {
        if !chunk.ends_with(b"\n") {
            break;
        }
        consumed += chunk.len() as u64;
        let line = chunk.strip_suffix(b"\n").unwrap_or(chunk);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(|byte| byte.is_ascii_whitespace()) {
            continue;
        }
        // Preserve old inline work until checksum validation, without parsing the line twice.
        #[derive(Serialize, Deserialize)]
        struct WirePayload {
            seq: u64,
            writer_id: String,
            ts_ms: i64,
            #[serde(default)]
            updated_at: String,
            #[serde(default)]
            upserts: Vec<serde_json::Value>,
            #[serde(default)]
            removes: Vec<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            skipped: Option<Vec<TrajectoryIndexSkippedFile>>,
        }
        #[derive(Deserialize)]
        struct WireRecord {
            #[serde(default = "default_journal_schema_version")]
            schema: u32,
            #[serde(flatten)]
            payload: WirePayload,
            checksum: u32,
        }
        let wire: WireRecord = serde_json::from_slice(line).map_err(|error| IndexReadError {
            reason: PerfComponent::IndexRecoveryJournalParse,
            message: format!("Corrupt trajectory index journal line: {error}"),
        })?;
        if wire.schema != TRAJECTORY_INDEX_JOURNAL_SCHEMA_VERSION {
            return Err(IndexReadError {
                reason: PerfComponent::IndexRecoveryUnsupportedSchema,
                message: format!(
                    "Unsupported trajectory index journal schema version {}",
                    wire.schema
                ),
            });
        }
        if crc32(
            &serde_json::to_vec(&wire.payload).map_err(|e| IndexReadError {
                reason: PerfComponent::IndexRecoveryJournalParse,
                message: e.to_string(),
            })?,
        ) != wire.checksum
        {
            return Err(IndexReadError {
                reason: PerfComponent::IndexRecoveryChecksum,
                message: "Trajectory index journal checksum mismatch".to_string(),
            });
        }
        let mut record = TrajectoryIndexJournalRecord {
            schema: wire.schema,
            checksum: wire.checksum,
            payload: TrajectoryIndexJournalPayload {
                seq: wire.payload.seq,
                writer_id: wire.payload.writer_id,
                ts_ms: wire.payload.ts_ms,
                updated_at: wire.payload.updated_at,
                upserts: wire
                    .payload
                    .upserts
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<Result<_, _>>()
                    .map_err(|e| IndexReadError {
                        reason: PerfComponent::IndexRecoveryJournalParse,
                        message: format!("Invalid journal entry: {e}"),
                    })?,
                removes: wire.payload.removes,
                skipped: wire.payload.skipped,
            },
        };
        for entry in &mut record.payload.upserts {
            entry.compact_work();
        }
        records.push(record.payload);
    }
    Ok(JournalScan {
        records,
        consumed,
    })
}

fn apply_journal_payload_to_index(
    index: &mut TrajectoryIndex,
    payload: &TrajectoryIndexJournalPayload,
) {
    if !payload.removes.is_empty() {
        let removed: HashSet<&str> = payload.removes.iter().map(String::as_str).collect();
        index
            .entries
            .retain(|entry| !removed.contains(entry.id.as_str()));
    }
    for entry in &payload.upserts {
        index.needs_compaction |= entry
            .work
            .as_ref()
            .is_some_and(|work| work.needs_compaction);
        index.entries.retain(|existing| existing.id != entry.id);
        index
            .skipped_files
            .retain(|skipped| skipped.file_name != entry.file_name);
        index.entries.push(entry.clone());
    }
    if let Some(skipped) = &payload.skipped {
        index.skipped_files = skipped.clone();
    }
    if !payload.updated_at.is_empty() {
        index.updated_at = payload.updated_at.clone();
    }
    index.applied_seq = payload.seq;
}

#[derive(Clone, Debug, Default)]
struct TrajectoryIndexJournalCursor {
    checkpoint: Option<FileGeneration>,
    journal_offset: u64,
    last_seq: u64,
}

struct PersistedTrajectoryIndex {
    index: TrajectoryIndex,
    cursor: TrajectoryIndexJournalCursor,
    checkpoint_present: bool,
}

fn read_trajectory_index_journal_tail_sync(path: &Path, offset: u64) -> Result<Vec<u8>, String> {
    use std::io::{Read, Seek};

    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "Failed to open trajectory index journal {:?}: {error}",
                path
            ));
        }
    };
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).map_err(|error| {
            format!(
                "Failed to seek trajectory index journal {:?}: {error}",
                path
            )
        })?;
    }
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).map_err(|error| {
        format!(
            "Failed to read trajectory index journal {:?}: {error}",
            path
        )
    })?;
    Ok(tail)
}

fn read_persisted_trajectory_index_sync(
    dir: &Path,
) -> Result<Option<PersistedTrajectoryIndex>, String> {
    if !dir.exists() {
        return Ok(None);
    }
    with_trajectory_index_file_lock(dir, INDEX_LOCK_TIMEOUT, INDEX_LOCK_RETRY, None, || {
        read_persisted_trajectory_index_locked_sync(dir)
    })
}

// Caller must hold .index.json.lock for the checkpoint + journal snapshot.
fn read_persisted_trajectory_index_locked_sync(
    dir: &Path,
) -> Result<Option<PersistedTrajectoryIndex>, String> {
    read_persisted_trajectory_index_locked_typed(dir).map_err(Into::into)
}

fn read_persisted_trajectory_index_locked_typed(
    dir: &Path,
) -> Result<Option<PersistedTrajectoryIndex>, IndexReadError> {
    let journal_path = trajectory_index_journal_path(dir);
    let checkpoint_stamp =
        regular_file_generation(&trajectory_index_path(dir)).map_err(|message| IndexReadError {
            reason: PerfComponent::IndexRecoveryCheckpointRead,
            message,
        })?;
    let checkpoint = read_trajectory_index_typed(dir)?;
    let journal_bytes =
        read_trajectory_index_journal_tail_sync(&journal_path, 0).map_err(|message| {
            IndexReadError {
                reason: PerfComponent::IndexRecoveryJournalRead,
                message,
            }
        })?;
    if checkpoint.is_none() && journal_bytes.is_empty() {
        return Ok(None);
    }
    let mut index = checkpoint.clone().unwrap_or_else(|| TrajectoryIndex {
        schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
        updated_at: Utc::now().to_rfc3339(),
        entries: Vec::new(),
        skipped_files: Vec::new(),
        applied_seq: 0,
        baseline: None,
        needs_compaction: false,
    });
    let scan = scan_trajectory_index_journal_typed(&journal_bytes)?;
    let watermark = index.applied_seq;
    let last_seq = replay_journal_records(&mut index, &scan.records, watermark);
    Ok(Some(PersistedTrajectoryIndex {
        index,
        cursor: TrajectoryIndexJournalCursor {
            checkpoint: checkpoint_stamp,
            journal_offset: scan.consumed,
            last_seq,
        },
        checkpoint_present: checkpoint.is_some(),
    }))
}

// Writers allocate sequences while holding .index.json.lock, so a valid journal
// is strictly increasing across writers. Skip against the running high-water
// mark: duplicate or regressing records must never roll back newer state. Use
// exactly the same rule for full replay, incremental replay, and checkpointing.
fn replay_journal_records(
    index: &mut TrajectoryIndex,
    records: &[TrajectoryIndexJournalPayload],
    watermark: u64,
) -> u64 {
    let mut last_seq = watermark;
    for payload in records {
        if payload.seq <= last_seq {
            continue;
        }
        apply_journal_payload_to_index(index, payload);
        last_seq = payload.seq;
    }
    index.applied_seq = last_seq;
    last_seq
}

static TRAJECTORY_INDEX_LOCKS: std::sync::OnceLock<AMutex<HashMap<String, Arc<AMutex<()>>>>> =
    std::sync::OnceLock::new();

#[derive(Clone)]
struct CachedLegacyTrajectoryIndex {
    index: TrajectoryIndex,
    generation: DirectoryGeneration,
    last_access: u64,
}

static LEGACY_TRAJECTORY_INDEX_CACHE: std::sync::OnceLock<
    AMutex<HashMap<PathBuf, CachedLegacyTrajectoryIndex>>,
> = std::sync::OnceLock::new();

fn legacy_trajectory_index_cache() -> &'static AMutex<HashMap<PathBuf, CachedLegacyTrajectoryIndex>>
{
    LEGACY_TRAJECTORY_INDEX_CACHE.get_or_init(|| AMutex::new(HashMap::new()))
}

async fn cache_legacy_trajectory_index(dir: &Path, index: TrajectoryIndex) {
    let generation = match directory_generation(dir, index_file_names(&index)).await {
        Ok(generation) if generation_describes_rows(&generation, &index) => generation,
        _ => {
            invalidate_legacy_trajectory_index_cache(dir).await;
            return;
        }
    };
    let mut cache = legacy_trajectory_index_cache().lock().await;
    let key = dir.to_path_buf();
    let last_access = next_trajectory_index_cache_access_stamp();
    if let Some(entry) = cache.get_mut(&key) {
        entry.index = index;
        entry.generation = generation;
        entry.last_access = last_access;
        return;
    }
    if !cache.contains_key(&key) && cache.len() >= MAX_CACHED_TRAJECTORY_DIRECTORIES {
        if let Some(stale) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.last_access)
            .map(|(path, _)| path.clone())
        {
            cache.remove(&stale);
        }
    }
    cache.insert(
        key,
        CachedLegacyTrajectoryIndex {
            index,
            generation,
            last_access,
        },
    );
}

async fn invalidate_legacy_trajectory_index_cache(dir: &Path) {
    legacy_trajectory_index_cache().lock().await.remove(dir);
}

fn get_trajectory_index_locks() -> &'static AMutex<HashMap<String, Arc<AMutex<()>>>> {
    TRAJECTORY_INDEX_LOCKS.get_or_init(|| AMutex::new(HashMap::new()))
}

async fn get_trajectory_index_lock(dir: &Path) -> Arc<AMutex<()>> {
    let key = dir.to_string_lossy().to_string();
    let mut locks = get_trajectory_index_locks().lock().await;
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(AMutex::new(())))
        .clone()
}

const INDEX_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const INDEX_LOCK_RETRY: Duration = Duration::from_millis(25);
const COORDINATOR_FLUSH_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone)]
enum TrajectoryIndexMutation {
    Upsert(TrajectoryIndexEntry),
    Remove(HashSet<String>),
    RecoveryProjection(Arc<RecoveryHydration>),
    Reconcile(Option<TrajectorySourceIdentity>),
}

#[derive(Clone)]
struct PendingTrajectoryIndexMutation {
    sequence: u64,
    mutation: TrajectoryIndexMutation,
}

fn entry_counts_as_displayable_chat(entry: &TrajectoryIndexEntry) -> bool {
    entry.displayable_chat && !matches!(entry.source, TrajectoryIndexSource::Buddy)
}

#[derive(Default)]
struct DirectoryEntryIds {
    displayable: HashMap<String, bool>,
    displayable_count: usize,
    // Only a full listing may answer "this directory renders nothing". An incremental
    // register from an upsert knows one id, never the whole directory.
    synced: bool,
    // Mirrors the owning state's generation_verified_at, which sits behind an async lock.
    verified_at: Option<Instant>,
}

// Cross-directory hints derived from the per-directory indexes the coordinator has loaded.
// Never authoritative: a hit is re-verified against a fresh listing, a miss falls back to the
// caller's own scan, so a stale hint can neither resolve a dead path nor hide a live one.
// `dirs_by_id` preserves the order in which each directory was first registered, which is
// coordinator-load order and not the caller's directory order.
#[derive(Default)]
struct TrajectoryIndexEntryLocations {
    dirs_by_id: HashMap<String, Vec<PathBuf>>,
    ids_by_dir: HashMap<PathBuf, DirectoryEntryIds>,
    canonical_by_raw: HashMap<PathBuf, PathBuf>,
}

impl TrajectoryIndexEntryLocations {
    fn register(&mut self, dir: &Path, id: &str, displayable: bool) {
        let ids = self.ids_by_dir.entry(dir.to_path_buf()).or_default();
        match ids.displayable.insert(id.to_string(), displayable) {
            Some(previous) => {
                ids.displayable_count = ids
                    .displayable_count
                    .saturating_sub(usize::from(previous))
                    .saturating_add(usize::from(displayable));
            }
            None => {
                ids.displayable_count += usize::from(displayable);
                let dirs = self.dirs_by_id.entry(id.to_string()).or_default();
                if !dirs.iter().any(|known| known == dir) {
                    dirs.push(dir.to_path_buf());
                }
            }
        }
    }

    fn unregister(&mut self, dir: &Path, id: &str) {
        if let Some(ids) = self.ids_by_dir.get_mut(dir) {
            if let Some(displayable) = ids.displayable.remove(id) {
                ids.displayable_count = ids
                    .displayable_count
                    .saturating_sub(usize::from(displayable));
            }
        }
        if let Some(dirs) = self.dirs_by_id.get_mut(id) {
            dirs.retain(|known| known != dir);
            if dirs.is_empty() {
                self.dirs_by_id.remove(id);
            }
        }
    }

    fn sync_directory(&mut self, dir: &Path, entries: &[TrajectoryIndexEntry]) {
        let unchanged = self.ids_by_dir.get(dir).is_some_and(|ids| {
            ids.displayable.len() == entries.len()
                && entries.iter().all(|entry| {
                    ids.displayable.get(&entry.id) == Some(&entry_counts_as_displayable_chat(entry))
                })
        });
        if unchanged {
            self.mark_synced(dir);
            return;
        }
        let current: HashSet<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        let stale: Vec<String> = self
            .ids_by_dir
            .get(dir)
            .map(|ids| {
                ids.displayable
                    .keys()
                    .filter(|id| !current.contains(id.as_str()))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        for id in stale {
            self.unregister(dir, &id);
        }
        self.ids_by_dir.entry(dir.to_path_buf()).or_default();
        for entry in entries {
            self.register(dir, &entry.id, entry_counts_as_displayable_chat(entry));
        }
        self.mark_synced(dir);
    }

    fn mark_synced(&mut self, dir: &Path) {
        if let Some(ids) = self.ids_by_dir.get_mut(dir) {
            ids.synced = true;
        }
    }

    fn set_verified_at(&mut self, dir: &Path, verified_at: Option<Instant>) {
        if let Some(ids) = self.ids_by_dir.get_mut(dir) {
            ids.verified_at = verified_at;
        }
    }

    fn forget_directory(&mut self, dir: &Path) {
        let Some(ids) = self.ids_by_dir.remove(dir) else {
            return;
        };
        for id in ids.displayable.keys() {
            if let Some(dirs) = self.dirs_by_id.get_mut(id) {
                dirs.retain(|known| known != dir);
                if dirs.is_empty() {
                    self.dirs_by_id.remove(id);
                }
            }
        }
    }

    fn dirs_for_id(&self, id: &str) -> Vec<PathBuf> {
        self.dirs_by_id.get(id).cloned().unwrap_or_default()
    }

    fn directory_is_synced(&self, dir: &Path) -> bool {
        self.ids_by_dir.get(dir).is_some_and(|ids| ids.synced)
    }

    fn directory_has_displayable_entries(
        &self,
        dir: &Path,
        now: Instant,
        ttl: Duration,
    ) -> Option<bool> {
        let ids = self.ids_by_dir.get(dir)?;
        if !ids.synced {
            return None;
        }
        let verified = !ttl.is_zero()
            && ids
                .verified_at
                .is_some_and(|verified_at| now.duration_since(verified_at) < ttl);
        verified.then(|| ids.displayable_count > 0)
    }
}

#[derive(Default)]
struct TrajectoryIndexDirectoryState {
    key: PathBuf,
    index: Option<Arc<TrajectoryIndex>>,
    entries: Option<Arc<Vec<TrajectoryIndexEntry>>>,
    work_validation: Option<(usize, Option<usize>)>,
    work_serialized_size: Option<usize>,
    #[cfg(test)]
    work_validation_count: usize,
    generation: Option<DirectoryGeneration>,
    generation_verified_at: Option<Instant>,
    loaded: bool,
    load: Option<SharedIndexLoad>,
    load_generation: u64,
    recovery_hydration: Option<SharedRecoveryHydration>,
    recovery_hydration_generation: u64,
    recovery_checkpoint_required: bool,
    recovery_flush_required: bool,
    last_access: u64,
    next_sequence: u64,
    pending: Vec<PendingTrajectoryIndexMutation>,
    journal_cursor: Option<TrajectoryIndexJournalCursor>,
    journal_started_at: Option<Instant>,
    persisted: Option<TrajectoryIndex>,
}

impl TrajectoryIndexDirectoryState {
    fn generation_is_within_ttl(&self, now: Instant, ttl: Duration) -> bool {
        !ttl.is_zero()
            && self
                .generation_verified_at
                .is_some_and(|verified_at| now.duration_since(verified_at) < ttl)
    }

    fn set_index(&mut self, index: Arc<TrajectoryIndex>) {
        self.index = Some(index);
        self.entries = None;
        self.work_validation = None;
        self.work_serialized_size = None;
    }

    fn index_mut(&mut self) -> Option<&mut TrajectoryIndex> {
        self.entries = None;
        self.work_validation = None;
        self.work_serialized_size = None;
        self.index.as_mut().map(Arc::make_mut)
    }

    fn apply_mutation(&mut self, mutation: &TrajectoryIndexMutation) -> Result<(), String> {
        let remaining = self.work_serialized_size.and_then(|size| {
            let index = self.index.as_ref()?;
            let mut removed = index_size_envelope(index)?;
            for entry in &index.entries {
                let remove = match mutation {
                    TrajectoryIndexMutation::Upsert(new) => entry.id == new.id,
                    TrajectoryIndexMutation::Remove(ids) => ids.contains(&entry.id),
                    TrajectoryIndexMutation::RecoveryProjection(_)
                    | TrajectoryIndexMutation::Reconcile(_) => return None,
                };
                if remove {
                    removed = removed.checked_add(exact_index_value_size(entry)?)?;
                }
            }
            if let TrajectoryIndexMutation::Upsert(new) = mutation {
                for skipped in &index.skipped_files {
                    if skipped.file_name == new.file_name {
                        removed = removed.checked_add(exact_index_value_size(skipped)?)?;
                    }
                }
            }
            size.checked_sub(removed)
        });
        if let Some(index) = self.index_mut() {
            apply_mutation_to_index(index, mutation)?;
        }
        self.work_serialized_size = remaining.and_then(|size| {
            let index = self.index.as_ref()?;
            let added = match mutation {
                TrajectoryIndexMutation::Upsert(entry) => exact_index_value_size(entry)?,
                TrajectoryIndexMutation::Remove(_) => 0,
                TrajectoryIndexMutation::RecoveryProjection(_)
                | TrajectoryIndexMutation::Reconcile(_) => return None,
            };
            size.checked_add(index_size_envelope(index)?)?
                .checked_add(added)
        });
        Ok(())
    }

    fn publish_flushed_index(&mut self, index: Arc<TrajectoryIndex>) {
        let size = self.work_serialized_size.and_then(|size| {
            let previous = self.index.as_ref()?;
            if previous.entries != index.entries || previous.skipped_files != index.skipped_files {
                return None;
            }
            if previous
                .entries
                .iter()
                .zip(&index.entries)
                .any(|(old, new)| {
                    old.total_cost_usd.map(f64::to_bits) != new.total_cost_usd.map(f64::to_bits)
                        || old
                            .worktree
                            .as_ref()
                            .zip(new.worktree.as_ref())
                            .is_some_and(|(old, new)| {
                                old.root.as_os_str() != new.root.as_os_str()
                                    || old.source_workspace_root.as_os_str()
                                        != new.source_workspace_root.as_os_str()
                                    || old.repo_root.as_os_str() != new.repo_root.as_os_str()
                            })
                })
            {
                return None;
            }
            size.checked_sub(index_size_envelope(previous)?)?
                .checked_add(index_size_envelope(&index)?)
        });
        self.set_index(index);
        self.work_serialized_size = size;
    }
}

fn exact_index_value_size(value: &impl Serialize) -> Option<usize> {
    crate::coordination::bounds::exact_serialized_size(value).ok()
}

fn index_size_envelope(index: &TrajectoryIndex) -> Option<usize> {
    exact_index_value_size(&(index.schema_version, &index.updated_at, index.applied_seq))?
        .checked_add(index.entries.len().saturating_sub(1))?
        .checked_add(index.skipped_files.len().saturating_sub(1))
}

#[derive(Clone)]
pub struct TrajectoryIndexCoordinator {
    directories: Arc<AMutex<HashMap<PathBuf, Arc<AMutex<TrajectoryIndexDirectoryState>>>>>,
    entry_locations: Arc<StdMutex<TrajectoryIndexEntryLocations>>,
    lock_timeout: Duration,
    lock_retry: Duration,
    generation_ttl: Duration,
    listing_counter_scope: TrajectoryIndexListingCounterScope,
}

type SharedIndexLoad = Shared<BoxFuture<'static, Result<Arc<CoordinatorLoadResult>, String>>>;
type RecoveryHydration = Vec<(TrajectoryIndexEntry, Option<TrajectoryIndexEntry>)>;
type SharedRecoveryHydration = Shared<BoxFuture<'static, Result<Arc<RecoveryHydration>, String>>>;

impl Default for TrajectoryIndexCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

fn coordinator_span(component: PerfComponent, dir: &Path) -> Option<perf_diagnostics::PerfSpan> {
    if !perf_diagnostics::is_enabled() {
        return None;
    }
    let index_path = trajectory_index_path(dir);
    Some(perf_diagnostics::span(component, None, Some(&index_path)))
}

fn finish_coordinator_span(
    span: Option<perf_diagnostics::PerfSpan>,
    outcome: PerfOutcome,
    item_count: Option<u64>,
) {
    if let Some(span) = span {
        span.finish(outcome, None, item_count, None, None);
    }
}

fn record_coordinator_event(component: PerfComponent) {
    debug_assert!(
        component.is_counter_only(),
        "{component:?} carries real work and must be recorded as a timed span"
    );
    if !perf_diagnostics::is_enabled() {
        return;
    }
    perf_diagnostics::record(
        component,
        None,
        PerfOutcome::Success,
        0,
        None,
        Some(1),
        None,
    );
}

impl TrajectoryIndexCoordinator {
    pub fn new() -> Self {
        Self {
            directories: Arc::new(AMutex::new(HashMap::new())),
            entry_locations: Arc::new(StdMutex::new(TrajectoryIndexEntryLocations::default())),
            lock_timeout: INDEX_LOCK_TIMEOUT,
            lock_retry: INDEX_LOCK_RETRY,
            generation_ttl: default_directory_generation_ttl(),
            listing_counter_scope: TrajectoryIndexListingCounterScope::Global,
        }
    }

    #[cfg(test)]
    fn with_timing(lock_timeout: Duration, lock_retry: Duration) -> Self {
        Self {
            lock_timeout,
            lock_retry,
            ..Self::new()
        }
    }

    #[cfg(test)]
    fn with_listing_counter_scope(
        listing_counter_scope: TrajectoryIndexListingCounterScope,
    ) -> Self {
        Self {
            listing_counter_scope,
            ..Self::new()
        }
    }

    #[cfg(test)]
    fn with_generation_ttl(mut self, generation_ttl: Duration) -> Self {
        self.generation_ttl = generation_ttl;
        self
    }

    #[cfg(test)]
    pub(crate) fn new_with_local_listing_counters() -> Self {
        Self::with_listing_counter_scope(TrajectoryIndexListingCounterScope::local())
    }

    #[cfg(test)]
    pub(crate) fn listing_counters_for_test(&self) -> TrajectoryIndexListingCounters {
        self.listing_counter_scope.snapshot()
    }

    pub(super) fn record_listing_caller(&self, caller: TrajectoryIndexListingCaller) {
        self.listing_counter_scope.record_listing_caller(caller);
    }

    async fn directory_state(
        &self,
        dir: &Path,
    ) -> Result<Arc<AMutex<TrajectoryIndexDirectoryState>>, String> {
        let key = crate::files_correction::canonicalize_normalized_path(dir.to_path_buf());
        let mut directories = self.directories.lock().await;
        if let Some(state) = directories.get(&key) {
            if let Ok(mut state_guard) = state.try_lock() {
                state_guard.last_access = next_trajectory_index_cache_access_stamp();
            }
            return Ok(state.clone());
        }
        if directories.len() >= MAX_CACHED_TRAJECTORY_DIRECTORIES {
            let stale = directories
                .iter()
                .filter_map(|(path, state)| {
                    if Arc::strong_count(state) != 1 {
                        return None;
                    }
                    let state = state.try_lock().ok()?;
                    (state.pending.is_empty()
                        && !state.recovery_checkpoint_required
                        && state
                            .load
                            .as_ref()
                            .is_none_or(|load| load.clone().now_or_never().is_some())
                        && state
                            .recovery_hydration
                            .as_ref()
                            .is_none_or(|load| load.clone().now_or_never().is_some()))
                    .then_some((path.clone(), state.last_access))
                })
                .min_by_key(|(_, last_access)| *last_access)
                .map(|(path, _)| path);
            let Some(stale) = stale else {
                return Err(
                    "Trajectory index directory cache is full with pending writes".to_string(),
                );
            };
            directories.remove(&stale);
            self.entry_locations_mut().forget_directory(&stale);
            self.listing_counter_scope.record_directory_eviction();
        }
        let state = Arc::new(AMutex::new(TrajectoryIndexDirectoryState {
            key: key.clone(),
            last_access: next_trajectory_index_cache_access_stamp(),
            ..Default::default()
        }));
        directories.insert(key, state.clone());
        Ok(state)
    }

    fn entry_locations_mut(&self) -> std::sync::MutexGuard<'_, TrajectoryIndexEntryLocations> {
        self.entry_locations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sync_entry_locations(&self, key: &Path, entries: &[TrajectoryIndexEntry]) {
        self.entry_locations_mut().sync_directory(key, entries);
    }

    fn sync_generation_verified_at(&self, state: &TrajectoryIndexDirectoryState) {
        self.entry_locations_mut()
            .set_verified_at(&state.key, state.generation_verified_at);
    }

    fn canonical_directory_key(&self, dir: &Path) -> PathBuf {
        if let Some(key) = self.entry_locations_mut().canonical_by_raw.get(dir) {
            return key.clone();
        }
        let key = crate::files_correction::canonicalize_normalized_path(dir.to_path_buf());
        let mut locations = self.entry_locations_mut();
        if locations.canonical_by_raw.len() >= MAX_CACHED_TRAJECTORY_DIRECTORIES {
            locations.canonical_by_raw.clear();
        }
        locations
            .canonical_by_raw
            .insert(dir.to_path_buf(), key.clone());
        key
    }

    /// Directories the coordinator has fully listed, re-verified against disk within the
    /// generation TTL, and that hold no chat the sidebar would render. `None` means "unknown"
    /// (never listed, only touched by an upsert, evicted, or verified too long ago), so the
    /// caller must still list. A directory is never skipped on the strength of a hint that a
    /// single upsert produced, and a skip is only ever as stale as the listing cache itself.
    pub fn directory_has_displayable_entries(&self, dir: &Path) -> Option<bool> {
        let key = self.canonical_directory_key(dir);
        self.entry_locations_mut()
            .directory_has_displayable_entries(&key, Instant::now(), self.generation_ttl)
    }

    /// Directories the id-map believes hold `chat_id`, in the order each directory was first
    /// registered with this coordinator, without listing anything.
    pub fn entry_dirs_for_id(&self, chat_id: &str) -> Vec<PathBuf> {
        self.entry_locations_mut().dirs_for_id(chat_id)
    }

    /// The subset of `dirs` whose id map cannot answer for the whole directory, i.e. the ones the
    /// coordinator has never fully listed (or has since evicted). For every other directory
    /// `find_entries_by_id` already consulted a complete id map, so a miss there is an answer and
    /// re-listing the directory could only repeat it.
    ///
    /// Deliberately keyed on `synced` alone and not on the generation TTL that
    /// `directory_has_displayable_entries` also demands. Skipping a listing here cannot hide a
    /// chat: callers still stat `<dir>/<chat_id>.json` in every directory, which is what actually
    /// resolves a file that appeared after the last listing. Skipping a listing *there* would
    /// stop the sidebar rendering that chat at all, hence the stricter rule. T-13's invariant is
    /// unchanged either way: a directory that was never listed never answers for itself.
    pub fn unsynced_directories(&self, dirs: &[PathBuf]) -> Vec<PathBuf> {
        dirs.iter()
            .filter(|dir| {
                let key = self.canonical_directory_key(dir);
                !self.entry_locations_mut().directory_is_synced(&key)
            })
            .cloned()
            .collect()
    }

    /// Resolves one chat id straight to its directories instead of sweeping every known
    /// trajectory directory. Each hint costs one listing call, and every hit is re-checked
    /// against that directory's freshly validated entries.
    ///
    /// Hits come back in coordinator-load order: the order in which each directory was first
    /// registered by any listing, reconcile, or upsert from any caller. That is not
    /// `list_trajectory_dirs` order. An id that lives in exactly one directory resolves
    /// identically either way; an id duplicated across directories can resolve to a different,
    /// still valid, file than a full scan would have returned first.
    pub async fn find_entries_by_id(
        &self,
        chat_id: &str,
        caller: TrajectoryIndexListingCaller,
    ) -> Vec<(PathBuf, TrajectoryIndexEntry)> {
        let dirs = self.entry_dirs_for_id(chat_id);
        let mut found = Vec::with_capacity(dirs.len());
        for dir in dirs {
            self.record_listing_caller(caller);
            let entries = match self.list_metadata_entries_shared(&dir, None).await {
                Ok(entries) => entries,
                Err(error) => {
                    tracing::warn!("Failed to read trajectory index {:?}: {}", dir, error);
                    continue;
                }
            };
            if let Some(entry) = entries.iter().find(|entry| entry.id == chat_id) {
                found.push((dir, entry.clone()));
            }
        }
        found
    }

    #[cfg(test)]
    pub async fn find_entry_by_id(
        &self,
        chat_id: &str,
        caller: TrajectoryIndexListingCaller,
    ) -> Option<(PathBuf, TrajectoryIndexEntry)> {
        self.find_entries_by_id(chat_id, caller)
            .await
            .into_iter()
            .next()
    }

    async fn ensure_loaded(
        &self,
        dir: &Path,
        source_hint: Option<TrajectorySourceIdentity>,
    ) -> Result<Arc<AMutex<TrajectoryIndexDirectoryState>>, String> {
        let state = self.directory_state(dir).await?;
        let (load, generation) = {
            let mut guard = state.lock().await;
            if guard.loaded {
                drop(guard);
                return Ok(state);
            }
            if guard.load.is_none() {
                let load_span =
                    coordinator_span(PerfComponent::TrajectoryIndexCoordinatorLoad, dir);
                let index_read_span = coordinator_span(PerfComponent::TrajectoryIndexRead, dir);
                let lock_wait_span = coordinator_span(PerfComponent::TrajectoryIndexLockWait, dir);
                let listing_counter_scope = self.listing_counter_scope.clone();
                let dir = dir.to_path_buf();
                let task = tokio::task::spawn_blocking(move || {
                    let result = load_trajectory_index_for_coordinator_sync(
                        &dir,
                        source_hint,
                        index_read_span,
                        lock_wait_span,
                        &listing_counter_scope,
                    );
                    let item_count = result
                        .as_ref()
                        .ok()
                        .map(|loaded| loaded.index.entries.len() as u64);
                    finish_coordinator_span(
                        load_span,
                        if result.is_ok() {
                            PerfOutcome::Success
                        } else {
                            PerfOutcome::Failure
                        },
                        item_count,
                    );
                    result.map(Arc::new)
                });
                guard.load = Some(
                    async move {
                        task.await.map_err(|error| {
                            format!("Trajectory index coordinator load task failed: {error}")
                        })?
                    }
                    .boxed()
                    .shared(),
                );
                guard.load_generation = guard.load_generation.wrapping_add(1);
            }
            (guard.load.as_ref().unwrap().clone(), guard.load_generation)
        };
        let loaded = load.await;

        let mut state_guard = state.lock().await;
        if state_guard.load_generation == generation {
            state_guard.load = None;
        }
        let loaded = loaded?;
        if !state_guard.loaded {
            let mut index = loaded.index.clone();
            state_guard.persisted = Some(index.clone());
            for pending in &state_guard.pending {
                if !matches!(pending.mutation, TrajectoryIndexMutation::Reconcile(_)) {
                    apply_mutation_to_index(&mut index, &pending.mutation)?;
                }
            }
            let index = Arc::new(index);
            self.sync_entry_locations(&state_guard.key, &index.entries);
            // A file edited while no coordinator had the index loaded leaves it unverified.
            let current = generation_describes_rows(&loaded.generation, &index);
            state_guard.set_index(index);
            if current {
                state_guard.generation = Some(loaded.generation.clone());
                state_guard.generation_verified_at = Some(loaded.verified_at);
            } else {
                state_guard.generation = None;
                state_guard.generation_verified_at = None;
            }
            self.sync_generation_verified_at(&state_guard);
            state_guard.loaded = true;
            state_guard.journal_cursor = Some(loaded.cursor.clone());
            if loaded.needs_flush {
                push_pending_mutation(
                    &mut state_guard,
                    TrajectoryIndexMutation::Reconcile(loaded.source_hint.clone()),
                );
                state_guard.recovery_flush_required = true;
            }
        }
        drop(state_guard);
        Ok(state)
    }

    pub async fn snapshot(
        &self,
        dir: &Path,
        source_hint: Option<TrajectorySourceIdentity>,
    ) -> Result<TrajectoryIndex, String> {
        let state = self.ensure_loaded(dir, source_hint).await?;
        let index = state.lock().await.index.clone();
        index
            .map(|index| (*index).clone())
            .ok_or_else(|| "Trajectory index coordinator did not load an index".to_string())
    }

    pub async fn work_snapshot(&self, dir: &Path) -> Result<Arc<TrajectoryIndex>, String> {
        let settings = crate::file_activity::settings();
        self.work_snapshot_with_limits(
            dir,
            settings.max_work_history_rows,
            settings.max_work_history_bytes,
        )
        .await
    }

    async fn work_snapshot_with_limits(
        &self,
        dir: &Path,
        max_rows: usize,
        max_bytes: usize,
    ) -> Result<Arc<TrajectoryIndex>, String> {
        let state = self.ensure_loaded(dir, None).await?;
        let mut guard = state.lock().await;
        let index = guard
            .index
            .as_ref()
            .ok_or_else(|| "Work index unavailable".to_string())?;
        let size = match guard.work_validation {
            Some((cap, size)) if cap == max_bytes => size,
            _ => {
                let size = match guard.work_serialized_size {
                    Some(size) => (size <= max_bytes).then_some(size),
                    None => {
                        let size = crate::coordination::bounds::serialized_size(index, max_bytes);
                        #[cfg(test)]
                        {
                            guard.work_validation_count += 1;
                        }
                        size
                    }
                };
                if let Some(size) = size {
                    guard.work_serialized_size = Some(size);
                }
                guard.work_validation = Some((max_bytes, size));
                size
            }
        };
        size.ok_or_else(|| "Work history exceeds configured projection limits".to_string())?;
        let index = guard
            .index
            .clone()
            .ok_or_else(|| "Work index unavailable".to_string())?;
        drop(guard);
        if index.entries.len() > max_rows
            && index
                .entries
                .iter()
                .filter(|entry| entry.displayable_chat)
                .nth(max_rows)
                .is_some()
        {
            return Err("Work history exceeds configured projection limits".into());
        }
        Ok(index)
    }

    pub async fn upsert(&self, dir: &Path, entry: TrajectoryIndexEntry) -> Result<(), String> {
        self.upsert_if(dir, entry, || true).await.map(|_| ())
    }

    async fn upsert_if(
        &self,
        dir: &Path,
        entry: TrajectoryIndexEntry,
        current: impl FnOnce() -> bool + Send,
    ) -> Result<bool, String> {
        validate_trajectory_index_entry(&entry)?;
        let state = self.directory_state(dir).await?;
        let mut state_guard = state.lock().await;
        if !current() {
            return Ok(false);
        }
        state_guard.apply_mutation(&TrajectoryIndexMutation::Upsert(entry.clone()))?;
        refresh_generation_for_entry(&mut state_guard, dir, &entry);
        self.entry_locations_mut().register(
            &state_guard.key,
            &entry.id,
            entry_counts_as_displayable_chat(&entry),
        );
        self.sync_generation_verified_at(&state_guard);
        crate::coordination::catalog_cache::publish_session(&entry.id);
        push_pending_mutation(&mut state_guard, TrajectoryIndexMutation::Upsert(entry));
        Ok(true)
    }

    pub async fn remove(&self, dir: &Path, chat_ids: HashSet<String>) -> Result<(), String> {
        if chat_ids.is_empty() {
            return Ok(());
        }
        let state = self.directory_state(dir).await?;
        let mut state_guard = state.lock().await;
        state_guard.apply_mutation(&TrajectoryIndexMutation::Remove(chat_ids.clone()))?;
        crate::coordination::catalog_cache::invalidate_sources();
        state_guard.generation = None;
        state_guard.generation_verified_at = None;
        {
            let mut locations = self.entry_locations_mut();
            for chat_id in &chat_ids {
                locations.unregister(&state_guard.key, chat_id);
            }
            locations.set_verified_at(&state_guard.key, None);
        }
        push_pending_mutation(&mut state_guard, TrajectoryIndexMutation::Remove(chat_ids));
        Ok(())
    }

    pub async fn reconcile(
        &self,
        dir: &Path,
        source_hint: Option<TrajectorySourceIdentity>,
    ) -> Result<TrajectoryIndex, String> {
        let state = self.ensure_loaded(dir, source_hint.clone()).await?;
        let index = state.lock().await.index.clone();
        let index = index
            .map(|index| (*index).clone())
            .ok_or_else(|| "Trajectory index coordinator did not load an index".to_string())?;
        let reconcile_span =
            coordinator_span(PerfComponent::TrajectoryIndexCoordinatorReconcile, dir);
        let dir = dir.to_path_buf();
        let reconcile_dir = dir.clone();
        let source_hint_for_reconcile = source_hint.clone();
        let listing_counter_scope = self.listing_counter_scope.clone();
        let reconciled = tokio::task::spawn_blocking(move || {
            let result = reconcile_trajectory_index_sync(
                &reconcile_dir,
                index,
                source_hint_for_reconcile,
                &listing_counter_scope,
            );
            let item_count = result
                .as_ref()
                .ok()
                .map(|(index, _)| index.entries.len() as u64);
            finish_coordinator_span(
                reconcile_span,
                if result.is_ok() {
                    PerfOutcome::Success
                } else {
                    PerfOutcome::Failure
                },
                item_count,
            );
            result
        })
        .await
        .map_err(|error| {
            format!("Trajectory index coordinator reconcile task failed: {error}")
        })??;

        let mut state_guard = state.lock().await;
        let mut index = reconciled.0;
        for pending in &state_guard.pending {
            if !matches!(pending.mutation, TrajectoryIndexMutation::Reconcile(_)) {
                apply_mutation_to_index(&mut index, &pending.mutation)?;
            }
        }
        let index = Arc::new(index);
        self.sync_entry_locations(&state_guard.key, &index.entries);
        state_guard.set_index(index.clone());
        if reconciled.1 {
            crate::coordination::catalog_cache::invalidate_sources();
            push_pending_mutation(
                &mut state_guard,
                TrajectoryIndexMutation::Reconcile(source_hint),
            );
        }
        drop(state_guard);
        let generation = directory_generation(dir.as_path(), index_file_names(&index)).await?;
        let mut state_guard = state.lock().await;
        // A file edited after the reconcile read it leaves the cache unverified.
        if state_guard
            .index
            .as_deref()
            .is_some_and(|current| generation_describes_rows(&generation, current))
        {
            state_guard.generation = Some(generation);
            state_guard.generation_verified_at = Some(Instant::now());
        } else {
            state_guard.generation = None;
            state_guard.generation_verified_at = None;
        }
        self.sync_generation_verified_at(&state_guard);
        drop(state_guard);
        Ok((*index).clone())
    }

    #[cfg(test)]
    pub async fn list_entries(
        &self,
        dir: &Path,
        source_hint: Option<TrajectorySourceIdentity>,
    ) -> Result<Vec<TrajectoryIndexEntry>, String> {
        let entries = self.list_entries_shared(dir, source_hint).await?;
        Ok(Arc::try_unwrap(entries).unwrap_or_else(|entries| (*entries).clone()))
    }

    pub async fn list_entries_shared(
        &self,
        dir: &Path,
        source_hint: Option<TrajectorySourceIdentity>,
    ) -> Result<Arc<Vec<TrajectoryIndexEntry>>, String> {
        let entries = self.list_metadata_entries_shared(dir, source_hint).await?;
        let state = self.directory_state(dir).await?;
        if entries
            .iter()
            .all(|entry| entry.recovery_projection_version == RECOVERY_PROJECTION_VERSION)
        {
            let needs_checkpoint = state.lock().await.recovery_checkpoint_required;
            if needs_checkpoint {
                self.checkpoint_directory(dir).await?;
                let current = shared_entries(&state).await?;
                if current
                    .iter()
                    .any(|entry| entry.recovery_projection_version != RECOVERY_PROJECTION_VERSION)
                {
                    return Err(
                        "Trajectory recovery metadata changed while loading; retry required".into(),
                    );
                }
                return Ok(current);
            }
            return Ok(entries);
        }
        let (hydration, generation) = {
            let mut guard = state.lock().await;
            if guard.recovery_hydration.is_none() {
                let entries = entries.clone();
                let dir = dir.to_path_buf();
                let task = tokio::task::spawn_blocking(move || {
                    #[cfg(test)]
                    wait_for_index_test_io(&dir, "projection");
                    entries
                        .iter()
                        .filter(|entry| {
                            entry.recovery_projection_version != RECOVERY_PROJECTION_VERSION
                        })
                        .filter_map(|entry| {
                            if let Some(hydrated) =
                                hydrate_unchanged_recovery_projection(&dir, entry)
                            {
                                return Some((entry.clone(), Some(hydrated)));
                            }
                            let Some(path) = recovery_projection_path(&dir, entry) else {
                                return Some((entry.clone(), None));
                            };
                            match read_and_index_single_trajectory_sync(
                                &dir,
                                &path,
                                Some(TrajectorySourceIdentity::from(&entry.source)),
                            ) {
                                SingleTrajectoryIndexResult::Indexed(hydrated) => {
                                    Some((entry.clone(), Some(hydrated)))
                                }
                                SingleTrajectoryIndexResult::Skipped => Some((entry.clone(), None)),
                                SingleTrajectoryIndexResult::TransientFailure => None,
                            }
                        })
                        .collect::<RecoveryHydration>()
                });
                guard.recovery_hydration = Some(
                    async move {
                        task.await.map(Arc::new).map_err(|error| {
                            format!("Trajectory recovery projection task failed: {error}")
                        })
                    }
                    .boxed()
                    .shared(),
                );
                guard.recovery_hydration_generation =
                    guard.recovery_hydration_generation.wrapping_add(1);
            }
            (
                guard.recovery_hydration.as_ref().unwrap().clone(),
                guard.recovery_hydration_generation,
            )
        };
        let hydrated = hydration.await;
        let hydrated = match hydrated {
            Ok(hydrated) => hydrated,
            Err(error) => {
                let mut guard = state.lock().await;
                if guard.recovery_hydration_generation == generation {
                    guard.recovery_hydration = None;
                }
                return Err(error);
            }
        };
        let mut fresh = HashMap::new();
        for (original, entry) in hydrated.iter() {
            let current = match entry {
                Some(entry) => trajectory_index_entry_is_fresh(dir, entry).await,
                None => {
                    recovery_projection_path(dir, original).is_none()
                        || trajectory_index_entry_is_fresh(dir, original).await
                }
            };
            if current {
                fresh.insert(original.id.as_str(), (original, entry));
            }
        }
        {
            let mut guard = state.lock().await;
            let updates: RecoveryHydration = fresh
                .into_values()
                .map(|(original, entry)| (original.clone(), entry.clone()))
                .collect();
            if !updates.is_empty() {
                let mutation = TrajectoryIndexMutation::RecoveryProjection(Arc::new(updates));
                guard.apply_mutation(&mutation)?;
                push_pending_mutation(&mut guard, mutation);
                guard.recovery_checkpoint_required = true;
            }
            if guard.recovery_hydration_generation == generation {
                guard.recovery_hydration = None;
            }
        }
        self.checkpoint_directory(dir).await?;
        let entries = shared_entries(&state).await?;
        if entries
            .iter()
            .any(|entry| entry.recovery_projection_version != RECOVERY_PROJECTION_VERSION)
        {
            return Err(
                "Trajectory recovery metadata changed while loading; retry required".into(),
            );
        }
        Ok(entries)
    }

    pub async fn list_metadata_entries_shared(
        &self,
        dir: &Path,
        source_hint: Option<TrajectorySourceIdentity>,
    ) -> Result<Arc<Vec<TrajectoryIndexEntry>>, String> {
        let span = perf_diagnostics::span(PerfComponent::TrajectoryIndexCacheHit, None, None);
        let listing = self.list_entries_shared_inner(dir, source_hint).await;
        match &listing {
            Ok((entries, true)) => span.finish(
                PerfOutcome::Success,
                None,
                Some(entries.len() as u64),
                None,
                None,
            ),
            _ => span.discard(),
        }
        listing.map(|(entries, _)| entries)
    }

    async fn list_entries_shared_inner(
        &self,
        dir: &Path,
        source_hint: Option<TrajectorySourceIdentity>,
    ) -> Result<(Arc<Vec<TrajectoryIndexEntry>>, bool), String> {
        let state = self.ensure_loaded(dir, source_hint.clone()).await?;
        let needs_flush = state.lock().await.recovery_flush_required;
        if needs_flush {
            self.flush_directory(dir).await?;
        }
        let now = Instant::now();
        let (loaded, has_generation, within_ttl) = {
            let state_guard = state.lock().await;
            (
                state_guard.index.is_some(),
                state_guard.generation.is_some(),
                state_guard.generation_is_within_ttl(now, self.generation_ttl),
            )
        };
        if !loaded {
            return Err("Trajectory index coordinator did not load an index".to_string());
        }
        let fresh = if has_generation && within_ttl {
            true
        } else {
            self.generation_matches_disk(dir, &state).await
        };
        if !fresh {
            let recovery_flush_required = matches!(
                read_trajectory_index_with_counter_scope(dir, &self.listing_counter_scope).await,
                Ok(None) | Err(_)
            );
            let recovery_source_hint = source_hint.clone();
            let entries = self.reconcile(dir, source_hint).await?.entries;
            if recovery_flush_required {
                let mut state_guard = state.lock().await;
                push_pending_mutation(
                    &mut state_guard,
                    TrajectoryIndexMutation::Reconcile(recovery_source_hint),
                );
                state_guard.recovery_flush_required = true;
                drop(state_guard);
                self.flush_directory(dir).await?;
            }
            return Ok((Arc::new(entries), false));
        }
        self.listing_counter_scope.record_listing_cache_hit();
        Ok((shared_entries(&state).await?, true))
    }

    async fn generation_matches_disk(
        &self,
        dir: &Path,
        state: &Arc<AMutex<TrajectoryIndexDirectoryState>>,
    ) -> bool {
        let (index, generation) = {
            let state_guard = state.lock().await;
            (state_guard.index.clone(), state_guard.generation.clone())
        };
        let (Some(index), Some(generation)) = (index, generation) else {
            return false;
        };
        self.listing_counter_scope.record_generation_check();
        let fresh = cached_index_is_fresh(dir, index_file_names(&index), generation)
            .await
            .unwrap_or(false);
        let mut state_guard = state.lock().await;
        state_guard.generation_verified_at = fresh.then(Instant::now);
        self.sync_generation_verified_at(&state_guard);
        fresh
    }

    pub async fn flush_directory(&self, dir: &Path) -> Result<(), String> {
        self.flush_directory_inner(dir, false).await
    }

    pub async fn checkpoint_directory(&self, dir: &Path) -> Result<(), String> {
        self.flush_directory_inner(dir, true).await
    }

    async fn flush_directory_inner(
        &self,
        dir: &Path,
        force_checkpoint: bool,
    ) -> Result<(), String> {
        let state = self.ensure_loaded(dir, None).await?;
        let flush_serializer = get_trajectory_index_lock(dir).await;
        let _flush_guard = flush_serializer.lock().await;
        let (pending, last_sequence, cursor, cached, journal_started_at) = {
            let state_guard = state.lock().await;
            let last_sequence = state_guard.pending.last().map(|last| last.sequence);
            if last_sequence.is_none() && !force_checkpoint {
                return Ok(());
            }
            (
                state_guard.pending.clone(),
                last_sequence.unwrap_or(0),
                state_guard.journal_cursor.clone(),
                state_guard.persisted.clone(),
                state_guard.journal_started_at,
            )
        };
        let force_checkpoint = force_checkpoint
            || journal_started_at
                .is_some_and(|started_at| started_at.elapsed() >= JOURNAL_CHECKPOINT_MAX_AGE);
        let dir = dir.to_path_buf();
        let flush_dir = dir.clone();
        let lock_timeout = self.lock_timeout;
        let lock_retry = self.lock_retry;
        let flush_span = coordinator_span(PerfComponent::TrajectoryIndexCoordinatorFlush, &dir);
        let reconcile_span = pending
            .iter()
            .any(|pending| matches!(pending.mutation, TrajectoryIndexMutation::Reconcile(_)))
            .then(|| coordinator_span(PerfComponent::TrajectoryIndexCoordinatorReconcile, &dir))
            .flatten();
        let index_read_span = coordinator_span(PerfComponent::TrajectoryIndexRead, &dir);
        let lock_wait_span = coordinator_span(PerfComponent::TrajectoryIndexLockWait, &dir);
        let index_write_span = coordinator_span(PerfComponent::TrajectoryIndexWrite, &dir);
        let listing_counter_scope = self.listing_counter_scope.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let result = flush_trajectory_index_mutations_sync(
                &flush_dir,
                pending,
                cursor
                    .zip(cached)
                    .map(|(cursor, index)| SyncedPersistedIndex {
                        index,
                        cursor,
                        checkpoint_present: true,
                        rebuilt: false,
                    }),
                force_checkpoint,
                FlushLockOptions {
                    timeout: lock_timeout,
                    retry: lock_retry,
                },
                FlushSpans {
                    index_read: index_read_span,
                    lock_wait: lock_wait_span,
                    index_write: index_write_span,
                    reconcile: reconcile_span,
                },
                &listing_counter_scope,
            );
            let item_count = result
                .as_ref()
                .ok()
                .map(|outcome| outcome.index.entries.len() as u64);
            finish_coordinator_span(
                flush_span,
                if result.is_ok() {
                    PerfOutcome::Success
                } else {
                    PerfOutcome::Failure
                },
                item_count,
            );
            #[cfg(test)]
            wait_for_index_test_io(&flush_dir, "flush");
            result
        })
        .await
        .map_err(|error| format!("Trajectory index coordinator flush task failed: {error}"))??;

        let mut state_guard = state.lock().await;
        state_guard
            .pending
            .retain(|pending| pending.sequence > last_sequence);
        state_guard.journal_cursor = Some(outcome.cursor);
        if outcome.checkpointed {
            state_guard.journal_started_at = None;
        } else if outcome.appended && state_guard.journal_started_at.is_none() {
            state_guard.journal_started_at = Some(Instant::now());
        }
        let mut index = outcome.index;
        state_guard.persisted = Some(index.clone());
        for pending in &state_guard.pending {
            if !matches!(pending.mutation, TrajectoryIndexMutation::Reconcile(_)) {
                apply_mutation_to_index(&mut index, &pending.mutation)?;
            }
        }
        refresh_generation_after_index_write(&mut state_guard, &dir, &index);
        let index = Arc::new(index);
        self.sync_entry_locations(&state_guard.key, &index.entries);
        self.sync_generation_verified_at(&state_guard);
        state_guard.publish_flushed_index(index);
        state_guard.recovery_flush_required = false;
        if outcome.checkpointed && state_guard.pending.is_empty() {
            state_guard.recovery_checkpoint_required = false;
        }
        Ok(())
    }

    pub async fn flush_all(&self) -> Result<(), String> {
        let directories: Vec<PathBuf> = self.directories.lock().await.keys().cloned().collect();
        let mut first_error = None;
        for directory in directories {
            if let Err(error) = self.flush_directory(&directory).await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub async fn checkpoint_all(&self) -> Result<(), String> {
        let directories: Vec<PathBuf> = self.directories.lock().await.keys().cloned().collect();
        let mut first_error = None;
        for directory in directories {
            if let Err(error) = self.checkpoint_directory(&directory).await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    async fn has_pending_mutations(&self) -> bool {
        let directories: Vec<Arc<AMutex<TrajectoryIndexDirectoryState>>> =
            self.directories.lock().await.values().cloned().collect();
        for state in directories {
            if !state.lock().await.pending.is_empty() {
                return true;
            }
        }
        false
    }
}

pub async fn trajectory_index_coordinator_background_task(
    coordinator: Arc<TrajectoryIndexCoordinator>,
    shutdown_flag: Arc<std::sync::atomic::AtomicBool>,
) {
    let mut idle_since = Instant::now();
    while !shutdown_flag.load(std::sync::atomic::Ordering::Relaxed) {
        tokio::time::sleep(COORDINATOR_FLUSH_INTERVAL).await;
        if coordinator.has_pending_mutations().await {
            idle_since = Instant::now();
        }
        if let Err(error) = coordinator.flush_all().await {
            tracing::warn!("trajectory index coordinator flush failed: {error}");
        }
        if idle_since.elapsed() >= JOURNAL_IDLE_CHECKPOINT_DELAY {
            idle_since = Instant::now();
            if shutdown_flag.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            if let Err(error) = coordinator.checkpoint_all().await {
                tracing::warn!("trajectory index coordinator idle checkpoint failed: {error}");
            }
        }
    }
    if let Err(error) = coordinator.flush_all().await {
        tracing::warn!("trajectory index coordinator shutdown flush failed: {error}");
    }
    if let Err(error) = coordinator.checkpoint_all().await {
        tracing::warn!("trajectory index coordinator shutdown checkpoint failed: {error}");
    }
}

async fn shared_entries(
    state: &Arc<AMutex<TrajectoryIndexDirectoryState>>,
) -> Result<Arc<Vec<TrajectoryIndexEntry>>, String> {
    let (cached, index) = {
        let state_guard = state.lock().await;
        (state_guard.entries.clone(), state_guard.index.clone())
    };
    if let Some(cached) = cached {
        return Ok(cached);
    }
    let index =
        index.ok_or_else(|| "Trajectory index coordinator did not load an index".to_string())?;
    let entries = Arc::new(index.entries.clone());
    let mut state_guard = state.lock().await;
    if state_guard
        .index
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, &index))
    {
        state_guard.entries = Some(entries.clone());
    }
    Ok(entries)
}

fn push_pending_mutation(
    state: &mut TrajectoryIndexDirectoryState,
    mutation: TrajectoryIndexMutation,
) {
    state.next_sequence += 1;
    state.pending.push(PendingTrajectoryIndexMutation {
        sequence: state.next_sequence,
        mutation,
    });
    record_coordinator_event(PerfComponent::TrajectoryIndexEnqueue);
}

pub fn trajectory_index_path(dir: &Path) -> PathBuf {
    dir.join(TRAJECTORY_INDEX_FILE)
}

pub fn trajectory_file_path_for_entry(dir: &Path, entry: &TrajectoryIndexEntry) -> PathBuf {
    dir.join(&entry.file_name)
}

struct CoordinatorLoadResult {
    index: TrajectoryIndex,
    generation: DirectoryGeneration,
    verified_at: Instant,
    needs_flush: bool,
    source_hint: Option<TrajectorySourceIdentity>,
    cursor: TrajectoryIndexJournalCursor,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileGeneration {
    file_len: u64,
    file_modified_at: SystemTime,
}

/// Whether `generation` is the state of the file a row was built from: the length and the
/// modification time (to the millisecond) the row recorded.
fn file_generation_describes(
    generation: &FileGeneration,
    file_len: u64,
    file_modified_unix_ms: i64,
) -> bool {
    generation.file_len == file_len
        && generation
            .file_modified_at
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| i64::try_from(since.as_millis()).ok())
            == Some(file_modified_unix_ms)
}

/// Whether `generation` records, for every row of `index`, the file state the row was built
/// from. A generation taken after a file changed under its row (an edit between the read or check
/// that produced the row and the stat) must not vouch for the row: the next freshness check would
/// compare the disk with the new state and keep serving the old row.
fn generation_describes_rows(generation: &DirectoryGeneration, index: &TrajectoryIndex) -> bool {
    let mut rows = index
        .entries
        .iter()
        .map(|entry| {
            (
                &entry.file_name,
                entry.file_len,
                entry.file_modified_unix_ms,
            )
        })
        .chain(index.skipped_files.iter().map(|skipped| {
            (
                &skipped.file_name,
                skipped.file_len,
                skipped.file_modified_unix_ms,
            )
        }));
    rows.all(|(file_name, file_len, file_modified_unix_ms)| {
        // `indexed_files` is sorted by name (`index_file_names` order).
        generation
            .indexed_files
            .binary_search_by(|(name, _)| name.as_str().cmp(file_name.as_str()))
            .ok()
            .and_then(|position| generation.indexed_files[position].1.as_ref())
            .is_some_and(|file| file_generation_describes(file, file_len, file_modified_unix_ms))
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirectoryContentsGeneration {
    metadata: FileGeneration,
    entry_count: usize,
    names: Vec<std::ffi::OsString>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DirectoryGeneration {
    root: Option<DirectoryContentsGeneration>,
    index: Option<FileGeneration>,
    children: Vec<(String, DirectoryContentsGeneration)>,
    indexed_files: Vec<(String, Option<FileGeneration>)>,
}

fn path_generation(path: &Path) -> Result<Option<FileGeneration>, String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Failed to read metadata {:?}: {error}", path)),
    };
    if metadata.file_type().is_symlink() {
        return Ok(None);
    }
    Ok(Some(FileGeneration {
        file_len: metadata.len(),
        file_modified_at: metadata
            .modified()
            .map_err(|error| format!("Failed to read modified time for {:?}: {error}", path))?,
    }))
}

fn regular_file_generation(path: &Path) -> Result<Option<FileGeneration>, String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Failed to read metadata {:?}: {error}", path)),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(None);
    }
    Ok(Some(FileGeneration {
        file_len: metadata.len(),
        file_modified_at: metadata
            .modified()
            .map_err(|error| format!("Failed to read modified time for {:?}: {error}", path))?,
    }))
}

fn directory_contents_generation(
    path: &Path,
) -> Result<Option<DirectoryContentsGeneration>, String> {
    let Some(metadata) = path_generation(path)? else {
        return Ok(None);
    };
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Failed to read directory {:?}: {error}", path)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|error| format!("Failed to read directory entry in {:?}: {error}", path))?;
        names.push(entry.file_name());
    }
    names.sort();
    Ok(Some(DirectoryContentsGeneration {
        metadata,
        entry_count: names.len(),
        names,
    }))
}

fn index_file_names(index: &TrajectoryIndex) -> Vec<String> {
    let mut names: Vec<String> = index
        .entries
        .iter()
        .map(|entry| entry.file_name.clone())
        .chain(
            index
                .skipped_files
                .iter()
                .map(|entry| entry.file_name.clone()),
        )
        .collect();
    names.sort();
    names.dedup();
    names
}

fn directory_generation_sync(
    dir: &Path,
    indexed_file_names: Vec<String>,
) -> Result<DirectoryGeneration, String> {
    let root = directory_contents_generation(dir)?;
    let mut child_names = Vec::new();
    if root.is_some() {
        let entries = std::fs::read_dir(dir)
            .map_err(|error| format!("Failed to read trajectory directory {:?}: {error}", dir))?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "Failed to read trajectory directory entry in {:?}: {error}",
                    dir
                )
            })?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| format!("Trajectory directory has non-UTF-8 entry in {:?}", dir))?;
            let file_type = entry.file_type().map_err(|error| {
                format!(
                    "Failed to read trajectory directory entry type in {:?}: {error}",
                    dir
                )
            })?;
            if file_type.is_dir() && !file_type.is_symlink() && !name.starts_with('.') {
                child_names.push(name);
            }
        }
    }
    child_names.sort();
    child_names.dedup();

    let mut children = Vec::with_capacity(child_names.len());
    for child in child_names {
        let Some(generation) = directory_contents_generation(&dir.join(&child))? else {
            return Err(format!(
                "Trajectory child directory changed while checking freshness: {:?}",
                dir.join(&child)
            ));
        };
        children.push((child, generation));
    }

    let indexed_files = indexed_file_names
        .into_iter()
        .map(|file_name| {
            regular_file_generation(&dir.join(&file_name)).map(|generation| (file_name, generation))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(DirectoryGeneration {
        root,
        index: path_generation(&trajectory_index_path(dir))?,
        children,
        indexed_files,
    })
}

async fn directory_generation(
    dir: &Path,
    indexed_file_names: Vec<String>,
) -> Result<DirectoryGeneration, String> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        wait_for_index_test_io(&dir, "generation");
        directory_generation_sync(&dir, indexed_file_names)
    })
    .await
    .map_err(|error| format!("Trajectory index generation task failed: {error}"))?
}

fn cached_index_is_fresh_sync(
    dir: &Path,
    indexed_file_names: Vec<String>,
    generation: &DirectoryGeneration,
) -> Result<bool, String> {
    if &directory_generation_sync(dir, indexed_file_names)? != generation {
        return Ok(false);
    }
    Ok(generation
        .indexed_files
        .iter()
        .all(|(_, generation)| generation.is_some()))
}

async fn cached_index_is_fresh(
    dir: &Path,
    indexed_file_names: Vec<String>,
    generation: DirectoryGeneration,
) -> Result<bool, String> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        cached_index_is_fresh_sync(&dir, indexed_file_names, &generation)
    })
    .await
    .map_err(|error| format!("Trajectory index freshness task failed: {error}"))?
}

fn refresh_generation_for_entry(
    state: &mut TrajectoryIndexDirectoryState,
    dir: &Path,
    entry: &TrajectoryIndexEntry,
) {
    let file_name = entry.file_name.as_str();
    let Some(generation) = state.generation.as_mut() else {
        state.generation_verified_at = None;
        return;
    };
    let (Ok(file_generation), Ok(Some(root))) = (
        regular_file_generation(&dir.join(file_name)),
        directory_contents_generation(dir),
    ) else {
        state.generation = None;
        state.generation_verified_at = None;
        return;
    };
    // Record the file's generation only if it is the state the row was built from. A file that
    // changed after the check that accepted the row (an external writer does not take this lock)
    // leaves the cache unverified, so the next listing re-reads it instead of pairing the old row
    // with the new file.
    if !file_generation.as_ref().is_some_and(|file| {
        file_generation_describes(file, entry.file_len, entry.file_modified_unix_ms)
    }) {
        state.generation = None;
        state.generation_verified_at = None;
        return;
    }
    let expected_names = |previous: Option<&DirectoryContentsGeneration>, added: &str| {
        let mut names = previous.map_or_else(Vec::new, |previous| previous.names.clone());
        names.push(std::ffi::OsString::from(added));
        names.sort();
        names.dedup();
        names
    };
    let root_name = file_name.split('/').next().unwrap_or(file_name);
    if root.names != expected_names(generation.root.as_ref(), root_name) {
        state.generation = None;
        state.generation_verified_at = None;
        return;
    }
    let entry_is_new = !generation
        .indexed_files
        .iter()
        .any(|(name, existing)| name == file_name && existing.is_some());
    let root_gained_entry = match file_name.split_once('/') {
        Some((child, _)) => !generation.children.iter().any(|(name, _)| name == child),
        None => entry_is_new,
    };
    let expected_root_entries = generation
        .root
        .as_ref()
        .map(|previous| previous.entry_count + usize::from(root_gained_entry));
    if expected_root_entries.is_some_and(|expected| expected != root.entry_count) {
        state.generation = None;
        state.generation_verified_at = None;
        return;
    }
    if let Some((child, leaf)) = file_name.split_once('/') {
        let Ok(Some(child_generation)) = directory_contents_generation(&dir.join(child)) else {
            state.generation = None;
            state.generation_verified_at = None;
            return;
        };
        let previous = generation.children.iter().find(|(name, _)| name == child);
        if child_generation.names != expected_names(previous.map(|(_, value)| value), leaf) {
            state.generation = None;
            state.generation_verified_at = None;
            return;
        }
        match generation
            .children
            .iter_mut()
            .find(|(name, _)| name == child)
        {
            Some(slot) => {
                let expected_entries = slot.1.entry_count + usize::from(entry_is_new);
                if child_generation.entry_count != expected_entries {
                    state.generation = None;
                    state.generation_verified_at = None;
                    return;
                }
                slot.1 = child_generation;
            }
            None => {
                generation
                    .children
                    .push((child.to_string(), child_generation));
                generation.children.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
    }
    generation.root = Some(root);
    match generation
        .indexed_files
        .iter_mut()
        .find(|(name, _)| name == file_name)
    {
        Some(slot) => slot.1 = file_generation,
        None => {
            generation
                .indexed_files
                .push((file_name.to_string(), file_generation));
            generation.indexed_files.sort_by(|a, b| a.0.cmp(&b.0));
            generation.indexed_files.dedup_by(|a, b| a.0 == b.0);
        }
    }
    state.generation_verified_at = Some(Instant::now());
}

fn refresh_generation_after_index_write(
    state: &mut TrajectoryIndexDirectoryState,
    dir: &Path,
    index: &TrajectoryIndex,
) {
    let Some(generation) = state.generation.as_mut() else {
        state.generation_verified_at = None;
        return;
    };
    let known: Vec<String> = generation
        .indexed_files
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    if known != index_file_names(index) {
        state.generation = None;
        state.generation_verified_at = None;
        return;
    }
    let root = directory_contents_generation(dir).ok().flatten();
    let index_generation = path_generation(&trajectory_index_path(dir)).ok().flatten();
    if root.is_none() || index_generation.is_none() {
        state.generation = None;
        state.generation_verified_at = None;
        return;
    }
    generation.root = root;
    generation.index = index_generation;
    state.generation_verified_at = Some(Instant::now());
}

fn load_trajectory_index_for_coordinator_sync(
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
    index_read_span: Option<perf_diagnostics::PerfSpan>,
    lock_wait_span: Option<perf_diagnostics::PerfSpan>,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<CoordinatorLoadResult, String> {
    #[cfg(test)]
    wait_for_index_test_io(dir, "load");
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("Failed to create trajectory directory {:?}: {error}", dir))?;
    with_trajectory_index_file_lock(
        dir,
        INDEX_LOCK_TIMEOUT,
        INDEX_LOCK_RETRY,
        lock_wait_span,
        || {
            load_trajectory_index_for_coordinator_locked_sync(
                dir,
                source_hint,
                index_read_span,
                listing_counter_scope,
            )
        },
    )
}

// Used by flush while it already owns the cross-process lock; never reacquire it.
fn load_trajectory_index_for_coordinator_locked_sync(
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
    index_read_span: Option<perf_diagnostics::PerfSpan>,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<CoordinatorLoadResult, String> {
    let index_read = read_persisted_trajectory_index_locked_typed(dir);
    let item_count = index_read
        .as_ref()
        .ok()
        .and_then(|loaded| loaded.as_ref())
        .map(|loaded| loaded.index.entries.len() as u64);
    finish_coordinator_span(
        index_read_span,
        if index_read.is_ok() {
            PerfOutcome::Success
        } else {
            PerfOutcome::Failure
        },
        item_count,
    );
    match index_read {
        Ok(Some(loaded)) => {
            let (index, cursor, needs_flush) =
                (loaded.index, loaded.cursor, !loaded.checkpoint_present);
            let generation = directory_generation_sync(dir, index_file_names(&index))?;
            Ok(CoordinatorLoadResult {
                index,
                generation,
                verified_at: Instant::now(),
                needs_flush,
                source_hint,
                cursor,
            })
        }
        fallback => {
            if let Err(error) = fallback {
                perf_diagnostics::record(
                    error.reason,
                    None,
                    PerfOutcome::Failure,
                    0,
                    None,
                    None,
                    None,
                );
            }
            let (entries, skipped_files) =
                scan_trajectory_index_data_sync(dir, source_hint.clone(), listing_counter_scope)?;
            let index = TrajectoryIndex {
                schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
                updated_at: Utc::now().to_rfc3339(),
                entries,
                skipped_files,
                applied_seq: 0,
                baseline: None,
                needs_compaction: false,
            };
            let generation = directory_generation_sync(dir, index_file_names(&index))?;
            Ok(CoordinatorLoadResult {
                index,
                generation,
                verified_at: Instant::now(),
                needs_flush: true,
                source_hint,
                cursor: TrajectoryIndexJournalCursor::default(),
            })
        }
    }
}

fn read_trajectory_index_sync(dir: &Path) -> Result<Option<TrajectoryIndex>, String> {
    read_trajectory_index_typed(dir).map_err(Into::into)
}

fn read_trajectory_index_typed(dir: &Path) -> Result<Option<TrajectoryIndex>, IndexReadError> {
    let path = trajectory_index_path(dir);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(IndexReadError {
                reason: PerfComponent::IndexRecoveryCheckpointRead,
                message: format!("Failed to read trajectory index {:?}: {error}", path),
            });
        }
    };
    let mut index =
        serde_json::from_str::<TrajectoryIndex>(&content).map_err(|error| IndexReadError {
            reason: PerfComponent::IndexRecoveryCheckpointParse,
            message: format!("Failed to parse trajectory index {:?}: {error}", path),
        })?;
    if index.schema_version != TRAJECTORY_INDEX_SCHEMA_VERSION {
        return Err(IndexReadError {
            reason: PerfComponent::IndexRecoveryUnsupportedSchema,
            message: format!(
                "Unsupported trajectory index schema version {} in {:?}",
                index.schema_version, path
            ),
        });
    }
    for entry in &mut index.entries {
        index.needs_compaction |= entry.compact_work();
    }
    Ok(Some(index))
}

fn apply_mutation_to_index(
    index: &mut TrajectoryIndex,
    mutation: &TrajectoryIndexMutation,
) -> Result<(), String> {
    match mutation {
        TrajectoryIndexMutation::Upsert(entry) => {
            validate_trajectory_index_entry(entry)?;
            index.entries.retain(|existing| existing.id != entry.id);
            index
                .skipped_files
                .retain(|skipped| skipped.file_name != entry.file_name);
            index.entries.push(entry.clone());
        }
        TrajectoryIndexMutation::Remove(chat_ids) => {
            index.entries.retain(|entry| !chat_ids.contains(&entry.id));
        }
        TrajectoryIndexMutation::RecoveryProjection(updates) => {
            let updates: HashMap<_, _> = updates
                .iter()
                .map(|(original, entry)| (original.id.as_str(), (original, entry)))
                .collect();
            let mut removed = HashSet::new();
            for current in &mut index.entries {
                if let Some((original, replacement)) = updates.get(current.id.as_str()) {
                    if current == *original {
                        if let Some(replacement) = replacement {
                            *current = replacement.clone();
                        } else {
                            removed.insert(current.id.clone());
                        }
                    }
                }
            }
            index.entries.retain(|entry| !removed.contains(&entry.id));
        }
        TrajectoryIndexMutation::Reconcile(_) => {}
    }
    index.schema_version = TRAJECTORY_INDEX_SCHEMA_VERSION;
    index.updated_at = Utc::now().to_rfc3339();
    Ok(())
}

fn validate_trajectory_index_entry(entry: &TrajectoryIndexEntry) -> Result<(), String> {
    if !index_entry_file_name_is_valid(&entry.file_name)
        || Path::new(&entry.file_name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            != Some(entry.id.as_str())
    {
        return Err(format!(
            "Invalid trajectory index entry path: {}",
            entry.file_name
        ));
    }
    Ok(())
}

fn reconcile_trajectory_index_sync(
    dir: &Path,
    index: TrajectoryIndex,
    source_hint: Option<TrajectorySourceIdentity>,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<(TrajectoryIndex, bool), String> {
    let disk_files = scan_trajectory_dir_files_sync(dir, listing_counter_scope)?;
    let skipped_by_file: HashMap<String, TrajectoryIndexSkippedFile> = index
        .skipped_files
        .iter()
        .cloned()
        .map(|skipped| (skipped.file_name.clone(), skipped))
        .collect();
    let entries_by_file: HashMap<String, TrajectoryIndexEntry> = index
        .entries
        .iter()
        .cloned()
        .map(|entry| (entry.file_name.clone(), entry))
        .collect();
    let mut entries = Vec::with_capacity(disk_files.len());
    let mut skipped_files = Vec::new();
    let mut changed = false;

    for disk in &disk_files {
        if let Some(entry) = entries_by_file.get(&disk.file_name) {
            if entry.file_len == disk.file_len
                && entry.file_modified_unix_ms == disk.file_modified_unix_ms
            {
                entries.push(entry.clone());
                continue;
            }
        }
        if let Some(skipped) = skipped_by_file.get(&disk.file_name) {
            if skipped.file_len == disk.file_len
                && skipped.file_modified_unix_ms == disk.file_modified_unix_ms
            {
                skipped_files.push(skipped.clone());
                continue;
            }
        }
        let path = dir.join(&disk.file_name);
        match read_and_index_single_trajectory_sync(dir, &path, source_hint.clone()) {
            SingleTrajectoryIndexResult::Indexed(entry) => {
                entries.push(entry);
                changed = true;
            }
            SingleTrajectoryIndexResult::Skipped => {
                skipped_files.push(TrajectoryIndexSkippedFile {
                    file_name: disk.file_name.clone(),
                    file_len: disk.file_len,
                    file_modified_unix_ms: disk.file_modified_unix_ms,
                });
                changed = true;
            }
            SingleTrajectoryIndexResult::TransientFailure => {
                if let Some(entry) = entries_by_file.get(&disk.file_name) {
                    entries.push(entry.clone());
                } else if let Some(skipped) = skipped_by_file.get(&disk.file_name) {
                    skipped_files.push(skipped.clone());
                }
            }
        }
    }

    let disk_names: HashSet<&str> = disk_files
        .iter()
        .map(|disk| disk.file_name.as_str())
        .collect();
    changed |= entries_by_file
        .keys()
        .chain(skipped_by_file.keys())
        .any(|file_name| !disk_names.contains(file_name.as_str()));
    let entries = dedupe_entries_by_id(entries);
    Ok((
        TrajectoryIndex {
            schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
            updated_at: if changed {
                Utc::now().to_rfc3339()
            } else {
                index.updated_at
            },
            entries,
            skipped_files,
            applied_seq: index.applied_seq,
            baseline: None,
            needs_compaction: index.needs_compaction,
        },
        changed,
    ))
}

fn with_trajectory_index_file_lock<T>(
    dir: &Path,
    timeout: Duration,
    retry: Duration,
    lock_wait_span: Option<perf_diagnostics::PerfSpan>,
    operation: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let lock_path = dir.join(format!(".{TRAJECTORY_INDEX_FILE}.lock"));
    let lock = crate::host::lock::open_lock(&lock_path).map_err(|error| {
        format!(
            "Failed to open trajectory index lock {:?}: {error}",
            lock_path
        )
    });
    let mut lock = match lock {
        Ok(lock) => lock,
        Err(error) => {
            finish_coordinator_span(lock_wait_span, PerfOutcome::Failure, None);
            return Err(error);
        }
    };
    let deadline = Instant::now() + timeout;
    loop {
        match crate::host::lock::try_lock(&mut lock) {
            Ok(_guard) => {
                finish_coordinator_span(lock_wait_span, PerfOutcome::Success, None);
                return operation();
            }
            Err(error)
                if crate::host::lock::is_already_locked(&error) && Instant::now() < deadline =>
            {
                std::thread::sleep(retry);
            }
            Err(error) if crate::host::lock::is_already_locked(&error) => {
                finish_coordinator_span(lock_wait_span, PerfOutcome::Failure, None);
                return Err(format!(
                    "Timed out waiting for trajectory index lock {:?}",
                    lock_path
                ));
            }
            Err(error) => {
                finish_coordinator_span(lock_wait_span, PerfOutcome::Failure, None);
                return Err(format!(
                    "Failed to acquire trajectory index lock {:?}: {error}",
                    lock_path
                ));
            }
        }
    }
}

struct SyncedPersistedIndex {
    index: TrajectoryIndex,
    cursor: TrajectoryIndexJournalCursor,
    checkpoint_present: bool,
    rebuilt: bool,
}

fn sync_persisted_index_for_flush_sync(
    dir: &Path,
    cached: Option<SyncedPersistedIndex>,
    source_hint: Option<TrajectorySourceIdentity>,
    index_read_span: Option<perf_diagnostics::PerfSpan>,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<SyncedPersistedIndex, String> {
    let journal_path = trajectory_index_journal_path(dir);
    let checkpoint_stamp = regular_file_generation(&trajectory_index_path(dir))?;
    let journal_len = regular_file_generation(&journal_path)?
        .map(|generation| generation.file_len)
        .unwrap_or(0);
    if let (Some(cached), true) = (cached, checkpoint_stamp.is_some()) {
        let cursor = cached.cursor;
        if cursor.checkpoint == checkpoint_stamp && journal_len >= cursor.journal_offset {
            let tail =
                read_trajectory_index_journal_tail_sync(&journal_path, cursor.journal_offset);
            if let Ok(tail) = tail {
                if let Ok(scan) = scan_trajectory_index_journal(&tail) {
                    let mut index = cached.index;
                    let last_seq =
                        replay_journal_records(&mut index, &scan.records, cursor.last_seq);
                    finish_coordinator_span(index_read_span, PerfOutcome::Skipped, Some(0));
                    let synced = SyncedPersistedIndex {
                        index,
                        cursor: TrajectoryIndexJournalCursor {
                            checkpoint: checkpoint_stamp,
                            journal_offset: cursor.journal_offset + scan.consumed,
                            last_seq,
                        },
                        checkpoint_present: true,
                        rebuilt: false,
                    };
                    return Ok(synced);
                }
            }
        }
    }
    let loaded = load_trajectory_index_for_coordinator_locked_sync(
        dir,
        source_hint,
        index_read_span,
        listing_counter_scope,
    )?;
    Ok(SyncedPersistedIndex {
        index: loaded.index,
        cursor: loaded.cursor,
        checkpoint_present: !loaded.needs_flush,
        rebuilt: loaded.needs_flush,
    })
}

struct TrajectoryIndexFlushOutcome {
    index: TrajectoryIndex,
    cursor: TrajectoryIndexJournalCursor,
    checkpointed: bool,
    appended: bool,
}

fn trajectory_index_delta(
    baseline_entries: &[TrajectoryIndexEntry],
    index: &TrajectoryIndex,
) -> (Vec<TrajectoryIndexEntry>, Vec<String>) {
    let baseline: HashMap<&str, &TrajectoryIndexEntry> = baseline_entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let upserts: Vec<TrajectoryIndexEntry> = index
        .entries
        .iter()
        .filter(|entry| baseline.get(entry.id.as_str()) != Some(entry))
        .cloned()
        .collect();
    let current: HashSet<&str> = index
        .entries
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    let mut removes: Vec<String> = baseline
        .keys()
        .filter(|id| !current.contains(*id))
        .map(|id| (*id).to_string())
        .collect();
    removes.sort();
    (upserts, removes)
}

fn repair_torn_journal_tail_sync(path: &Path, journal_len: u64) -> Result<u64, String> {
    if journal_len == 0 {
        return Ok(0);
    }
    let last_byte = read_trajectory_index_journal_tail_sync(path, journal_len - 1)?;
    if last_byte.last() == Some(&b'\n') {
        return Ok(journal_len);
    }
    let bytes = read_trajectory_index_journal_tail_sync(path, 0)?;
    let keep = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|position| position as u64 + 1)
        .unwrap_or(0);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|error| {
            format!(
                "Failed to open trajectory index journal for repair {:?}: {error}",
                path
            )
        })?;
    file.set_len(keep).map_err(|error| {
        format!(
            "Failed to truncate torn trajectory index journal {:?}: {error}",
            path
        )
    })?;
    Ok(keep)
}

fn append_trajectory_index_journal_sync(
    dir: &Path,
    journal_len: u64,
    payload: TrajectoryIndexJournalPayload,
) -> Result<u64, String> {
    use std::io::Write;

    let path = trajectory_index_journal_path(dir);
    let journal_len = repair_torn_journal_tail_sync(&path, journal_len)?;
    let line = encode_journal_record(payload)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| {
            format!(
                "Failed to open trajectory index journal {:?}: {error}",
                path
            )
        })?;
    file.write_all(&line).map_err(|error| {
        format!(
            "Failed to append to trajectory index journal {:?}: {error}",
            path
        )
    })?;
    file.flush().map_err(|error| {
        format!(
            "Failed to flush trajectory index journal {:?}: {error}",
            path
        )
    })?;
    Ok(journal_len + line.len() as u64)
}

fn truncate_trajectory_index_journal_sync(dir: &Path) -> Result<(), String> {
    let path = trajectory_index_journal_path(dir);
    match std::fs::OpenOptions::new().write(true).open(&path) {
        Ok(file) => file.set_len(0).map_err(|error| {
            format!(
                "Failed to truncate trajectory index journal {:?}: {error}",
                path
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Failed to open trajectory index journal {:?}: {error}",
            path
        )),
    }
}

struct FlushLockOptions {
    timeout: Duration,
    retry: Duration,
}

struct FlushSpans {
    index_read: Option<perf_diagnostics::PerfSpan>,
    lock_wait: Option<perf_diagnostics::PerfSpan>,
    index_write: Option<perf_diagnostics::PerfSpan>,
    reconcile: Option<perf_diagnostics::PerfSpan>,
}

// Caller owns the cross-process lock for replacement and journal truncation.
fn checkpoint_index_sync(
    dir: &Path,
    synced: SyncedPersistedIndex,
    index_write_span: Option<perf_diagnostics::PerfSpan>,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<TrajectoryIndexFlushOutcome, String> {
    let mut index = synced.index;
    index.applied_seq = synced.cursor.last_seq;
    for entry in &mut index.entries {
        entry.compact_work();
        if let Some(work) = &mut entry.work {
            work.needs_compaction = false;
        }
    }
    index.needs_compaction = false;
    let item_count = index.entries.len() as u64;
    let write_result = write_trajectory_index_atomic_sync(dir, &index)
        .and_then(|_| truncate_trajectory_index_journal_sync(dir));
    finish_coordinator_span(
        index_write_span,
        if write_result.is_ok() {
            PerfOutcome::Success
        } else {
            PerfOutcome::Failure
        },
        Some(item_count),
    );
    write_result?;
    listing_counter_scope.record_checkpoint_write();
    record_coordinator_event(PerfComponent::TrajectoryIndexCheckpoint);
    let cursor = TrajectoryIndexJournalCursor {
        checkpoint: regular_file_generation(&trajectory_index_path(dir))?,
        journal_offset: 0,
        last_seq: index.applied_seq,
    };
    Ok(TrajectoryIndexFlushOutcome {
        index,
        cursor,
        checkpointed: true,
        appended: false,
    })
}

fn flush_trajectory_index_mutations_sync(
    dir: &Path,
    pending: Vec<PendingTrajectoryIndexMutation>,
    cached: Option<SyncedPersistedIndex>,
    force_checkpoint: bool,
    lock: FlushLockOptions,
    spans: FlushSpans,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<TrajectoryIndexFlushOutcome, String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("Failed to create trajectory directory {:?}: {error}", dir))?;
    with_trajectory_index_file_lock(dir, lock.timeout, lock.retry, spans.lock_wait, || {
        let synced = sync_persisted_index_for_flush_sync(
            dir,
            cached,
            None,
            spans.index_read,
            listing_counter_scope,
        )?;
        let mut cursor = synced.cursor;
        let checkpoint_present = synced.checkpoint_present;
        let rebuilt = synced.rebuilt
            || synced.index.needs_compaction
            || synced
                .index
                .entries
                .iter()
                .any(|e| e.work.as_ref().is_some_and(|w| w.needs_compaction));
        let baseline_entries = synced.index.entries.clone();
        let baseline_skipped = synced.index.skipped_files.clone();
        let mut index = synced.index;
        let mut reconcile_span = spans.reconcile;
        for pending in pending {
            match pending.mutation {
                TrajectoryIndexMutation::Reconcile(source_hint) => {
                    let reconciled = reconcile_trajectory_index_sync(
                        dir,
                        index,
                        source_hint,
                        listing_counter_scope,
                    );
                    let item_count = reconciled
                        .as_ref()
                        .ok()
                        .map(|(index, _)| index.entries.len() as u64);
                    finish_coordinator_span(
                        reconcile_span.take(),
                        if reconciled.is_ok() {
                            PerfOutcome::Success
                        } else {
                            PerfOutcome::Failure
                        },
                        item_count,
                    );
                    index = reconciled?.0;
                }
                mutation => apply_mutation_to_index(&mut index, &mutation)?,
            }
        }
        let (upserts, removes) = trajectory_index_delta(&baseline_entries, &index);
        let skipped_changed = index.skipped_files != baseline_skipped;
        let has_delta = !upserts.is_empty() || !removes.is_empty() || skipped_changed;
        let journal_len = regular_file_generation(&trajectory_index_journal_path(dir))?
            .map(|generation| generation.file_len)
            .unwrap_or(0);
        if !has_delta && !rebuilt && checkpoint_present && journal_len == 0 {
            finish_coordinator_span(spans.index_write, PerfOutcome::Skipped, Some(0));
            index.applied_seq = cursor.last_seq;
            return Ok(TrajectoryIndexFlushOutcome {
                index,
                cursor,
                checkpointed: false,
                appended: false,
            });
        }
        let needs_checkpoint = force_checkpoint
            || rebuilt
            || !checkpoint_present
            || journal_len >= JOURNAL_CHECKPOINT_MAX_BYTES;
        if !has_delta && !needs_checkpoint {
            finish_coordinator_span(spans.index_write, PerfOutcome::Skipped, Some(0));
            index.applied_seq = cursor.last_seq;
            return Ok(TrajectoryIndexFlushOutcome {
                index,
                cursor,
                checkpointed: false,
                appended: false,
            });
        }
        if needs_checkpoint {
            return checkpoint_index_sync(
                dir,
                SyncedPersistedIndex {
                    index,
                    cursor,
                    checkpoint_present,
                    rebuilt,
                },
                spans.index_write,
                listing_counter_scope,
            );
        }
        let seq = cursor.last_seq + 1;
        let payload = TrajectoryIndexJournalPayload {
            seq,
            writer_id: trajectory_index_writer_id().to_string(),
            ts_ms: Utc::now().timestamp_millis(),
            updated_at: index.updated_at.clone(),
            upserts,
            removes,
            skipped: skipped_changed.then(|| index.skipped_files.clone()),
        };
        let item_count = (payload.upserts.len() + payload.removes.len()) as u64;
        let append_result = append_trajectory_index_journal_sync(dir, journal_len, payload);
        finish_coordinator_span(
            spans.index_write,
            if append_result.is_ok() {
                PerfOutcome::Success
            } else {
                PerfOutcome::Failure
            },
            Some(item_count),
        );
        let journal_offset = append_result?;
        listing_counter_scope.record_journal_append();
        record_coordinator_event(PerfComponent::TrajectoryIndexJournalAppend);
        index.applied_seq = seq;
        cursor.journal_offset = journal_offset;
        cursor.last_seq = seq;
        Ok(TrajectoryIndexFlushOutcome {
            index,
            cursor,
            checkpointed: false,
            appended: true,
        })
    })
}

fn write_trajectory_index_atomic_sync(dir: &Path, index: &TrajectoryIndex) -> Result<(), String> {
    write_trajectory_index_atomic_sync_with_rename_failure(dir, index, false)
}

fn write_trajectory_index_atomic_sync_with_rename_failure(
    dir: &Path,
    index: &TrajectoryIndex,
    force_rename_failure: bool,
) -> Result<(), String> {
    let path = trajectory_index_path(dir);
    let tmp_path = dir.join(format!(".{}.tmp-{}", TRAJECTORY_INDEX_FILE, Uuid::new_v4()));
    let content = serde_json::to_vec(index)
        .map_err(|error| format!("Failed to serialize trajectory index {:?}: {error}", path))?;
    let result = (|| {
        std::fs::write(&tmp_path, content).map_err(|error| {
            format!(
                "Failed to write temporary trajectory index {:?}: {error}",
                tmp_path
            )
        })?;
        if force_rename_failure {
            return Err("Failed to rename: injected rename failure".to_string());
        }
        #[cfg(windows)]
        if path.exists() {
            let backup_path = dir.join(format!(
                ".{}.replace-{}",
                TRAJECTORY_INDEX_FILE,
                Uuid::new_v4()
            ));
            std::fs::rename(&path, &backup_path).map_err(|error| {
                format!("Failed to move trajectory index aside {:?}: {error}", path)
            })?;
            if let Err(error) = std::fs::rename(&tmp_path, &path) {
                let _ = std::fs::rename(&backup_path, &path);
                return Err(format!(
                    "Failed to replace trajectory index {:?}: {error}",
                    path
                ));
            }
            let _ = std::fs::remove_file(backup_path);
            return Ok(());
        }
        std::fs::rename(&tmp_path, &path)
            .map_err(|error| format!("Failed to rename trajectory index {:?}: {error}", path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

fn trajectory_index_tmp_prefix() -> String {
    format!(".{TRAJECTORY_INDEX_FILE}.tmp-")
}

pub async fn sweep_trajectory_index_tmp_files(dir: &Path, max_age: Duration) -> usize {
    let prefix = trajectory_index_tmp_prefix();
    let mut read_dir = match fs::read_dir(dir).await {
        Ok(read_dir) => read_dir,
        Err(_) => return 0,
    };
    let now = SystemTime::now();
    let mut removed = 0;
    while let Ok(Some(entry)) = read_dir.next_entry().await {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path).await else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        let old_enough = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= max_age);
        if old_enough && fs::remove_file(&path).await.is_ok() {
            removed += 1;
        }
    }
    removed
}

pub async fn sweep_trajectory_index_tmp_files_in_roots(
    roots: &[PathBuf],
    max_age: Duration,
) -> usize {
    let mut removed = 0;
    for root in roots {
        removed += sweep_trajectory_index_tmp_files(root, max_age).await;
    }
    removed
}

fn unix_modified_ms(metadata: &std::fs::Metadata) -> Result<i64, String> {
    let modified = metadata
        .modified()
        .map_err(|e| format!("Failed to read modified time: {e}"))?;
    let duration = modified
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("Modified time predates Unix epoch: {e}"))?;
    i64::try_from(duration.as_millis()).map_err(|_| "Modified time is too large".to_string())
}

fn file_metadata(path: &Path) -> Result<(u64, i64), String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to read trajectory metadata {:?}: {e}", path))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("Trajectory path is not a regular file: {:?}", path));
    }
    Ok((metadata.len(), unix_modified_ms(&metadata)?))
}

pub fn source_from_hint_or_value(
    value: &serde_json::Value,
    source_hint: Option<TrajectorySourceIdentity>,
) -> TrajectorySourceIdentity {
    match TrajectorySourceIdentity::from_json(value) {
        Ok(TrajectorySourceIdentity::Normal) => {
            source_hint.unwrap_or(TrajectorySourceIdentity::Normal)
        }
        Ok(source) => source,
        Err(_) => source_hint.unwrap_or(TrajectorySourceIdentity::Normal),
    }
}

pub fn entry_from_trajectory_value(
    dir: &Path,
    path: &Path,
    value: &serde_json::Value,
    source_hint: Option<TrajectorySourceIdentity>,
    source_hash: Option<[u8; 32]>,
) -> Result<TrajectoryIndexEntry, String> {
    entry_from_owned_trajectory_value(dir, path, value.clone(), source_hint, source_hash)
}

pub(crate) fn entry_from_owned_trajectory_value(
    dir: &Path,
    path: &Path,
    value: serde_json::Value,
    source_hint: Option<TrajectorySourceIdentity>,
    source_hash: Option<[u8; 32]>,
) -> Result<TrajectoryIndexEntry, String> {
    let source = source_from_hint_or_value(&value, source_hint);
    let data = serde_json::from_value::<TrajectoryData>(value)
        .map_err(|e| format!("Failed to parse trajectory {:?}: {e}", path))?;
    let metrics = crate::chat::trajectories::TrajectoryMetrics {
        authors: super::author::saved_authors(&data.messages),
        used: data.messages.iter().any(super::unused::is_use_saved),
        line_changes: calculate_line_changes_from_messages(&data.messages),
        task_progress: calculate_task_progress_from_messages(&data.messages),
        token_totals: calculate_token_totals_from_messages(&data.messages),
        measured_tokens: data
            .messages
            .iter()
            .filter_map(|message| message.get("usage"))
            .filter_map(|usage| usage.get("total_tokens").and_then(|value| value.as_u64()))
            .reduce(u64::saturating_add),
    };
    let message_count = data.messages.len();
    entry_from_trajectory_metadata(
        dir,
        path,
        data,
        source,
        source_hash,
        message_count,
        &metrics,
    )
}

pub(crate) fn entry_from_saved_trajectory(
    dir: &Path,
    path: &Path,
    mut value: serde_json::Value,
    source_hint: Option<TrajectorySourceIdentity>,
    source_hash: [u8; 32],
    message_count: usize,
    metrics: &crate::chat::trajectories::TrajectoryMetrics,
) -> Result<TrajectoryIndexEntry, String> {
    let source = source_from_hint_or_value(&value, source_hint);
    // Use the final committed metadata (including preserved fields and timestamps), but never
    // deserialize or clone the message payload that the save has already scanned.
    value
        .as_object_mut()
        .ok_or("Trajectory is not an object")?
        .insert("messages".into(), serde_json::json!([]));
    let data = serde_json::from_value::<TrajectoryData>(value)
        .map_err(|e| format!("Failed to parse trajectory metadata {:?}: {e}", path))?;
    entry_from_trajectory_metadata(
        dir,
        path,
        data,
        source,
        Some(source_hash),
        message_count,
        metrics,
    )
}

fn entry_from_trajectory_metadata(
    dir: &Path,
    path: &Path,
    data: TrajectoryData,
    source: TrajectorySourceIdentity,
    source_hash: Option<[u8; 32]>,
    message_count: usize,
    metrics: &crate::chat::trajectories::TrajectoryMetrics,
) -> Result<TrajectoryIndexEntry, String> {
    if data.id.is_empty() || data.created_at.is_empty() {
        return Err(format!(
            "Trajectory {:?} is missing required metadata",
            path
        ));
    }
    let bare_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("Trajectory path has no UTF-8 file name: {:?}", path))?
        .to_string();
    if bare_name == TRAJECTORY_INDEX_FILE || !bare_name.ends_with(".json") {
        return Err(format!("Not a trajectory JSON file: {:?}", path));
    }
    let file_name = path
        .strip_prefix(dir)
        .ok()
        .and_then(|rel| rel.to_str())
        .map(|rel| rel.replace('\\', "/"))
        .filter(|rel| index_entry_file_name_is_valid(rel))
        .unwrap_or(bare_name);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| format!("Trajectory path has no UTF-8 file stem: {:?}", path))?;
    if stem != data.id {
        return Err(format!(
            "Trajectory id mismatch for {:?}: expected {}, found {}",
            path, stem, data.id
        ));
    }
    let (file_len, file_modified_unix_ms) = file_metadata(path)?;
    let (total_lines_added, total_lines_removed) = metrics.line_changes;
    let (tasks_total, tasks_done, tasks_failed) = metrics.task_progress;
    let token_totals = &metrics.token_totals;
    let parent_id = data
        .extra
        .get("parent_id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let link_type = data
        .extra
        .get("link_type")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let root_chat_id = data
        .extra
        .get("root_chat_id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let created_by = super::trajectories::stored_chat_owner(data.extra.get("created_by"))
        .map_err(|error| format!("Trajectory {path:?} has an invalid created_by: {error}"))?;
    let is_title_generated = data
        .extra
        .get("isTitleGenerated")
        .or_else(|| data.extra.get("is_title_generated"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let worktree = data
        .extra
        .get("worktree")
        .and_then(|v| serde_json::from_value::<WorktreeMeta>(v.clone()).ok());
    let waiting_for_card_ids = data
        .extra
        .get("waiting_for_card_ids")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .unwrap_or_default();
    let displayable_chat = trajectory_metadata_is_displayable_chat(Some(&data.mode), &data.extra);

    let (recovery_state, recovery_projection_error) =
        recovery_projection_from_value(data.extra.get("recovery"));

    Ok(TrajectoryIndexEntry {
        recovery_state,
        recovery_projection_version: RECOVERY_PROJECTION_VERSION,
        recovery_projection_error,
        work: Some(CompactWorkMetadata {
            records: [],
            provenance_complete: false,
            source_revision: data
                .extra
                .get("version")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            measured_tokens: metrics.measured_tokens,
            needs_compaction: false,
        }),
        work_ref: Some(WorkReference {
            version: 1,
            state: if source_hash.is_some() {
                WorkReferenceState::SourceBound
            } else {
                WorkReferenceState::Unresolved
            },
            source_sha256: source_hash,
            revision: data
                .extra
                .get("version")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
        }),
        id: data.id,
        file_name,
        source: TrajectoryIndexSource::from(&source),
        created_at: data.created_at.clone(),
        updated_at: if data.updated_at.is_empty() {
            data.created_at.clone()
        } else {
            data.updated_at
        },
        title: trajectory_meta_title(&data.title),
        model: data.model,
        mode: data.mode,
        message_count,
        unused: Some(!metrics.used),
        authors: metrics.authors.clone(),
        parent_id,
        link_type,
        root_chat_id,
        created_by,
        is_title_generated,
        worktree,
        total_lines_added,
        total_lines_removed,
        tasks_total,
        tasks_done,
        tasks_failed,
        total_prompt_tokens: token_totals.prompt_tokens,
        total_completion_tokens: token_totals.completion_tokens,
        total_tokens: token_totals.total_tokens,
        total_cache_read_tokens: token_totals.cache_read_tokens,
        total_cache_creation_tokens: token_totals.cache_creation_tokens,
        total_cost_usd: token_totals.cost_usd,
        displayable_chat,
        waiting_for_card_ids,
        file_len,
        file_modified_unix_ms,
    })
}

fn recovery_projection_from_value(
    value: Option<&serde_json::Value>,
) -> (Option<RecoveryState>, bool) {
    match value {
        Some(value) if !value.is_null() => {
            match serde_json::from_value::<RecoveryRecord>(value.clone()) {
                Ok(mut record) => {
                    record.interrupt_on_reload();
                    (Some(record.state), false)
                }
                Err(_) => (None, true),
            }
        }
        _ => (None, false),
    }
}

#[derive(Deserialize)]
struct TrajectoryRecoveryProjection {
    id: String,
    #[serde(default)]
    recovery: Option<serde_json::Value>,
    #[serde(default)]
    messages: Vec<MessageKind>,
}

#[derive(Deserialize)]
struct MessageKind {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    event: Option<serde_json::Value>,
}

fn hydrate_unchanged_recovery_projection(
    dir: &Path,
    entry: &TrajectoryIndexEntry,
) -> Option<TrajectoryIndexEntry> {
    let path = recovery_projection_path(dir, entry)?;
    let before = regular_file_generation(&path).ok()??;
    if before.file_len != entry.file_len
        || before
            .file_modified_at
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis()
            != u128::try_from(entry.file_modified_unix_ms).ok()?
    {
        return None;
    }
    let content = std::fs::read(&path).ok()?;
    let projection: TrajectoryRecoveryProjection = serde_json::from_slice(&content).ok()?;
    if projection.id != entry.id || regular_file_generation(&path).ok()?.as_ref() != Some(&before) {
        return None;
    }
    let (recovery_state, recovery_projection_error) =
        recovery_projection_from_value(projection.recovery.as_ref());
    let mut hydrated = entry.clone();
    hydrated.recovery_state = recovery_state;
    hydrated.recovery_projection_error = recovery_projection_error;
    hydrated.recovery_projection_version = RECOVERY_PROJECTION_VERSION;
    hydrated.unused = Some(projection.messages.iter().all(|message| {
        super::unused::is_setup_note(
            message.role.as_deref(),
            message.tool_call_id.as_deref(),
            message.event.as_ref(),
        )
    }));
    Some(hydrated)
}

fn recovery_projection_path(dir: &Path, entry: &TrajectoryIndexEntry) -> Option<PathBuf> {
    validate_trajectory_index_entry(entry).ok()?;
    let path = trajectory_file_path_for_entry(dir, entry);
    if path.file_stem()?.to_str()? != entry.id {
        return None;
    }
    let parent = path.parent()?;
    if parent != dir {
        let metadata = std::fs::symlink_metadata(parent).ok()?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return None;
        }
    }
    Some(path)
}

pub async fn read_trajectory_index(dir: &Path) -> Result<Option<TrajectoryIndex>, String> {
    read_trajectory_index_with_counter_scope(dir, &GLOBAL_TRAJECTORY_INDEX_LISTING_COUNTER_SCOPE)
        .await
}

async fn read_trajectory_index_with_counter_scope(
    dir: &Path,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<Option<TrajectoryIndex>, String> {
    if !perf_diagnostics::is_enabled() {
        return read_trajectory_index_inner(dir, listing_counter_scope).await;
    }
    let path = trajectory_index_path(dir);
    let span = perf_diagnostics::span(PerfComponent::TrajectoryIndexRead, None, Some(&path));
    let result = read_trajectory_index_inner(dir, listing_counter_scope).await;
    span.finish(
        if result.is_ok() {
            PerfOutcome::Success
        } else {
            PerfOutcome::Failure
        },
        None,
        result
            .as_ref()
            .ok()
            .and_then(|index| index.as_ref())
            .map(|index| index.entries.len() as u64),
        None,
        None,
    );
    result
}

async fn read_trajectory_index_inner(
    dir: &Path,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<Option<TrajectoryIndex>, String> {
    listing_counter_scope.record_index_read();
    let path = trajectory_index_path(dir);
    let load_dir = dir.to_path_buf();
    let loaded =
        tokio::task::spawn_blocking(move || read_persisted_trajectory_index_sync(&load_dir))
            .await
            .map_err(|e| format!("Trajectory index parse task failed for {:?}: {e}", path))??;
    Ok(loaded.map(|loaded| {
        let mut index = loaded.index;
        index.baseline = Some(Arc::new(index.clone()));
        index
    }))
}

pub async fn write_trajectory_index_atomic(
    dir: &Path,
    index: &TrajectoryIndex,
) -> Result<(), String> {
    let result = write_trajectory_index_atomic_owned(dir, index.clone()).await;
    if result.is_ok() {
        crate::coordination::catalog_cache::invalidate_sources();
    }
    result
}

async fn write_trajectory_index_atomic_owned(
    dir: &Path,
    index: TrajectoryIndex,
) -> Result<(), String> {
    let result = if !perf_diagnostics::is_enabled() {
        write_trajectory_index_atomic_owned_inner(dir, index).await
    } else {
        let path = trajectory_index_path(dir);
        let entry_count = index.entries.len() as u64;
        let span = perf_diagnostics::span(PerfComponent::TrajectoryIndexWrite, None, Some(&path));
        let result = write_trajectory_index_atomic_owned_inner(dir, index).await;
        span.finish(
            if result.is_ok() {
                PerfOutcome::Success
            } else {
                PerfOutcome::Failure
            },
            None,
            Some(entry_count),
            None,
            None,
        );
        result
    };
    if result.is_ok() {
        invalidate_legacy_trajectory_index_cache(dir).await;
    }
    result
}

async fn write_trajectory_index_atomic_owned_inner(
    dir: &Path,
    index: TrajectoryIndex,
) -> Result<(), String> {
    write_trajectory_index_atomic_owned_inner_with_rename_failure(dir, index, false).await
}

// Caller holds .index.json.lock. Derive only the caller's edits, never treat
// entries absent from an old snapshot as removals of another writer's commits.
// Rebase on the checkpoint and the journal prefix the caller observed; the
// replay below retains the rule that newer journal commits win conflicts.
// A snapshot without read provenance is additive, not authority to delete
// entries it never observed (e.g. a freshly rebuilt or deserialized snapshot).
fn rebase_checkpoint_snapshot_sync(
    dir: &Path,
    mut supplied: TrajectoryIndex,
) -> Result<TrajectoryIndex, String> {
    let mut current = match read_trajectory_index_sync(dir) {
        Ok(Some(current)) => current,
        Ok(None) => return Ok(supplied),
        // A rebuild can repair a corrupt checkpoint, but a read-derived
        // snapshot must not silently replace one that became unreadable.
        Err(_) if supplied.baseline.is_none() => return Ok(supplied),
        Err(error) => return Err(error),
    };
    // The caller may already have observed journal entries that have not yet
    // been compacted. Seed those before applying its delta, otherwise unchanged
    // entries would disappear when the subsequent replay skips its watermark.
    let observed_seq = supplied
        .baseline
        .as_ref()
        .map(|base| base.applied_seq)
        .unwrap_or(supplied.applied_seq);
    let bytes = read_trajectory_index_journal_tail_sync(&trajectory_index_journal_path(dir), 0)?;
    let scan = scan_trajectory_index_journal(&bytes)?;
    let observed: Vec<_> = scan
        .records
        .into_iter()
        .filter(|record| record.seq <= observed_seq)
        .collect();
    let watermark = current.applied_seq;
    replay_journal_records(&mut current, &observed, watermark);
    let baseline = supplied.baseline.take();
    let baseline_entries = baseline
        .as_ref()
        .map(|base| base.entries.as_slice())
        .unwrap_or(&[]);
    let (upserts, removes) = trajectory_index_delta(baseline_entries, &supplied);
    let changed: HashSet<&str> = upserts
        .iter()
        .map(|entry| entry.id.as_str())
        .chain(removes.iter().map(String::as_str))
        .collect();
    current
        .entries
        .retain(|entry| !changed.contains(entry.id.as_str()));
    current.entries.extend(upserts);
    // Skipped files need the same three-way merge, keyed by relative filename.
    let empty = Vec::new();
    let old_skipped = baseline
        .as_ref()
        .map(|base| &base.skipped_files)
        .unwrap_or(&empty);
    let old: HashMap<&str, &TrajectoryIndexSkippedFile> = old_skipped
        .iter()
        .map(|entry| (entry.file_name.as_str(), entry))
        .collect();
    let new: HashMap<&str, &TrajectoryIndexSkippedFile> = supplied
        .skipped_files
        .iter()
        .map(|entry| (entry.file_name.as_str(), entry))
        .collect();
    current
        .skipped_files
        .retain(|entry| old.get(entry.file_name.as_str()) == new.get(entry.file_name.as_str()));
    current.skipped_files.extend(
        supplied
            .skipped_files
            .iter()
            .filter(|entry| old.get(entry.file_name.as_str()) != Some(entry))
            .cloned(),
    );
    current.updated_at = supplied.updated_at;
    current.applied_seq = current.applied_seq.max(observed_seq);
    Ok(current)
}

async fn write_trajectory_index_atomic_owned_inner_with_rename_failure(
    dir: &Path,
    index: TrajectoryIndex,
    force_rename_failure: bool,
) -> Result<(), String> {
    let dir = dir.to_path_buf();
    // Keep the entire checkpoint transaction in one blocking task: no file-lock
    // guard crosses an await, and callers must obey TRAJECTORY_INDEX_LOCK_ORDER.
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("Failed to create trajectory directory {:?}: {error}", dir))?;
        with_trajectory_index_file_lock(&dir, INDEX_LOCK_TIMEOUT, INDEX_LOCK_RETRY, None, || {
            let mut index = rebase_checkpoint_snapshot_sync(&dir, index)?;
            // A writer may have appended since this snapshot was read. Preserve
            // those commits before replacing the checkpoint and clearing the log.
            let bytes =
                read_trajectory_index_journal_tail_sync(&trajectory_index_journal_path(&dir), 0)?;
            let scan = scan_trajectory_index_journal(&bytes)?;
            let watermark = index.applied_seq;
            replay_journal_records(&mut index, &scan.records, watermark);
            write_trajectory_index_atomic_sync_with_rename_failure(
                &dir,
                &index,
                force_rename_failure,
            )?;
            truncate_trajectory_index_journal_sync(&dir)
        })
    })
    .await
    .map_err(|error| format!("Trajectory index checkpoint task failed: {error}"))?
}

pub fn index_entry_file_name_is_valid(file_name: &str) -> bool {
    if file_name.contains('\\')
        || file_name.contains(':')
        || file_name.starts_with('/')
        || !file_name.ends_with(".json")
    {
        return false;
    }
    let mut parts = file_name.split('/');
    let (Some(first), second, None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let (folder, name) = match second {
        Some(name) => (Some(first), name),
        None => (None, first),
    };
    if name.is_empty() || name == TRAJECTORY_INDEX_FILE || name.starts_with('.') {
        return false;
    }
    match folder {
        Some(folder) => {
            !folder.is_empty() && folder != "." && folder != ".." && !folder.contains('/')
        }
        None => true,
    }
}

pub async fn trajectory_index_entry_is_fresh(dir: &Path, entry: &TrajectoryIndexEntry) -> bool {
    if !index_entry_file_name_is_valid(&entry.file_name) {
        return false;
    }
    let path = trajectory_file_path_for_entry(dir, entry);
    let stem_matches = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem == entry.id);
    if !stem_matches {
        return false;
    }
    let metadata = match fs::symlink_metadata(&path).await {
        Ok(metadata) => metadata,
        Err(_) => return false,
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return false;
    }
    let modified_ms = match unix_modified_ms(&metadata) {
        Ok(ms) => ms,
        Err(_) => return false,
    };
    metadata.len() == entry.file_len && modified_ms == entry.file_modified_unix_ms
}

pub async fn upsert_trajectory_index_entry(
    dir: &Path,
    entry: TrajectoryIndexEntry,
) -> Result<(), String> {
    upsert_trajectory_index_entry_if(dir, entry, || true)
        .await
        .map(|_| ())
}

async fn upsert_trajectory_index_entry_if(
    dir: &Path,
    entry: TrajectoryIndexEntry,
    current: impl FnOnce() -> bool + Send,
) -> Result<bool, String> {
    let diagnostics_enabled = perf_diagnostics::is_enabled();
    let lock_span = diagnostics_enabled.then(|| {
        let index_path = trajectory_index_path(dir);
        perf_diagnostics::span(
            PerfComponent::TrajectoryIndexLockWait,
            Some(&entry.id),
            Some(&index_path),
        )
    });
    let lock = get_trajectory_index_lock(dir).await;
    let _guard = lock.lock().await;
    if let Some(lock_span) = lock_span {
        lock_span.finish(PerfOutcome::Success, None, None, None, None);
    }
    let mut index = match read_trajectory_index(dir).await {
        Ok(Some(index)) => index,
        Ok(None) | Err(_) => {
            let (entries, skipped_files) = scan_trajectory_index_data(dir, None).await?;
            TrajectoryIndex {
                schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
                updated_at: Utc::now().to_rfc3339(),
                entries,
                skipped_files,
                applied_seq: 0,
                baseline: None,
                needs_compaction: false,
            }
        }
    };
    if !current() {
        return Ok(false);
    }
    crate::coordination::catalog_cache::publish_session(&entry.id);
    index.entries.retain(|existing| existing.id != entry.id);
    index
        .skipped_files
        .retain(|skipped| skipped.file_name != entry.file_name);
    index.entries.push(entry);
    index.updated_at = Utc::now().to_rfc3339();
    write_trajectory_index_atomic_owned(dir, index).await?;
    Ok(true)
}

pub(super) async fn upsert_current_trajectory_index_entry(
    coordinator: &TrajectoryIndexCoordinator,
    dir: &Path,
    entry: TrajectoryIndexEntry,
    current: impl FnOnce() -> bool + Send,
) -> Result<bool, String> {
    if trajectory_index_coordinator_rollout_enabled() {
        coordinator.upsert_if(dir, entry, current).await
    } else {
        upsert_trajectory_index_entry_if(dir, entry, current).await
    }
}

pub async fn upsert_trajectory_index_entry_with_rollout(
    coordinator: &TrajectoryIndexCoordinator,
    dir: &Path,
    entry: TrajectoryIndexEntry,
) -> Result<(), String> {
    if trajectory_index_coordinator_rollout_enabled() {
        coordinator.upsert(dir, entry).await
    } else {
        upsert_trajectory_index_entry(dir, entry).await
    }
}

pub async fn upsert_trajectory_index_entry_from_owned_value_with_rollout(
    coordinator: &TrajectoryIndexCoordinator,
    dir: &Path,
    path: &Path,
    value: serde_json::Value,
    source_hint: Option<TrajectorySourceIdentity>,
) -> Result<(), String> {
    // This caller supplies an in-memory value, not the exact committed bytes.
    // Do not bind metadata A to a racing on-disk hash B.
    let source_hash = None;
    upsert_trajectory_index_entry_from_committed_value(
        coordinator,
        dir,
        path,
        value,
        source_hint,
        source_hash,
    )
    .await
}

pub async fn upsert_trajectory_index_entry_from_committed_value(
    coordinator: &TrajectoryIndexCoordinator,
    dir: &Path,
    path: &Path,
    value: serde_json::Value,
    source_hint: Option<TrajectorySourceIdentity>,
    source_hash: Option<[u8; 32]>,
) -> Result<(), String> {
    let dir_owned = dir.to_path_buf();
    let path_owned = path.to_path_buf();
    let entry = tokio::task::spawn_blocking(move || {
        entry_from_owned_trajectory_value(&dir_owned, &path_owned, value, source_hint, source_hash)
    })
    .await
    .map_err(|e| format!("Trajectory index entry task failed for {:?}: {e}", path))??;
    upsert_trajectory_index_entry_with_rollout(coordinator, dir, entry).await
}

pub async fn upsert_trajectory_index_entry_from_value(
    dir: &Path,
    path: &Path,
    value: &serde_json::Value,
    source_hint: Option<TrajectorySourceIdentity>,
) -> Result<(), String> {
    let entry = entry_from_trajectory_value(dir, path, value, source_hint, None)?;
    upsert_trajectory_index_entry(dir, entry).await
}

pub async fn upsert_trajectory_index_entry_from_owned_value(
    dir: &Path,
    path: &Path,
    value: serde_json::Value,
    source_hint: Option<TrajectorySourceIdentity>,
) -> Result<(), String> {
    let dir_owned = dir.to_path_buf();
    let path_owned = path.to_path_buf();
    let entry = tokio::task::spawn_blocking(move || {
        entry_from_trajectory_value(&dir_owned, &path_owned, &value, source_hint, None)
    })
    .await
    .map_err(|e| format!("Trajectory index entry task failed for {:?}: {e}", path))??;
    upsert_trajectory_index_entry(dir, entry).await
}

pub async fn remove_trajectory_index_entries(
    dir: &Path,
    chat_ids: &HashSet<String>,
) -> Result<(), String> {
    if chat_ids.is_empty() {
        return Ok(());
    }
    let diagnostics_enabled = perf_diagnostics::is_enabled();
    let lock_span = diagnostics_enabled.then(|| {
        let index_path = trajectory_index_path(dir);
        perf_diagnostics::span(
            PerfComponent::TrajectoryIndexLockWait,
            None,
            Some(&index_path),
        )
    });
    let lock = get_trajectory_index_lock(dir).await;
    let _guard = lock.lock().await;
    if let Some(lock_span) = lock_span {
        lock_span.finish(PerfOutcome::Success, None, None, None, None);
    }
    let mut index = match read_trajectory_index(dir).await? {
        Some(index) => index,
        None => return Ok(()),
    };
    let before = index.entries.len();
    index.entries.retain(|entry| !chat_ids.contains(&entry.id));
    if index.entries.len() == before {
        return Ok(());
    }
    index.updated_at = Utc::now().to_rfc3339();
    write_trajectory_index_atomic_owned(dir, index).await
}

pub async fn remove_trajectory_index_entries_with_rollout(
    coordinator: &TrajectoryIndexCoordinator,
    dir: &Path,
    chat_ids: &HashSet<String>,
) -> Result<(), String> {
    if trajectory_index_coordinator_rollout_enabled() {
        coordinator.remove(dir, chat_ids.clone()).await
    } else {
        remove_trajectory_index_entries(dir, chat_ids).await
    }
}

pub async fn remove_trajectory_index_entry_with_rollout(
    coordinator: &TrajectoryIndexCoordinator,
    dir: &Path,
    chat_id: &str,
) -> Result<(), String> {
    remove_trajectory_index_entries_with_rollout(
        coordinator,
        dir,
        &HashSet::from([chat_id.to_string()]),
    )
    .await
}

#[cfg(test)]
pub async fn list_trajectory_entries_with_rollout_for(
    coordinator: &TrajectoryIndexCoordinator,
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
    caller: TrajectoryIndexListingCaller,
) -> Result<Vec<TrajectoryIndexEntry>, String> {
    let entries =
        list_trajectory_entries_with_rollout_shared_for(coordinator, dir, source_hint, caller)
            .await?;
    Ok(Arc::try_unwrap(entries).unwrap_or_else(|entries| (*entries).clone()))
}

pub async fn list_trajectory_entries_with_rollout_shared_for(
    coordinator: &TrajectoryIndexCoordinator,
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
    caller: TrajectoryIndexListingCaller,
) -> Result<Arc<Vec<TrajectoryIndexEntry>>, String> {
    coordinator.record_listing_caller(caller);
    if trajectory_index_coordinator_rollout_enabled() {
        coordinator
            .list_metadata_entries_shared(dir, source_hint)
            .await
    } else {
        list_trajectory_entries_from_index_or_rebuild_with_counter_scope(
            dir,
            source_hint,
            &coordinator.listing_counter_scope,
        )
        .await
        .map(Arc::new)
    }
}

fn dedupe_entries_by_id(entries: Vec<TrajectoryIndexEntry>) -> Vec<TrajectoryIndexEntry> {
    let mut position_by_id: HashMap<String, usize> = HashMap::new();
    let mut deduped: Vec<TrajectoryIndexEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        match position_by_id.get(&entry.id) {
            Some(&position) => {
                if entry.file_modified_unix_ms > deduped[position].file_modified_unix_ms {
                    deduped[position] = entry;
                }
            }
            None => {
                position_by_id.insert(entry.id.clone(), deduped.len());
                deduped.push(entry);
            }
        }
    }
    deduped
}

struct DiskTrajectoryFile {
    file_name: String,
    file_len: u64,
    file_modified_unix_ms: i64,
}

fn scan_trajectory_dir_files_sync(
    dir: &Path,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<Vec<DiskTrajectoryFile>, String> {
    listing_counter_scope.record_directory_scan();
    let read_dir = match std::fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "Failed to read trajectory directory {:?}: {error}",
                dir
            ));
        }
    };
    let mut scan_targets = vec![(dir.to_path_buf(), None)];
    for entry in read_dir.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() && !file_type.is_symlink() && !name.starts_with('.') {
            scan_targets.push((entry.path(), Some(name)));
        }
    }
    let mut files = Vec::new();
    for (scan_dir, prefix) in scan_targets {
        let Ok(entries) = std::fs::read_dir(scan_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_name) = entry.file_name().into_string() else {
                continue;
            };
            if crate::python_tool::workspace::is_python_workspace_path(&entry.path()) {
                continue;
            }
            if file_name == TRAJECTORY_INDEX_FILE
                || file_name.starts_with('.')
                || !file_name.ends_with(".json")
            {
                continue;
            }
            let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                continue;
            }
            let Ok(file_modified_unix_ms) = unix_modified_ms(&metadata) else {
                continue;
            };
            let file_name = prefix
                .as_ref()
                .map(|prefix| format!("{prefix}/{file_name}"))
                .unwrap_or(file_name);
            files.push(DiskTrajectoryFile {
                file_name,
                file_len: metadata.len(),
                file_modified_unix_ms,
            });
        }
    }
    Ok(files)
}

fn read_and_index_single_trajectory_sync(
    dir: &Path,
    path: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
) -> SingleTrajectoryIndexResult {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
        _ => return SingleTrajectoryIndexResult::TransientFailure,
    };
    if metadata.len() == 0 {
        return SingleTrajectoryIndexResult::TransientFailure;
    }
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(_) => return SingleTrajectoryIndexResult::TransientFailure,
    };
    let value = match serde_json::from_str::<serde_json::Value>(&content) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!("Failed to parse trajectory {:?}: {}", path, error);
            return SingleTrajectoryIndexResult::Skipped;
        }
    };
    if value
        .get("link_type")
        .and_then(|value| value.as_str())
        .is_some_and(|link_type| link_type.starts_with("internal:"))
    {
        return SingleTrajectoryIndexResult::Skipped;
    }
    match entry_from_trajectory_value(
        dir,
        path,
        &value,
        source_hint,
        Some(source_sha256(content.as_bytes())),
    ) {
        Ok(entry) => SingleTrajectoryIndexResult::Indexed(entry),
        Err(error) => {
            tracing::debug!("Skipping non-indexable trajectory {:?}: {}", path, error);
            SingleTrajectoryIndexResult::Skipped
        }
    }
}

fn scan_trajectory_index_data_sync(
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<(Vec<TrajectoryIndexEntry>, Vec<TrajectoryIndexSkippedFile>), String> {
    let disk_files = scan_trajectory_dir_files_sync(dir, listing_counter_scope)?;
    let mut entries = Vec::new();
    let mut skipped_files = Vec::new();
    for disk in disk_files {
        let path = dir.join(&disk.file_name);
        match read_and_index_single_trajectory_sync(dir, &path, source_hint.clone()) {
            SingleTrajectoryIndexResult::Indexed(entry) => entries.push(entry),
            SingleTrajectoryIndexResult::Skipped => {
                skipped_files.push(TrajectoryIndexSkippedFile {
                    file_name: disk.file_name,
                    file_len: disk.file_len,
                    file_modified_unix_ms: disk.file_modified_unix_ms,
                })
            }
            SingleTrajectoryIndexResult::TransientFailure => {}
        }
    }
    Ok((dedupe_entries_by_id(entries), skipped_files))
}

async fn scan_trajectory_dir_files(
    dir: &Path,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<Vec<DiskTrajectoryFile>, String> {
    listing_counter_scope.record_directory_scan();
    let dir = dir.to_path_buf();
    let dir_for_err = dir.clone();
    tokio::task::spawn_blocking(move || {
        let read_dir = match std::fs::read_dir(&dir) {
            Ok(read_dir) => read_dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(format!(
                    "Failed to read trajectory directory {:?}: {e}",
                    dir
                ));
            }
        };
        let mut scan_targets: Vec<(std::path::PathBuf, Option<String>)> = vec![(dir.clone(), None)];
        for entry in read_dir.flatten() {
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(_) => continue,
            };
            if name.starts_with('.') {
                continue;
            }
            match entry.file_type() {
                Ok(file_type) if file_type.is_dir() && !file_type.is_symlink() => {
                    scan_targets.push((entry.path(), Some(name)));
                }
                _ => {}
            }
        }

        let mut files = Vec::new();
        for (scan_dir, prefix) in scan_targets {
            let scan_read_dir = match std::fs::read_dir(&scan_dir) {
                Ok(read_dir) => read_dir,
                Err(_) => continue,
            };
            for entry in scan_read_dir {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(_) => continue,
                };
                let file_name = match entry.file_name().into_string() {
                    Ok(name) => name,
                    Err(_) => continue,
                };
                if crate::python_tool::workspace::is_python_workspace_path(&entry.path()) {
                    continue;
                }
                if file_name == TRAJECTORY_INDEX_FILE
                    || file_name.starts_with('.')
                    || !file_name.ends_with(".json")
                {
                    continue;
                }
                let metadata = match std::fs::symlink_metadata(entry.path()) {
                    Ok(metadata) => metadata,
                    Err(_) => continue,
                };
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    continue;
                }
                let file_modified_unix_ms = match unix_modified_ms(&metadata) {
                    Ok(ms) => ms,
                    Err(_) => continue,
                };
                let relative_name = match &prefix {
                    Some(prefix) => format!("{prefix}/{file_name}"),
                    None => file_name,
                };
                files.push(DiskTrajectoryFile {
                    file_name: relative_name,
                    file_len: metadata.len(),
                    file_modified_unix_ms,
                });
            }
        }
        Ok(files)
    })
    .await
    .map_err(|e| format!("Failed to scan trajectory directory {:?}: {e}", dir_for_err))?
}

async fn read_and_index_single_trajectory(
    dir: &Path,
    path: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
) -> SingleTrajectoryIndexResult {
    const INTERNAL_LINK_TAIL_BYTES: u64 = 64 * 1024;

    let mut file = match fs::File::open(path).await {
        Ok(file) => file,
        Err(_) => return SingleTrajectoryIndexResult::TransientFailure,
    };
    let file_len = match file.metadata().await {
        Ok(metadata) => metadata.len(),
        Err(_) => return SingleTrajectoryIndexResult::TransientFailure,
    };
    let tail_start = file_len.saturating_sub(INTERNAL_LINK_TAIL_BYTES);
    if file.seek(SeekFrom::Start(tail_start)).await.is_err() {
        return SingleTrajectoryIndexResult::TransientFailure;
    }
    let mut tail = Vec::new();
    if file.read_to_end(&mut tail).await.is_err() {
        return SingleTrajectoryIndexResult::TransientFailure;
    }
    let tail = String::from_utf8_lossy(&tail);
    if tail.lines().any(|line| {
        let Some(value) = line
            .strip_suffix(',')
            .unwrap_or(line)
            .strip_prefix("  \"link_type\": ")
        else {
            return false;
        };
        serde_json::from_str::<String>(value).is_ok_and(|value| value.starts_with("internal:"))
    }) {
        return SingleTrajectoryIndexResult::Skipped;
    }

    let content = match fs::read_to_string(path).await {
        Ok(content) => content,
        Err(_) => return SingleTrajectoryIndexResult::TransientFailure,
    };
    let dir = dir.to_path_buf();
    let path = path.to_path_buf();
    match tokio::task::spawn_blocking(move || {
        let value = serde_json::from_str::<serde_json::Value>(&content).map_err(|e| {
            tracing::warn!("Failed to parse trajectory {:?}: {}", path, e);
        })?;
        if value
            .get("link_type")
            .and_then(|value| value.as_str())
            .is_some_and(|link_type| link_type.starts_with("internal:"))
        {
            return Err(());
        }
        entry_from_trajectory_value(
            &dir,
            &path,
            &value,
            source_hint,
            Some(source_sha256(content.as_bytes())),
        )
        .map_err(|e| {
            tracing::debug!("Skipping non-indexable trajectory {:?}: {}", path, e);
        })
    })
    .await
    {
        Ok(Ok(entry)) => SingleTrajectoryIndexResult::Indexed(entry),
        Ok(Err(())) => SingleTrajectoryIndexResult::Skipped,
        Err(_) => SingleTrajectoryIndexResult::TransientFailure,
    }
}

enum SingleTrajectoryIndexResult {
    Indexed(TrajectoryIndexEntry),
    Skipped,
    TransientFailure,
}

async fn scan_trajectory_index_data(
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
) -> Result<(Vec<TrajectoryIndexEntry>, Vec<TrajectoryIndexSkippedFile>), String> {
    let disk_files =
        scan_trajectory_dir_files(dir, &GLOBAL_TRAJECTORY_INDEX_LISTING_COUNTER_SCOPE).await?;
    let mut entries = Vec::new();
    let mut skipped_files = Vec::new();
    for disk in disk_files {
        let path = dir.join(&disk.file_name);
        match read_and_index_single_trajectory(dir, &path, source_hint.clone()).await {
            SingleTrajectoryIndexResult::Indexed(entry) => entries.push(entry),
            SingleTrajectoryIndexResult::Skipped => {
                skipped_files.push(TrajectoryIndexSkippedFile {
                    file_name: disk.file_name,
                    file_len: disk.file_len,
                    file_modified_unix_ms: disk.file_modified_unix_ms,
                });
            }
            SingleTrajectoryIndexResult::TransientFailure => {}
        }
    }
    Ok((dedupe_entries_by_id(entries), skipped_files))
}

pub async fn rebuild_trajectory_index_from_disk(
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
) -> Result<Vec<TrajectoryIndexEntry>, String> {
    if !perf_diagnostics::is_enabled() {
        return rebuild_trajectory_index_from_disk_inner(dir, source_hint).await;
    }
    let index_path = trajectory_index_path(dir);
    let span = perf_diagnostics::span(
        PerfComponent::TrajectoryIndexRebuild,
        None,
        Some(&index_path),
    );
    let result = rebuild_trajectory_index_from_disk_inner(dir, source_hint).await;
    span.finish(
        if result.is_ok() {
            PerfOutcome::Success
        } else {
            PerfOutcome::Failure
        },
        None,
        result.as_ref().ok().map(|entries| entries.len() as u64),
        None,
        None,
    );
    result
}

async fn rebuild_trajectory_index_from_disk_inner(
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
) -> Result<Vec<TrajectoryIndexEntry>, String> {
    let diagnostics_enabled = perf_diagnostics::is_enabled();
    let lock_span = diagnostics_enabled.then(|| {
        let index_path = trajectory_index_path(dir);
        perf_diagnostics::span(
            PerfComponent::TrajectoryIndexLockWait,
            None,
            Some(&index_path),
        )
    });
    let lock = get_trajectory_index_lock(dir).await;
    let _guard = lock.lock().await;
    if let Some(lock_span) = lock_span {
        lock_span.finish(PerfOutcome::Success, None, None, None, None);
    }
    let baseline = read_trajectory_index(dir)
        .await
        .ok()
        .flatten()
        .and_then(|index| index.baseline);
    let (entries, skipped_files) = scan_trajectory_index_data(dir, source_hint).await?;
    let index = TrajectoryIndex {
        schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
        updated_at: Utc::now().to_rfc3339(),
        entries: entries.clone(),
        skipped_files,
        applied_seq: 0,
        baseline,
        needs_compaction: false,
    };
    write_trajectory_index_atomic_owned(dir, index).await?;
    Ok(entries)
}

pub async fn list_trajectory_entries_from_index_or_rebuild(
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
) -> Result<Vec<TrajectoryIndexEntry>, String> {
    list_trajectory_entries_from_index_or_rebuild_with_counter_scope(
        dir,
        source_hint,
        &GLOBAL_TRAJECTORY_INDEX_LISTING_COUNTER_SCOPE,
    )
    .await
}

async fn list_trajectory_entries_from_index_or_rebuild_with_counter_scope(
    dir: &Path,
    source_hint: Option<TrajectorySourceIdentity>,
    listing_counter_scope: &TrajectoryIndexListingCounterScope,
) -> Result<Vec<TrajectoryIndexEntry>, String> {
    let cached = {
        let mut cache = legacy_trajectory_index_cache().lock().await;
        if let Some(entry) = cache.get_mut(dir) {
            entry.last_access = next_trajectory_index_cache_access_stamp();
            Some(entry.clone())
        } else {
            None
        }
    };
    if let Some(cached) = cached {
        if let Ok(true) = cached_index_is_fresh(
            dir,
            index_file_names(&cached.index),
            cached.generation.clone(),
        )
        .await
        {
            listing_counter_scope.record_listing_cache_hit();
            return Ok(cached.index.entries);
        }
    }
    let diagnostics_enabled = perf_diagnostics::is_enabled();
    let lock_span = diagnostics_enabled.then(|| {
        let index_path = trajectory_index_path(dir);
        perf_diagnostics::span(
            PerfComponent::TrajectoryIndexLockWait,
            None,
            Some(&index_path),
        )
    });
    let lock = get_trajectory_index_lock(dir).await;
    let _guard = lock.lock().await;
    if let Some(lock_span) = lock_span {
        lock_span.finish(PerfOutcome::Success, None, None, None, None);
    }
    let disk_files = scan_trajectory_dir_files(dir, listing_counter_scope).await?;

    let (existing_entries, existing_skipped, index_unreadable, baseline) =
        match read_trajectory_index_with_counter_scope(dir, listing_counter_scope).await {
            Ok(Some(index)) => (index.entries, index.skipped_files, false, index.baseline),
            Ok(None) => (Vec::new(), Vec::new(), false, None),
            Err(_) => (Vec::new(), Vec::new(), true, None),
        };

    let skipped_by_file: HashMap<String, TrajectoryIndexSkippedFile> = existing_skipped
        .into_iter()
        .map(|skipped| (skipped.file_name.clone(), skipped))
        .collect();

    let by_file: HashMap<String, TrajectoryIndexEntry> = existing_entries
        .into_iter()
        .map(|entry| (entry.file_name.clone(), entry))
        .collect();

    let mut new_entries: Vec<TrajectoryIndexEntry> = Vec::with_capacity(disk_files.len());
    let mut new_skipped = Vec::new();
    let mut content_changed = index_unreadable;

    for disk in &disk_files {
        if let Some(entry) = by_file.get(&disk.file_name) {
            if entry.file_len == disk.file_len
                && entry.file_modified_unix_ms == disk.file_modified_unix_ms
            {
                if entry.recovery_projection_version == RECOVERY_PROJECTION_VERSION {
                    new_entries.push(entry.clone());
                    continue;
                }
                let dir = dir.to_path_buf();
                let entry = entry.clone();
                if let Ok(Some(hydrated)) = tokio::task::spawn_blocking(move || {
                    hydrate_unchanged_recovery_projection(&dir, &entry)
                })
                .await
                {
                    new_entries.push(hydrated);
                    content_changed = true;
                    continue;
                }
            }
        }
        if let Some(skipped) = skipped_by_file.get(&disk.file_name) {
            if skipped.file_len == disk.file_len
                && skipped.file_modified_unix_ms == disk.file_modified_unix_ms
            {
                new_skipped.push(skipped.clone());
                continue;
            }
        }
        let path = dir.join(&disk.file_name);
        match read_and_index_single_trajectory(dir, &path, source_hint.clone()).await {
            SingleTrajectoryIndexResult::Indexed(entry) => {
                new_entries.push(entry);
                content_changed = true;
            }
            SingleTrajectoryIndexResult::Skipped => {
                new_skipped.push(TrajectoryIndexSkippedFile {
                    file_name: disk.file_name.clone(),
                    file_len: disk.file_len,
                    file_modified_unix_ms: disk.file_modified_unix_ms,
                });
                content_changed = true;
            }
            SingleTrajectoryIndexResult::TransientFailure => {
                if let Some(entry) = by_file.get(&disk.file_name) {
                    new_entries.push(entry.clone());
                } else if let Some(skipped) = skipped_by_file.get(&disk.file_name) {
                    new_skipped.push(skipped.clone());
                }
            }
        }
    }

    if !content_changed {
        let disk_names: HashSet<&str> = disk_files
            .iter()
            .map(|disk| disk.file_name.as_str())
            .collect();
        content_changed = by_file
            .keys()
            .chain(skipped_by_file.keys())
            .any(|file_name| !disk_names.contains(file_name.as_str()));
    }

    let new_entries = dedupe_entries_by_id(new_entries);

    let index = if content_changed {
        let index = TrajectoryIndex {
            schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
            updated_at: Utc::now().to_rfc3339(),
            entries: new_entries.clone(),
            skipped_files: new_skipped,
            applied_seq: 0,
            baseline,
            needs_compaction: false,
        };
        write_trajectory_index_atomic_owned(dir, index.clone()).await?;
        index
    } else {
        let existing = read_trajectory_index_with_counter_scope(dir, listing_counter_scope)
            .await?
            .unwrap_or_default();
        TrajectoryIndex {
            schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
            updated_at: existing.updated_at,
            entries: new_entries.clone(),
            skipped_files: new_skipped,
            applied_seq: existing.applied_seq,
            baseline: None,
            needs_compaction: false,
        }
    };
    cache_legacy_trajectory_index(dir, index).await;
    Ok(new_entries)
}

pub(crate) fn list_candidate_from_entry(
    dir: &Path,
    entry: &TrajectoryIndexEntry,
) -> TrajectoryListCandidate {
    TrajectoryListCandidate {
        id: entry.id.clone(),
        updated_at: entry.updated_at.clone(),
        path: trajectory_file_path_for_entry(dir, entry),
        indexed_meta: Some(meta_from_entry(entry)),
        indexed_file_len: Some(entry.file_len),
        indexed_file_modified_unix_ms: Some(entry.file_modified_unix_ms),
    }
}

pub fn meta_from_entry(entry: &TrajectoryIndexEntry) -> TrajectoryMeta {
    let source = TrajectorySourceIdentity::from(&entry.source);
    let (task_id, task_role, agent_id, card_id) = match &entry.source {
        TrajectoryIndexSource::Task {
            task_id,
            role,
            agent_id,
            card_id,
            ..
        } => (
            Some(task_id.clone()),
            Some(role.clone()),
            agent_id.clone(),
            card_id.clone(),
        ),
        _ => (None, None, None, None),
    };
    TrajectoryMeta {
        persistence_pending: None,
        id: entry.id.clone(),
        title: entry.title.clone(),
        created_at: entry.created_at.clone(),
        updated_at: entry.updated_at.clone(),
        model: entry.model.clone(),
        mode: entry.mode.clone(),
        message_count: entry.message_count,
        authors: entry.authors.clone(),
        parent_id: entry.parent_id.clone(),
        link_type: entry.link_type.clone(),
        task_id,
        task_role,
        agent_id,
        card_id,
        session_state: None,
        root_chat_id: entry.root_chat_id.clone(),
        worktree: entry.worktree.clone(),
        total_lines_added: entry.total_lines_added,
        total_lines_removed: entry.total_lines_removed,
        tasks_total: entry.tasks_total,
        tasks_done: entry.tasks_done,
        tasks_failed: entry.tasks_failed,
        total_prompt_tokens: entry.total_prompt_tokens,
        total_completion_tokens: entry.total_completion_tokens,
        total_tokens: entry.total_tokens,
        total_cache_read_tokens: entry.total_cache_read_tokens,
        total_cache_creation_tokens: entry.total_cache_creation_tokens,
        total_cost_usd: entry.total_cost_usd,
        alias: None,
        unused: entry.unused.unwrap_or(entry.message_count == 0),
        archived: false,
        source,
    }
}

#[cfg(test)]
struct IndexTestIoGate {
    started: tokio::sync::Notify,
    release: StdMutex<std::sync::mpsc::Receiver<()>>,
    calls: AtomicU64,
}

#[cfg(test)]
fn index_test_io_gates() -> &'static StdMutex<HashMap<(PathBuf, &'static str), Arc<IndexTestIoGate>>>
{
    static GATES: std::sync::OnceLock<
        StdMutex<HashMap<(PathBuf, &'static str), Arc<IndexTestIoGate>>>,
    > = std::sync::OnceLock::new();
    GATES.get_or_init(|| StdMutex::new(HashMap::new()))
}

#[cfg(test)]
fn wait_for_index_test_io(dir: &Path, operation: &'static str) {
    let gate = index_test_io_gates()
        .lock()
        .unwrap()
        .get(&(dir.to_path_buf(), operation))
        .cloned();
    if let Some(gate) = gate {
        gate.calls.fetch_add(1, Ordering::SeqCst);
        gate.started.notify_one();
        let _ = gate.release.lock().unwrap().recv();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::perf_diagnostics::{self, MemoryPerfSink, PerfClock, PerfComponent, PerfRecorder};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestClock {
        now: AtomicU64,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                now: AtomicU64::new(0),
            }
        }
    }

    impl PerfClock for TestClock {
        fn now_us(&self) -> u64 {
            self.now.fetch_add(1, Ordering::SeqCst)
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coordinator_recovery_records_only_actual_bounded_trigger() {
        let temp = tempfile::tempdir().unwrap();
        let invalid_entry_payload = r#"{"seq":1,"writer_id":"private","ts_ms":1,"updated_at":"now","upserts":[{}],"removes":[]}"#;
        let invalid_entry = format!(
            "{{\"schema\":1,{},\"checksum\":{}}}\n",
            &invalid_entry_payload[1..invalid_entry_payload.len() - 1],
            crc32(invalid_entry_payload.as_bytes()),
        );
        let cases = [
            ("absent", None, None, None),
            ("valid", None, None, None),
            (
                "checkpoint_read",
                None,
                None,
                Some(PerfComponent::IndexRecoveryCheckpointRead),
            ),
            (
                "checkpoint_parse",
                Some(b"not json".to_vec()),
                None,
                Some(PerfComponent::IndexRecoveryCheckpointParse),
            ),
            (
                "unsupported",
                Some(br#"{"schema_version":999,"updated_at":"now","entries":[]}"#.to_vec()),
                None,
                Some(PerfComponent::IndexRecoveryUnsupportedSchema),
            ),
            (
                "journal_read",
                None,
                None,
                Some(PerfComponent::IndexRecoveryJournalRead),
            ),
            (
                "journal_parse",
                None,
                Some(b"{bad}\n".to_vec()),
                Some(PerfComponent::IndexRecoveryJournalParse),
            ),
            (
                "invalid_entry",
                None,
                Some(invalid_entry.into_bytes()),
                Some(PerfComponent::IndexRecoveryJournalParse),
            ),
            (
                "checksum",
                None,
                Some(
                    b"{\"schema\":1,\"seq\":1,\"writer_id\":\"private\",\"ts_ms\":1,\"updated_at\":\"now\",\"upserts\":[],\"removes\":[],\"checksum\":0}\n".to_vec(),
                ),
                Some(PerfComponent::IndexRecoveryChecksum),
            ),
        ];
        for (name, checkpoint, journal, expected) in cases {
            let dir = temp.path().join(name);
            write_trajectory(&dir, "recovered", "Private title", "agent").await;
            let scope = TrajectoryIndexListingCounterScope::Local(Arc::new(
                TrajectoryIndexListingCounterState::new(),
            ));
            if name == "valid" {
                let (mut entries, skipped_files) =
                    scan_trajectory_index_data_sync(&dir, None, &scope).unwrap();
                assert_eq!(entries.len(), 1);
                entries[0].title = "Retained checkpoint title".into();
                let index = TrajectoryIndex {
                    schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
                    entries,
                    skipped_files,
                    ..Default::default()
                };
                std::fs::write(
                    trajectory_index_path(&dir),
                    serde_json::to_vec(&index).unwrap(),
                )
                .unwrap();
            }
            if name == "checkpoint_read" {
                std::fs::create_dir(trajectory_index_path(&dir)).unwrap();
            }
            if name == "journal_read" {
                std::fs::create_dir(trajectory_index_journal_path(&dir)).unwrap();
            }
            if let Some(bytes) = checkpoint {
                std::fs::write(trajectory_index_path(&dir), bytes).unwrap();
            }
            if let Some(bytes) = journal {
                std::fs::write(trajectory_index_journal_path(&dir), bytes).unwrap();
            }
            let sink = Arc::new(MemoryPerfSink::new());
            let recorder = Arc::new(PerfRecorder::with_salt(
                Arc::new(TestClock::new()),
                sink.clone(),
                [1; 32],
            ));
            let _guard = perf_diagnostics::install_test_recorder(recorder);
            let loaded =
                load_trajectory_index_for_coordinator_sync(&dir, None, None, None, &scope).unwrap();
            assert_eq!(loaded.index.entries.len(), 1, "{name}");
            assert_eq!(loaded.index.entries[0].id, "recovered");
            assert_eq!(
                loaded.index.entries[0].title,
                if name == "valid" {
                    "Retained checkpoint title"
                } else {
                    "Private title"
                },
                "{name}"
            );
            let telemetry = crate::chat::perf_telemetry::PerformanceTelemetry::new(true);
            for event in sink.events() {
                telemetry.record(&event);
            }
            let snapshot = telemetry.snapshot();
            let reasons = [
                PerfComponent::IndexRecoveryCheckpointRead,
                PerfComponent::IndexRecoveryCheckpointParse,
                PerfComponent::IndexRecoveryUnsupportedSchema,
                PerfComponent::IndexRecoveryJournalRead,
                PerfComponent::IndexRecoveryJournalParse,
                PerfComponent::IndexRecoveryChecksum,
            ];
            for reason in reasons {
                let aggregate = &snapshot.components[reason.index()];
                assert_eq!(
                    aggregate.sample_count,
                    u64::from(expected == Some(reason)),
                    "{name}: {}",
                    reason.as_str()
                );
                assert_eq!(aggregate.success_count, 0);
                assert_eq!(aggregate.failure_count, u64::from(expected == Some(reason)));
                assert!(aggregate.counter_only);
                assert_eq!(aggregate.min_us, None);
                assert_eq!(aggregate.max_us, None);
                assert_eq!(aggregate.p50_us, None);
                assert_eq!(aggregate.p95_us, None);
                assert_eq!(aggregate.p99_us, None);
            }
            let rendered = serde_json::to_string(&snapshot).unwrap();
            assert!(!rendered.contains("Private title"));
            assert!(!rendered.contains("Retained checkpoint title"));
            assert!(!rendered.contains("recovered"));
            assert!(!rendered.contains(temp.path().to_str().unwrap()));
        }
    }

    fn install_perf_recorder() -> (perf_diagnostics::TestRecorderGuard, Arc<MemoryPerfSink>) {
        let sink = Arc::new(MemoryPerfSink::new());
        let recorder = Arc::new(PerfRecorder::with_salt(
            Arc::new(TestClock::new()),
            sink.clone(),
            [3; 32],
        ));
        (perf_diagnostics::install_test_recorder(recorder), sink)
    }

    fn trajectory_text(id: &str, title: &str, mode: &str) -> String {
        let value = json!({
            "id": id,
            "title": title,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:01Z",
            "model": "test-model",
            "mode": mode,
            "tool_use": "agent",
            "messages": [{"role":"user","content":"hello"}],
            "root_chat_id": id
        });
        serde_json::to_string_pretty(&value).unwrap()
    }

    const OWNER: &str = "0123456789abcdef0123456789abcdef";

    async fn write_owned_trajectory(
        dir: &Path,
        id: &str,
        created_by: serde_json::Value,
    ) -> PathBuf {
        fs::create_dir_all(dir).await.unwrap();
        let mut value: serde_json::Value =
            serde_json::from_str(&trajectory_text(id, "Owned", "agent")).unwrap();
        value["created_by"] = created_by;
        let path = dir.join(format!("{id}.json"));
        fs::write(&path, serde_json::to_string_pretty(&value).unwrap())
            .await
            .unwrap();
        path
    }

    #[tokio::test]
    async fn index_entry_projects_created_by_and_keeps_legacy_entries_unstamped() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let legacy_path = write_trajectory(dir, "legacy", "Legacy", "agent").await;
        let legacy = entry_for_path(dir, &legacy_path).await;
        assert!(legacy.created_by.is_none());
        let encoded = serde_json::to_value(&legacy).unwrap();
        assert!(encoded.get("created_by").is_none());

        let owned_path = write_owned_trajectory(dir, "owned", json!(OWNER)).await;
        let owned = entry_for_path(dir, &owned_path).await;
        assert_eq!(
            owned
                .created_by
                .as_ref()
                .map(refact_chat_api::ChatOwnerId::as_str),
            Some(OWNER)
        );
        let encoded = serde_json::to_value(&owned).unwrap();
        assert_eq!(encoded["created_by"], json!(OWNER));
        assert_eq!(
            serde_json::from_value::<TrajectoryIndexEntry>(encoded.clone()).unwrap(),
            owned
        );
        let mut old_index_entry = encoded;
        old_index_entry
            .as_object_mut()
            .unwrap()
            .remove("created_by");
        assert!(
            serde_json::from_value::<TrajectoryIndexEntry>(old_index_entry)
                .unwrap()
                .created_by
                .is_none()
        );

        let null_path = write_owned_trajectory(dir, "null-owner", serde_json::Value::Null).await;
        assert!(entry_for_path(dir, &null_path).await.created_by.is_none());
    }

    #[tokio::test]
    async fn index_entry_rejects_invalid_created_by() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for (id, invalid) in [
            ("empty", json!("")),
            ("upper", json!("0123456789ABCDEF0123456789ABCDEF")),
            ("short", json!("0123456789abcdef")),
            ("number", json!(7)),
            ("object", json!({"id": OWNER})),
        ] {
            let path = write_owned_trajectory(dir, id, invalid.clone()).await;
            let value = serde_json::from_str(&fs::read_to_string(&path).await.unwrap()).unwrap();
            let error = entry_from_trajectory_value(dir, &path, &value, None, None).unwrap_err();
            assert!(error.contains("invalid created_by"), "{invalid}: {error}");
        }
    }

    async fn write_trajectory(dir: &Path, id: &str, title: &str, mode: &str) -> PathBuf {
        fs::create_dir_all(dir).await.unwrap();
        let path = dir.join(format!("{id}.json"));
        fs::write(&path, trajectory_text(id, title, mode))
            .await
            .unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_watcher_projection_cannot_replace_newer_entry() {
        use crate::chat::persistence::CommitStamp;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "chat-1", "Old", "agent").await;
        let stamp = CommitStamp::observed(
            &std::fs::symlink_metadata(&path).unwrap(),
            crate::chat::persistence::file_pin(&path).unwrap().unwrap(),
            crate::chat::persistence::StampTime::now(),
        )
        .unwrap();
        let old_entry = entry_for_path(dir, &path).await;
        let replacement = write_trajectory(dir, "staged", "New", "agent").await;
        let value = fs::read_to_string(&replacement)
            .await
            .unwrap()
            .replace("staged", "chat-1");
        fs::write(&replacement, value).await.unwrap();
        fs::rename(replacement, &path).await.unwrap();
        let new_entry = entry_for_path(dir, &path).await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator.upsert(dir, new_entry).await.unwrap();
        let verified = stamp.verify(&path);
        assert!(
            verified.is_none(),
            "the replaced file no longer holds the stamped bytes"
        );
        assert!(!coordinator
            .upsert_if(dir, old_entry, || {
                verified.is_some_and(|verified| verified.still_current(&path))
            })
            .await
            .unwrap());
        let state = coordinator.directory_state(dir).await.unwrap();
        let state = state.lock().await;
        assert_eq!(state.pending.len(), 1);
    }

    /// The row a conditional upsert accepted describes the file as its check saw it. An external
    /// edit right after that check must not leave the new file's generation vouching for the old
    /// row: listings stop trusting the cache, and once the upsert is flushed the file is read
    /// again.
    #[tokio::test]
    async fn an_edit_after_a_conditional_upsert_is_reindexed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "one", "Old", "agent").await;
        let scope = TrajectoryIndexListingCounterScope::local();
        let coordinator = TrajectoryIndexCoordinator::with_listing_counter_scope(scope.clone())
            .with_generation_ttl(Duration::from_secs(30));
        coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        let checked = entry_for_path(dir, &path).await;
        let edited = trajectory_text("one", "Edited right after the check", "agent");
        assert!(coordinator
            .upsert_if(dir, checked, || {
                std::fs::write(&path, &edited).unwrap();
                true
            })
            .await
            .unwrap());
        let hits = scope.snapshot().cache_hits;
        coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        assert_eq!(
            scope.snapshot().cache_hits,
            hits,
            "the cache vouched for the old row after its file changed"
        );
        // The accepted upsert stays pending (and wins over the disk) until it is flushed.
        coordinator.flush_directory(dir).await.unwrap();
        let listed = coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        assert_eq!(listed[0].title, "Edited right after the check");
    }

    /// A reconcile builds rows from the bytes it read. An edit that lands before it records the
    /// files' generation must not leave those rows looking current for the edited file.
    #[tokio::test]
    async fn an_edit_during_a_reconcile_is_reindexed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "one", "Old", "agent").await;
        // With no TTL every listing compares the cached generation with the disk.
        let coordinator = TrajectoryIndexCoordinator::new().with_generation_ttl(Duration::ZERO);
        coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        std::fs::write(&path, trajectory_text("one", "First edit", "agent")).unwrap();
        let (gate, release) = gate_index_io(dir, "generation");
        let mut release = Some(release);
        let mut listing = Box::pin(coordinator.list_metadata_entries_shared(dir, None));
        drive_until_gated_io_started(&mut listing, &gate, "the reconciling listing").await;
        std::fs::write(
            &path,
            trajectory_text(
                "one",
                "Second edit, before the generation was taken",
                "agent",
            ),
        )
        .unwrap();
        drop(release.take());
        let reconciled = tokio::time::timeout(GATE_WATCHDOG, listing)
            .await
            .expect("watchdog: the reconciling listing did not finish after the gate opened")
            .unwrap();
        assert_eq!(reconciled[0].title, "First edit");
        index_test_io_gates()
            .lock()
            .unwrap()
            .remove(&(dir.to_path_buf(), "generation"));
        let listed = coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        assert_eq!(
            listed[0].title,
            "Second edit, before the generation was taken"
        );
    }

    /// A persisted index is not current for a file edited while no coordinator had it loaded.
    #[tokio::test]
    async fn a_file_edited_while_unloaded_is_reindexed_on_load() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "one", "Old", "agent").await;
        write_trajectory_index_atomic_sync(
            dir,
            &TrajectoryIndex {
                schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
                entries: vec![entry_for_path(dir, &path).await],
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(
            &path,
            trajectory_text("one", "Edited while unloaded", "agent"),
        )
        .unwrap();
        let coordinator =
            TrajectoryIndexCoordinator::new().with_generation_ttl(Duration::from_secs(30));
        let listed = coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        assert_eq!(listed[0].title, "Edited while unloaded");
    }

    #[tokio::test]
    async fn work_snapshot_reuses_validation_and_preserves_cow_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        let first = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        let state = coordinator.directory_state(dir).await.unwrap();
        for _ in 0..3 {
            let warm = coordinator
                .work_snapshot_with_limits(dir, 10, usize::MAX)
                .await
                .unwrap();
            assert!(Arc::ptr_eq(&first, &warm));
        }
        assert_eq!(state.lock().await.work_validation_count, 1);

        let mut entry = entry_for_path(dir, &path).await;
        entry.title = "Changed".into();
        coordinator.upsert(dir, entry).await.unwrap();
        assert!(state.lock().await.work_validation.is_none());
        let updated = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &updated));
        assert_eq!(first.entries[0].title, "One");
        assert_eq!(updated.entries[0].title, "Changed");
        assert_eq!(state.lock().await.work_validation_count, 1);

        coordinator
            .remove(dir, HashSet::from(["chat-1".to_string()]))
            .await
            .unwrap();
        assert!(state.lock().await.work_validation.is_none());
        let removed = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        assert!(removed.entries.is_empty());
        assert_eq!(updated.entries.len(), 1);
        assert_eq!(state.lock().await.work_validation_count, 1);

        state.lock().await.set_index(first.clone());
        assert!(state.lock().await.work_validation.is_none());
        let replaced = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &replaced));
        assert_eq!(state.lock().await.work_validation_count, 2);
    }

    #[tokio::test]
    async fn work_snapshot_exact_size_tracks_upserts_removals_and_invalidations() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        let first = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        let state = coordinator.directory_state(dir).await.unwrap();
        assert_eq!(
            state.lock().await.work_serialized_size,
            Some(serde_json::to_vec(first.as_ref()).unwrap().len())
        );
        let mut entry = entry_for_path(dir, &path).await;
        entry.title = "growth \"\\ 🐈".into();
        coordinator.upsert(dir, entry).await.unwrap();
        let grown = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            state.lock().await.work_serialized_size,
            Some(serde_json::to_vec(grown.as_ref()).unwrap().len())
        );
        assert_eq!(state.lock().await.work_validation_count, 1);
        let cap = serde_json::to_vec(grown.as_ref()).unwrap().len();
        assert!(coordinator
            .work_snapshot_with_limits(dir, 10, cap)
            .await
            .is_ok());
        assert!(coordinator
            .work_snapshot_with_limits(dir, 10, cap - 1)
            .await
            .is_err());

        coordinator
            .remove(dir, HashSet::from(["missing".to_string()]))
            .await
            .unwrap();
        let unchanged = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            state.lock().await.work_serialized_size,
            Some(serde_json::to_vec(unchanged.as_ref()).unwrap().len())
        );
        assert_eq!(state.lock().await.work_validation_count, 1);
        state.lock().await.set_index(unchanged.clone());
        assert_eq!(state.lock().await.work_serialized_size, None);
        let restored = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            state.lock().await.work_serialized_size,
            Some(serde_json::to_vec(restored.as_ref()).unwrap().len())
        );
        assert_eq!(state.lock().await.work_validation_count, 2);
    }

    #[tokio::test]
    async fn work_snapshot_flush_publication_preserves_only_wire_exact_sizes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        let original = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        let state = coordinator.directory_state(dir).await.unwrap();
        let mut entry = entry_for_path(dir, &path).await;
        entry.title = "Changed after validation".into();
        coordinator.upsert(dir, entry).await.unwrap();
        let pending = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        let before_flush_size = serde_json::to_vec(pending.as_ref()).unwrap().len();
        assert_eq!(
            state.lock().await.work_serialized_size,
            Some(before_flush_size)
        );
        coordinator.flush_all().await.unwrap();
        let after_flush = coordinator
            .work_snapshot_with_limits(dir, 10, usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            state.lock().await.work_serialized_size,
            Some(serde_json::to_vec(after_flush.as_ref()).unwrap().len())
        );
        assert_eq!(state.lock().await.work_validation_count, 1);
        assert_eq!(original.entries[0].title, "One");
        assert_eq!(after_flush.entries[0].title, "Changed after validation");
        let persisted = read_trajectory_index(dir).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(after_flush.as_ref()).unwrap(),
            serde_json::to_value(&persisted).unwrap()
        );
    }

    #[tokio::test]
    async fn work_snapshot_exact_size_covers_duplicate_rows_skips_and_empty_arrays() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "dup", "Duplicate", "agent").await;
        let entry = entry_for_path(dir, &path).await;
        let skipped = TrajectoryIndexSkippedFile {
            file_name: entry.file_name.clone(),
            file_len: 12,
            file_modified_unix_ms: 34,
        };
        let mut index = TrajectoryIndex {
            schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
            updated_at: "2026-01-01T00:00:00Z".into(),
            entries: vec![entry.clone(), entry.clone()],
            skipped_files: vec![skipped.clone()],
            applied_seq: 9,
            baseline: None,
            needs_compaction: false,
        };
        let mut state = TrajectoryIndexDirectoryState::default();
        state.set_index(Arc::new(index.clone()));
        state.work_serialized_size = Some(serde_json::to_vec(&index).unwrap().len());
        state
            .apply_mutation(&TrajectoryIndexMutation::Remove(HashSet::from([
                "dup".into()
            ])))
            .unwrap();
        assert!(state.index.as_ref().unwrap().entries.is_empty());
        let actual = serde_json::to_vec(state.index.as_ref().unwrap().as_ref())
            .unwrap()
            .len();
        assert_eq!(state.work_serialized_size, Some(actual));
        assert!(actual < serde_json::to_vec(&index).unwrap().len());

        index.entries.clear();
        let mut state = TrajectoryIndexDirectoryState::default();
        state.set_index(Arc::new(index.clone()));
        state.work_serialized_size = Some(serde_json::to_vec(&index).unwrap().len());
        let mut replacement = entry;
        replacement.title = "quote \" slash \\ unicode 雪".into();
        state
            .apply_mutation(&TrajectoryIndexMutation::Upsert(replacement))
            .unwrap();
        let actual = serde_json::to_vec(state.index.as_ref().unwrap().as_ref())
            .unwrap()
            .len();
        assert_eq!(state.work_serialized_size, Some(actual));
        assert!(state.index.as_ref().unwrap().skipped_files.is_empty());
    }

    #[tokio::test]
    async fn work_snapshot_flush_wire_equality_hazards_invalidate_exact_size() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "hazard", "Hazard", "agent").await;
        let entry = entry_for_path(dir, &path).await;
        let mut previous = TrajectoryIndex {
            entries: vec![entry],
            updated_at: "2026-01-01T00:00:00Z".into(),
            ..Default::default()
        };
        previous.entries[0].total_cost_usd = Some(0.0);
        let mut state = TrajectoryIndexDirectoryState::default();
        state.set_index(Arc::new(previous.clone()));
        state.work_serialized_size = Some(serde_json::to_vec(&previous).unwrap().len());

        let mut next = previous.clone();
        next.applied_seq = 10;
        next.updated_at.push('x');
        state.publish_flushed_index(Arc::new(next.clone()));
        assert_eq!(
            state.work_serialized_size,
            Some(serde_json::to_vec(&next).unwrap().len())
        );

        next.entries[0].total_cost_usd = Some(-0.0);
        state.publish_flushed_index(Arc::new(next.clone()));
        assert_eq!(state.work_serialized_size, None);
        state.work_serialized_size = Some(serde_json::to_vec(&next).unwrap().len());
        next.entries[0].total_cost_usd = Some(0.0);
        next.entries[0].worktree = Some(crate::chat::types::WorktreeMeta {
            id: "w".into(),
            kind: "git".into(),
            root: PathBuf::from("a//b"),
            source_workspace_root: PathBuf::from("a//b"),
            repo_root: PathBuf::from("a//b"),
            branch: None,
            base_branch: None,
            base_commit: None,
            task_id: None,
            card_id: None,
            agent_id: None,
            enforce: false,
        });
        state.publish_flushed_index(Arc::new(next.clone()));
        assert_eq!(state.work_serialized_size, None);
        let exact = serde_json::to_vec(&next).unwrap().len();
        state.work_serialized_size = Some(exact);
        let mut skipped_change = next.clone();
        skipped_change
            .skipped_files
            .push(TrajectoryIndexSkippedFile {
                file_name: "other.json".into(),
                file_len: 1,
                file_modified_unix_ms: 2,
            });
        state.publish_flushed_index(Arc::new(skipped_change));
        assert_eq!(state.work_serialized_size, None);
        assert_eq!(
            state.index.as_ref().unwrap().skipped_files[0].file_name,
            "other.json"
        );
        state.set_index(Arc::new(next.clone()));
        state.work_serialized_size = Some(exact);
        let mut spelling = next.clone();
        spelling.entries[0].worktree.as_mut().unwrap().root = PathBuf::from("a/b");
        spelling.entries[0]
            .worktree
            .as_mut()
            .unwrap()
            .source_workspace_root = PathBuf::from("a/b");
        spelling.entries[0].worktree.as_mut().unwrap().repo_root = PathBuf::from("a/b");
        assert_eq!(next.entries, spelling.entries);
        assert_ne!(
            next.entries[0].worktree.as_ref().unwrap().root.as_os_str(),
            spelling.entries[0]
                .worktree
                .as_ref()
                .unwrap()
                .root
                .as_os_str()
        );
        state.publish_flushed_index(Arc::new(spelling));
        assert_eq!(state.work_serialized_size, None);
    }

    #[tokio::test]
    async fn work_snapshot_row_limit_counts_displayable_history_only() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write_trajectory(dir, "chat-1", "Visible", "agent").await;
        write_trajectory(dir, "task-agent", "Hidden", "task_agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        let snapshot = coordinator
            .work_snapshot_with_limits(dir, 1, usize::MAX)
            .await
            .unwrap();
        assert_eq!(snapshot.entries.len(), 2);
        assert_eq!(
            snapshot
                .entries
                .iter()
                .filter(|entry| entry.displayable_chat)
                .count(),
            1
        );
        let exact_size = serde_json::to_vec(snapshot.as_ref()).unwrap().len();
        assert!(coordinator
            .work_snapshot_with_limits(dir, 1, exact_size - 1)
            .await
            .is_err());
        assert!(coordinator
            .work_snapshot_with_limits(dir, 0, exact_size)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn work_snapshot_revalidates_live_limits_and_caches_denials_only_at_exact_cap() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write_trajectory(dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        let first = coordinator
            .work_snapshot_with_limits(dir, 1, usize::MAX)
            .await
            .unwrap();
        let state = coordinator.directory_state(dir).await.unwrap();
        let exact_size = serde_json::to_vec(first.as_ref()).unwrap().len();
        assert_eq!(state.lock().await.work_validation_count, 1);
        assert!(coordinator
            .work_snapshot_with_limits(dir, 0, usize::MAX)
            .await
            .is_err());
        assert_eq!(state.lock().await.work_validation_count, 1);
        for _ in 0..2 {
            assert!(coordinator
                .work_snapshot_with_limits(dir, 1, exact_size - 1)
                .await
                .is_err());
        }
        assert_eq!(state.lock().await.work_validation_count, 1);
        let restored = coordinator
            .work_snapshot_with_limits(dir, 1, exact_size)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &restored));
        assert_eq!(state.lock().await.work_validation_count, 1);
        assert!(coordinator
            .work_snapshot_with_limits(dir, 0, exact_size)
            .await
            .is_err());
        assert_eq!(state.lock().await.work_validation_count, 1);
        assert!(coordinator
            .work_snapshot_with_limits(dir, 1, 0)
            .await
            .is_err());
        assert_eq!(state.lock().await.work_validation_count, 1);
        let relaxed = coordinator
            .work_snapshot_with_limits(dir, 1, usize::MAX)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&first, &relaxed));
        assert_eq!(state.lock().await.work_validation_count, 1);
    }

    fn gate_index_io(
        dir: &Path,
        operation: &'static str,
    ) -> (Arc<IndexTestIoGate>, std::sync::mpsc::Sender<()>) {
        let (release, receiver) = std::sync::mpsc::channel();
        let gate = Arc::new(IndexTestIoGate {
            started: tokio::sync::Notify::new(),
            release: StdMutex::new(receiver),
            calls: AtomicU64::new(0),
        });
        index_test_io_gates()
            .lock()
            .unwrap()
            .insert((dir.to_path_buf(), operation), gate.clone());
        (gate, release)
    }

    /// Diagnostic bound for a gated step: a stall fails the test with a
    /// message instead of hanging it. It is not a budget the step must meet.
    const GATE_WATCHDOG: Duration = Duration::from_secs(120);

    /// Polls `operation` until its gated index I/O has started.
    ///
    /// One `futures::poll!` is not enough. The first poll can stop at a
    /// contended await before the operation spawns its gated I/O (a
    /// checkpoint first locks the process-wide `TRAJECTORY_INDEX_LOCKS`
    /// registry, which concurrent tests use), and then nothing polls it while
    /// the test waits for the gate. The operation cannot finish while its gate
    /// is closed, so finishing first fails the test.
    async fn drive_until_gated_io_started<F>(operation: &mut F, gate: &IndexTestIoGate, what: &str)
    where
        F: std::future::Future + Unpin,
    {
        let finished_first = tokio::time::timeout(GATE_WATCHDOG, async {
            tokio::select! {
                biased;
                _ = gate.started.notified() => false,
                _ = operation => true,
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("watchdog: {what} did not reach its gated index I/O within {GATE_WATCHDOG:?}")
        });
        assert!(
            !finished_first,
            "{what} finished before its gated index I/O started"
        );
    }

    /// Runs `operation`, which must finish while a gate is closed. If it stalls, the gate is
    /// opened (its release sender dropped) before the test fails, so the gated I/O can finish and
    /// the test reports instead of hanging.
    async fn finish_while_gated<T>(
        release: &mut Option<std::sync::mpsc::Sender<()>>,
        what: &str,
        operation: impl std::future::Future<Output = T>,
    ) -> T {
        match tokio::time::timeout(GATE_WATCHDOG, operation).await {
            Ok(value) => value,
            Err(_) => {
                drop(release.take());
                panic!(
                    "watchdog: {what} did not finish within {GATE_WATCHDOG:?} with the gate closed"
                );
            }
        }
    }

    #[tokio::test]
    async fn coordinator_cold_load_is_shared_after_waiter_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write_trajectory(dir, "one", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new_with_local_listing_counters();
        let (gate, release) = gate_index_io(dir, "load");
        let mut first = Box::pin(coordinator.ensure_loaded(dir, None));
        drive_until_gated_io_started(&mut first, &gate, "the first cold load").await;
        let mut sibling = Box::pin(coordinator.ensure_loaded(dir, None));
        assert!(matches!(
            futures::poll!(&mut sibling),
            std::task::Poll::Pending
        ));
        drop(first);
        drop(sibling);
        let mut replacement = Box::pin(coordinator.ensure_loaded(dir, None));
        assert!(matches!(
            futures::poll!(&mut replacement),
            std::task::Poll::Pending
        ));
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
        drop(release);
        let state = tokio::time::timeout(GATE_WATCHDOG, replacement)
            .await
            .expect("watchdog: the replacement load did not finish after the gate opened")
            .unwrap();
        assert!(state.lock().await.loaded);
        assert_eq!(
            coordinator
                .list_metadata_entries_shared(dir, None)
                .await
                .unwrap()[0]
                .id,
            "one"
        );
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
        index_test_io_gates()
            .lock()
            .unwrap()
            .remove(&(dir.to_path_buf(), "load"));
    }

    #[tokio::test]
    async fn metadata_listing_and_writes_do_not_wait_for_legacy_recovery_projection() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "one", "One", "agent").await;
        let mut entry = entry_for_path(dir, &path).await;
        entry.recovery_projection_version = 0;
        let index = TrajectoryIndex {
            schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
            entries: vec![entry.clone()],
            ..Default::default()
        };
        write_trajectory_index_atomic_sync(dir, &index).unwrap();
        let scope = TrajectoryIndexListingCounterScope::local();
        let coordinator = TrajectoryIndexCoordinator::with_listing_counter_scope(scope.clone())
            .with_generation_ttl(Duration::from_secs(30));
        let metadata = coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        assert_eq!(metadata[0], entry);
        assert_eq!(scope.snapshot().directory_scans, 0);
        assert_eq!(scope.snapshot().checkpoint_writes, 0);
        let (gate, release) = gate_index_io(dir, "projection");
        let mut release = Some(release);
        let mut strict = Box::pin(coordinator.list_entries_shared(dir, None));
        drive_until_gated_io_started(&mut strict, &gate, "the strict listing").await;
        drop(strict);
        let (listed, persisted) = finish_while_gated(
            &mut release,
            "the metadata listing, upsert and flush",
            async {
                let listed = coordinator
                    .list_metadata_entries_shared(dir, None)
                    .await
                    .unwrap();
                let local_path = write_trajectory(dir, "local", "Local", "agent").await;
                coordinator
                    .upsert(dir, entry_for_path(dir, &local_path).await)
                    .await
                    .unwrap();
                coordinator.flush_directory(dir).await.unwrap();
                (listed, read_trajectory_index(dir).await.unwrap().unwrap())
            },
        )
        .await;
        assert_eq!(listed[0], entry);
        assert_eq!(persisted.entries.len(), 2);
        drop(release.take());
        let hydrated =
            tokio::time::timeout(GATE_WATCHDOG, coordinator.list_entries_shared(dir, None))
                .await
                .expect("watchdog: the hydrating listing did not finish after the gate opened")
                .unwrap();
        assert_eq!(hydrated.len(), 2);
        assert!(hydrated
            .iter()
            .all(|entry| entry.recovery_projection_version == RECOVERY_PROJECTION_VERSION));
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
        let restarted = TrajectoryIndexCoordinator::new();
        assert!(restarted
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap()
            .iter()
            .all(|entry| entry.recovery_projection_version == RECOVERY_PROJECTION_VERSION));
        index_test_io_gates()
            .lock()
            .unwrap()
            .remove(&(dir.to_path_buf(), "projection"));
    }

    #[tokio::test]
    async fn recovery_projection_skips_invalid_legacy_identity_without_poisoning_valid_chats() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "valid", "Valid", "agent").await;
        let mut valid = entry_for_path(dir, &path).await;
        valid.recovery_projection_version = 0;
        let mut invalid = valid.clone();
        invalid.id = "invalid".into();
        invalid.file_name = "invalid.json".into();
        let bytes = br#"{"messages":[],"recovery":null}"#;
        let invalid_path = dir.join("invalid.json");
        fs::write(&invalid_path, bytes).await.unwrap();
        let (len, modified) = file_metadata(&invalid_path).unwrap();
        invalid.file_len = len;
        invalid.file_modified_unix_ms = modified;
        write_trajectory_index_atomic_sync(
            dir,
            &TrajectoryIndex {
                schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
                entries: vec![valid, invalid],
                ..Default::default()
            },
        )
        .unwrap();
        let coordinator =
            TrajectoryIndexCoordinator::new().with_generation_ttl(Duration::from_secs(30));
        assert_eq!(
            coordinator
                .list_metadata_entries_shared(dir, None)
                .await
                .unwrap()
                .len(),
            2
        );
        let strict = coordinator.list_entries_shared(dir, None).await.unwrap();
        assert_eq!(strict.len(), 1);
        assert_eq!(strict[0].id, "valid");
        assert_eq!(
            strict[0].recovery_projection_version,
            RECOVERY_PROJECTION_VERSION
        );
        assert!(invalid_path.is_file());
        assert_eq!(
            coordinator
                .list_entries_shared(dir, None)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn cold_load_errors_are_retryable_and_cancelled_completion_keeps_original_freshness() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let coordinator = TrajectoryIndexCoordinator::new();
        fs::create_dir(dir.join(".index.json.lock")).await.unwrap();
        assert!(coordinator.ensure_loaded(dir, None).await.is_err());
        fs::remove_dir(dir.join(".index.json.lock")).await.unwrap();
        write_trajectory(dir, "one", "One", "agent").await;
        let loaded = load_trajectory_index_for_coordinator_sync(
            dir,
            None,
            None,
            None,
            &TrajectoryIndexListingCounterScope::local(),
        )
        .unwrap();
        let original_verified_at = loaded.verified_at;
        let state = coordinator.directory_state(dir).await.unwrap();
        {
            let mut guard = state.lock().await;
            guard.load_generation += 1;
            guard.load = Some(
                futures::future::ready(Ok(Arc::new(loaded)))
                    .boxed()
                    .shared(),
            );
        }
        let state = coordinator.ensure_loaded(dir, None).await.unwrap();
        assert_eq!(
            state.lock().await.generation_verified_at,
            Some(original_verified_at)
        );
    }

    #[tokio::test]
    async fn projection_mutation_preserves_foreign_replacement_and_batches_index_updates() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "one", "One", "agent").await;
        let mut original = entry_for_path(dir, &path).await;
        original.recovery_projection_version = 0;
        let mut hydrated = original.clone();
        hydrated.recovery_projection_version = RECOVERY_PROJECTION_VERSION;
        let mutation = TrajectoryIndexMutation::RecoveryProjection(Arc::new(vec![(
            original.clone(),
            Some(hydrated.clone()),
        )]));
        let mut index = TrajectoryIndex {
            entries: vec![original.clone()],
            ..Default::default()
        };
        apply_mutation_to_index(&mut index, &mutation).unwrap();
        assert_eq!(index.entries[0], hydrated);
        let mut foreign = original;
        foreign.title = "Foreign newer checkpoint".into();
        index.entries[0] = foreign.clone();
        apply_mutation_to_index(&mut index, &mutation).unwrap();
        assert_eq!(index.entries[0], foreign);
    }

    #[tokio::test]
    async fn completed_cancelled_loads_do_not_exhaust_directory_cache() {
        let coordinator = TrajectoryIndexCoordinator::new();
        let root = PathBuf::from("cancelled-index-load-cache-test");
        for n in 0..MAX_CACHED_TRAJECTORY_DIRECTORIES {
            let state = coordinator
                .directory_state(&root.join(n.to_string()))
                .await
                .unwrap();
            let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
            let load: SharedIndexLoad = async move {
                let _ = receiver.await;
                Err("completed abandoned load".into())
            }
            .boxed()
            .shared();
            let mut waiter = Box::pin(load.clone());
            assert!(matches!(
                futures::poll!(&mut waiter),
                std::task::Poll::Pending
            ));
            drop(waiter);
            sender.send(()).unwrap();
            state.lock().await.load = Some(load);
        }
        coordinator
            .directory_state(&root.join("next"))
            .await
            .unwrap();
        assert_eq!(
            coordinator.directories.lock().await.len(),
            MAX_CACHED_TRAJECTORY_DIRECTORIES
        );
    }

    #[tokio::test]
    async fn older_checkpoint_cannot_clear_a_newer_projection_durability_requirement() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "one", "One", "agent").await;
        let mut original = entry_for_path(dir, &path).await;
        original.recovery_projection_version = 0;
        write_trajectory_index_atomic_sync(
            dir,
            &TrajectoryIndex {
                schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
                entries: vec![original.clone()],
                ..Default::default()
            },
        )
        .unwrap();
        let coordinator =
            TrajectoryIndexCoordinator::new().with_generation_ttl(Duration::from_secs(30));
        coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        let state = coordinator.directory_state(dir).await.unwrap();
        let pending_path = write_trajectory(dir, "pending", "Pending write", "agent").await;
        coordinator
            .upsert(dir, entry_for_path(dir, &pending_path).await)
            .await
            .unwrap();
        let (gate, release) = gate_index_io(dir, "flush");
        let mut release = Some(release);
        let mut older = Box::pin(coordinator.checkpoint_directory(dir));
        drive_until_gated_io_started(&mut older, &gate, "the older checkpoint").await;
        let mut hydrated = original.clone();
        hydrated.recovery_projection_version = RECOVERY_PROJECTION_VERSION;
        finish_while_gated(&mut release, "the projection update", async {
            let mut guard = state.lock().await;
            let mutation = TrajectoryIndexMutation::RecoveryProjection(Arc::new(vec![(
                original,
                Some(hydrated),
            )]));
            guard.apply_mutation(&mutation).unwrap();
            push_pending_mutation(&mut guard, mutation);
            guard.recovery_checkpoint_required = true;
        })
        .await;
        drop(release.take());
        tokio::time::timeout(GATE_WATCHDOG, older)
            .await
            .expect("watchdog: the older checkpoint did not finish after the gate opened")
            .unwrap();
        assert!(state.lock().await.recovery_checkpoint_required);
        index_test_io_gates()
            .lock()
            .unwrap()
            .remove(&(dir.to_path_buf(), "flush"));
        coordinator.list_entries_shared(dir, None).await.unwrap();
        assert!(!state.lock().await.recovery_checkpoint_required);
        let persisted = read_trajectory_index(dir).await.unwrap().unwrap();
        assert_eq!(
            persisted
                .entries
                .iter()
                .find(|entry| entry.id == "one")
                .unwrap()
                .recovery_projection_version,
            RECOVERY_PROJECTION_VERSION
        );
    }

    #[tokio::test]
    async fn recovery_projection_fallback_preserves_the_indexed_source_hint() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "one", "Old", "agent").await;
        let mut entry = entry_for_path(dir, &path).await;
        entry.source = TrajectoryIndexSource::Buddy;
        entry.recovery_projection_version = 0;
        write_trajectory_index_atomic_sync(
            dir,
            &TrajectoryIndex {
                schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
                entries: vec![entry],
                ..Default::default()
            },
        )
        .unwrap();
        let coordinator =
            TrajectoryIndexCoordinator::new().with_generation_ttl(Duration::from_secs(30));
        coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        let (gate, release) = gate_index_io(dir, "projection");
        let mut strict = Box::pin(coordinator.list_entries_shared(dir, None));
        drive_until_gated_io_started(&mut strict, &gate, "the strict listing").await;
        write_trajectory(dir, "one", "New longer title from file", "agent").await;
        drop(release);
        let entries = tokio::time::timeout(GATE_WATCHDOG, strict)
            .await
            .expect("watchdog: the strict listing did not finish after the gate opened")
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, TrajectoryIndexSource::Buddy);
        assert_eq!(entries[0].title, "New longer title from file");
        assert_eq!(
            entries[0].recovery_projection_version,
            RECOVERY_PROJECTION_VERSION
        );
        index_test_io_gates()
            .lock()
            .unwrap()
            .remove(&(dir.to_path_buf(), "projection"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recovery_projection_refuses_symlinked_conversation_folders() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let path = write_trajectory(external.path(), "one", "Private", "agent").await;
        let mut entry = entry_for_path(external.path(), &path).await;
        entry.file_name = "conversation/one.json".into();
        entry.recovery_projection_version = 0;
        std::os::unix::fs::symlink(external.path(), root.path().join("conversation")).unwrap();
        assert!(recovery_projection_path(root.path(), &entry).is_none());
        assert!(hydrate_unchanged_recovery_projection(root.path(), &entry).is_none());
    }

    #[tokio::test]
    async fn recovery_projection_does_not_replace_a_newer_index_entry() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "one", "Old", "agent").await;
        let mut entry = entry_for_path(dir, &path).await;
        entry.recovery_projection_version = 0;
        write_trajectory_index_atomic_sync(
            dir,
            &TrajectoryIndex {
                schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
                entries: vec![entry],
                ..Default::default()
            },
        )
        .unwrap();
        let coordinator =
            TrajectoryIndexCoordinator::new().with_generation_ttl(Duration::from_secs(30));
        coordinator
            .list_metadata_entries_shared(dir, None)
            .await
            .unwrap();
        let (gate, release) = gate_index_io(dir, "projection");
        let mut release = Some(release);
        let mut strict = Box::pin(coordinator.list_entries_shared(dir, None));
        drive_until_gated_io_started(&mut strict, &gate, "the strict listing").await;
        let newer = finish_while_gated(&mut release, "the newer upsert", async {
            write_trajectory(dir, "one", "New authoritative title", "agent").await;
            let newer = entry_for_path(dir, &path).await;
            coordinator.upsert(dir, newer.clone()).await.unwrap();
            newer
        })
        .await;
        drop(release.take());
        assert_eq!(
            tokio::time::timeout(GATE_WATCHDOG, strict)
                .await
                .expect("watchdog: the strict listing did not finish after the gate opened")
                .unwrap()[0],
            newer
        );
        index_test_io_gates()
            .lock()
            .unwrap()
            .remove(&(dir.to_path_buf(), "projection"));
    }

    #[tokio::test]
    async fn current_recovery_projection_hydrates_legacy_once_and_survives_restart() {
        for coordinated in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join("trajectories");
            let cases = if coordinated {
                vec![
                    (
                        "waiting",
                        Some("waiting"),
                        Some(RecoveryState::NeedsAction),
                        false,
                    ),
                    (
                        "succeeded",
                        Some("succeeded"),
                        Some(RecoveryState::Succeeded),
                        false,
                    ),
                    (
                        "exhausted",
                        Some("exhausted"),
                        Some(RecoveryState::Exhausted),
                        false,
                    ),
                    ("null", None, None, false),
                    ("malformed", None, None, true),
                    (
                        "invalid-policy",
                        Some("succeeded"),
                        Some(RecoveryState::NeedsAction),
                        false,
                    ),
                ]
            } else {
                vec![
                    (
                        "waiting",
                        Some("waiting"),
                        Some(RecoveryState::NeedsAction),
                        false,
                    ),
                    ("null", None, None, false),
                ]
            };
            let mut legacy_entries = Vec::new();
            for (id, state, _, _) in &cases {
                let path = write_trajectory(&dir, id, id, "agent").await;
                let mut value: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
                value["messages"].as_array_mut().unwrap().push(json!({
                    "role": "event", "content": "archived recovery",
                    "extra": {"recovery": {"state": "needs_action"}}
                }));
                if let Some(state) = state {
                    value["recovery"] = json!({
                        "operation_id": "op", "run_id": "run", "revision": 1,
                        "state": state, "policy": {"mode": "transient", "max_retries": 2,
                            "delay_ms": 10000, "total_timeout_ms": 600000},
                        "policy_source": "global", "manual": false, "retries_used": 0,
                        "latest_error": {"category": "network", "title": "Offline",
                            "explanation": "offline", "suggested_action": "retry",
                            "is_retryable": true, "raw_error": "private"},
                        "attempts": []
                    });
                }
                if *id == "null" {
                    value["recovery"] = serde_json::Value::Null;
                } else if *id == "malformed" {
                    value["recovery"] = json!({"state": "needs_action"});
                } else if *id == "invalid-policy" {
                    value["recovery"]["policy"]["max_retries"] = json!(101);
                }
                fs::write(&path, serde_json::to_vec(&value).unwrap())
                    .await
                    .unwrap();
                let entry = entry_from_trajectory_value(&dir, &path, &value, None, None).unwrap();
                let mut legacy = serde_json::to_value(entry).unwrap();
                for field in [
                    "recovery_state",
                    "recovery_projection_version",
                    "recovery_projection_error",
                ] {
                    legacy.as_object_mut().unwrap().remove(field);
                }
                legacy_entries.push(legacy);
            }
            fs::write(
                trajectory_index_path(&dir),
                serde_json::to_vec(&json!({
                    "schema_version": TRAJECTORY_INDEX_SCHEMA_VERSION,
                    "updated_at": "2026-01-01T00:00:00Z", "entries": legacy_entries
                }))
                .unwrap(),
            )
            .await
            .unwrap();
            let scope = TrajectoryIndexListingCounterScope::local();
            let coordinator = TrajectoryIndexCoordinator::with_listing_counter_scope(scope.clone())
                .with_generation_ttl(Duration::from_secs(30));
            let cold = if coordinated {
                coordinator.list_entries(&dir, None).await.unwrap()
            } else {
                list_trajectory_entries_from_index_or_rebuild_with_counter_scope(&dir, None, &scope)
                    .await
                    .unwrap()
            };
            assert_eq!(cold.len(), cases.len());
            if coordinated {
                assert_eq!(scope.snapshot().checkpoint_writes, 1);
            }
            for (id, _, expected, error) in &cases {
                let entry = cold.iter().find(|entry| entry.id == *id).unwrap();
                assert_eq!(entry.recovery_state, *expected, "{id}");
                assert_eq!(
                    entry.recovery_projection_version, RECOVERY_PROJECTION_VERSION,
                    "{id}"
                );
                assert_eq!(entry.recovery_projection_error, *error, "{id}");
            }
            let persisted = read_trajectory_index(&dir).await.unwrap().unwrap();
            assert_eq!(persisted.entries.len(), cases.len());
            assert!(persisted
                .entries
                .iter()
                .all(|entry| entry.recovery_projection_version == RECOVERY_PROJECTION_VERSION));
            scope.reset();
            let warm = if coordinated {
                coordinator.list_entries(&dir, None).await.unwrap()
            } else {
                list_trajectory_entries_from_index_or_rebuild_with_counter_scope(&dir, None, &scope)
                    .await
                    .unwrap()
            };
            assert_eq!(warm, cold);
            assert_eq!(scope.snapshot().directory_scans, 0);
            assert_eq!(scope.snapshot().index_reads, 0);
            if coordinated {
                scope.reset();
                let restarted =
                    TrajectoryIndexCoordinator::with_listing_counter_scope(scope.clone());
                assert_eq!(restarted.list_entries(&dir, None).await.unwrap(), cold);
                assert_eq!(scope.snapshot().directory_scans, 0);
                assert_eq!(scope.snapshot().checkpoint_writes, 0);
                let path = write_trajectory(&dir, "foreign", "Foreign", "agent").await;
                let mut value: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).await.unwrap()).unwrap();
                let waiting_path = dir.join("waiting.json");
                let waiting: serde_json::Value =
                    serde_json::from_slice(&fs::read(waiting_path).await.unwrap()).unwrap();
                value["recovery"] = waiting["recovery"].clone();
                fs::write(&path, serde_json::to_vec(&value).unwrap())
                    .await
                    .unwrap();
                coordinator
                    .upsert(&dir, entry_for_path(&dir, &path).await)
                    .await
                    .unwrap();
                coordinator.flush_all().await.unwrap();
                let persisted = read_persisted_trajectory_index_sync(&dir).unwrap().unwrap();
                assert!(persisted.cursor.journal_offset > 0);
                let cached = SyncedPersistedIndex {
                    index: TrajectoryIndex {
                        entries: cold.clone(),
                        ..persisted.index
                    },
                    cursor: TrajectoryIndexJournalCursor {
                        journal_offset: 0,
                        last_seq: 0,
                        ..persisted.cursor
                    },
                    checkpoint_present: true,
                    rebuilt: false,
                };
                let synced =
                    sync_persisted_index_for_flush_sync(&dir, Some(cached), None, None, &scope)
                        .unwrap();
                assert_eq!(
                    synced
                        .index
                        .entries
                        .iter()
                        .find(|entry| entry.id == "foreign")
                        .unwrap()
                        .recovery_projection_version,
                    0
                );
                let path = write_trajectory(&dir, "local", "Local", "agent").await;
                restarted
                    .upsert(&dir, entry_for_path(&dir, &path).await)
                    .await
                    .unwrap();
                restarted.flush_all().await.unwrap();
                let merged = restarted.list_entries(&dir, None).await.unwrap();
                assert_eq!(merged.len(), cold.len() + 2);
                assert!(merged
                    .iter()
                    .all(|entry| entry.recovery_projection_version == RECOVERY_PROJECTION_VERSION));
                assert_eq!(
                    merged
                        .iter()
                        .find(|entry| entry.id == "foreign")
                        .unwrap()
                        .recovery_state,
                    Some(RecoveryState::NeedsAction)
                );
                scope.reset();
                assert_eq!(restarted.list_entries(&dir, None).await.unwrap(), merged);
                assert_eq!(scope.snapshot().directory_scans, 0);
                assert_eq!(scope.snapshot().index_reads, 0);
                assert_eq!(scope.snapshot().checkpoint_writes, 0);
            }
        }
    }

    #[serial_test::serial(trajectory_perf)]
    #[tokio::test]
    async fn coordinator_advisory_lock_wait_is_recorded_for_a_contended_flush() {
        let _lock = perf_diagnostics::PERF_RECORDER_TEST_LOCK.lock().unwrap();
        let (_guard, sink) = install_perf_recorder();
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let blocker = crate::host::lock::open_lock(&dir.join(".index.json.lock")).unwrap();
        let mut blocker = blocker;
        let blocker_guard = crate::host::lock::try_lock(&mut blocker).unwrap();
        let coordinator = TrajectoryIndexCoordinator::with_timing(
            Duration::from_millis(25),
            Duration::from_millis(5),
        );
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();

        assert!(coordinator.flush_all().await.is_err());

        let events = sink.events();
        assert!(events.iter().any(|event| {
            event.component == PerfComponent::TrajectoryIndexLockWait.as_str()
                && event.outcome == PerfOutcome::Failure.as_str()
                && event.path_hash.is_some()
        }));
        drop(blocker_guard);
    }

    #[tokio::test]
    async fn internal_trace_skip_is_cached_and_changed_visible_file_is_indexed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("trace.json");
        let internal = format!(
            concat!(
                "{{\n",
                "  \"id\": \"trace\",\n",
                "  \"title\": \"Trace\",\n",
                "  \"created_at\": \"2026-01-01T00:00:00Z\",\n",
                "  \"updated_at\": \"2026-01-01T00:00:01Z\",\n",
                "  \"model\": \"test-model\",\n",
                "  \"mode\": \"agent\",\n",
                "  \"tool_use\": \"agent\",\n",
                "  \"messages\": [{{\"role\":\"user\",\"content\":\"{}\"}}],\n",
                "  \"link_type\": \"internal:tool-trace\"\n",
                "}}"
            ),
            "x".repeat(128 * 1024)
        );
        fs::write(&path, internal).await.unwrap();

        assert!(list_trajectory_entries_from_index_or_rebuild(&dir, None)
            .await
            .unwrap()
            .is_empty());
        let first_index = read_trajectory_index(&dir).await.unwrap().unwrap();
        assert_eq!(first_index.skipped_files.len(), 1);
        assert_eq!(first_index.skipped_files[0].file_name, "trace.json");
        let marker = first_index.updated_at;

        assert!(list_trajectory_entries_from_index_or_rebuild(&dir, None)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            read_trajectory_index(&dir)
                .await
                .unwrap()
                .unwrap()
                .updated_at,
            marker
        );

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        write_trajectory(&dir, "trace", "Visible", "agent").await;
        let entries = list_trajectory_entries_from_index_or_rebuild(&dir, None)
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Visible");
        let final_index = read_trajectory_index(&dir).await.unwrap().unwrap();
        assert!(final_index.skipped_files.is_empty());
        assert_eq!(final_index.entries.len(), 1);
    }

    #[tokio::test]
    async fn upsert_after_missing_index_preserves_existing_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path_1 = write_trajectory(&dir, "chat-1", "One", "agent").await;
        write_trajectory(&dir, "chat-2", "Two", "agent").await;
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path_1).await.unwrap()).unwrap();

        upsert_trajectory_index_entry_from_value(&dir, &path_1, &value, None)
            .await
            .unwrap();
        let entries = list_trajectory_entries_from_index_or_rebuild(&dir, None)
            .await
            .unwrap();

        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|entry| entry.id == "chat-2"));
    }

    #[tokio::test]
    async fn new_journal_is_verifiable_by_old_typed_reader() {
        // Frozen a18db4d6f contract; 51d71d76e has identical relevant structs
        // and CRC32 implementation. Unknown entry fields are dropped by serde.
        #[derive(Serialize, Deserialize)]
        struct OldWork {
            records: Vec<serde_json::Value>,
            provenance_complete: bool,
            source_revision: u64,
            measured_tokens: Option<u64>,
        }
        #[derive(Serialize, Deserialize)]
        struct OldEntry {
            pub id: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub work: Option<OldWork>,
            pub file_name: String,
            #[serde(default)]
            pub source: TrajectoryIndexSource,
            pub created_at: String,
            pub updated_at: String,
            pub title: String,
            pub model: String,
            pub mode: String,
            pub message_count: usize,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub parent_id: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub link_type: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub root_chat_id: Option<String>,
            #[serde(default)]
            pub is_title_generated: bool,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub worktree: Option<WorktreeMeta>,
            #[serde(default)]
            pub total_lines_added: i64,
            #[serde(default)]
            pub total_lines_removed: i64,
            #[serde(default)]
            pub tasks_total: i32,
            #[serde(default)]
            pub tasks_done: i32,
            #[serde(default)]
            pub tasks_failed: i32,
            #[serde(default)]
            pub total_prompt_tokens: u64,
            #[serde(default)]
            pub total_completion_tokens: u64,
            #[serde(default)]
            pub total_tokens: u64,
            #[serde(default)]
            pub total_cache_read_tokens: u64,
            #[serde(default)]
            pub total_cache_creation_tokens: u64,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub total_cost_usd: Option<f64>,
            #[serde(default)]
            pub displayable_chat: bool,
            #[serde(default)]
            pub waiting_for_card_ids: Vec<String>,
            #[serde(default)]
            pub file_len: u64,
            #[serde(default)]
            pub file_modified_unix_ms: i64,
        }
        #[derive(Serialize, Deserialize)]
        struct OldPayload {
            seq: u64,
            writer_id: String,
            ts_ms: i64,
            #[serde(default)]
            updated_at: String,
            #[serde(default)]
            upserts: Vec<OldEntry>,
            #[serde(default)]
            removes: Vec<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            skipped: Option<Vec<TrajectoryIndexSkippedFile>>,
        }
        #[derive(Serialize, Deserialize)]
        struct OldRecord {
            #[serde(default = "default_journal_schema_version")]
            schema: u32,
            #[serde(flatten)]
            payload: OldPayload,
            checksum: u32,
        }
        let temp = tempfile::tempdir().unwrap();
        let path = write_trajectory(temp.path(), "compat", "Compatible", "agent").await;
        let mut entry = entry_for_path(temp.path(), &path).await;
        entry.recovery_state = Some(RecoveryState::NeedsAction);
        entry.recovery_projection_error = true;
        assert!(entry.work_ref.is_some());
        let bytes = encode_journal_record(TrajectoryIndexJournalPayload {
            seq: 1,
            writer_id: "new".into(),
            ts_ms: 1,
            updated_at: "now".into(),
            upserts: vec![entry],
            removes: vec![],
            skipped: None,
        })
        .unwrap();
        let old: OldRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            crc32(&serde_json::to_vec(&old.payload).unwrap()),
            old.checksum,
            "old typed journal reader must verify the new writer checksum"
        );
        assert!(
            !old.payload.upserts[0]
                .work
                .as_ref()
                .unwrap()
                .provenance_complete
        );
        let replay = scan_trajectory_index_journal(&bytes).unwrap();
        assert!(
            replay.records[0].upserts[0].work_ref.is_none(),
            "journal replay without a reference must remain unresolved"
        );
    }

    #[tokio::test]
    async fn a_replayed_entry_learns_again_whether_its_chat_was_used() {
        let note = |id| json!({"role":"cd_instruction","content":"note","tool_call_id":id});
        let event = |kind| json!({"role":"event","content":"note","event":{"subkind":kind}});
        for (note, unused) in [
            (note("worktree_enabled"), true),
            (note(""), false),
            (event("mode_switch"), true),
            (event("system_notice"), false),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path();
            let path = write_trajectory(dir, "chat", "Chat", "agent").await;
            let mut saved: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&path).await.unwrap()).unwrap();
            saved["messages"] = json!([note]);
            fs::write(&path, saved.to_string()).await.unwrap();
            let entry = entry_for_path(dir, &path).await;
            assert_eq!(entry.unused, Some(unused));
            let bytes = encode_journal_record(TrajectoryIndexJournalPayload {
                seq: 1,
                writer_id: "new".into(),
                ts_ms: 1,
                updated_at: "now".into(),
                upserts: vec![entry],
                removes: vec![],
                skipped: None,
            })
            .unwrap();
            let replay = scan_trajectory_index_journal(&bytes).unwrap();
            let replayed = &replay.records[0].upserts[0];
            assert_eq!(replayed.unused, None, "older engines verify the journal");
            let hydrated = hydrate_unchanged_recovery_projection(dir, replayed).unwrap();
            assert_eq!(hydrated.unused, Some(unused));
        }
    }

    #[tokio::test]
    async fn legacy_inline_journal_replay_cannot_resurrect_records() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "journal", "Journal secret", "agent").await;
        let mut entry = serde_json::to_value(entry_for_path(dir, &path).await).unwrap();
        entry["work"] = json!({"records":[{"path":"/guarded/journal", "zone":"guarded", "attribution":"observed"}], "provenance_complete":true, "source_revision":8, "measured_tokens":12});
        entry.as_object_mut().unwrap().remove("work_ref");
        let payload = json!({"seq":1,"writer_id":"old","ts_ms":1,"updated_at":"now","upserts":[entry],"removes":[]});
        let checksum = crc32(&serde_json::to_vec(&payload).unwrap());
        let mut record = json!({"schema":1});
        record
            .as_object_mut()
            .unwrap()
            .extend(payload.as_object().unwrap().clone());
        record["checksum"] = json!(checksum);
        let mut bytes = serde_json::to_vec(&record).unwrap();
        bytes.push(b'\n');
        let scan = scan_trajectory_index_journal(&bytes).unwrap();
        assert_eq!(scan.records.len(), 1);
        let mut index = TrajectoryIndex::default();
        replay_journal_records(&mut index, &scan.records, 0);
        assert_eq!(index.entries[0].id, "journal");
        assert!(!index.entries[0].work.as_ref().unwrap().provenance_complete);
        assert_eq!(
            index.entries[0].work_ref.as_ref().unwrap().state,
            WorkReferenceState::Unresolved
        );
        assert!(index.entries[0].work.as_ref().unwrap().needs_compaction);
    }

    #[tokio::test]
    async fn compacting_write_preserves_unchanged_legacy_sibling_and_truncates_journal() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = write_trajectory(dir, "sibling", "Private sibling", "agent").await;
        let entry = entry_for_path(dir, &path).await;
        let mut wire = serde_json::to_value(&entry).unwrap();
        wire["work"] = json!({"records":[{"path":"/guarded/secret", "zone":"guarded", "attribution":"declared"}], "provenance_complete":true, "source_revision":7, "measured_tokens":42});
        wire.as_object_mut().unwrap().remove("work_ref");
        let checkpoint = json!({"schema_version":1,"entries":[wire],"applied_seq":0});
        std::fs::write(
            trajectory_index_path(dir),
            serde_json::to_vec(&checkpoint).unwrap(),
        )
        .unwrap();
        let coordinator = TrajectoryIndexCoordinator::default();
        let loaded = coordinator.snapshot(dir, None).await.unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert!(loaded.entries[0].work.as_ref().unwrap().records.is_empty());
        let path = write_trajectory(dir, "new", "New", "agent").await;
        coordinator
            .upsert(dir, entry_for_path(dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(trajectory_index_path(dir)).unwrap()).unwrap();
        let entries = disk["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        let sibling = entries.iter().find(|e| e["id"] == "sibling").unwrap();
        assert_eq!(sibling["work"]["records"], json!([]));
        assert_eq!(sibling["work"]["provenance_complete"], false);
        assert_eq!(sibling["work_ref"]["state"], "unresolved");
        assert_eq!(sibling["work"]["measured_tokens"], 42);
        assert_eq!(
            std::fs::metadata(trajectory_index_journal_path(dir))
                .map(|m| m.len())
                .unwrap_or(0),
            0
        );
    }

    #[tokio::test]
    async fn displayable_filter_marks_task_buddy_and_child_links_non_displayable() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        for (id, mode, extra) in [
            ("task-agent", "task_agent", json!({})),
            ("task-planner", "task_planner", json!({})),
            ("buddy", "agent", json!({"buddy_meta": {"x": true}})),
            (
                "child",
                "agent",
                json!({"parent_id": "root", "link_type": "subagent"}),
            ),
        ] {
            fs::create_dir_all(&dir).await.unwrap();
            let path = dir.join(format!("{id}.json"));
            let mut value = json!({
                "id": id,
                "title": id,
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:01Z",
                "model": "test-model",
                "mode": mode,
                "tool_use": "agent",
                "messages": []
            });
            for (k, v) in extra.as_object().unwrap() {
                value[k] = v.clone();
            }
            fs::write(&path, serde_json::to_string(&value).unwrap())
                .await
                .unwrap();
            let entry = entry_from_trajectory_value(&dir, &path, &value, None, None).unwrap();
            assert!(!entry.displayable_chat, "{id} should be hidden");
        }
    }

    async fn entry_for_path(dir: &Path, path: &Path) -> TrajectoryIndexEntry {
        let value = serde_json::from_str(&fs::read_to_string(path).await.unwrap()).unwrap();
        entry_from_trajectory_value(dir, path, &value, None, None).unwrap()
    }

    #[tokio::test]
    async fn probe_external_new_file_before_upsert_is_still_listed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        assert_eq!(coordinator.list_entries(&dir, None).await.unwrap().len(), 1);

        // an external writer drops a new trajectory into the same directory
        tokio::time::sleep(Duration::from_millis(20)).await;
        write_trajectory(&dir, "chat-2", "Two", "agent").await;

        // our own process then saves chat-1 again
        let rewritten = write_trajectory(&dir, "chat-1", "Renamed", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &rewritten).await)
            .await
            .unwrap();

        let ids: Vec<String> = coordinator
            .list_entries(&dir, None)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert!(
            ids.contains(&"chat-2".to_string()),
            "listing lost the externally created trajectory: {ids:?}"
        );
    }

    #[tokio::test]
    async fn coordinator_recovers_an_unflushed_committed_trajectory_on_restart() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        drop(coordinator);

        let restarted = TrajectoryIndexCoordinator::new();
        let entries = restarted.list_entries(&dir, None).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "chat-1");
        restarted.flush_all().await.unwrap();
        assert_eq!(
            read_trajectory_index(&dir)
                .await
                .unwrap()
                .unwrap()
                .entries
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn coordinator_orders_remove_then_upsert_and_upsert_then_remove() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let entry = entry_for_path(&dir, &path).await;
        let coordinator = TrajectoryIndexCoordinator::new();
        let ids = HashSet::from(["chat-1".to_string()]);

        coordinator.remove(&dir, ids.clone()).await.unwrap();
        coordinator.upsert(&dir, entry.clone()).await.unwrap();
        coordinator.flush_all().await.unwrap();
        assert_eq!(
            read_trajectory_index(&dir)
                .await
                .unwrap()
                .unwrap()
                .entries
                .len(),
            1
        );

        coordinator.upsert(&dir, entry).await.unwrap();
        coordinator.remove(&dir, ids).await.unwrap();
        coordinator.flush_all().await.unwrap();
        assert!(read_trajectory_index(&dir)
            .await
            .unwrap()
            .unwrap()
            .entries
            .is_empty());
    }

    #[tokio::test]
    async fn coordinator_failed_flush_retains_pending_mutations_for_retry() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();

        let blocker = crate::host::lock::open_lock(&dir.join(".index.json.lock")).unwrap();
        let mut blocker = blocker;
        let _guard = crate::host::lock::try_lock(&mut blocker).unwrap();
        let fast = TrajectoryIndexCoordinator::with_timing(
            Duration::from_millis(25),
            Duration::from_millis(5),
        );
        fast.upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        assert!(fast.flush_all().await.is_err());
        drop(_guard);
        fast.flush_all().await.unwrap();

        assert_eq!(
            read_trajectory_index(&dir)
                .await
                .unwrap()
                .unwrap()
                .entries
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn write_trajectory_index_atomic_owned_inner_cleans_temp_file_on_failure() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        fs::create_dir_all(&dir).await.unwrap();
        let error = write_trajectory_index_atomic_owned_inner_with_rename_failure(
            &dir,
            TrajectoryIndex::default(),
            true,
        )
        .await
        .unwrap_err();
        assert!(error.contains("Failed to rename"));

        let mut entries = tokio::fs::read_dir(&dir).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            assert!(!entry
                .file_name()
                .to_string_lossy()
                .contains(".index.json.tmp-"));
        }
    }

    #[tokio::test]
    async fn legacy_cached_listing_reflects_external_creation_and_deletion() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;

        assert_eq!(
            list_trajectory_entries_from_index_or_rebuild(&dir, None)
                .await
                .unwrap()
                .len(),
            1
        );

        write_trajectory(&dir, "chat-2", "Two", "agent").await;
        assert_eq!(
            list_trajectory_entries_from_index_or_rebuild(&dir, None)
                .await
                .unwrap()
                .len(),
            2
        );

        fs::remove_file(path).await.unwrap();
        let entries = list_trajectory_entries_from_index_or_rebuild(&dir, None)
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "chat-2");
    }

    #[tokio::test]
    async fn cached_listings_reflect_created_modified_and_deleted_trajectories() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        assert_eq!(coordinator.list_entries(&dir, None).await.unwrap().len(), 1);

        write_trajectory(&dir, "chat-2", "Two", "agent").await;
        assert_eq!(coordinator.list_entries(&dir, None).await.unwrap().len(), 2);

        tokio::time::sleep(Duration::from_millis(20)).await;
        write_trajectory(&dir, "chat-1", "Renamed", "agent").await;
        let entries = coordinator.list_entries(&dir, None).await.unwrap();
        assert_eq!(
            entries
                .iter()
                .find(|entry| entry.id == "chat-1")
                .unwrap()
                .title,
            "Renamed"
        );

        fs::remove_file(dir.join("chat-2.json")).await.unwrap();
        let entries = coordinator.list_entries(&dir, None).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "chat-1");
    }

    #[tokio::test]
    async fn upsert_of_a_rewritten_trajectory_keeps_the_listing_fresh() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let listing_counter_scope = TrajectoryIndexListingCounterScope::local();
        let coordinator =
            TrajectoryIndexCoordinator::with_listing_counter_scope(listing_counter_scope.clone());
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        coordinator.list_entries(&dir, None).await.unwrap();

        tokio::time::sleep(Duration::from_millis(20)).await;
        let rewritten = write_trajectory(&dir, "chat-1", "Renamed", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &rewritten).await)
            .await
            .unwrap();
        let subchat = write_trajectory(&dir.join("chat-1"), "subchat-1", "Sub", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &subchat).await)
            .await
            .unwrap();
        listing_counter_scope.reset();

        let entries = coordinator.list_entries(&dir, None).await.unwrap();

        assert_eq!(
            entries
                .iter()
                .find(|entry| entry.id == "chat-1")
                .unwrap()
                .title,
            "Renamed"
        );
        assert!(entries.iter().any(|entry| entry.id == "subchat-1"));
        let counters = listing_counter_scope.snapshot();
        assert_eq!(counters.directory_scans, 0);
        assert_eq!(counters.cache_hits, 1);
    }

    #[tokio::test]
    async fn external_subchat_created_before_a_nested_upsert_is_still_listed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        fs::create_dir_all(dir.join("chat-1")).await.unwrap();
        let scope = TrajectoryIndexListingCounterScope::local();
        let coordinator = TrajectoryIndexCoordinator::with_listing_counter_scope(scope.clone());
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        coordinator.list_entries(&dir, None).await.unwrap();

        write_trajectory(&dir.join("chat-1"), "subchat-external", "External", "agent").await;
        let mine = write_trajectory(&dir.join("chat-1"), "subchat-mine", "Mine", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &mine).await)
            .await
            .unwrap();
        scope.reset();
        let entries = coordinator.list_entries(&dir, None).await.unwrap();
        assert!(entries.iter().any(|entry| entry.id == "subchat-external"));
        assert!(entries.iter().any(|entry| entry.id == "subchat-mine"));
        assert_eq!(scope.snapshot().directory_scans, 1);
    }

    async fn write_internal_trajectory(dir: &Path, id: &str) {
        fs::create_dir_all(dir).await.unwrap();
        let value = json!({
            "id": id,
            "title": id,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:01Z",
            "model": "test-model",
            "mode": "agent",
            "tool_use": "agent",
            "messages": [],
            "link_type": "internal:tool-trace"
        });
        fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_string_pretty(&value).unwrap(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn list_entries_within_ttl_does_not_rebuild_file_names() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        write_trajectory(&dir, "chat-1", "One", "agent").await;
        write_trajectory(&dir, "chat-2", "Two", "agent").await;
        write_internal_trajectory(&dir, "trace-1").await;
        let scope = TrajectoryIndexListingCounterScope::local();
        let coordinator = TrajectoryIndexCoordinator::with_listing_counter_scope(scope.clone())
            .with_generation_ttl(Duration::from_secs(30));
        let cold = coordinator.list_entries(&dir, None).await.unwrap();
        assert_eq!(cold.len(), 2);

        scope.reset();
        let warm = coordinator.list_entries(&dir, None).await.unwrap();
        let counters = scope.snapshot();

        assert_eq!(warm, cold);
        assert_eq!(counters.generation_checks, 0);
        assert_eq!(counters.directory_scans, 0);
        assert_eq!(counters.index_reads, 0);
        assert_eq!(counters.cache_hits, 1);
    }

    #[tokio::test]
    async fn list_entries_outside_ttl_still_validates_freshness() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        write_trajectory(&dir, "chat-1", "One", "agent").await;
        let scope = TrajectoryIndexListingCounterScope::local();
        let coordinator = TrajectoryIndexCoordinator::with_listing_counter_scope(scope.clone())
            .with_generation_ttl(Duration::from_millis(50));
        assert_eq!(coordinator.list_entries(&dir, None).await.unwrap().len(), 1);

        tokio::time::sleep(Duration::from_millis(80)).await;
        scope.reset();
        let unchanged = coordinator.list_entries(&dir, None).await.unwrap();
        let counters = scope.snapshot();
        assert_eq!(unchanged.len(), 1);
        assert_eq!(counters.generation_checks, 1);
        assert_eq!(counters.directory_scans, 0);
        assert_eq!(counters.cache_hits, 1);

        write_trajectory(&dir, "chat-2", "Two", "agent").await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        scope.reset();
        let changed = coordinator.list_entries(&dir, None).await.unwrap();
        let counters = scope.snapshot();
        assert_eq!(changed.len(), 2);
        assert_eq!(counters.generation_checks, 1);
        assert_eq!(counters.directory_scans, 1);
        assert_eq!(counters.cache_hits, 0);
    }

    #[tokio::test]
    async fn flush_without_changes_does_not_rewrite_the_index() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        let entry = entry_for_path(&dir, &path).await;
        coordinator.upsert(&dir, entry.clone()).await.unwrap();
        coordinator.flush_all().await.unwrap();
        let index_path = trajectory_index_path(&dir);
        let before_bytes = fs::read(&index_path).await.unwrap();
        let before_modified = fs::metadata(&index_path).await.unwrap().modified().unwrap();

        tokio::time::sleep(Duration::from_millis(20)).await;
        coordinator.upsert(&dir, entry).await.unwrap();
        coordinator.flush_all().await.unwrap();

        assert_eq!(fs::read(&index_path).await.unwrap(), before_bytes);
        assert_eq!(
            fs::metadata(&index_path).await.unwrap().modified().unwrap(),
            before_modified
        );
        assert_eq!(coordinator.list_entries(&dir, None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn tmp_sweeper_removes_only_old_index_tmp_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        write_trajectory(&dir, "chat-1", "One", "agent").await;
        let old = dir.join(format!("{}old", trajectory_index_tmp_prefix()));
        let fresh = dir.join(format!("{}fresh", trajectory_index_tmp_prefix()));
        let unrelated = dir.join("notes.tmp-old");
        for path in [&old, &fresh, &unrelated] {
            fs::write(path, b"{}").await.unwrap();
        }
        let stale_time = SystemTime::now() - Duration::from_secs(20 * 60);
        for path in [&old, &unrelated] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(stale_time)
                .unwrap();
        }

        let removed = sweep_trajectory_index_tmp_files_in_roots(
            &[dir.clone()],
            TRAJECTORY_INDEX_TMP_SWEEP_MAX_AGE,
        )
        .await;

        assert_eq!(removed, 1);
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(unrelated.exists());
        assert!(dir.join("chat-1.json").exists());
    }

    fn listing_calls(
        counters: &TrajectoryIndexListingCounters,
        caller: TrajectoryIndexListingCaller,
    ) -> u64 {
        counters
            .calls_by_caller
            .iter()
            .find(|(name, _)| *name == caller.as_str())
            .expect("known caller")
            .1
    }

    fn canonical(dir: &Path) -> PathBuf {
        crate::files_correction::canonicalize_normalized_path(dir.to_path_buf())
    }

    #[tokio::test]
    async fn find_entry_by_id_resolves_without_sweeping_all_dirs() {
        const DIRECTORY_COUNT: usize = 24;

        let temp = tempfile::tempdir().unwrap();
        let scope = TrajectoryIndexListingCounterScope::local();
        let coordinator = TrajectoryIndexCoordinator::with_listing_counter_scope(scope.clone())
            .with_generation_ttl(Duration::from_secs(30));
        let mut dirs = Vec::new();
        for number in 0..DIRECTORY_COUNT {
            let dir = temp.path().join(format!("trajectories-{number}"));
            write_trajectory(&dir, &format!("chat-{number}"), "One", "agent").await;
            coordinator.list_entries(&dir, None).await.unwrap();
            dirs.push(dir);
        }

        scope.reset();
        let (dir, entry) = coordinator
            .find_entry_by_id("chat-17", TrajectoryIndexListingCaller::ChatPathLookup)
            .await
            .expect("the id map resolves the chat");
        let counters = scope.snapshot();

        assert_eq!(dir, canonical(&dirs[17]));
        assert_eq!(entry.id, "chat-17");
        assert_eq!(
            trajectory_file_path_for_entry(&dir, &entry),
            canonical(&dirs[17]).join("chat-17.json")
        );
        assert_eq!(
            listing_calls(&counters, TrajectoryIndexListingCaller::ChatPathLookup),
            1,
            "one resolution must cost one listing, not one per directory"
        );
        assert_eq!(counters.directory_scans, 0);
        assert_eq!(counters.index_reads, 0);
    }

    #[tokio::test]
    async fn find_entry_by_id_handles_missing_and_duplicate_ids() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        write_trajectory(&first, "chat-1", "One", "agent").await;
        write_trajectory(&second, "chat-1", "Two", "agent").await;
        let scope = TrajectoryIndexListingCounterScope::local();
        let coordinator = TrajectoryIndexCoordinator::with_listing_counter_scope(scope.clone())
            .with_generation_ttl(Duration::from_secs(30));
        coordinator.list_entries(&first, None).await.unwrap();
        coordinator.list_entries(&second, None).await.unwrap();

        scope.reset();
        assert!(coordinator
            .find_entry_by_id("chat-missing", TrajectoryIndexListingCaller::ChatPathLookup)
            .await
            .is_none());
        assert_eq!(
            listing_calls(
                &scope.snapshot(),
                TrajectoryIndexListingCaller::ChatPathLookup
            ),
            0,
            "a miss must not list anything"
        );

        let hits = coordinator
            .find_entries_by_id("chat-1", TrajectoryIndexListingCaller::ChatPathLookup)
            .await;

        // Precedence is coordinator-load order: the directory registered first wins. Here that
        // is the listing order above, not `list_trajectory_dirs` order, and a duplicated id may
        // therefore resolve to a different (still valid) file than the full scan would pick.
        assert_eq!(
            hits.iter().map(|(dir, _)| dir.clone()).collect::<Vec<_>>(),
            vec![canonical(&first), canonical(&second)]
        );
        assert_eq!(hits[0].1.title, "One");
        assert_eq!(
            coordinator
                .find_entry_by_id("chat-1", TrajectoryIndexListingCaller::ChatPathLookup)
                .await
                .unwrap()
                .0,
            canonical(&first)
        );
    }

    #[tokio::test]
    async fn id_map_stays_consistent_across_reconcile_and_removal() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        let (found_dir, entry) = coordinator
            .find_entry_by_id("chat-1", TrajectoryIndexListingCaller::ChatPathLookup)
            .await
            .unwrap();
        assert!(trajectory_file_path_for_entry(&found_dir, &entry).exists());

        write_trajectory(&dir, "chat-2", "Two", "agent").await;
        coordinator.reconcile(&dir, None).await.unwrap();
        let (found_dir, entry) = coordinator
            .find_entry_by_id("chat-2", TrajectoryIndexListingCaller::ChatPathLookup)
            .await
            .unwrap();
        assert!(trajectory_file_path_for_entry(&found_dir, &entry).exists());

        fs::remove_file(dir.join("chat-2.json")).await.unwrap();
        coordinator.reconcile(&dir, None).await.unwrap();
        assert!(coordinator
            .find_entry_by_id("chat-2", TrajectoryIndexListingCaller::ChatPathLookup)
            .await
            .is_none());
        assert!(coordinator.entry_dirs_for_id("chat-2").is_empty());

        coordinator
            .remove(&dir, HashSet::from(["chat-1".to_string()]))
            .await
            .unwrap();
        coordinator.checkpoint_all().await.unwrap();
        assert!(coordinator.entry_dirs_for_id("chat-1").is_empty());
        assert!(coordinator
            .find_entry_by_id("chat-1", TrajectoryIndexListingCaller::ChatPathLookup)
            .await
            .is_none());
    }

    async fn sidebar_refresh(
        coordinator: &TrajectoryIndexCoordinator,
        dirs: &[PathBuf],
    ) -> Vec<String> {
        let mut rendered = Vec::new();
        for dir in dirs {
            if coordinator.directory_has_displayable_entries(dir) == Some(false) {
                continue;
            }
            let entries = list_trajectory_entries_with_rollout_shared_for(
                coordinator,
                dir,
                None,
                TrajectoryIndexListingCaller::Sidebar,
            )
            .await
            .unwrap();
            for entry in entries.iter() {
                if entry_counts_as_displayable_chat(entry) {
                    rendered.push(entry.id.clone());
                }
            }
        }
        rendered
    }

    #[tokio::test]
    async fn a_new_displayable_chat_in_a_skipped_task_dir_is_still_rendered() {
        let temp = tempfile::tempdir().unwrap();
        let coordinator =
            TrajectoryIndexCoordinator::new().with_generation_ttl(Duration::from_secs(30));
        let chats_dir = temp.path().join("trajectories");
        let task_dir = temp.path().join("tasks/task-1/trajectories/planner");
        write_trajectory(&chats_dir, "chat-1", "One", "agent").await;
        write_trajectory(&task_dir, "planner-1", "Planner", "task_planner").await;
        let dirs = vec![chats_dir, task_dir.clone()];
        assert_eq!(
            sidebar_refresh(&coordinator, &dirs).await,
            vec!["chat-1".to_string()]
        );

        let promoted = write_trajectory(&task_dir, "review-1", "Review", "agent").await;
        coordinator
            .upsert(&task_dir, entry_for_path(&task_dir, &promoted).await)
            .await
            .unwrap();

        assert_eq!(
            sidebar_refresh(&coordinator, &dirs).await,
            vec!["chat-1".to_string(), "review-1".to_string()]
        );
    }

    #[tokio::test]
    async fn upsert_before_first_listing_does_not_hide_the_directory() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator =
            TrajectoryIndexCoordinator::new().with_generation_ttl(Duration::from_secs(30));

        // A non-displayable chat lands in a directory the coordinator has never listed.
        let planner = write_trajectory(&dir, "planner-1", "Planner", "task_planner").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &planner).await)
            .await
            .unwrap();

        assert_eq!(
            coordinator.directory_has_displayable_entries(&dir),
            None,
            "one upsert never knows the whole directory"
        );
        assert_eq!(
            sidebar_refresh(&coordinator, &[dir.clone()]).await,
            vec!["chat-1".to_string()]
        );
    }

    #[tokio::test]
    async fn externally_created_displayable_chat_in_a_skipped_dir_is_still_rendered() {
        let temp = tempfile::tempdir().unwrap();
        let coordinator =
            TrajectoryIndexCoordinator::new().with_generation_ttl(Duration::from_millis(1));
        let chats_dir = temp.path().join("trajectories");
        let task_dir = temp.path().join("tasks/task-1/trajectories/planner");
        write_trajectory(&chats_dir, "chat-1", "One", "agent").await;
        write_trajectory(&task_dir, "planner-1", "Planner", "task_planner").await;
        let dirs = vec![chats_dir, task_dir.clone()];
        assert_eq!(
            sidebar_refresh(&coordinator, &dirs).await,
            vec!["chat-1".to_string()]
        );

        // an external writer creates a real chat in the skipped directory, without any upsert
        write_trajectory(&task_dir, "review-1", "Review", "agent").await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert_eq!(
            sidebar_refresh(&coordinator, &dirs).await,
            vec!["chat-1".to_string(), "review-1".to_string()]
        );
    }

    #[tokio::test]
    async fn coordinator_cross_process_child_writer() {
        let Ok(dir) = std::env::var("REFACT_TRAJECTORY_INDEX_CHILD_DIR") else {
            return;
        };
        let id = std::env::var("REFACT_TRAJECTORY_INDEX_CHILD_ID").unwrap();
        let dir = PathBuf::from(dir);
        let path = dir.join(format!("{id}.json"));
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        fs::write(dir.join(format!(".ready-{id}")), "ready")
            .await
            .unwrap();
        let release = dir.join(".release");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !release.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        coordinator.flush_all().await.unwrap();
    }

    #[tokio::test]
    async fn coordinator_cross_process_concurrent_writers_lose_zero_durable_entries() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        write_trajectory(&dir, "chat-1", "One", "agent").await;
        write_trajectory(&dir, "chat-2", "Two", "agent").await;
        let executable = std::env::current_exe().unwrap();
        let child_dir = dir.to_string_lossy().into_owned();
        let spawn_child = |id: &'static str| {
            let executable = executable.clone();
            let child_dir = child_dir.clone();
            tokio::task::spawn_blocking(move || {
                std::process::Command::new(executable)
                    .args([
                        "--exact",
                        "chat::trajectory_index::tests::coordinator_cross_process_child_writer",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env("REFACT_TRAJECTORY_INDEX_CHILD_DIR", child_dir)
                    .env("REFACT_TRAJECTORY_INDEX_CHILD_ID", id)
                    .status()
                    .unwrap()
            })
        };
        let first = spawn_child("chat-1");
        let second = spawn_child("chat-2");
        tokio::time::timeout(Duration::from_secs(10), async {
            while !dir.join(".ready-chat-1").exists() || !dir.join(".ready-chat-2").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        fs::write(dir.join(".release"), "release").await.unwrap();
        assert!(first.await.unwrap().success());
        assert!(second.await.unwrap().success());
        let index = read_trajectory_index(&dir).await.unwrap().unwrap();
        assert_eq!(index.entries.len(), 2);
    }

    #[tokio::test]
    async fn coordinator_rebuilds_corrupt_index_and_retains_skipped_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        write_trajectory(&dir, "chat-1", "One", "agent").await;
        fs::write(
            dir.join("internal.json"),
            json!({
                "id": "internal",
                "title": "Internal",
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:01Z",
                "model": "test-model",
                "mode": "agent",
                "tool_use": "agent",
                "messages": [],
                "link_type": "internal:test"
            })
            .to_string(),
        )
        .await
        .unwrap();
        fs::write(trajectory_index_path(&dir), "corrupt")
            .await
            .unwrap();
        let coordinator = TrajectoryIndexCoordinator::new();
        let snapshot = coordinator.snapshot(&dir, None).await.unwrap();
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.skipped_files.len(), 1);
        coordinator.flush_all().await.unwrap();
        let persisted = read_trajectory_index(&dir).await.unwrap().unwrap();
        assert_eq!(persisted.entries.len(), 1);
        assert_eq!(persisted.skipped_files.len(), 1);
    }

    #[tokio::test]
    async fn coordinator_listing_repairs_a_corrupt_cached_index() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        coordinator.list_entries(&dir, None).await.unwrap();

        fs::write(trajectory_index_path(&dir), "corrupt")
            .await
            .unwrap();

        let entries = coordinator.list_entries(&dir, None).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "chat-1");
        assert_eq!(
            read_trajectory_index(&dir)
                .await
                .unwrap()
                .unwrap()
                .entries
                .len(),
            1
        );
    }

    async fn journal_len(dir: &Path) -> u64 {
        fs::metadata(trajectory_index_journal_path(dir))
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0)
    }

    #[test]
    fn journal_replay_does_not_apply_regressing_or_duplicate_sequences() {
        let records: Vec<_> = [5, 3, 5, 6]
            .into_iter()
            .map(|seq| TrajectoryIndexJournalPayload {
                seq,
                writer_id: "test".to_string(),
                ts_ms: 0,
                updated_at: seq.to_string(),
                upserts: Vec::new(),
                removes: Vec::new(),
                skipped: None,
            })
            .collect();
        let mut index = TrajectoryIndex::default();
        assert_eq!(replay_journal_records(&mut index, &records[..3], 0), 5);
        assert_eq!(index.updated_at, "5");
        assert_eq!(replay_journal_records(&mut index, &records, 5), 6);
        assert_eq!(index.updated_at, "6");
        assert_eq!(index.applied_seq, 6);
    }

    #[tokio::test]
    async fn interleaved_coordinator_flushes_have_strictly_increasing_journal_sequences() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-0", "Initial", "agent").await;
        let first = TrajectoryIndexCoordinator::new();
        let second = TrajectoryIndexCoordinator::new();
        first
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        first.flush_all().await.unwrap();
        second.snapshot(&dir, None).await.unwrap();
        for n in 1..=6 {
            let coordinator = if n % 2 == 0 { &first } else { &second };
            let path = write_trajectory(&dir, &format!("chat-{n}"), "New", "agent").await;
            coordinator
                .upsert(&dir, entry_for_path(&dir, &path).await)
                .await
                .unwrap();
            coordinator.flush_all().await.unwrap();
        }
        let bytes = fs::read(trajectory_index_journal_path(&dir)).await.unwrap();
        let scan = scan_trajectory_index_journal(&bytes).unwrap();
        let seqs: Vec<_> = scan.records.iter().map(|record| record.seq).collect();
        assert_eq!(seqs.len(), 6);
        assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "{seqs:?}");
        assert_eq!(
            read_trajectory_index(&dir)
                .await
                .unwrap()
                .unwrap()
                .entries
                .len(),
            7
        );
    }

    #[tokio::test]
    async fn legacy_checkpoint_preserves_journal_commits_after_its_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        let stale = read_trajectory_index(&dir).await.unwrap().unwrap();
        let path = write_trajectory(&dir, "chat-2", "Two", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        assert!(journal_len(&dir).await > 0);
        write_trajectory_index_atomic(&dir, &stale).await.unwrap();
        assert_eq!(journal_len(&dir).await, 0);
        let persisted = read_trajectory_index(&dir).await.unwrap().unwrap();
        assert_eq!(persisted.entries.len(), 2);
        assert!(persisted.applied_seq > stale.applied_seq);
    }

    #[tokio::test]
    async fn legacy_checkpoint_preserves_already_compacted_commits() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path = write_trajectory(&dir, "chat-1", "One", "agent").await;
        upsert_trajectory_index_entry(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        let mut stale = read_trajectory_index(&dir).await.unwrap().unwrap();
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator.snapshot(&dir, None).await.unwrap();
        let path = write_trajectory(&dir, "chat-2", "Two", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        assert!(journal_len(&dir).await > 0);
        let latest = read_trajectory_index(&dir).await.unwrap().unwrap();
        write_trajectory_index_atomic(&dir, &latest).await.unwrap();
        assert_eq!(journal_len(&dir).await, 0);
        // A's pending deletion must apply, without deleting B's compacted insert.
        stale.entries.clear();
        write_trajectory_index_atomic(&dir, &stale).await.unwrap();
        let persisted = read_trajectory_index(&dir).await.unwrap().unwrap();
        assert_eq!(
            persisted
                .entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["chat-2"]
        );
        assert_eq!(persisted.applied_seq, latest.applied_seq);
    }

    #[tokio::test]
    async fn legacy_checkpoint_does_not_resurrect_compacted_removals_or_updates() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        for id in ["removed", "updated", "unchanged"] {
            let path = write_trajectory(&dir, id, "Old", "agent").await;
            upsert_trajectory_index_entry(&dir, entry_for_path(&dir, &path).await)
                .await
                .unwrap();
        }
        let mut stale = read_trajectory_index(&dir).await.unwrap().unwrap();
        let mut latest = stale.clone();
        latest.entries.retain(|entry| entry.id != "removed");
        latest
            .entries
            .iter_mut()
            .find(|entry| entry.id == "updated")
            .unwrap()
            .title = "New".into();
        write_trajectory_index_atomic(&dir, &latest).await.unwrap();
        stale
            .entries
            .iter_mut()
            .find(|entry| entry.id == "unchanged")
            .unwrap()
            .title = "Local".into();
        write_trajectory_index_atomic(&dir, &stale).await.unwrap();
        let persisted = read_trajectory_index(&dir).await.unwrap().unwrap();
        assert!(!persisted.entries.iter().any(|entry| entry.id == "removed"));
        assert_eq!(
            persisted
                .entries
                .iter()
                .find(|entry| entry.id == "updated")
                .unwrap()
                .title,
            "New"
        );
        assert_eq!(
            persisted
                .entries
                .iter()
                .find(|entry| entry.id == "unchanged")
                .unwrap()
                .title,
            "Local"
        );
    }

    #[tokio::test]
    async fn persisted_reader_and_checkpoint_writer_wait_for_file_lock() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_path_buf();
        let index = TrajectoryIndex {
            schema_version: TRAJECTORY_INDEX_SCHEMA_VERSION,
            updated_at: Utc::now().to_rfc3339(),
            ..Default::default()
        };
        write_trajectory_index_atomic(&dir, &index).await.unwrap();
        let lock_dir = dir.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            let mut lock =
                crate::host::lock::open_lock(&lock_dir.join(".index.json.lock")).unwrap();
            let _guard = crate::host::lock::try_lock(&mut lock).unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        ready_rx.await.unwrap();
        let read_dir = dir.clone();
        let mut reader =
            tokio::task::spawn_blocking(move || read_persisted_trajectory_index_sync(&read_dir));
        let write_dir = dir.clone();
        let mut writer =
            tokio::spawn(async move { write_trajectory_index_atomic(&write_dir, &index).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut reader)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut writer)
                .await
                .is_err()
        );
        release_tx.send(()).unwrap();
        blocker.await.unwrap();
        reader.await.unwrap().unwrap();
        writer.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn journal_replay_recovers_unflushed_commits_after_a_restart() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path_1 = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path_1).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        let checkpoint_bytes = fs::read(trajectory_index_path(&dir)).await.unwrap();

        let path_2 = write_trajectory(&dir, "chat-2", "Two", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path_2).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();

        assert!(
            journal_len(&dir).await > 0,
            "the batch must reach the journal"
        );
        assert_eq!(
            fs::read(trajectory_index_path(&dir)).await.unwrap(),
            checkpoint_bytes,
            "an appended batch must not rewrite the checkpoint"
        );
        let checkpoint: TrajectoryIndex = serde_json::from_slice(&checkpoint_bytes).unwrap();
        assert_eq!(checkpoint.entries.len(), 1);
        drop(coordinator);

        let restarted = TrajectoryIndexCoordinator::new();
        let mut ids: Vec<String> = restarted
            .snapshot(&dir, None)
            .await
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["chat-1".to_string(), "chat-2".to_string()]);
        assert_eq!(
            read_trajectory_index(&dir)
                .await
                .unwrap()
                .unwrap()
                .entries
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn journal_tolerates_a_torn_last_line() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path_1 = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path_1).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        let path_2 = write_trajectory(&dir, "chat-2", "Two", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path_2).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();

        let journal_path = trajectory_index_journal_path(&dir);
        let mut journal = fs::read(&journal_path).await.unwrap();
        journal.extend_from_slice(br#"{"schema":1,"seq":99,"writer_id":"tor"#);
        fs::write(&journal_path, journal).await.unwrap();

        let index = read_trajectory_index(&dir).await.unwrap().unwrap();
        assert_eq!(index.entries.len(), 2);
        assert!(index.entries.iter().any(|entry| entry.id == "chat-2"));

        let path_3 = write_trajectory(&dir, "chat-3", "Three", "agent").await;
        let restarted = TrajectoryIndexCoordinator::new();
        restarted
            .upsert(&dir, entry_for_path(&dir, &path_3).await)
            .await
            .unwrap();
        restarted.flush_all().await.unwrap();
        assert_eq!(
            read_trajectory_index(&dir)
                .await
                .unwrap()
                .unwrap()
                .entries
                .len(),
            3
        );
    }

    #[tokio::test]
    async fn corrupt_journal_line_rebuilds_the_index_from_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path_1 = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path_1).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        let path_2 = write_trajectory(&dir, "chat-2", "Two", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path_2).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();

        let journal_path = trajectory_index_journal_path(&dir);
        let mut journal = b"{\"schema\":1,\"seq\":1,\"corrupt\":true}\n".to_vec();
        journal.extend_from_slice(&fs::read(&journal_path).await.unwrap());
        fs::write(&journal_path, journal).await.unwrap();

        assert!(read_trajectory_index(&dir).await.is_err());

        let restarted = TrajectoryIndexCoordinator::new();
        let mut ids: Vec<String> = restarted
            .list_entries(&dir, None)
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["chat-1".to_string(), "chat-2".to_string()]);
        assert_eq!(journal_len(&dir).await, 0, "recovery checkpoints the index");
        assert_eq!(
            read_trajectory_index(&dir)
                .await
                .unwrap()
                .unwrap()
                .entries
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn checkpoint_truncates_the_journal_and_advances_the_watermark() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path_1 = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let coordinator = TrajectoryIndexCoordinator::new();
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path_1).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        let path_2 = write_trajectory(&dir, "chat-2", "Two", "agent").await;
        coordinator
            .upsert(&dir, entry_for_path(&dir, &path_2).await)
            .await
            .unwrap();
        coordinator.flush_all().await.unwrap();
        assert!(journal_len(&dir).await > 0);

        coordinator.checkpoint_all().await.unwrap();

        assert_eq!(journal_len(&dir).await, 0);
        let raw = fs::read(trajectory_index_path(&dir)).await.unwrap();
        let checkpoint: TrajectoryIndex = serde_json::from_slice(&raw).unwrap();
        assert_eq!(checkpoint.entries.len(), 2);
        assert!(
            checkpoint.applied_seq > 0,
            "the checkpoint must carry the journal watermark"
        );
    }

    #[tokio::test]
    async fn a_shrunken_journal_forces_a_full_reload() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("trajectories");
        let path_1 = write_trajectory(&dir, "chat-1", "One", "agent").await;
        let first = TrajectoryIndexCoordinator::new();
        let second = TrajectoryIndexCoordinator::new();
        first
            .upsert(&dir, entry_for_path(&dir, &path_1).await)
            .await
            .unwrap();
        first.flush_all().await.unwrap();
        assert_eq!(second.snapshot(&dir, None).await.unwrap().entries.len(), 1);

        let path_2 = write_trajectory(&dir, "chat-2", "Two", "agent").await;
        first
            .upsert(&dir, entry_for_path(&dir, &path_2).await)
            .await
            .unwrap();
        first.flush_all().await.unwrap();

        let path_3 = write_trajectory(&dir, "chat-3", "Three", "agent").await;
        second
            .upsert(&dir, entry_for_path(&dir, &path_3).await)
            .await
            .unwrap();
        second.flush_all().await.unwrap();

        first.checkpoint_all().await.unwrap();
        assert_eq!(journal_len(&dir).await, 0);

        let path_4 = write_trajectory(&dir, "chat-4", "Four", "agent").await;
        second
            .upsert(&dir, entry_for_path(&dir, &path_4).await)
            .await
            .unwrap();
        second.flush_all().await.unwrap();

        let mut ids: Vec<String> = read_trajectory_index(&dir)
            .await
            .unwrap()
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            vec![
                "chat-1".to_string(),
                "chat-2".to_string(),
                "chat-3".to_string(),
                "chat-4".to_string()
            ]
        );
    }
}
