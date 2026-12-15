use crate::app_state::AppState;
/// Conservative catalog-wide clearance before any tool output is materialized.
/// App-provided JSON is never accepted as provenance.
pub async fn preflight(
    app: &AppState,
    runtime: &super::AppRuntime,
    caller: &super::Caller,
) -> Result<(), String> {
    preflight_mode(app, runtime, caller, true).await
}
pub async fn preflight_metadata(
    app: &AppState,
    runtime: &super::AppRuntime,
    caller: &super::Caller,
) -> Result<(), String> {
    preflight_mode(app, runtime, caller, false).await
}
async fn preflight_mode(
    app: &AppState,
    runtime: &super::AppRuntime,
    caller: &super::Caller,
    include_data: bool,
) -> Result<(), String> {
    let super::Caller::Tool {
        chat_id,
        model,
    } = caller
    else {
        return Ok(());
    };
    let model = match model {
        Some(m) => m.clone(),
        None => {
            let session = app
                .chat
                .sessions
                .read()
                .await
                .get(chat_id)
                .cloned()
                .ok_or("caller unavailable")?;
            let m = session.lock().await.thread.model.clone();
            m
        }
    };
    let scope = crate::coordination::scope::model_caller(app, chat_id, &model)
        .await
        .map_err(|e| e.message)?;
    if tokio::fs::canonicalize(&scope.source_root)
        .await
        .map_err(|_| "caller project unavailable")?
        != runtime.root
    {
        return Err("caller project changed".into());
    }
    let mut paths = Vec::new();
    let bindings = {
        let session = app
            .chat
            .sessions
            .read()
            .await
            .get(chat_id)
            .cloned()
            .ok_or("caller unavailable")?;
        let session = session.lock().await;
        session
            .thread
            .app_workspace
            .as_ref()
            .and_then(|w| w.supported())
            .map(|w| w.bindings.clone())
            .unwrap_or_default()
    };
    for record in runtime.store.list().await?.apps {
        let binding_files = bindings
            .iter()
            .filter(|b| include_data && b.app_id == record.manifest.app_id)
            .map(|b| format!(".local/state/binding-{}.json", b.binding_id));
        for file in record
            .files
            .into_iter()
            .chain(if include_data {
                vec![
                    ".local/state/shared.json".into(),
                    ".local/state/standalone.json".into(),
                ]
            } else {
                vec![]
            })
            .chain(binding_files)
        {
            let path = runtime
                .root
                .join(".refact/apps")
                .join(&record.slug)
                .join(file);
            paths.push(path);
        }
    }
    let destination = crate::privacy::records::provider_destination(&model);
    crate::privacy::filename_filter::check_paths(
        &app.gcx,
        &destination,
        paths.iter().map(|p| p.as_path()),
    )
    .map_err(|error| error.to_string())
}
