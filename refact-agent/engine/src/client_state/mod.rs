//! Client-state hub, its metadata projections and the caps/modes refresh workers (moved from
//! `http::routers::v1::client_state`). The SSE subscription and indexing-refresh routes stay in
//! the HTTP router, which re-exports these items under their old paths.

mod hub;
mod projection;
pub mod refresh;

pub(crate) use hub::{ClientStateHub, Cursor, Section, SectionUpdate};
pub(crate) use projection::{CapsMetadata, IndexingMetadata, IndexingState, ModesMetadata};
pub(crate) use refresh::MetadataRefresh;
