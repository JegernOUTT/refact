mod indexing_refresh;

use axum::Router;

use crate::app_state::AppState;

// moved to crate::client_state
#[doc(hidden)]
pub use crate::client_state::refresh;
#[doc(hidden)]
#[cfg(test)]
pub(crate) use crate::client_state::{
    CapsMetadata, IndexingMetadata, IndexingState, ModesMetadata, Section, SectionUpdate,
};
pub use indexing_refresh::INDEXING_REFRESH_PATH;

pub(crate) fn indexing_refresh_router() -> Router<AppState> {
    indexing_refresh::router()
}

#[cfg(test)]
mod sse;
#[cfg(test)]
pub(crate) use sse::router;

#[cfg(test)]
mod tests;
