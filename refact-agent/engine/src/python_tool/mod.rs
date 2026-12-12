//! Python tool state that core owns: per-chat workspaces and kernel sessions, approvals, the
//! catalog binding, the run view and skill-tool grants and binding. The runtime that runs a
//! `python` call (nested dispatch, engine functions, LLM helpers, skill-tool execution) lives in
//! `refact-python-tool` and is reached through [`crate::wiring::python`].
use std::sync::LazyLock;

pub mod approvals;
pub mod display;
pub mod registry;
pub mod result_artifact;
mod runtime_admission;
pub use runtime_admission::{
    python_execution_project, require_provider_runtime, require_provider_runtime_in_scope,
};
pub mod skill_tools;
pub mod workspace;
#[cfg(test)]
mod workspace_tests;
pub use approvals::{ApprovalAsk, ApprovalBroker, ApprovalOutcome, PythonToolRuntime, RunGuard};

#[cfg(test)]
mod approvals_tests;
pub mod catalog_binding;
pub mod workspace_view;

/// Text helpers core shares with the Python tool runtime's run rendering.
pub mod render {
    pub fn cut(text: &str, cap: usize) -> String {
        let count = text.chars().count();
        if count <= cap {
            return text.into();
        }
        let mut keep = cap;
        loop {
            let marker = format!("... {} more chars", count - keep);
            let next = cap.saturating_sub(marker.chars().count());
            if next >= keep {
                return format!("{}{}", text.chars().take(keep).collect::<String>(), marker)
                    .chars()
                    .take(cap)
                    .collect();
            }
            keep = next;
        }
    }
}

/// File checks core shares with the Python tool runtime's run output collection.
pub mod run_output {
    pub fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            meta.file_attributes() & 0x400 != 0
        }
        #[cfg(not(windows))]
        {
            let _ = meta;
            false
        }
    }
}

/// One engine change at a time across the engine: a script's engine changes (preview recheck and
/// apply) and the Settings routes take it, so a person's save cannot interleave with a script's
/// change.
pub static ENGINE_CHANGE_LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

/// A fallback can preserve an allow from a previous read. Only a Python invocation
/// with a captured turn to notify may use it; all other callers read current settings.
#[derive(Clone, Copy)]
pub enum ProjectSettingsRead<'a> {
    Strict,
    PythonTurn(&'a crate::chat::recovery::SettingsNoticeOwner),
}

impl<'a> ProjectSettingsRead<'a> {
    pub fn for_python_turn(
        owner: Option<&'a crate::chat::recovery::SettingsNoticeOwner>,
    ) -> Self {
        owner.map_or(Self::Strict, Self::PythonTurn)
    }

    pub async fn resolve(
        self,
        app: &crate::app_state::AppState,
        root: &std::path::Path,
    ) -> Result<refact_work_core::CoordinationSettings, String> {
        match self {
            Self::Strict => crate::runtime_settings::coordination_for_project(root).await,
            Self::PythonTurn(owner) => {
                let (settings, notice) =
                    crate::runtime_settings::python_coordination_for_project(root).await?;
                if let Some(notice) = notice {
                    owner.notify(app, notice).await;
                }
                Ok(settings)
            }
        }
    }
}
