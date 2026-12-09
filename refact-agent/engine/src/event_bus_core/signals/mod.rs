//! Change signals that core code bumps when the data behind a bus topic changes. The topic
//! producers in `crate::event_bus` subscribe to them; moved out of the `*_topics` modules.

pub mod apps;
pub mod insight;
pub mod state;
pub mod work;
pub mod workspace;
