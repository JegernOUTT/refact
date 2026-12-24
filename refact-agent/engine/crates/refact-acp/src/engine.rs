//! A project's engine, reached through the backend.

use std::sync::Arc;

use crate::backend::{Backend, BackendError, EngineCall, EngineReply, Subscription, Topic};

#[derive(Clone)]
pub struct Engine {
    backend: Arc<dyn Backend>,
    project_id: String,
}

impl Engine {
    pub fn new(backend: Arc<dyn Backend>, project_id: impl Into<String>) -> Self {
        Self {
            backend,
            project_id: project_id.into(),
        }
    }

    pub fn backend(&self) -> &Arc<dyn Backend> {
        &self.backend
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub async fn call(&self, call: EngineCall) -> Result<EngineReply, BackendError> {
        self.backend.call(&self.project_id, call).await
    }

    pub fn subscribe(&self, topic: Topic) -> Subscription {
        self.backend.subscribe(&self.project_id, topic)
    }
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("project_id", &self.project_id)
            .finish_non_exhaustive()
    }
}
