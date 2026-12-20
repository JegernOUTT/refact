pub mod archive;
pub mod browser;
pub mod delivery;
pub mod media;
mod process;
pub mod registry;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::app_state::AppState;
use registry::Published;

async fn deliver(
    app: &AppState,
    owner: &delivery::FeedOwner,
    chat_id: &str,
    id: &str,
    spec: &Value,
    envelope: &Value,
) {
    if envelope["event"] != "wake"
        && (envelope["feed"]["chat"] != "off" || envelope["change"] == "updated")
    {
        if let Err(error) = app.runtime.feed_archive.persist(app, chat_id, id).await {
            tracing::warn!(%error,%id,"Feed snapshot not saved");
        }
    }
    delivery::deliver(app, owner, chat_id, id, spec, envelope).await;
}

struct Sink {
    app: AppState,
    chat: String,
    id: String,
    index: usize,
}

impl Sink {
    async fn send(&self, value: Value) -> bool {
        !matches!(
            self.app
                .runtime
                .feeds
                .publish(&self.chat, &self.id, self.index, value)
                .await,
            Published::Ended | Published::Unknown
        )
    }
    fn gap(&self, reason: &str) {
        self.app
            .runtime
            .feeds
            .source_gap(&self.chat, &self.id, self.index, reason);
    }
    fn ended(&self, reason: &str) {
        self.app
            .runtime
            .feeds
            .source_ended(&self.chat, &self.id, self.index, reason);
    }
}

async fn bind(app: &AppState, chat_id: &str, mut spec: Value) -> Result<Value, String> {
    let media = matches!(
        spec["kind"].as_str(),
        Some("image" | "clip" | "filmstrip" | "video" | "pixels_changed")
    );
    if media && spec["domain"] == "browser" {
        return browser::bind_media_target(app, chat_id, spec).await;
    }
    if spec["domain"] != "desktop" {
        return Ok(spec);
    }
    let epoch = app
        .runtime
        .desktop
        .session_epoch(chat_id)
        .ok_or("Computer Use is off")?;
    let opened =
        spec["kind"] == "appears" && spec["target"]["path"].as_array().is_some_and(Vec::is_empty);
    if !opened && spec["follow"] != "active" {
        spec = app.runtime.desktop.execute(chat_id, "bind", spec).await?;
    }
    if media {
        if !spec["target"].is_object() {
            return Err("Missing desktop media target".into());
        }
        spec["target"]["_epoch"] = json!(epoch);
    }
    Ok(spec)
}

pub(crate) async fn bind_includes(
    app: &AppState,
    chat_id: &str,
    includes: &[Value],
) -> Result<Vec<Value>, String> {
    let mut bound = Vec::with_capacity(includes.len());
    for spec in includes {
        bound.push(bind(app, chat_id, spec.clone()).await?);
    }
    Ok(bound)
}

pub(crate) async fn capture(app: &AppState, chat_id: &str, spec: &Value) -> Result<Value, String> {
    match spec["domain"].as_str() {
        Some("browser") => browser::capture(app, chat_id, spec).await,
        Some("desktop") => {
            let mut spec = spec.clone();
            let epoch = spec["target"]
                .as_object_mut()
                .and_then(|target| target.remove("_epoch"))
                .and_then(|v| v.as_u64());
            let token = app
                .runtime
                .desktop
                .session_token(chat_id)
                .ok_or("Computer Use ended")?;
            if app.runtime.desktop.session_epoch(chat_id) != epoch {
                return Err("Computer Use session changed".into());
            }
            tokio::select! {
                biased;
                _=token.cancelled()=>Err("Computer Use ended".into()),
                value=app.runtime.desktop.execute(chat_id,"observe",spec)=>value,
            }
        }
        _ => Err("Capture needs a browser or desktop target".into()),
    }
}

enum Source {
    Browser(browser::Observer),
    Media(media::Observer),
    Process(process::Process),
    Desktop {
        spec: Value,
        first: Value,
        interval: Duration,
    },
}

impl Source {
    async fn open(
        app: &AppState,
        chat: &str,
        spec: Value,
        workspace: Option<&Path>,
    ) -> Result<Self, String> {
        let spec = bind(app, chat, spec).await?;
        let kind = spec["kind"].as_str().ok_or("Source kind is missing")?;
        match spec["domain"].as_str() {
            Some("browser" | "desktop") if matches!(kind, "image" | "video" | "pixels_changed") => {
                Ok(Self::Media(media::observe(app, chat, &spec).await?))
            }
            Some("browser") => Ok(Self::Browser(browser::observe(app, chat, &spec).await?)),
            Some("desktop") => {
                let poll = spec["options"]
                    .get("poll")
                    .map_or(Ok(0.25), |s| s.as_f64().ok_or("poll must be numeric"))?;
                let interval =
                    Duration::try_from_secs_f64(poll).map_err(|_| "Invalid poll duration")?;
                if interval.is_zero() {
                    return Err("poll must be positive".into());
                }
                let first = app
                    .runtime
                    .desktop
                    .execute(chat, "observe", spec.clone())
                    .await?;
                Ok(Self::Desktop {
                    spec,
                    first,
                    interval,
                })
            }
            Some("process") => Ok(Self::Process(
                process::Process::arm(app, chat, &spec, workspace).await?,
            )),
            _ => Err(format!("Unknown feed domain: {}", spec["domain"])),
        }
    }

    async fn run(self, sink: &Sink, finish: &CancellationToken) -> Result<(), String> {
        match self {
            Self::Browser(mut observer) => {
                let (mut dropped, mut gaps, mut suppressed) = (0, 0, 0);
                loop {
                    let next = observer.recv().await;
                    let current = (observer.dropped(), observer.gaps(), observer.suppressed());
                    if current.0 > dropped {
                        sink.gap(&format!(
                            "Browser observer dropped {} events",
                            current.0 - dropped
                        ));
                    }
                    if current.1 > gaps {
                        let reason = observer
                            .gap_reason()
                            .unwrap_or_else(|| "page unavailable".into());
                        sink.gap(&format!(
                            "Missed {} browser samples: {reason}",
                            current.1 - gaps
                        ));
                    }
                    if current.2 > suppressed {
                        sink.gap(&format!(
                            "{} observations withheld during tab takeover",
                            current.2 - suppressed
                        ));
                    }
                    (dropped, gaps, suppressed) = current;
                    let Some(value) = next else { break };
                    if !sink.send(value).await {
                        return Ok(());
                    }
                }
                if let Some(reason) = observer.close_reason() {
                    return Err(reason);
                }
            }
            Self::Media(mut observer) => {
                let mut draining = false;
                loop {
                    let next = tokio::select! {
                        biased;
                        _=finish.cancelled(), if !draining => {
                            observer.finish();
                            draining=true;
                            continue;
                        }
                        item=observer.recv()=>item,
                    };
                    let Some(value) = next else { break };
                    if value["skipped_segments"].as_u64().is_some_and(|n| n != 0) {
                        sink.gap(&format!(
                            "No captured frames in {} segments",
                            value["skipped_segments"]
                        ));
                    }
                    if !sink.send(media_item(value)).await {
                        return Ok(());
                    }
                }
                if let Some(reason) = observer.end_reason() {
                    return Err(reason.to_string());
                }
            }
            Self::Process(process) => process.run(&sink.app.runtime.exec_registry, sink).await?,
            Self::Desktop {
                spec,
                first,
                interval,
            } => {
                let mut observation = first;
                loop {
                    if !sink.send(desktop_item(&spec, observation)).await {
                        return Ok(());
                    }
                    tokio::time::sleep(interval).await;
                    observation = sink
                        .app
                        .runtime
                        .desktop
                        .execute(&sink.chat, "observe", spec.clone())
                        .await?;
                }
            }
        }
        Ok(())
    }
}

fn media_item(mut data: Value) -> Value {
    let mime = data.get_mut("m_type").map(Value::take);
    let bytes = data.get_mut("m_content").map(Value::take);
    let kind = data["kind"].as_str().unwrap_or("capture");
    let state = if data["partial"] == true {
        "partial"
    } else {
        "ready"
    };
    let at = data.get("at_ms").or_else(|| data.get("end_ms"));
    json!({"summary":kind,"prefiltered":true,"observed_at_ms":at,"final":data["final"]==true,"data":data,
        "parts":[{"id":"capture","state":state,"m_type":mime,"m_content":bytes,"reason":data["reason"]}]})
}

fn desktop_item(spec: &Value, mut value: Value) -> Value {
    let kind = spec["kind"].as_str().unwrap_or("change");
    let mode = if value.is_boolean() && !matches!(kind, "changes" | "value") {
        if matches!(kind, "disappears" | "closed") {
            value = json!(!value.as_bool().unwrap_or_default());
        }
        "level"
    } else {
        "value"
    };
    json!({"summary":format!("Desktop {kind}"),"data":{"value":value},"prefiltered":true,
        "sample":{"mode":mode,"value":value}})
}

pub(crate) async fn arm(
    app: AppState,
    chat_id: String,
    id: String,
    spec: Value,
    cancel: CancellationToken,
    finish: CancellationToken,
) -> Result<JoinHandle<()>, String> {
    let mut sources = Vec::new();
    let workspace = spec["caller"]["project_root"].as_str().map(Path::new);
    for (index, source) in spec["sources"]
        .as_array()
        .ok_or("Missing sources")?
        .iter()
        .enumerate()
    {
        if matches!(source["domain"].as_str(), Some("timer" | "channel")) {
            continue;
        }
        let mut descriptor = source.clone();
        descriptor["initial"] = spec["initial"].clone();
        descriptor["follow"] = spec["follow"].clone();
        let session = if source["domain"] == "desktop" {
            app.runtime
                .desktop
                .session_token(&chat_id)
                .ok_or("Computer Use is off")?
        } else {
            cancel.clone()
        };
        let receiver = tokio::select! {
            biased;
            _=app.gcx.shutdown.cancelled()=>return Err("Engine shut down during subscription".into()),
            _=cancel.cancelled()=>return Err("Subscription cancelled".into()),
            _=session.cancelled()=>return Err("Computer Use ended during subscription".into()),
            opened=Source::open(&app,&chat_id,descriptor,workspace)=>opened?,
        };
        sources.push((index, receiver, session));
    }
    Ok(tokio::spawn(async move {
        let mut tasks = JoinSet::new();
        let mut indices = std::collections::HashMap::new();
        for (index, source, session) in sources {
            let sink = Sink {
                app: app.clone(),
                chat: chat_id.clone(),
                id: id.clone(),
                index,
            };
            let token = cancel.clone();
            let drain = finish.clone();
            let task=tasks.spawn(async move {
                let media=matches!(&source,Source::Media(_));
                tokio::select! {
                    biased;
                    _=sink.app.gcx.shutdown.cancelled()=>{},
                    _=token.cancelled()=>{},
                    _=session.cancelled()=>sink.ended("Computer Use ended"),
                    _=drain.cancelled(), if !media=>{},
                    result=source.run(&sink,&drain)=>{
                        if !drain.is_cancelled(){
                            sink.ended(result.as_ref().err().map(String::as_str).unwrap_or("source ended"));
                        } else if let Err(reason)=result {
                            if reason!="finished" {sink.gap(&reason);}
                        }
                    }
                }
            });
            indices.insert(task.id(), index);
        }
        while let Some(result) = tasks.join_next().await {
            if let Err(e) = result {
                tracing::error!(%e,%id,"Feed source task failed");
                if let Some(&index) = indices.get(&e.id()) {
                    app.runtime
                        .feeds
                        .source_ended(&chat_id, &id, index, "observer task failed");
                }
            }
        }
    }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn attach(
    app: AppState,
    chat_id: String,
    id: String,
    seq: u64,
    part_id: String,
    mut request: Value,
    item: Value,
    media: Arc<media::Media>,
    cancel: CancellationToken,
) -> Result<Value, String> {
    request["at_ms"] = item["observed_at_ms"].clone();
    let collecting = json!({"state":"collecting"});
    app.runtime
        .feeds
        .patch_part(&chat_id, &id, seq, &part_id, collecting)
        .await;
    let mut part = tokio::select! {
        biased;
        _=cancel.cancelled()=>return Err("Capture cancelled".into()),
        _=app.gcx.shutdown.cancelled()=>return Err("Engine shutdown".into()),
        result=media.collect(&request)=>result?,
    };
    if part["partial"] == true {
        part["state"] = json!("partial");
    }
    Ok(part)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disappearance_is_an_edge_and_boolean_values_can_change_both_ways() {
        let sample =
            |kind: &str, value| desktop_item(&json!({"kind":kind}), json!(value))["sample"].clone();
        assert_eq!(
            sample("disappears", true),
            json!({"mode":"level","value":false})
        );
        assert_eq!(
            sample("disappears", false),
            json!({"mode":"level","value":true})
        );
        assert_eq!(
            sample("changes", false),
            json!({"mode":"value","value":false})
        );
    }
    #[test]
    fn final_segment_keeps_its_capture_time_when_draining() {
        let segment = media_item(
            json!({"m_type":"video/webm","m_content":"abc","kind":"video","partial":true,"final":true,"end_ms":1024}),
        );
        assert_eq!(segment["observed_at_ms"], 1024);
        assert_eq!(segment["final"], true);
        assert_eq!(segment["parts"][0]["state"], "partial");
    }
    #[test]
    fn frame_bytes_live_in_the_media_part_not_the_summary() {
        let frame = media_item(
            json!({"m_type":"image/png","m_content":"abc", "at_ms":15, "kind":"image", "width":20}),
        );
        assert_eq!(frame["parts"][0]["m_content"], "abc");
        assert_eq!(frame["parts"][0]["state"], "ready");
        assert_eq!(frame["observed_at_ms"], 15);
        assert_eq!(frame["data"]["width"], 20);
        assert!(!frame["data"].to_string().contains("abc"));
    }
}
