use std::time::Instant;

use refact_chat_api::{PythonCallRecord, PythonCallStatus};
use refact_python_kernel::protocol::HostResult;
use serde_json::{json, Value};

use crate::call_validation::MultimodalElement;
use crate::ext::hooks_runner::ControlVerdict;
use super::dispatcher::{NestedDispatcher, NestedOutcome};
use super::envelope::preview;

fn exception(error: &str) -> (&str, &str) {
    match error.split_once(": ") {
        Some((
            kind @ ("TypeError"
            | "LookupError"
            | "TimeoutError"
            | "ValueError"
            | "NotImplementedError"
            | "PermissionError"
            | "RuntimeError"),
            detail,
        )) => (kind, detail),
        _ => ("RuntimeError", error),
    }
}

fn is_vision(name: &str, op: &str) -> bool {
    name == "desktop" && matches!(op, "vision_ask" | "vision_locate" | "vision_ocr")
}

impl NestedDispatcher {
    pub(super) async fn dispatch_automation(
        &self,
        seq: u32,
        function: &str,
        kwargs: Value,
        too_large: Option<String>,
        site: (Option<u32>, Option<u32>),
    ) -> NestedOutcome {
        let started = Instant::now();
        let c = &self.config;
        let name = function.trim_start_matches("_refact_");
        let op = kwargs["op"].as_str().unwrap_or_default();
        let tool = if name == "show" {
            "frame_show".to_owned()
        } else {
            format!("{name}_{op}")
        };
        let mut args = if name == "show" {
            kwargs.clone()
        } else {
            kwargs["args"].clone()
        };
        let mut record = self.new_record(seq, &tool, &args, site);
        c.sink.call_started(&record);
        let call = self.automation_call(name, op, &tool, &mut record, &mut args, too_large);
        let result = if is_vision(name, op) {
            call.await
        } else {
            tokio::select! {
                biased;
                _ = c.cancel.cancelled() => Err("Python run cancelled".to_owned()),
                result = call => result,
            }
        };
        let stopped = c.cancel.is_cancelled();
        let (result, images) = match result {
            Ok((value, images)) => {
                record.status = PythonCallStatus::Ok;
                if record.summary.is_empty() {
                    record.summary = value
                        .get("summary")
                        .or_else(|| value.get("effect"))
                        .and_then(Value::as_str)
                        .map(preview)
                        .unwrap_or_else(|| tool.clone());
                }
                (HostResult::Ok(value), images)
            }
            Err(error) => {
                let (kind, message) = exception(&error);
                record.status = if stopped {
                    PythonCallStatus::Cancelled
                } else if kind == "PermissionError" {
                    PythonCallStatus::Denied
                } else {
                    PythonCallStatus::Failed
                };
                record.summary = preview(message);
                (
                    HostResult::Err {
                        exc_type: kind.into(),
                        message: message.into(),
                    },
                    Vec::new(),
                )
            }
        };
        self.finish_call(seq, record, started, &args, None, result, images, stopped)
            .await
    }

    async fn automation_call(
        &self,
        name: &str,
        op: &str,
        tool: &str,
        record: &mut PythonCallRecord,
        args: &mut Value,
        too_large: Option<String>,
    ) -> Result<(Value, Vec<MultimodalElement>), String> {
        let c = &self.config;
        let binding = format!("_refact_{name}");
        if !c
            .catalog
            .helpers
            .iter()
            .any(|helper| helper.py_name == binding && helper.is_async)
        {
            return Err(format!(
                "PermissionError: {name} is not available in this Python run"
            ));
        }
        if let Some(size) = too_large {
            return Err(format!(
                "ValueError: {name} arguments exceed transport size: {size}"
            ));
        }
        if !args.is_object() || (name != "show" && op.is_empty()) {
            return Err("TypeError: expected an operation and named arguments".into());
        }
        let vision = is_vision(name, op);
        if !vision && !self.charge_nested_call() {
            return Err("nested call budget exhausted".into());
        }
        match self.pre_tool_use(tool, args.clone(), &record.call_id).await {
            ControlVerdict::Allow => (),
            ControlVerdict::Deny(reason) => return Err(format!("PermissionError: {reason}")),
            ControlVerdict::Rewrite(data) if data.is_object() => {
                *args = data;
                record.args_preview = super::approvals::args_preview(&args.to_string(), 1000, 200);
            }
            ControlVerdict::Rewrite(_) => {
                return Err("TypeError: hook rewrite must be an object".into())
            }
        }
        if let Some(rule) = self.engine_deny_rule(tool).await {
            return Err(format!("PermissionError: {rule}"));
        }
        if vision {
            let value = super::vision::execute_recorded(self, op, args, record).await?;
            return Ok((value, Vec::new()));
        }
        let _permit = if name == "feeds" && matches!(op, "next" | "get" | "changes") {
            None
        } else {
            Some(
                self.parallel
                    .acquire()
                    .await
                    .map_err(|_| "dispatcher closed")?,
            )
        };
        let app = &c.app;
        let chat = &c.chat_id;
        let value = match name {
            "show" => {
                let mime = args["mime"]
                    .as_str()
                    .ok_or("TypeError: expected image MIME type")?;
                let data = args["data"]
                    .as_str()
                    .ok_or("TypeError: expected base64 image data")?;
                let image = MultimodalElement::new(mime.to_owned(), data.to_owned())?;
                if !image.is_image() {
                    return Err("TypeError: expected an image".into());
                }
                let index = super::envelope::reserve_image(&image, &self.images)
                    .ok_or("Image exceeds this Python run's output budget")?;
                return Ok((
                    json!({"images":[{"index":index,"image":mime}]}),
                    vec![image],
                ));
            }
            "feeds" => {
                if op == "subscribe" {
                    args["caller"] =
                        json!({"tool_call_id":c.outer_tool_call_id, "project_root":c.project_root});
                    for spec in ["sources", "include"]
                        .iter()
                        .filter_map(|key| args[*key].as_array())
                        .flatten()
                    {
                        let required = match spec["domain"].as_str() {
                            Some("browser") => Some("chrome"),
                            Some("process") => Some("process_subscribe"),
                            _ => None,
                        };
                        if let Some(required) = required {
                            if !c.catalog.functions.iter().any(|f| f.tool_name == required) {
                                return Err(format!("PermissionError: {required} is not available in this Python run"));
                            }
                        }
                    }
                }
                app.runtime
                    .feeds
                    .execute(app, chat, &c.run_id, op, args.clone())
                    .await?
            }
            "desktop" => match op {
                "progress" => {
                    let options = app.runtime.automation.progress(chat, &c.run_id, args)?;
                    refact_lsp::automation::notify(app, chat).await;
                    options
                }
                "checkpoint" | "resume" => {
                    let key = args["name"]
                        .as_str()
                        .ok_or("TypeError: expected a checkpoint name")?;
                    let save = if op == "checkpoint" {
                        Some(
                            args.get("data")
                                .ok_or("TypeError: missing checkpoint data")?,
                        )
                    } else {
                        None
                    };
                    let dir = self
                        .workspace
                        .as_ref()
                        .ok_or("Missing Python workspace")?
                        .dir();
                    refact_lsp::automation::checkpoint(dir, key, save).await?
                }
                _ => app.runtime.desktop.execute(chat, op, args.clone()).await?,
            },
            _ => return Err(format!("Unknown Python namespace {name}")),
        };
        Ok((value, Vec::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn propagates_known_action_errors_without_inventing_types_from_native_errors() {
        assert_eq!(
            exception("TimeoutError: Save timed out"),
            ("TimeoutError", "Save timed out")
        );
        assert_eq!(
            exception("driver: disconnected"),
            ("RuntimeError", "driver: disconnected")
        );
    }
}
