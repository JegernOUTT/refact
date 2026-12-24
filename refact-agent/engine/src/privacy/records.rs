use std::path::{Path, PathBuf};

use refact_privacy::{Destination, DestinationId, DestinationKind};

use crate::files_correction::RegisteredWorktreePathMapping;
use crate::files_in_workspace::registered_alias_paths;
use crate::global_context::GlobalContext;

pub fn provider_destination(model_id: &str) -> Destination {
    Destination {
        id: DestinationId(
            model_id
                .split_once('/')
                .map_or(model_id, |(provider, _)| provider)
                .to_string(),
        ),
        kind: DestinationKind::Provider,
        display_name: model_id.to_string(),
    }
}

pub fn record_path_candidates_with_workspaces(
    gcx: &GlobalContext,
    path: &Path,
    mappings: &[RegisteredWorktreePathMapping],
    workspaces: &[PathBuf],
) -> Vec<PathBuf> {
    let mut candidates = registered_alias_paths(path, mappings);
    candidates.push(path.to_path_buf());
    if let Some(facts) = gcx.file_index.get(path) {
        candidates.extend(gcx.file_index.aliases_of(&facts, path));
    }
    let aliases = candidates.clone();
    candidates.extend(workspaces.iter().flat_map(|workspace| {
        aliases
            .iter()
            .filter_map(move |alias| alias.strip_prefix(workspace).ok().map(Path::to_path_buf))
    }));
    candidates.sort();
    candidates.dedup();
    candidates
}

pub(crate) fn privacy_roots_with_workspaces(
    workspaces: &[PathBuf],
    mappings: &[RegisteredWorktreePathMapping],
) -> Vec<PathBuf> {
    let mut roots = workspaces.to_vec();
    roots.extend(
        mappings
            .iter()
            .flat_map(|mapping| [mapping.root.clone(), mapping.source_root.clone()]),
    );
    roots.sort();
    roots.dedup();
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn live_path_candidates_preserve_registered_alias_fanout() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let source = dunce::canonicalize(source).unwrap();
        let file = source.join("file.txt");
        std::fs::write(&file, "value").unwrap();
        let mappings = (0..16)
            .map(
                |index| crate::files_correction::RegisteredWorktreePathMapping {
                    root: temp.path().join(format!("worktree-{index}")),
                    source_root: source.clone(),
                    copy_of: source.clone(),
                    adopted: false,
                },
            )
            .collect::<Vec<_>>();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut policy = refact_privacy::PrivacyPolicy::default();
        let roots = privacy_roots_with_workspaces(&[], &mappings);
        policy.blocked.push(
            mappings[15]
                .root
                .join("file.txt")
                .to_string_lossy()
                .into_owned(),
        );
        let compiled = policy.compile().unwrap();
        let candidates = record_path_candidates_with_workspaces(&gcx, &file, &mappings, &[]);
        for mapping in &mappings {
            assert!(candidates.contains(&mapping.root.join("file.txt")));
        }
        assert_eq!(
            compiled
                .strictest_zone_for_paths_with_roots(&candidates, &roots)
                .name,
            "blocked"
        );
        policy.blocked = vec![file.to_string_lossy().into_owned()];
        let compiled = policy.compile().unwrap();
        for mapping in &mappings {
            let candidates = record_path_candidates_with_workspaces(
                &gcx,
                &mapping.root.join("file.txt"),
                &mappings,
                &[],
            );
            assert!(candidates.contains(&file));
            assert_eq!(
                compiled
                    .strictest_zone_for_paths_with_roots(&candidates, &roots)
                    .name,
                "blocked"
            );
        }
    }
}
