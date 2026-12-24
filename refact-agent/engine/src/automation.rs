use std::collections::HashMap;
use std::path::Path;

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::app_state::AppState;
use crate::python_tool::workspace::atomic_write;

#[derive(Clone, Serialize)]
struct Progress {
    run_id: String,
    label: String,
    done: u64,
    total: Option<u64>,
    controls: Map<String, Value>,
}

#[derive(Default)]
pub struct Workflows {
    current: Mutex<HashMap<String, Progress>>,
    cleanup: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Workflows {
    pub fn track_cleanup(&self, handle: tokio::task::JoinHandle<()>) {
        let mut tasks = self.cleanup.lock();
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }

    pub fn progress(&self, chat: &str, run: &str, args: &Value) -> Result<Value, String> {
        let label = args["label"].as_str().ok_or("progress needs a label")?;
        let done = args
            .get("done")
            .map(|value| value.as_u64().ok_or("done must be a nonnegative integer"))
            .transpose()?
            .unwrap_or_default();
        let total = match args.get("total") {
            Some(value) if !value.is_null() => Some(
                value
                    .as_u64()
                    .ok_or("total must be a nonnegative integer")?,
            ),
            _ => None,
        };
        let defaults = match args.get("controls") {
            Some(value) if !value.is_null() => value
                .as_object()
                .ok_or("controls must be an object")?
                .clone(),
            _ => Map::new(),
        };
        let mut current = self.current.lock();
        let mut controls = defaults;
        if let Some(previous) = current
            .get(chat)
            .filter(|v| v.run_id == run && v.label == label)
        {
            for (key, value) in &previous.controls {
                controls.insert(key.clone(), value.clone());
            }
        }
        current.insert(
            chat.to_owned(),
            Progress {
                run_id: run.to_owned(),
                label: label.to_owned(),
                done,
                total,
                controls: controls.clone(),
            },
        );
        Ok(Value::Object(controls))
    }

    pub fn steer(&self, chat: &str, args: &Value) -> Result<(), String> {
        let values = args["controls"].as_object().ok_or("steer needs controls")?;
        let mut current = self.current.lock();
        let active = current.get_mut(chat).ok_or("No active workflow")?;
        if args.get("run_id").is_some_and(|id| id != &active.run_id) {
            return Err("The selected workflow has ended".into());
        }
        if let Some(key) = values.keys().find(|k| !active.controls.contains_key(*k)) {
            return Err(format!("Unknown workflow control: {key}"));
        }
        active.controls.extend(values.clone());
        Ok(())
    }

    pub fn snapshot(&self, chat: &str) -> Option<Value> {
        self.current.lock().get(chat).map(|p| serde_json::json!(p))
    }

    pub fn end_run(&self, chat: &str, run: &str) -> bool {
        let mut current = self.current.lock();
        if current.get(chat).is_some_and(|state| state.run_id == run) {
            current.remove(chat);
            return true;
        }
        false
    }

    pub fn end_chat(&self, chat: &str) {
        self.current.lock().remove(chat);
    }
}

pub(crate) fn end_chat(app: &AppState, chat_id: &str) {
    app.runtime.feed_archive.end_chat(chat_id);
    app.runtime.feeds.end_chat(chat_id);
    app.runtime.automation.end_chat(chat_id);
    app.runtime.desktop.end_chat(chat_id);
    app.gcx.editor_links.end_chat(chat_id);
    crate::feeds::delivery::end_chat(app, chat_id);
}

pub async fn notify(app: &AppState, chat_id: &str) {
    crate::feeds::delivery::notify_feed_updated(app, chat_id, "automation").await;
}

pub async fn checkpoint(dir: &Path, name: &str, save: Option<&Value>) -> Result<Value, String> {
    if name.trim().is_empty() {
        return Err("checkpoint name is empty".into());
    }
    let path = dir.join(format!(
        "checkpoint-{:x}.json",
        Sha256::digest(name.as_bytes())
    ));
    if let Some(data) = save {
        let encoded = serde_json::to_vec(data).map_err(|e| e.to_string())?;
        atomic_write(&path, &encoded).await?;
        return Ok(Value::Null);
    }
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("Reading checkpoint: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(format!("Opening checkpoint: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn steering_survives_loop_defaults_but_not_another_run() {
        let workflows = Workflows::default();
        let mut step = json!({"label":"Triage", "done":0, "total":3, "controls":{"branch":"all"}});
        assert_eq!(
            workflows.progress("chat", "one", &step).unwrap()["branch"],
            "all"
        );
        let patch = json!({"run_id":"one", "controls":{"branch":"main"}});
        assert!(workflows.steer("other", &patch).is_err());
        workflows.steer("chat", &patch).unwrap();
        step["done"] = json!(1);
        assert_eq!(
            workflows.progress("chat", "one", &step).unwrap()["branch"],
            "main"
        );
        assert_eq!(workflows.snapshot("chat").unwrap()["done"], 1);
        assert_eq!(
            workflows.progress("chat", "two", &step).unwrap()["branch"],
            "all"
        );
        assert!(!workflows.end_run("chat", "one"));
        assert!(workflows.steer("chat", &patch).is_err());
        assert!(workflows.end_run("chat", "two"));
        assert!(workflows.snapshot("chat").is_none());
    }

    #[tokio::test]
    async fn checkpoints_replace_and_restore_complete_json_in_their_own_workspace() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("session");
        tokio::fs::create_dir(&dir).await.unwrap();
        let key = "../orders";
        assert_eq!(checkpoint(&dir, key, None).await.unwrap(), Value::Null);
        for marker in [json!({"cursor":3}), json!({"cursor":null,"done":true})] {
            checkpoint(&dir, key, Some(&marker)).await.unwrap();
            assert_eq!(checkpoint(&dir, key, None).await.unwrap(), marker);
        }
        assert_eq!(checkpoint(&dir, "orders", None).await.unwrap(), Value::Null);
        let file = dir.join(format!(
            "checkpoint-{:x}.json",
            Sha256::digest(key.as_bytes())
        ));
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        assert_eq!(
            files,
            [file.clone(), file.with_extension("trajectory.lock")]
        );
        assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 1);
    }
}
