use refact_apps_core::{
    apply_mutation, dataset_document_path, parse_capability, run_query, ToolCallResult,
    CapabilityRequest, DatasetScope, PreparedToolCall,
};
use serde_json::{json, Value};
use uuid::Uuid;
use super::{AppRuntime, Caller};
use crate::app_state::AppState;

pub(crate) const VIEW_DENIED: &str = "App view access denied";

pub(super) struct Request {
    pub app_id: Uuid,
    pub expected_revision: String,
    pub view_id: Option<Uuid>,
    pub view_token: Option<String>,
    pub binding_id: Option<Uuid>,
    pub op: String,
    pub params: Value,
}

pub(super) async fn search(
    app: &AppState,
    runtime: &AppRuntime,
    caller: &Caller,
    query: &str,
) -> Result<Value, String> {
    let Caller::Tool {
        chat_id, ..
    } = caller
    else {
        return Err("tool discovery requires an agent chat".into());
    };
    if query.len() > 256 {
        return Err("search query too long".into());
    }
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or("caller unavailable")?;
    let bindings = {
        let guard = session.lock().await;
        if guard.closed {
            return Err("caller chat closed".into());
        }
        let Some(workspace) = guard.thread.app_workspace.as_ref() else {
            return Ok(json!({"tools":[],"truncated":false}));
        };
        let workspace = workspace.supported().ok_or("unsupported App workspace")?;
        workspace.validate()?;
        workspace.bindings.clone()
    };
    let query = query.to_lowercase();
    let mut tools = Vec::new();
    let mut bytes = 0;
    let catalog = runtime
        .store
        .list_published_projected(move |bundle| {
            let manifest = &bundle.manifest;
            let bound: Vec<_> = bindings
                .iter()
                .filter(|b| b.app_id == manifest.app_id)
                .map(|b| b.binding_id)
                .collect();
            if bound.is_empty() || manifest.tools.is_empty() {
                return None;
            }
            Some((
                manifest.app_id,
                manifest.name.clone(),
                bundle.revision.clone(),
                bound,
                manifest.describe_capabilities().tools,
            ))
        })
        .await?;
    for (id, name, revision, bindings, description) in catalog {
        for tool in description {
            let text = format!("{} {} {}", name, tool.tool_id, tool.description).to_lowercase();
            if !query.split_whitespace().all(|token| text.contains(token)) {
                continue;
            }
            for binding in &bindings {
                let row = json!({"app_id":id,"name":name,"expected_revision":revision,"binding_id":binding,"tool":tool});
                bytes += serde_json::to_vec(&row).map_err(|e| e.to_string())?.len();
                if tools.len() >= 32 || bytes > 65536 {
                    return Ok(json!({"tools":tools,"truncated":true}));
                }
                tools.push(row);
            }
        }
    }
    Ok(json!({"tools":tools,"truncated":false}))
}

impl Request {
    pub(super) async fn execute(
        self,
        app: &AppState,
        runtime: &AppRuntime,
        caller: &Caller,
    ) -> Result<Value, String> {
        if !self.params.is_object()
            || serde_json::to_vec(&self.params)
                .map_err(|e| e.to_string())?
                .len()
                > 1024 * 1024
        {
            return Err("capability parameters must be an object of at most 1 MiB".into());
        }
        // Model tools already hold the workspace lease. Bind the host side in the same order.
        let _lease = if matches!(caller, Caller::Tool { .. }) {
            None
        } else {
            let view = runtime
                .views
                .lock()
                .await
                .check(self.view_id.ok_or(VIEW_DENIED)?, self.view_token.as_deref())
                .map_err(|_| VIEW_DENIED)?;
            if self.binding_id != view.binding_id
                || view.app_id != self.app_id
                || matches!(caller, Caller::HostChat { chat_id } if view.chat_id.as_ref().is_some_and(|id| id != chat_id))
            {
                return Err(VIEW_DENIED.into());
            }
            if let Some(chat_id) = view.chat_id {
                let session = app
                    .chat
                    .sessions
                    .read()
                    .await
                    .get(&chat_id)
                    .cloned()
                    .ok_or(VIEW_DENIED)?;
                Some(crate::chat::app_workspace::AppWorkspaceMutationLease::acquire(session).await)
            } else {
                None
            }
        };
        let _activation = runtime.activation.lock().await;
        let (binding, chat) = match caller {
            Caller::Tool {
                chat_id, ..
            } => {
                if self.view_id.is_some() || self.view_token.is_some() || self.binding_id.is_none()
                {
                    return Err(
                        "agent capabilities require a binding and no view credentials".into(),
                    );
                }
                super::validate_binding(app, runtime, self.app_id, Some(chat_id), self.binding_id)
                    .await?;
                (self.binding_id, Some(chat_id.clone()))
            }
            Caller::Host
            | Caller::HostChat {
                ..
            } => {
                let view_id = self.view_id.ok_or(VIEW_DENIED)?;
                let view = super::commands::checked_view(
                    app,
                    runtime,
                    view_id,
                    self.view_token.as_deref(),
                )
                .await
                .map_err(|e| {
                    if e == "view published revision changed" {
                        "published revision conflict"
                    } else {
                        VIEW_DENIED
                    }
                })?;
                if view.revision != self.expected_revision {
                    return Err("published revision conflict".into());
                }
                if self.op == "resource" {
                    return super::resources::query(app, runtime, &view, self.params)
                        .await
                        .map_err(|error| {
                            if error.starts_with("invalid resource query:")
                                || error == "unsupported resource"
                            {
                                error
                            } else if error.starts_with("view published revision changed:") {
                                "published revision conflict".into()
                            } else {
                                VIEW_DENIED.into()
                            }
                        });
                }
                (view.binding_id, view.chat_id)
            }
        };
        let scope = binding
            .map(|binding_id| DatasetScope::Binding {
                binding_id,
            })
            .unwrap_or(DatasetScope::Standalone);
        let record = runtime.store.get_by_id(self.app_id).await?;
        let manifest = runtime
            .store
            .published_by_id(self.app_id, &self.expected_revision)
            .await?
            .manifest;
        enum Operation {
            Read(refact_apps_core::DatasetQuery),
            Write(refact_apps_core::DatasetMutation),
        }
        let (dataset_id, operation) = match parse_capability(&manifest, &self.op, &self.params)? {
            CapabilityRequest::Describe => {
                return serde_json::to_value(manifest.describe_capabilities())
                    .map_err(|e| e.to_string())
            }
            CapabilityRequest::Query {
                dataset_id,
                query,
            }
            | CapabilityRequest::Call(PreparedToolCall::Query {
                dataset_id,
                query,
                ..
            }) => (dataset_id, Operation::Read(query)),
            CapabilityRequest::Mutate {
                dataset_id,
                mutation,
            }
            | CapabilityRequest::Call(PreparedToolCall::Transform {
                dataset_id,
                mutation,
                ..
            }) => (dataset_id, Operation::Write(mutation)),
            CapabilityRequest::Call(PreparedToolCall::Recipe(request)) => {
                let mut output = serde_json::to_value(ToolCallResult::RecipeRequest(request))
                    .map_err(|e| e.to_string())?;
                output["executed"] = json!(false);
                output["status"] = json!("proposed");
                return Ok(output);
            }
        };
        let def = manifest
            .dataset(&dataset_id)
            .ok_or("undeclared dataset")?
            .clone();
        let path = runtime
            .root
            .join(".refact/apps")
            .join(&record.slug)
            .join(".local")
            .join(dataset_document_path(&scope, &dataset_id)?);
        if let Caller::Tool {
            model, ..
        } = caller
        {
            let model = model
                .as_deref()
                .ok_or("dataset access requires a model destination")?;
            let destination = crate::privacy::records::provider_destination(model);
            crate::privacy::filename_filter::check_paths(&app.gcx, &destination, [path.as_path()])
                .map_err(|e| e.to_string())?;
        }
        let output = match operation {
            Operation::Read(query) => {
                let doc = runtime
                    .store
                    .read_dataset(
                        &record.slug,
                        self.app_id,
                        &self.expected_revision,
                        scope,
                        &dataset_id,
                    )
                    .await?;
                ToolCallResult::QueryResult(run_query(&def, &doc, &query)?)
            }
            Operation::Write(mutation) => {
                let outcome = runtime
                    .store
                    .update_dataset(
                        &record.slug,
                        self.app_id,
                        &self.expected_revision,
                        scope,
                        &dataset_id,
                        move |doc| apply_mutation(&def, doc, &mutation),
                    )
                    .await?;
                runtime.events.emit("app_event", json!({
                    "app_id":self.app_id,"chat_id":chat,"binding_id":binding,"channel":"dataset_changed",
                    "data":{"dataset":dataset_id,"revision":outcome.revision}
                }));
                ToolCallResult::MutationResult(outcome)
            }
        };
        let mut result = serde_json::to_value(output).map_err(|e| e.to_string())?;
        if matches!(caller, Caller::Tool { .. }) {
            result["source_records"] = json!([{"path":path}]);
        }
        Ok(result)
    }
}
