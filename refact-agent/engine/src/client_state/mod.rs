//! Client-state hub, its metadata projections and the caps/modes refresh workers (moved from
//! `http::routers::v1::client_state`). The indexing-refresh route lives in refact-server, which
//! re-exports these items under their old paths.

mod hub;
mod projection;
pub mod refresh;

pub use hub::{ClientStateHub, Cursor, Section, SectionUpdate};
pub use projection::{CapsMetadata, IndexingMetadata, IndexingState, ModesMetadata};
pub use refresh::MetadataRefresh;
