pub mod admission;
pub mod assignment;
pub mod board_lock;
pub mod comments;
pub mod custody;
pub mod events;
pub mod goal;
pub mod index;
pub mod overlap;
pub mod overlap_order;
pub mod storage;
pub mod types;
pub mod waves;
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixtures;

#[cfg(test)]
pub(crate) mod board_pause_tests;
#[cfg(test)]
mod card_seal_tests;
#[cfg(test)]
mod dependency_gate_ab_restart_tests;
#[cfg(test)]
mod dependency_gate_paths_tests;
#[cfg(test)]
mod spawn_gate_tests;

#[cfg(test)]
mod assignment_typed_tests;
#[cfg(test)]
mod withdrawal_provenance_tests;
