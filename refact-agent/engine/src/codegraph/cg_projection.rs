use std::time::{Duration, Instant};

use refact_codegraph::{CodeGraphService, IndexingProjectionStats};

use super::cg_status::eta_seconds;
use crate::global_context::GlobalContext;
use crate::client_state::IndexingMetadata;

pub(super) use crate::client_state::IndexingState as Phase;

const MIN_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const QUEUE_BUCKET_SIZE: usize = 100;

pub(super) fn progress_bucket(queued: usize) -> usize {
    queued.div_ceil(QUEUE_BUCKET_SIZE)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MeasurementGeneration {
    workspace: u64,
    graph: u64,
}

impl MeasurementGeneration {
    pub(super) fn new(workspace: u64, service: &CodeGraphService) -> Self {
        Self {
            workspace,
            graph: service.graph_generation(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sample {
    phase: Phase,
    queued: usize,
    parse_failures: Option<i64>,
    cross_file_edges: Option<i64>,
    cross_file_ready: bool,
    measured_generation: Option<MeasurementGeneration>,
}

impl Sample {
    fn should_publish(self, previous: Self, elapsed: Duration) -> bool {
        self.phase != previous.phase
            || self.measured_generation != previous.measured_generation
            || self.parse_failures != previous.parse_failures
            || self.cross_file_edges != previous.cross_file_edges
            || self.cross_file_ready != previous.cross_file_ready
            || (self.queued > 0 && previous.queued == 0)
            || (elapsed >= MIN_PROGRESS_INTERVAL
                && progress_bucket(self.queued) != progress_bucket(previous.queued))
    }
}

pub(super) fn publish_before_store_ready(gcx: &GlobalContext, phase: Phase) {
    loop {
        let generation = gcx.client_state.workspace_generation();
        if gcx.client_state.project_indexing(
            generation,
            phase,
            0,
            Some(IndexingMetadata::workspace_seed(phase, 0)),
        ) {
            return;
        }
    }
}

pub(super) struct IndexingProjection {
    store_workspace_generation: u64,
    last: Option<(u64, Sample, Instant)>,
    stats: Option<(MeasurementGeneration, Option<IndexingProjectionStats>)>,
}

impl IndexingProjection {
    pub(super) fn new(store_workspace_generation: u64) -> Self {
        Self {
            store_workspace_generation,
            last: None,
            stats: None,
        }
    }

    pub(super) fn owns_measurements(&self, workspace: u64) -> bool {
        self.store_workspace_generation == workspace
    }

    pub(super) async fn measure(
        &mut self,
        workspace: u64,
        service: &CodeGraphService,
        force: bool,
    ) {
        let key = MeasurementGeneration::new(workspace, service);
        if !self.owns_measurements(workspace)
            || (!force
                && self
                    .stats
                    .as_ref()
                    .is_some_and(|(previous, _)| *previous == key))
        {
            return;
        }
        let stats = match service.indexing_projection_stats().await {
            Ok(stats) => Some(stats),
            Err(err) => {
                tracing::warn!("codegraph: unable to measure current indexing aggregates: {err}");
                None
            }
        };
        if key == MeasurementGeneration::new(workspace, service) {
            self.stats = Some((key, stats));
            if force {
                self.last = None;
            }
        }
    }

    pub(super) fn measured_stats(&self) -> Option<&IndexingProjectionStats> {
        self.stats.as_ref().and_then(|(_, stats)| stats.as_ref())
    }

    pub(super) fn observe(
        &mut self,
        gcx: &GlobalContext,
        workspace: u64,
        service: &CodeGraphService,
        queued: usize,
        idle_phase: Phase,
    ) {
        let key = MeasurementGeneration::new(workspace, service);
        let measurement = self
            .stats
            .as_ref()
            .filter(|(generation, _)| *generation == key);
        let phase = if idle_phase == Phase::Error
            || measurement.is_some_and(|(_, stats)| stats.is_none())
            || !service.is_available()
            || !gcx.codegraph_error.lock().unwrap().is_empty()
        {
            Phase::Error
        } else if queued > 0 || !service.is_initial_index_done() {
            Phase::Indexing
        } else {
            idle_phase
        };
        let stats = measurement
            .filter(|_| phase != Phase::Error)
            .and_then(|(_, stats)| stats.as_ref());
        let parse_failures = stats.map(|stats| stats.parse_failures);
        let cross_file_edges = stats.map(|stats| stats.cross_file_edges);
        let cross_file_ready = phase == Phase::Working
            && queued == 0
            && stats.is_some_and(|stats| stats.dirty_paths == 0);
        let sample = Sample {
            phase,
            queued,
            parse_failures,
            cross_file_edges,
            cross_file_ready,
            measured_generation: stats.map(|_| key),
        };
        let now = Instant::now();
        let publish = self.last.is_none_or(|(generation, previous, at)| {
            workspace != generation || sample.should_publish(previous, now.duration_since(at))
        });
        let update = publish.then(|| {
            let throughput = if self.owns_measurements(workspace) {
                service.throughput_files_per_min()
            } else {
                0.0
            };
            IndexingMetadata::from_producer(
                phase,
                queued,
                throughput,
                eta_seconds(queued, throughput),
                stats.map(|stats| &stats.counts),
                parse_failures,
            )
            .with_cross_file(cross_file_edges, cross_file_ready)
        });
        if gcx
            .client_state
            .project_indexing(workspace, phase, queued, update)
            && publish
        {
            self.last = Some((workspace, sample, now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_is_coalesced_without_delaying_lifecycle_transitions() {
        let last = Sample {
            phase: Phase::Indexing,
            queued: 600,
            parse_failures: Some(0),
            cross_file_edges: None,
            cross_file_ready: false,
            measured_generation: None,
        };
        let same_bucket = Sample {
            queued: 599,
            ..last
        };
        let new_bucket = Sample {
            queued: 500,
            ..last
        };
        let parse_failure = Sample {
            parse_failures: Some(1),
            ..last
        };
        let ready = Sample {
            phase: Phase::Working,
            queued: 0,
            ..last
        };
        let error = Sample {
            phase: Phase::Error,
            ..last
        };

        assert!(!same_bucket.should_publish(last, MIN_PROGRESS_INTERVAL));
        assert!(!new_bucket.should_publish(last, Duration::ZERO));
        assert!(new_bucket.should_publish(last, MIN_PROGRESS_INTERVAL));
        assert!(parse_failure.should_publish(last, Duration::ZERO));
        assert!(parse_failure.should_publish(last, MIN_PROGRESS_INTERVAL));
        assert!(ready.should_publish(last, Duration::ZERO));
        assert!(error.should_publish(last, Duration::ZERO));
        assert!(!ready.should_publish(ready, MIN_PROGRESS_INTERVAL));
    }
}
