use crate::app_state::AppState;
use crate::files_correction::get_project_dirs;

pub use refact_ext::config_dirs::{
    collect_md_files_recursive, is_claude_dir, source_for_dir, CommandSource, ExtDirs,
};

pub async fn get_ext_dirs(app: AppState) -> ExtDirs {
    let config_dir = app.paths.config_dir.clone();
    let workspace_dirs = get_project_dirs(app.gcx.clone()).await;

    let mut global_dirs = Vec::new();
    if let Some(home) = home::home_dir() {
        global_dirs.push(home.join(".claude"));
    }
    global_dirs.push(config_dir.clone());

    let mut installed_dirs = Vec::new();
    let installed_root = config_dir.join("plugins").join("installed");
    if let Ok(mut entries) = tokio::fs::read_dir(&installed_root).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.is_dir() {
                installed_dirs.push(path);
            }
        }
    }
    installed_dirs.sort();

    let mut project_dirs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for dir in &workspace_dirs {
        if seen.insert(dir.clone()) {
            project_dirs.push(dir.join(".claude"));
            project_dirs.push(dir.join(".refact"));
        }
    }

    ExtDirs {
        global_dirs,
        installed_dirs,
        project_dirs,
    }
}

/// Skill-only discovery takes trusted application/session roots, never paths from a prompt.
/// An enforced worktree replaces workspace roots; it does not fall back to the source checkout.
pub async fn get_skill_roots(
    app: AppState,
    scope: Option<&crate::worktrees::scope::ExecutionScope>,
) -> crate::ext::skills::SkillRoots {
    let projects = skill_project_dirs(&app, scope).await;
    get_skill_roots_for_projects(&app, projects).await
}

/// `get_skill_roots` for the chat itself: with the folders an editor lends to it.
pub async fn get_chat_skill_roots(
    app: AppState,
    scope: Option<&crate::worktrees::scope::ExecutionScope>,
    chat_id: &str,
) -> crate::ext::skills::SkillRoots {
    let projects = skill_project_dirs(&app, scope).await;
    get_chat_skill_roots_for_projects(&app, projects, chat_id).await
}

pub(crate) async fn get_chat_skill_roots_for_projects(
    app: &AppState,
    projects: Vec<std::path::PathBuf>,
    chat_id: &str,
) -> crate::ext::skills::SkillRoots {
    let mut roots = super::lent_skills::roots(app, chat_id);
    roots.extend(get_skill_roots_for_projects(app, projects).await.0);
    crate::ext::skills::SkillRoots(roots)
}

pub(crate) async fn get_skill_roots_for_projects(
    app: &AppState,
    projects: Vec<std::path::PathBuf>,
) -> crate::ext::skills::SkillRoots {
    use crate::ext::skills::{SkillRoot, SkillRoots};

    let config = &app.paths.config_dir;
    let installed = config.join("plugins/installed");
    let mut plugins = Vec::new();
    if let Ok(mut entries) = tokio::fs::read_dir(&installed).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            if entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                plugins.push(entry.path());
            }
        }
    }
    plugins.sort();
    let mut roots = Vec::new();
    for plugin in plugins {
        if let Some(name) = plugin.file_name().and_then(|name| name.to_str()) {
            roots.push(SkillRoot::within(
                plugin.join("skills"),
                config,
                CommandSource::InstalledPlugin(name.to_owned()),
            ));
        }
    }
    if let Some(home) = home::home_dir() {
        roots.push(SkillRoot::within(
            home.join(".claude/skills"),
            &home,
            CommandSource::GlobalClaude,
        ));
        roots.push(SkillRoot::within(
            home.join(".agents/skills"),
            &home,
            CommandSource::GlobalAgents,
        ));
    }
    roots.push(SkillRoot::within(
        config.join("skills"),
        config,
        CommandSource::GlobalRefact,
    ));
    for path in additional_skill_roots(config, "skills.yaml").await {
        let path = if path.is_absolute() {
            path
        } else {
            config.join(path)
        };
        roots.push(SkillRoot::new(
            path.clone(),
            CommandSource::AdditionalSkills {
                path,
                project: None,
            },
        ));
    }
    roots.extend(project_skill_roots(projects).await);
    SkillRoots(roots)
}

async fn project_skill_roots(
    projects: Vec<std::path::PathBuf>,
) -> Vec<crate::ext::skills::SkillRoot> {
    use crate::ext::skills::SkillRoot;
    use std::path::Component;

    let mut roots = Vec::new();
    for project in projects {
        roots.push(SkillRoot::within(
            project.join(".claude/skills"),
            &project,
            CommandSource::ProjectClaude(project.clone()),
        ));
        roots.push(SkillRoot::within(
            project.join(".agents/skills"),
            &project,
            CommandSource::ProjectAgents(project.clone()),
        ));
        roots.push(SkillRoot::within(
            project.join(".refact/skills"),
            &project,
            CommandSource::ProjectRefact(project.clone()),
        ));
        for path in additional_skill_roots(&project, ".refact/skills.yaml").await {
            if path
                .components()
                .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
                || path.as_os_str().is_empty()
            {
                tracing::warn!(
                    ?path,
                    ?project,
                    "Ignoring additional skill root: use a relative path inside the checkout"
                );
                continue;
            }
            let path = project.join(path);
            roots.push(SkillRoot::within(
                path.clone(),
                &project,
                CommandSource::AdditionalSkills {
                    path,
                    project: Some(project.clone()),
                },
            ));
        }
    }
    roots
}

pub async fn skill_project_dirs(
    app: &AppState,
    scope: Option<&crate::worktrees::scope::ExecutionScope>,
) -> Vec<std::path::PathBuf> {
    let mut dirs = match scope.filter(|scope| scope.is_enforced()) {
        Some(scope) => vec![scope.project_dir()],
        None => crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await,
    };
    dirs.sort();
    dirs.dedup();
    dirs
}

pub(super) async fn read_skills_config<T: serde::de::DeserializeOwned + Send + 'static>(
    root: &std::path::Path,
    relative: &str,
) -> Option<T> {
    use std::io::Read;

    let root = root.to_owned();
    let path = root.join(relative);
    tokio::task::spawn_blocking(move || {
        const MAX_CONFIG_BYTES: u64 = 64 * 1024;
        let root = dunce::canonicalize(root).ok()?;
        let path = dunce::canonicalize(path).ok()?;
        if !path.starts_with(root) || !std::fs::symlink_metadata(&path).ok()?.is_file() {
            return None;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
        }
        let file = options.open(&path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            return None;
        }
        match serde_yaml::from_slice(&bytes) {
            Ok(config) => Some(config),
            Err(err) => {
                tracing::warn!(?path, %err, "Ignoring malformed skills config");
                None
            }
        }
    })
    .await
    .ok()
    .flatten()
}

async fn additional_skill_roots(root: &std::path::Path, relative: &str) -> Vec<std::path::PathBuf> {
    #[derive(Default, serde::Deserialize)]
    struct Config {
        #[serde(default)]
        additional_roots: Vec<std::path::PathBuf>,
    }
    read_skills_config::<Config>(root, relative)
        .await
        .unwrap_or_default()
        .additional_roots
        .into_iter()
        .filter(|path| !path.as_os_str().is_empty())
        .collect()
}

/// Look up the trusted, persisted thread worktree, not a client-provided path.
pub async fn skill_execution_scope(
    app: &AppState,
    chat_id: &str,
) -> Option<crate::worktrees::scope::ExecutionScope> {
    let session = app.chat.sessions.committed_session(chat_id)?;
    let session = session.lock().await;
    crate::worktrees::scope::ExecutionScope::from_thread(&session.thread)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::skills::{resolve_skills, SkillRoots};

    #[tokio::test]
    async fn checkout_roots_use_local_config_and_preserve_precedence() {
        let tmp = tempfile::tempdir().unwrap();
        let checkout = tmp.path().join("checkout");
        let other = tmp.path().join("outside");
        for (root, description) in [
            (checkout.join(".claude/skills"), "Claude"),
            (checkout.join(".agents/skills"), "Agents"),
            (checkout.join(".refact/skills"), "Refact"),
            (checkout.join("extra"), "Configured"),
            (other, "Outside"),
        ] {
            let dir = root.join("demo");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: demo\ndescription: {description}\n---\nInstructions"),
            )
            .unwrap();
        }
        std::fs::write(
            checkout.join(".refact/skills.yaml"),
            "additional_roots: [extra, ../outside]\n",
        )
        .unwrap();
        let roots = SkillRoots(project_skill_roots(vec![checkout.clone()]).await);
        assert_eq!(roots.0.len(), 4);
        let resolved = resolve_skills(&roots).await;
        assert_eq!(resolved.indices()[0].description, "Configured");
        assert!(
            matches!(resolved.indices()[0].source, CommandSource::AdditionalSkills { ref path, project: Some(ref project) } if *path == checkout.join("extra") && *project == checkout)
        );
    }
}
