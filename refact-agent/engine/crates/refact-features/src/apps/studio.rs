use refact_apps_core::{AppManifest, AppRecord, DraftEdit, ResourceContent};
use serde_json::{json, Value};

const TEMPLATES: [(&str, &str, &str, &str); 3] = [
    (
        "test-explorer",
        "Test Explorer",
        "Import test results, filter failures and request a reviewed test run.",
        include_str!("templates/test-explorer.html"),
    ),
    (
        "work-monitor",
        "Work Monitor",
        "Watch permitted work in a bound chat. Requires an internal source grant.",
        include_str!("templates/work-monitor.html"),
    ),
    (
        "notebook",
        "Session Notebook",
        "Keep notes per binding and stage a selection for the conversation.",
        include_str!("templates/notebook.html"),
    ),
];

pub(super) fn templates() -> Value {
    let templates: Vec<_> = TEMPLATES
        .iter()
        .map(|(id, name, description, _)| json!({"id":id,"name":name,"description":description}))
        .collect();
    json!({"templates":templates})
}

pub(super) fn scaffold(record: &AppRecord, template: &str) -> Result<Vec<DraftEdit>, String> {
    let (_, _, description, html) = TEMPLATES
        .iter()
        .find(|t| t.0 == template)
        .ok_or("unknown App template")?;
    let id = record.manifest.app_id;
    let name = &record.manifest.name;
    let mut manifest: AppManifest = match template {
        "test-explorer" => refact_apps_core::test_explorer_manifest(id, name)?,
        "work-monitor" => serde_json::from_value(json!({
            "schema_version":1, "app_id":id, "name":name,
            "sources":[{
                "source_id":"work", "channel":"work",
                "driver":{"type":"internal","topic":"refact.agents"},
                "permissions":[{"type":"internal","topic":"refact.agents"}]
            }]
        }))
        .map_err(|e| e.to_string())?,
        _ => serde_json::from_value(json!({"schema_version":1,"app_id":id,"name":name}))
            .map_err(|e| e.to_string())?,
    };
    manifest.description = description.to_string();
    manifest.validate()?;
    let write = |path: &str, text: String| DraftEdit::Write {
        path: path.to_owned(),
        content: ResourceContent::Text(text),
    };
    Ok(vec![
        write(
            "app.json",
            serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?,
        ),
        write("ui/index.html", html.to_string()),
    ])
}
