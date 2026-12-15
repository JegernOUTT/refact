use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::caps::BaseModelRecord;
use crate::global_context::GlobalContext;
use crate::privacy::classification_cache::{privacy_key, PrivacyKey};
use crate::privacy::filename_filter::{check_paths, PathCheckError};
use crate::privacy::records::provider_destination;

use super::error::WorkError;
use super::types::{WorkRootRef, WorkRow};

pub fn policy_key(gcx: &Arc<GlobalContext>, model: &BaseModelRecord) -> Result<String, WorkError> {
    let policy = crate::privacy::classification_cache::policy_fingerprint(gcx)
        .unwrap_or_else(|_| "unavailable".to_owned());
    Ok(format!("{}:{}", model.id, policy))
}

pub(super) fn filter_paths<T, I>(
    gcx: &Arc<GlobalContext>,
    model: Option<&BaseModelRecord>,
    items: Vec<T>,
    paths: impl Fn(&T) -> I,
) -> Result<Vec<T>, WorkError>
where
    I: IntoIterator,
    I::Item: AsRef<Path>,
{
    let mut clearance = ScopedClearance {
        gcx,
        model,
        stamp: None,
    };
    let result = items
        .into_iter()
        .filter_map(|item| match clearance.allows(paths(&item)) {
            Ok(true) => Some(Ok(item)),
            Ok(false) => None,
            Err(error) => Some(Err(error)),
        })
        .collect();
    clearance.finish()?;
    result
}

pub(super) fn check_model_paths(
    gcx: &Arc<GlobalContext>,
    model: &BaseModelRecord,
    paths: impl IntoIterator<Item = impl AsRef<Path>>,
) -> Result<bool, WorkError> {
    with_clearance(gcx, model, |clearance| clearance.allows(paths))
}

pub(super) struct ScopedClearance<'a> {
    gcx: &'a Arc<GlobalContext>,
    model: Option<&'a BaseModelRecord>,
    stamp: Option<PrivacyKey>,
}

impl ScopedClearance<'_> {
    fn allows(
        &mut self,
        paths: impl IntoIterator<Item = impl AsRef<Path>>,
    ) -> Result<bool, WorkError> {
        let paths: Vec<_> = paths.into_iter().collect();
        if paths.is_empty() {
            return Ok(true);
        }
        let Some(model) = self.model.filter(|model| !model.id.trim().is_empty()) else {
            return Ok(false);
        };
        if self.stamp.is_none() {
            self.stamp = Some(privacy_key(self.gcx).map_err(|_| WorkError::policy_unavailable())?);
        }
        match check_paths(
            self.gcx,
            &provider_destination(&model.id),
            paths.iter().map(AsRef::as_ref),
        ) {
            Ok(()) => Ok(true),
            Err(PathCheckError::Denied(_) | PathCheckError::Refused(_)) => Ok(false),
            Err(PathCheckError::Unavailable(_)) => Err(WorkError::policy_unavailable()),
        }
    }

    fn finish(&self) -> Result<(), WorkError> {
        if let Some(before) = &self.stamp {
            let after = privacy_key(self.gcx).map_err(|_| WorkError::policy_unavailable())?;
            if *before != after {
                return Err(WorkError::policy_unavailable());
            }
        }
        Ok(())
    }

    pub(super) fn clear_rows(&mut self, rows: Vec<WorkRow>) -> Result<Vec<WorkRow>, WorkError> {
        let mut visible = Vec::new();
        for mut row in rows {
            let paths = row.disclosed_paths().into_iter().map(|path| {
                let path = PathBuf::from(path);
                if path.is_absolute() {
                    path
                } else {
                    row.root
                        .path
                        .as_ref()
                        .map_or(path.clone(), |root| Path::new(root).join(path))
                }
            });
            if self.allows(paths)? {
                row.current_tool = row.current_tool.and_then(|tool| {
                    let name = tool.split([':', '(', ' ']).next().unwrap_or("").trim();
                    (!name.is_empty()
                        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
                    .then(|| name.to_string())
                });
                visible.push(row);
            }
        }
        Ok(visible)
    }

    pub(super) fn clear_roots(
        &mut self,
        roots: Vec<WorkRootRef>,
    ) -> Result<Vec<WorkRootRef>, WorkError> {
        let mut visible = Vec::new();
        for root in roots {
            if self.allows(root.path.iter().chain(&root.source_path).map(Path::new))? {
                visible.push(root);
            }
        }
        Ok(visible)
    }
}

#[cfg(test)]
pub(crate) fn clear_rows(
    gcx: &Arc<GlobalContext>,
    rows: Vec<WorkRow>,
    model: &BaseModelRecord,
) -> Result<Vec<WorkRow>, WorkError> {
    with_clearance(gcx, model, |clearance| clearance.clear_rows(rows))
}

pub(super) fn with_clearance<T>(
    gcx: &Arc<GlobalContext>,
    model: &BaseModelRecord,
    work: impl FnOnce(&mut ScopedClearance<'_>) -> Result<T, WorkError>,
) -> Result<T, WorkError> {
    let mut clearance = ScopedClearance {
        gcx,
        model: Some(model),
        stamp: None,
    };
    let result = work(&mut clearance);
    clearance.finish()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::types::{
        Disclosure, RootPresence, WorkKindTag, WorkRootKind, WorkRootRef, WorkStateTag,
    };
    use refact_work_core::WorkKey;

    fn row() -> WorkRow {
        WorkRow {
            key: WorkKey::trajectory("chat"),
            metadata: Default::default(),
            kind: WorkKindTag::Chat,
            state: WorkStateTag::Running,
            attention: false,
            title: Some("sensitive title".into()),
            summary: Some("sensitive summary".into()),
            root: WorkRootRef {
                id: "project".into(),
                kind: WorkRootKind::Project,
                path: None,
                branch: None,
                project: "project".into(),
                source_path: None,
                presence: RootPresence::Unknown,
            },
            parent_chat_id: None,
            root_chat_id: None,
            chat_id: Some("chat".into()),
            model: None,
            current_tool: Some("shell: token=private".into()),
            declared_files: vec![],
            observed_files: vec![],
            queue_size: 0,
            step_count: 0,
            open_questions: 0,
            updated_at_ms: 1,
            stale: false,
            disclosure: Disclosure::Full,
            provenance_complete: true,
        }
    }

    #[tokio::test]
    async fn tool_argument_previews_are_not_exposed() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let model = BaseModelRecord {
            id: "trusted/model".into(),
            ..Default::default()
        };
        let rows = clear_rows(&gcx, vec![row()], &model).unwrap();
        assert_eq!(rows[0].current_tool.as_deref(), Some("shell"));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn scoped_clearance_revokes_equal_policy_identity_swap_and_load_error() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let model = BaseModelRecord {
            id: "trusted/model".into(),
            ..Default::default()
        };
        let error = with_clearance(&gcx, &model, |clearance| {
            let mut named = row();
            named.declared_files.push("example.rs".into());
            assert_eq!(clearance.clear_rows(vec![named])?.len(), 1);
            let policy = gcx.privacy_policy_load.read().unwrap().policy.clone();
            gcx.privacy_policy_load.write().unwrap().policy = Arc::new((*policy).clone());
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.code, "policy_unavailable");
        let error = with_clearance(&gcx, &model, |clearance| {
            let mut named = row();
            named.declared_files.push("example.rs".into());
            clearance.clear_rows(vec![named])?;
            gcx.privacy_policy_load.write().unwrap().error = Some("fixture load failure".into());
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.code, "policy_unavailable");
        assert_eq!(
            with_clearance(&gcx, &model, |clearance| clearance.clear_rows(vec![row()]))
                .unwrap()
                .len(),
            1
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn scoped_clearance_finish_failure_precedes_closure_error() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let model = BaseModelRecord {
            id: "trusted/model".into(),
            ..Default::default()
        };
        let stable = with_clearance(&gcx, &model, |_| {
            Err::<(), _>(super::super::error::WorkError::cursor_expired())
        })
        .unwrap_err();
        assert_eq!(
            stable.code,
            super::super::error::WorkError::cursor_expired().code
        );
        for load_error in [false, true] {
            let error = with_clearance(&gcx, &model, |clearance| {
                let mut named = row();
                named.declared_files.push("example.rs".into());
                clearance.clear_rows(vec![named])?;
                if load_error {
                    gcx.privacy_policy_load.write().unwrap().error =
                        Some("fixture load failure".into());
                } else {
                    let policy = gcx.privacy_policy_load.read().unwrap().policy.clone();
                    gcx.privacy_policy_load.write().unwrap().policy = Arc::new((*policy).clone());
                }
                Err::<(), _>(super::super::error::WorkError::cursor_expired())
            })
            .unwrap_err();
            assert_eq!(error.code, "policy_unavailable");
        }
    }
}
