//! Change signals that core code bumps when the data behind a bus topic changes. The topic
//! producers in `crate::event_bus` subscribe to them; moved out of the `*_topics` modules.

pub(crate) mod apps;
pub(crate) mod insight;
pub(crate) mod state;
pub(crate) mod work;
pub(crate) mod workspace;
