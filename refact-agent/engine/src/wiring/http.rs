//! HTTP routes contributed by crates above `refact-lsp`.
//!
//! The v1 router is assembled in core; a subsystem that moved into an upper crate registers its
//! routes here before the engine starts, and `make_v1_router` applies every registered extension
//! before the shared layers, so contributed routes get the same middleware and state as core ones.

use std::sync::Mutex;

use axum::Router;

use crate::app_state::AppState;

/// Adds routes to the v1 router; receives the router before layers and state are applied.
pub type RouteExtension = fn(Router<AppState>, &AppState) -> Router<AppState>;

#[derive(Default)]
struct Registry {
    entries: Vec<(&'static str, RouteExtension)>,
}

impl Registry {
    fn register(&mut self, name: &'static str, extension: RouteExtension) {
        if !self.entries.iter().any(|(existing, _)| *existing == name) {
            self.entries.push((name, extension));
        }
    }

    fn apply(&self, router: Router<AppState>, app_state: &AppState) -> Router<AppState> {
        self.entries.iter().fold(router, |router, (_, extension)| {
            extension(router, app_state)
        })
    }

    fn names(&self) -> Vec<&'static str> {
        self.entries.iter().map(|(name, _)| *name).collect()
    }
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    entries: Vec::new(),
});

/// Registers `extension` under `name`. Registering the same name again keeps the first one, so
/// installers can be called more than once.
pub fn register(name: &'static str, extension: RouteExtension) {
    REGISTRY.lock().unwrap().register(name, extension);
}

/// Applies the registered extensions in registration order.
pub fn apply(router: Router<AppState>, app_state: &AppState) -> Router<AppState> {
    REGISTRY.lock().unwrap().apply(router, app_state)
}

/// Names of the registered extensions, in registration order.
pub fn registered() -> Vec<&'static str> {
    REGISTRY.lock().unwrap().names()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(router: Router<AppState>, _: &AppState) -> Router<AppState> {
        router
    }

    fn second(router: Router<AppState>, _: &AppState) -> Router<AppState> {
        router
    }

    #[test]
    fn registration_keeps_order_and_ignores_repeated_names() {
        let mut registry = Registry::default();
        registry.register("first", first);
        registry.register("second", second);
        registry.register("first", second);
        assert_eq!(registry.names(), vec!["first", "second"]);
        assert_eq!(registry.entries.len(), 2);
    }
}
