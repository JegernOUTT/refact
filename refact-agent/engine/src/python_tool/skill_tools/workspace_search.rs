//! A search key is metadata, not a pack revision or a source capability.
//! Only current, model-visible workspace winners get a chat-bound inspect selector.
use std::path::{Component, Path, PathBuf};

use refact_skills::{
    pack_source::{PackSource, SourceError, SourceRequest},
    search::{CandidateKey, SearchCandidate},
    CommandSource, ResolvedSkill, SkillResolution,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    chat::types::ChatSession, ext::temporary_skills::scope_project,
    worktrees::scope::ExecutionScope,
};

pub(super) const PREFIX: &str = "workspace-search:";

#[derive(PartialEq, Eq)]
pub(super) struct WorkspaceSearch {
    nonce: Uuid,
    project: PathBuf,
    scope: Option<ExecutionScope>,
}

impl WorkspaceSearch {
    pub(super) fn current(session: &ChatSession, scope: Option<&ExecutionScope>) -> Option<Self> {
        if session.closed || ExecutionScope::from_thread(&session.thread).as_ref() != scope {
            return None;
        }
        Some(Self {
            nonce: session.temporary_skills.workspace_search_nonce(),
            project: scope_project(scope, session.work_project_root.as_deref()).ok()?,
            scope: scope.cloned(),
        })
    }

    pub(super) fn project(&self) -> &Path {
        &self.project
    }

    pub(super) fn selector(&self, key: &CandidateKey, skill: &ResolvedSkill) -> Option<String> {
        if &SearchCandidate::installed(skill)?.candidate_key() != key {
            return None;
        }
        self.request(skill)?;
        let digest = self.fingerprint(key.as_str(), &skill.raw_content);
        Some(format!("{PREFIX}{}:{digest}", key.as_str()))
    }

    pub(super) fn lookup<'a>(
        &self,
        source: &SourceRequest,
        installed: &'a SkillResolution,
    ) -> Result<(SourceRequest, &'a ResolvedSkill), SourceError> {
        let (key, digest) = source
            .source
            .strip_prefix(PREFIX)
            .and_then(|source| source.split_once(':'))
            .ok_or(SourceError::InvalidSource)?;
        let hex = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !key.strip_prefix("sk1_").is_some_and(hex)
            || !hex(digest)
            || source.git_ref.is_some()
            || source.path.is_some()
        {
            return Err(SourceError::InvalidSource);
        }
        let skill = installed
            .winners
            .values()
            .find(|skill| {
                SearchCandidate::installed(skill)
                    .is_some_and(|candidate| candidate.candidate_key().as_str() == key)
            })
            .ok_or(SourceError::StaleCandidate)?;
        let request = self.request(skill).ok_or(SourceError::StaleCandidate)?;
        if self.fingerprint(key, &skill.raw_content) != digest {
            return Err(SourceError::StaleCandidate);
        }
        Ok((request, skill))
    }

    fn request(&self, skill: &ResolvedSkill) -> Option<SourceRequest> {
        let owner = match &skill.full.index.source {
            CommandSource::ProjectAgents(root)
            | CommandSource::ProjectClaude(root)
            | CommandSource::ProjectRefact(root)
            | CommandSource::AdditionalSkills {
                project: Some(root),
                ..
            } => root,
            _ => return None,
        };
        let dir = skill.path.parent()?;
        let relative = dir.strip_prefix(&self.project).ok()?;
        if relative.as_os_str().is_empty() || dunce::canonicalize(owner).ok()? != self.project {
            return None;
        }
        let parts = relative
            .components()
            .map(|part| match part {
                Component::Normal(part) => part.to_str(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let path = parts.join("/");
        let request = SourceRequest {
            source: format!("./{path}"),
            git_ref: None,
            path: None,
        };
        // Check the existing source grammar; don't reinterpret unsupported paths.
        (request.parse().ok()?
            == PackSource::Local {
                path,
            })
        .then_some(request)
    }

    fn fingerprint(&self, key: &str, content: &str) -> String {
        // Bind the indexed SKILL.md, not a whole-pack revision. Inspect resolves
        // companion files under the normal source policy.
        let scope = self.scope.as_ref();
        let mut hasher = Sha256::new();
        hasher.update(b"refact-workspace-skill-search-v1\0");
        for field in [
            self.nonce.as_bytes().as_slice(),
            self.project.as_os_str().as_encoded_bytes(),
            scope.map_or(&[][..], |scope| scope.worktree().id.as_bytes()),
            scope.map_or(&[][..], |scope| {
                scope.source_workspace_root().as_os_str().as_encoded_bytes()
            }),
            scope.map_or(&[][..], |scope| {
                scope.repo_root().as_os_str().as_encoded_bytes()
            }),
            scope.map_or(
                &[][..],
                |scope| if scope.is_enforced() { b"1" } else { b"0" },
            ),
            key.as_bytes(),
            content.as_bytes(),
        ] {
            hasher.update((field.len() as u64).to_be_bytes());
            hasher.update(field);
        }
        format!("{:x}", hasher.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_skills::{resolve_skills, SkillRoot, SkillRoots};
    use std::fs;

    fn source(source: impl Into<String>) -> SourceRequest {
        SourceRequest {
            source: source.into(),
            git_ref: None,
            path: None,
        }
    }

    async fn fixture(root: &Path, source: CommandSource) -> SkillResolution {
        let skills = root.join("skills");
        let dir = skills.join("handoff");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            "---\nname: handoff\ndescription: Fixture notes\n---\nInert body",
        )
        .unwrap();
        resolve_skills(&SkillRoots(vec![SkillRoot::within(skills, root, source)])).await
    }

    #[tokio::test]
    async fn workspace_search_selector_rejects_wrong_source_scope_and_revision() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let installed = fixture(&root, CommandSource::ProjectRefact(root.clone())).await;
        let winner = &installed.winners["handoff"];
        let key = SearchCandidate::installed(winner).unwrap().candidate_key();
        let mut chat = ChatSession::new("search-chat".into());
        chat.work_project_root = Some(root.clone());
        let binding = WorkspaceSearch::current(&chat, None).unwrap();
        let selector = binding.selector(&key, winner).unwrap();
        let request = source(selector);
        let (local, actual) = binding.lookup(&request, &installed).unwrap();
        assert_eq!(
            local.parse().unwrap(),
            PackSource::Local {
                path: "skills/handoff".into()
            }
        );
        assert_eq!(actual.path, winner.path);

        let stale = |binding: &WorkspaceSearch, skills: &SkillResolution| {
            assert_eq!(
                binding.lookup(&request, skills).unwrap_err(),
                SourceError::StaleCandidate
            );
        };
        stale(&binding, &SkillResolution::default());
        let missing = source(format!("{PREFIX}sk1_{}:{}", "0".repeat(64), "0".repeat(64)));
        assert_eq!(
            binding.lookup(&missing, &installed).unwrap_err(),
            SourceError::StaleCandidate
        );
        let global = fixture(&root, CommandSource::GlobalRefact).await;
        let global_skill = &global.winners["handoff"];
        let global_key = SearchCandidate::installed(global_skill)
            .unwrap()
            .candidate_key();
        assert!(binding.selector(&key, global_skill).is_none());
        assert!(binding.selector(&global_key, global_skill).is_none());
        stale(&binding, &global);

        let mut other = ChatSession::new("other-chat".into());
        other.work_project_root = Some(root.clone());
        stale(&WorkspaceSearch::current(&other, None).unwrap(), &installed);

        // A new project cannot use the same name or even the same file bytes.
        let other_root = root.join("checkout");
        let other_installed = fixture(
            &other_root,
            CommandSource::ProjectRefact(other_root.clone()),
        )
        .await;
        chat.work_project_root = Some(other_root.clone());
        let other_project = WorkspaceSearch::current(&chat, None).unwrap();
        stale(&other_project, &other_installed);
        stale(&other_project, &installed);

        // Scope identity also matters when the same root is reused.
        let worktree = serde_json::from_value(serde_json::json!({
            "id": "checkout-a", "kind": "worktree", "root": root,
            "source_workspace_root": root, "repo_root": root,
        }))
        .unwrap();
        let scope = ExecutionScope::from_worktree(&worktree);
        assert!(WorkspaceSearch::current(&chat, Some(&scope)).is_none());
        chat.thread.worktree = Some(worktree.clone());
        assert!(WorkspaceSearch::current(&chat, None).is_none());
        let scoped = WorkspaceSearch::current(&chat, Some(&scope)).unwrap();
        stale(&scoped, &installed);
        let scoped_request = source(scoped.selector(&key, winner).unwrap());
        assert!(scoped.lookup(&scoped_request, &installed).is_ok());
        let mut worktree = worktree;
        worktree.id = "checkout-b".into();
        let new_scope = ExecutionScope::from_worktree(&worktree);
        chat.thread.worktree = Some(worktree);
        let other_scope = WorkspaceSearch::current(&chat, Some(&new_scope)).unwrap();
        assert_eq!(
            other_scope.lookup(&scoped_request, &installed).unwrap_err(),
            SourceError::StaleCandidate
        );

        chat.thread.worktree = None;
        chat.work_project_root = Some(root.clone());
        let binding = WorkspaceSearch::current(&chat, None).unwrap();
        fs::write(
            &winner.path,
            "---\nname: handoff\ndescription: Fixture notes\n---\nEdited body",
        )
        .unwrap();
        let revised = resolve_skills(&SkillRoots(vec![SkillRoot::within(
            root.join("skills"),
            &root,
            CommandSource::ProjectRefact(root.clone()),
        )]))
        .await;
        assert_eq!(
            SearchCandidate::installed(&revised.winners["handoff"])
                .unwrap()
                .candidate_key(),
            key
        );
        stale(&binding, &revised);
        chat.temporary_skills.clear();
        stale(&WorkspaceSearch::current(&chat, None).unwrap(), &installed);

        for invalid in [
            source(key.as_str()),
            source(format!("{PREFIX}./skills/handoff")),
            source(format!("{PREFIX}marketplace:test/handoff")),
            SourceRequest {
                path: Some("other".into()),
                ..request.clone()
            },
            SourceRequest {
                git_ref: Some("HEAD".into()),
                ..request.clone()
            },
        ] {
            assert_eq!(
                binding.lookup(&invalid, &installed).unwrap_err(),
                SourceError::InvalidSource
            );
        }
    }
}
