pub mod approvals;
pub mod dispatcher;
pub mod display;
pub mod engine_fns;
pub mod envelope;
pub mod git;
pub mod hints;
pub mod llm;
#[cfg(test)]
mod llm_tests;
pub mod registry;
mod runtime_admission;
pub(crate) use runtime_admission::{
    python_execution_project, require_provider_runtime, require_provider_runtime_in_scope,
};
pub(crate) mod skill_tools;
pub mod workspace;
#[cfg(test)]
mod workspace_tests;
pub use approvals::{ApprovalAsk, ApprovalBroker, ApprovalOutcome, PythonToolRuntime, RunGuard};
pub use dispatcher::{CallSink, NestedDispatchConfig, NestedDispatcher, NestedOutcome};

#[cfg(test)]
mod approvals_tests;
pub mod catalog_binding;
#[cfg(test)]
mod catalog_binding_tests;
pub mod render;
pub mod workspace_view;

/// A fallback can preserve an allow from a previous read. Only a Python invocation
/// with a captured turn to notify may use it; all other callers read current settings.
#[derive(Clone, Copy)]
pub(crate) enum ProjectSettingsRead<'a> {
    Strict,
    PythonTurn(&'a crate::chat::recovery::SettingsNoticeOwner),
}

impl<'a> ProjectSettingsRead<'a> {
    pub(crate) fn for_python_turn(
        owner: Option<&'a crate::chat::recovery::SettingsNoticeOwner>,
    ) -> Self {
        owner.map_or(Self::Strict, Self::PythonTurn)
    }

    pub(crate) async fn resolve(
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

pub mod run_output;

#[cfg(test)]
mod e2e_tests;
