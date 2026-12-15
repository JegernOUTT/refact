//! Metadata discovery and exact-source operations in an admitted Code Mode run.
use refact_chat_api::PythonCallApproval;
use refact_python_catalog::{
    SKILL_DIAGNOSE, SKILL_ENABLE, SKILL_INSPECT, SKILL_INSTALL, SKILL_SEARCH, SKILL_UPDATE,
};
use refact_skills::{
    pack_source::{self as pack, SourceRequest},
    search,
};
use serde_json::{json, Value};

use super::{
    bridge::Live,
    workspace_search::{self, WorkspaceSearch},
    SkillToolError as Error,
};
use crate::{
    ext::{
        config_dirs::get_skill_roots,
        skill_catalogs, skill_review, skill_update,
        skill_sources::{self, SourceContext},
    },
    chat::tools::ForcedAsk,
    python_tool::{
        approvals::{ApprovalAsk, ApprovalOutcome},
        dispatcher::NestedDispatcher,
    },
    worktrees::scope::ExecutionScope,
};

impl NestedDispatcher {
    pub(super) async fn dispatch_skill_discovery(
        &self,
        function: &str,
        kwargs: &Value,
        call_id: &str,
        approval: &mut PythonCallApproval,
    ) -> Result<Value, Error> {
        tokio::select! {
            biased;
            _ = self.config.cancel.cancelled() => Err(Error::Cancelled),
            result = self.skill_discovery(function, kwargs, call_id, approval) => result,
        }
    }

    async fn skill_discovery(
        &self,
        function: &str,
        kwargs: &Value,
        call_id: &str,
        approval: &mut PythonCallApproval,
    ) -> Result<Value, Error> {
        let c = &self.config;
        let live = self.live_skill_authority().await?;
        self.skill_discovery_policy(&live, function, kwargs, call_id)
            .await?;
        let scope = ExecutionScope::from_thread(&live.1);
        if function == SKILL_DIAGNOSE {
            let id = kwargs["name"].as_str().ok_or(Error::InputSchema)?;
            use crate::ext::skill_load_diagnostics::{explain, ReadError};
            let report = explain(&c.app, &live.0, scope.as_ref(), id)
                .await
                .map_err(|error| match error {
                    ReadError::InvalidId => Error::InputSchema,
                    ReadError::Stale => Error::Stale,
                })?;
            self.live_skill_authority().await?;
            return serde_json::to_value(report).map_err(|_| Error::Worker);
        }
        let chat_project;
        let project = if matches!(function, SKILL_ENABLE | SKILL_INSPECT) {
            chat_project = crate::ext::temporary_skills::chat_project(&live.0, scope.as_ref())
                .await
                .map_err(Error::Source)?;
            chat_project.as_path()
        } else {
            live.2.as_deref().unwrap_or(&c.project_root)
        };
        if function == SKILL_UPDATE {
            return self
                .update_skill(kwargs, call_id, approval, &live, scope.as_ref(), project)
                .await;
        }
        let offset = kwargs["offset"].as_u64().unwrap_or(0) as usize;
        let limit = kwargs["limit"].as_u64().unwrap_or(8) as usize;
        if offset >= pack::MAX_PACKS || !(1..=pack::MAX_PAGE_SIZE).contains(&limit) {
            return Err(Error::InputLimit);
        }
        if function == SKILL_SEARCH {
            let query = kwargs["query"].as_str().ok_or(Error::InputSchema)?;
            if query.trim().is_empty()
                || query.len() > search::MAX_SEARCH_QUERY_BYTES
                || query.chars().any(char::is_control)
            {
                return Err(Error::InputLimit);
            }
            let provider = kwargs["provider"].as_str();
            if let Some(provider) = provider {
                match refact_skills::catalog_service::provider_needs_network(provider) {
                    Some(true) => {
                        self.approve_skill_source(
                            function,
                            call_id,
                            kwargs,
                            format!(
                                "Provider: {provider}\nOnly this keyword query is sent: {query}"
                            ),
                            ForcedAsk::SkillSourceAccess,
                            approval,
                        )
                        .await?
                    }
                    Some(false) => {}
                    None => {
                        return Err(Error::Source(
                            "Unknown public skill catalog provider".into(),
                        ))
                    }
                }
            }
            let catalog = if let Some(provider) = provider {
                skill_catalogs::discover_skill_catalogs(
                    &c.app.paths.config_dir,
                    Some(query),
                    Some(provider),
                )
                .await
            } else {
                skill_catalogs::offline_skill_catalogs(&c.app.paths.config_dir, query).await
            };
            let (catalog, error) = match catalog {
                Ok(catalog) => (Some(catalog), None),
                Err(skill_catalogs::SkillCatalogError::Configuration) => (
                    None,
                    Some("Invalid local skill_catalogs.json configuration"),
                ),
                Err(_) => (
                    None,
                    Some("Invalid query or unknown skill catalog provider"),
                ),
            };
            let installed = self
                .installed_for_discovery(scope.as_ref(), &live.1.model)
                .await?;
            let hits = search::search_skills_bounded(
                query,
                search::installed_candidates(&installed)
                    .chain(catalog.iter().flat_map(search::catalog_candidates)),
                128,
            );
            let (marketplace, marketplace_states) =
                skill_sources::cached_marketplace_leads(&c.app, query).await;
            let latest = self.live_skill_authority().await?;
            if !std::sync::Arc::ptr_eq(&latest.0, &live.0) || latest.2 != live.2 {
                return Err(Error::Stale);
            }
            let workspace = WorkspaceSearch::current(&*latest.0.lock().await, scope.as_ref());
            let installed_by_key: std::collections::BTreeMap<_, _> = workspace
                .iter()
                .flat_map(|_| installed.winners.values())
                .filter_map(|skill| {
                    Some((
                        search::SearchCandidate::installed(skill)?.candidate_key(),
                        skill,
                    ))
                })
                .collect();
            let locators: std::collections::BTreeMap<_, _> = catalog
                .iter()
                .flat_map(search::catalog_candidates)
                .filter_map(|candidate| {
                    Some((candidate.candidate_key(), candidate.catalog_item()?))
                })
                .collect();
            let mut results = Vec::new();
            for hit in hits {
                let scopes = installed_scopes(&installed, &hit.name);
                let is_installed = !scopes.is_empty();
                let mut value = serde_json::to_value(&hit).map_err(|_| Error::Worker)?;
                if let Some(item) = locators.get(&hit.primary.candidate_key) {
                    value["catalog_id"] = json!(hit.primary.candidate_key);
                    value["source_url"] = json!(item.catalog_url);
                    value["locator"] = json!(item.resolution);
                } else if hit.primary.kind == search::SearchKind::Installed {
                    if let Some(selector) = workspace.as_ref().and_then(|workspace| {
                        let skill = installed_by_key.get(&hit.primary.candidate_key)?;
                        workspace.selector(&hit.primary.candidate_key, skill)
                    }) {
                        value["inspect_source"] = json!(selector);
                    }
                }
                value["installed"] = json!(is_installed);
                value["installed_scopes"] = json!(scopes);
                value["verification"] =
                    json!(if hit.primary.kind == search::SearchKind::Installed {
                        "installed"
                    } else {
                        "unverified"
                    });
                results.push(value);
            }
            for lead in marketplace {
                let mut value = serde_json::to_value(&lead).map_err(|_| Error::Worker)?;
                let scopes = installed_scopes(&installed, &lead.name);
                value["scope"] = json!("catalog");
                value["installed"] = json!(!scopes.is_empty());
                value["installed_scopes"] = json!(scopes);
                results.push(value);
            }
            results.truncate(256);
            return Ok(page(
                results,
                offset,
                limit,
                json!({"providers": catalog.map(|r| r.providers), "catalog_error": error, "marketplace_states": marketplace_states}),
            ));
        }
        let text = |name: &str| kwargs[name].as_str().map(str::to_owned);
        let mut candidate = text("candidate_id");
        let source = if function == SKILL_ENABLE {
            match (text("source_or_candidate_id"), text("source")) {
                (Some(selector), None) if selector.starts_with("pack1_") => {
                    if candidate.is_some() || text("git_ref").is_some() || text("path").is_some() {
                        return Err(Error::InputSchema);
                    }
                    let request = live
                        .0
                        .lock()
                        .await
                        .temporary_skills
                        .candidate(project, &selector)
                        .ok_or_else(|| {
                            Error::Source(
                                "Candidate expired or not inspected in this chat; inspect it again"
                                    .into(),
                            )
                        })?;
                    candidate = Some(selector);
                    request
                }
                (Some(source), None) | (None, Some(source)) => SourceRequest {
                    source,
                    git_ref: text("git_ref"),
                    path: text("path"),
                },
                _ => return Err(Error::InputSchema),
            }
        } else {
            SourceRequest {
                source: text("source").ok_or(Error::InputSchema)?,
                git_ref: text("git_ref"),
                path: text("path"),
            }
        };
        if function == SKILL_INSTALL && candidate.is_none()
            || candidate.as_ref().is_some_and(|id| {
                id.len() != 70
                    || !id.starts_with("pack1_")
                    || !id[6..].bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err(Error::InputSchema);
        }
        let workspace = if source.source.starts_with(workspace_search::PREFIX) {
            if function != SKILL_INSPECT {
                return Err(Error::InputSchema);
            }
            let binding = WorkspaceSearch::current(&*live.0.lock().await, scope.as_ref())
                .filter(|binding| binding.project() == project)
                .ok_or_else(|| source_error(pack::SourceError::StaleCandidate))?;
            let installed = self
                .installed_for_discovery(scope.as_ref(), &live.1.model)
                .await?;
            Some((binding, installed))
        } else {
            None
        };
        let (source, exact_workspace_skill) = match &workspace {
            Some((binding, installed)) => {
                let (request, skill) = binding.lookup(&source, installed).map_err(source_error)?;
                (request, Some(skill))
            }
            None => (source, None),
        };
        let input = skill_sources::parse(&c.app, source.clone())
            .await
            .map_err(source_error)?;
        let network = if let Some(url) = input.source.remote_url() {
            let mut displayed = url.clone();
            displayed.set_query(None);
            self.approve_skill_source(
                function,
                call_id,
                kwargs,
                format!("Read skill pack from {displayed}; no chat or repository context is sent"),
                ForcedAsk::SkillSourceAccess,
                approval,
            )
            .await?;
            true
        } else {
            false
        };
        let mut resolved = SourceContext {
            app: &c.app,
            project,
            network,
            model: Some(&live.1.model),
        }
        .resolve(input)
        .await
        .map_err(source_error)?;
        if let Some(skill) = exact_workspace_skill {
            // A workspace directory can contain nested packs. This selector refers
            // only to its root record, and must not return a replacement SKILL.md.
            resolved.packs.retain(|pack| {
                pack.metadata.path.is_empty()
                    && pack.metadata.name == skill.full.index.name
                    && pack.skill.raw_content == skill.raw_content
            });
            if resolved.packs.is_empty() {
                return Err(source_error(pack::SourceError::StaleCandidate));
            }
        }
        if function == SKILL_INSTALL {
            let selected =
                pack::select(resolved.packs, candidate.as_deref()).map_err(source_error)?;
            let item_id = selected.metadata.candidate_id.clone();
            let revision = selected.metadata.revision.clone();
            let destination = kwargs["scope"].as_str().ok_or(Error::InputSchema)?;
            let (stage, review) = crate::ext::extensions_marketplace::prepare_resolved_install(
                &c.app,
                project,
                destination,
                item_id,
                Default::default(),
                kwargs["replace"].as_bool().unwrap_or(false),
                resolved.install_origin,
                selected,
            )
            .await
            .map_err(Error::Source)?;
            let preview = skill_review::install_preview(&review).map_err(Error::Source)?;
            self.approve_skill_source(
                function,
                call_id,
                kwargs,
                preview,
                ForcedAsk::SkillInstallation,
                approval,
            )
            .await?;
            let latest = self.live_skill_authority().await?;
            if latest.2 != live.2 || ExecutionScope::from_thread(&latest.1) != scope {
                return Err(Error::Stale);
            }
            let installed = crate::ext::extensions_marketplace::promote_skill(&c.app, stage)
                .await
                .map_err(Error::Source)?;
            self.refresh_installed_discovery(&latest, scope.as_ref())
                .await;
            return Ok(
                json!({"installed": true, "activated": false, "scope": installed.scope,
                "name": installed.name, "candidate_id": installed.item_id, "revision": revision,
                "digest": review.report.digest }),
            );
        }
        if function == SKILL_ENABLE {
            use crate::ext::temporary_skills;
            let selected =
                pack::select(resolved.packs, candidate.as_deref()).map_err(source_error)?;
            let candidate_id = selected.metadata.candidate_id.clone();
            let project = project.to_owned();
            let prepared = temporary_skills::prepare(
                selected,
                resolved.install_origin,
                scope.clone(),
                project.clone(),
                &c.chat_id,
                refact_chat_api::SkillActivationOrigin::Model,
                kwargs["arguments"].as_str().unwrap_or_default(),
            )
            .await
            .map_err(Error::Source)?;
            let preview =
                skill_review::activation_preview(&prepared.review).map_err(Error::Source)?;
            self.approve_skill_source(
                function,
                call_id,
                kwargs,
                preview,
                ForcedAsk::SkillSourceActivation,
                approval,
            )
            .await?;
            let latest = self.live_skill_authority().await?;
            if !std::sync::Arc::ptr_eq(&latest.0, &live.0)
                || ExecutionScope::from_thread(&latest.1) != scope
                || temporary_skills::chat_project(&latest.0, scope.as_ref())
                    .await
                    .map_err(Error::Source)?
                    != project
            {
                return Err(Error::Stale);
            }
            let result = temporary_skills::enable(&latest.0, &project, prepared)
                .await
                .map_err(Error::Source)?;
            let mut value = json!(result);
            value["scope"] = json!("chat");
            value["installed"] = json!(false);
            value["candidate_id"] = json!(candidate_id);
            return Ok(value);
        }
        debug_assert_eq!(function, SKILL_INSPECT);
        let (binding, installed) = match workspace {
            Some((binding, installed)) => (Some(binding), installed),
            None => (
                None,
                self.installed_for_discovery(scope.as_ref(), &live.1.model)
                    .await?,
            ),
        };
        let latest = self.live_skill_authority().await?;
        if !std::sync::Arc::ptr_eq(&latest.0, &live.0) || latest.2 != live.2 {
            return Err(Error::Stale);
        }
        {
            let mut session = latest.0.lock().await;
            if let Some(binding) = binding {
                if WorkspaceSearch::current(&session, scope.as_ref()).as_ref() != Some(&binding) {
                    return Err(source_error(pack::SourceError::StaleCandidate));
                }
            }
            for pack in resolved.packs.iter().skip(offset).take(limit) {
                session.temporary_skills.remember_candidate(
                    project,
                    &pack.metadata.candidate_id,
                    &source,
                );
            }
        }
        let entries = resolved
            .packs
            .into_iter()
            .map(|pack| {
                let scopes = installed_scopes(&installed, &pack.metadata.name);
                let mut value = json!(pack.metadata);
                value["installed"] = json!(!scopes.is_empty());
                value["installed_scopes"] = json!(scopes);
                value["scope"] = json!(if matches!(
                    &resolved.locator,
                    pack::PackSource::Local { .. }
                ) {
                    "project"
                } else {
                    "catalog"
                });
                value
            })
            .collect();
        Ok(page(
            entries,
            offset,
            limit,
            json!({"source": resolved.locator, "catalog_id":resolved.catalog_id, "provider":resolved.provider, "version":resolved.version, "verification":"pack_validated_not_trusted"}),
        ))
    }

    async fn update_skill(
        &self,
        kwargs: &Value,
        call_id: &str,
        approval: &mut PythonCallApproval,
        live: &Live,
        scope: Option<&ExecutionScope>,
        project: &std::path::Path,
    ) -> Result<Value, Error> {
        use crate::ext::extensions_marketplace::ApproveSkillRequest;
        use skill_update::UpdateStatus as Status;
        let c = &self.config;
        let req = serde_json::from_value(kwargs.clone()).map_err(|_| Error::InputSchema)?;
        let Some(target) = skill_update::target(&c.app, project, req)
            .await
            .map_err(Error::Source)?
        else {
            return Ok(json!(Status::NoTrackedSource));
        };
        let network = if let Some(source) = target.remote_source() {
            match self.approve_skill_source(
                SKILL_UPDATE, call_id, kwargs,
                format!("Read tracked skill pack from {source}; no chat or repository context is sent"),
                ForcedAsk::SkillSourceAccess, approval,
            ).await {
                Ok(()) => true,
                Err(Error::Cancelled | Error::Denied(_)) => return Ok(json!(Status::Cancelled)),
                Err(e) => return Err(e),
            }
        } else {
            false
        };
        let staged = target
            .stage(SourceContext {
                app: &c.app,
                project,
                network,
                model: Some(&live.1.model),
            })
            .await
            .map_err(Error::Source)?;
        let Status::UpdateAvailable {
            stage_id,
            review,
        } = staged
        else {
            return Ok(json!(staged));
        };
        let decision = ApproveSkillRequest {
            stage_id,
            digest: review.report.digest.clone(),
        };
        let preview = match skill_review::update_preview(&review) {
            Ok(preview) => preview,
            Err(e) => {
                let _ = skill_update::decide(&c.app, decision, false).await;
                return Err(Error::Source(e));
            }
        };
        if let Err(error) = self
            .approve_skill_source(
                SKILL_UPDATE,
                call_id,
                kwargs,
                preview,
                ForcedAsk::SkillInstallation,
                approval,
            )
            .await
        {
            let _ = skill_update::decide(&c.app, decision, false).await;
            return match error {
                Error::Cancelled | Error::Denied(_) => Ok(json!(Status::Cancelled)),
                other => Err(other),
            };
        }
        let latest = self.live_skill_authority().await?;
        if latest.2 != live.2
            || ExecutionScope::from_thread(&latest.1).as_ref() != scope
            || latest.1.model != live.1.model
        {
            let _ = skill_update::decide(&c.app, decision, false).await;
            return Err(Error::Stale);
        }
        let result = skill_update::decide(&c.app, decision, true)
            .await
            .map_err(Error::Source)?;
        self.refresh_installed_discovery(&latest, scope).await;
        Ok(json!(result))
    }

    async fn refresh_installed_discovery(&self, latest: &Live, scope: Option<&ExecutionScope>) {
        // Refresh discovery only. The regular refresh can apply configured startup activations.
        let app = &self.config.app;
        let projects = crate::ext::skill_activation::skill_projects(app, &latest.1, scope).await;
        if crate::ext::skills_context::load_skills_config(app, &projects)
            .await
            .auto_trigger
            == crate::ext::skills_context::SkillsAutoTrigger::Off
        {
            return;
        }
        if let Ok(index) = self.installed_for_discovery(scope, &latest.1.model).await {
            let mut current = latest.0.lock().await;
            if !current.closed
                && ExecutionScope::from_thread(&current.thread).as_ref() == scope
                && current.effective_thread().model == latest.1.model
            {
                let count = index
                    .available_indices()
                    .iter()
                    .filter(|skill| !skill.disable_model_invocation)
                    .count();
                // Keep the already-authorized MCP projection, if present.
                const MCP_INDEX: &str = "\n## MCP skills (activate by typing the slash command)";
                let (mut model_index, offered, omitted) =
                    crate::ext::skill_activation::local_catalog(&index);
                let binding =
                    crate::ext::skill_load_diagnostics::Binding::of(&current.effective_thread());
                current.skill_load_diagnostics.bind(binding);
                current.skill_load_diagnostics.catalog.offered = offered;
                current.skill_load_diagnostics.catalog.omitted = omitted;
                let mut total = count;
                if let Some(i) = current.skill_model_index.find(MCP_INDEX) {
                    let mcp = &current.skill_model_index[i..];
                    total += mcp.lines().filter(|line| line.starts_with("- `/")).count();
                    model_index.push_str(mcp);
                }
                current.skill_model_index = model_index;
                current.skills_available_count = total;
                current
                    .thread
                    .skills_status
                    .get_or_insert_with(Default::default)
                    .available_count = total;
                current.emit_skill_projection();
            }
        }
    }

    async fn installed_for_discovery(
        &self,
        scope: Option<&ExecutionScope>,
        model: &str,
    ) -> Result<refact_skills::SkillResolution, Error> {
        let app = &self.config.app;
        let roots = get_skill_roots(app.clone(), scope).await;
        let mut installed = refact_skills::resolve_skills(&roots).await;
        let filter = crate::privacy::filename_filter::committed(&app.gcx).map_err(Error::Denied)?;
        let destination = crate::privacy::records::provider_destination(model);
        installed.winners.retain(|_, pack| {
            matches!(
                pack.full.index.source,
                refact_skills::CommandSource::BuiltinRefact
            ) || filter
                .audit(&app.gcx, &destination, [pack.path.as_path()])
                .is_ok()
        });
        Ok(installed)
    }

    async fn skill_discovery_policy(
        &self,
        live: &Live,
        function: &str,
        kwargs: &Value,
        call_id: &str,
    ) -> Result<(), Error> {
        use crate::yaml_configs::customization_registry::{
            get_mode_config, map_legacy_mode_to_id, match_tool_confirm_action,
        };
        let c = &self.config;
        crate::agents::tool_authority::ensure_skill_tool(&c.app, &c.chat_id, function)
            .await
            .map_err(Error::Denied)?;
        let mode = get_mode_config(
            c.app.gcx.clone(),
            map_legacy_mode_to_id(&live.1.mode),
            Some(&live.1.model),
        )
        .await
        .ok_or_else(|| Error::Denied("Cannot resolve current mode policy".into()))?;
        if [refact_python_catalog::PYTHON_TOOL_NAME, function]
            .iter()
            .any(|name| {
                match_tool_confirm_action(&mode.tool_confirm.rules, name).as_deref() == Some("deny")
            })
        {
            return Err(Error::Denied("Mode policy denies skill discovery".into()));
        }
        match self.pre_tool_use(function, kwargs.clone(), call_id).await {
            crate::ext::hooks_runner::ControlVerdict::Allow => Ok(()),
            crate::ext::hooks_runner::ControlVerdict::Deny(reason) => Err(Error::Denied(reason)),
            crate::ext::hooks_runner::ControlVerdict::Rewrite(_) => Err(Error::Denied(
                "Skill source arguments cannot be rewritten by hooks".into(),
            )),
        }
    }

    async fn approve_skill_source(
        &self,
        function: &str,
        call_id: &str,
        kwargs: &Value,
        preview: String,
        rule: ForcedAsk,
        approval: &mut PythonCallApproval,
    ) -> Result<(), Error> {
        let c = &self.config;
        *approval = PythonCallApproval::Cancelled;
        match c
            .app
            .python_tool
            .approvals
            .request(
                &c.app,
                ApprovalAsk {
                    chat_id: c.chat_id.clone(),
                    tool_call_id: c.outer_tool_call_id.clone(),
                    run_id: c.run_id.clone(),
                    call_id: call_id.into(),
                    tool_name: function.into(),
                    args_preview: kwargs.to_string(),
                    command: Some(preview),
                    rule: rule.rule().into(),
                    editing_tool: false,
                    engine: None,
                },
            )
            .await
        {
            ApprovalOutcome::Allowed {
                for_chat: false,
            } => {
                *approval = PythonCallApproval::Allowed;
                let live = self.live_skill_authority().await?;
                self.skill_discovery_policy(&live, function, kwargs, call_id)
                    .await
            }
            ApprovalOutcome::Cancelled | ApprovalOutcome::Stopped => Err(Error::Cancelled),
            _ => {
                *approval = PythonCallApproval::Denied;
                Err(Error::Denied("Person-only approval not granted".into()))
            }
        }
    }
}

fn source_error(error: pack::SourceError) -> Error {
    Error::Source(error.to_string())
}

fn page(results: Vec<Value>, offset: usize, limit: usize, mut data: Value) -> Value {
    let total = results.len();
    data["results"] = json!(results
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>());
    data["next_offset"] = json!((offset + limit < total).then_some(offset + limit));
    data
}

fn installed_scopes(
    installed: &refact_skills::SkillResolution,
    name: &str,
) -> Vec<search::SearchScope> {
    use refact_skills::CommandSource::*;
    let mut scopes = Vec::new();
    for skill in installed
        .candidates
        .iter()
        .filter(|candidate| candidate.id == name)
    {
        let Some(winner) = installed.winners.get(name) else {
            break;
        };
        // Never infer outside the currently visible resolver winners.
        if winner.path != skill.path {
            continue;
        }
        let scope = match winner.full.index.source {
            ProjectAgents(_)
            | ProjectClaude(_)
            | ProjectRefact(_)
            | AdditionalSkills {
                project: Some(_), ..
            } => search::SearchScope::Project,
            BuiltinRefact => continue,
            _ => search::SearchScope::User,
        };
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    scopes
}
