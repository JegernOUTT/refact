use std::sync::Arc;

use crate::global_context::GlobalContext;

pub(crate) mod common;
mod native;
mod operator;
mod state;

pub(crate) use common::BuddyBusTasks;

pub(crate) fn start(gcx: &Arc<GlobalContext>) {
    state::start(gcx);
    native::start(gcx);
    operator::start(gcx);
}

#[cfg(test)]
pub(crate) fn start_native_for_test(gcx: &Arc<GlobalContext>) {
    native::start(gcx);
}
