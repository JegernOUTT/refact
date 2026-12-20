use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use refact_python_kernel::protocol::HostResult;
use serde_json::{json, Value};

use crate::call_validation::{ChatContent, ChatMessage, MultimodalElement, ReasoningEffort};
use crate::subchat::{ToolsPolicy, AUXILIARY_TEXT_STEPS};

pub const LLM_TIMEOUT: Duration = Duration::from_secs(180);

#[cfg(test)]
static TEST_TIMEOUTS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, Duration>>> =
    std::sync::LazyLock::new(Default::default);

/// Overrides the whole-call timeout of `llm()` for one chat in tests.
#[cfg(test)]
pub(crate) fn set_test_timeout(chat_id: &str, timeout: Option<Duration>) {
    let mut timeouts = TEST_TIMEOUTS.lock().unwrap_or_else(|e| e.into_inner());
    match timeout {
        Some(timeout) => timeouts.insert(chat_id.to_string(), timeout),
        None => timeouts.remove(chat_id),
    };
}

fn call_timeout(_chat_id: &str) -> Duration {
    #[cfg(test)]
    if let Some(timeout) = TEST_TIMEOUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(_chat_id)
    {
        return *timeout;
    }
    LLM_TIMEOUT
}

pub const MAX_SCHEMA_BYTES: usize = 16 * 1024;
pub const MAX_PROMPT_CHARS: usize = 400_000;
const ARGS: &[&str] = &["prompt", "system", "schema", "model", "max_tokens"];
const MODELS: &[&str] = &["light", "default", "thinking", "chat"];

/// Per-run limits and totals of the `llm()` helper.
#[derive(Default)]
pub struct LlmBudget {
    pub max_calls: usize,
    pub max_tokens: u64,
    pub calls: AtomicUsize,
    pub started: AtomicUsize,
    pub input_tokens: AtomicU64,
    pub output_tokens: AtomicU64,
    pub models: Mutex<BTreeSet<String>>,
}

impl LlmBudget {
    pub fn new(max_calls: usize, max_tokens: u64) -> Self {
        Self {
            max_calls,
            max_tokens,
            ..Default::default()
        }
    }
    /// `extra.python.llm`, present once a call was made.
    pub fn totals(&self) -> Option<Value> {
        let calls = self.calls.load(Ordering::Acquire);
        (calls > 0).then(|| {
            json!({
                "calls": calls,
                "input_tokens": self.input_tokens.load(Ordering::Acquire),
                "output_tokens": self.output_tokens.load(Ordering::Acquire),
                "models": self.models.lock().unwrap_or_else(|e| e.into_inner()).iter().collect::<Vec<_>>(),
            })
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LlmArgs {
    pub prompt: String,
    pub system: Option<String>,
    pub schema: Option<Value>,
    pub model: Option<String>,
    pub max_tokens: Option<usize>,
}

pub fn parse_args(kwargs: &Value, too_large: Option<&str>) -> Result<LlmArgs, String> {
    if let Some(size) = too_large {
        return Err(format!(
            "llm() arguments are too large to send: {size}; pass a file path or a smaller value"
        ));
    }
    let args = kwargs
        .as_object()
        .ok_or("llm() arguments must be keywords")?;
    if let Some(unknown) = args.keys().find(|k| !ARGS.contains(&k.as_str())) {
        return Err(format!(
            "llm() got an unexpected keyword argument '{unknown}'"
        ));
    }
    let text = |name: &str| -> Result<Option<String>, String> {
        match args.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("llm() argument '{name}' must be a str")),
        }
    };
    let prompt = text("prompt")?.ok_or("llm() missing required argument: 'prompt'")?;
    if prompt.trim().is_empty() {
        return Err("llm() prompt must not be empty".into());
    }
    let system = text("system")?;
    let total = prompt.chars().count() + system.as_deref().map_or(0, |s| s.chars().count());
    if total > MAX_PROMPT_CHARS {
        return Err(format!(
            "llm() prompt and system exceed {MAX_PROMPT_CHARS} characters ({total})"
        ));
    }
    let schema = parse_schema(args.get("schema"), "llm()")?;
    let model = text("model")?;
    if let Some(model) = &model {
        check_model_slot(model, "llm()")?;
    }
    let max_tokens = match args.get("max_tokens") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) if n.as_u64().is_some_and(|n| n > 0) => {
            Some(n.as_u64().unwrap() as usize)
        }
        Some(_) => return Err("llm() max_tokens must be a positive int".into()),
    };
    Ok(LlmArgs {
        prompt,
        system,
        schema,
        model,
        max_tokens,
    })
}

/// Checks a script's `schema` argument; `helper` names the function in errors.
pub(super) fn parse_schema(value: Option<&Value>, helper: &str) -> Result<Option<Value>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::Object(_)) => {
            if contains_repr(value) {
                return Err(format!("{helper} schema must be a JSON-serializable dict"));
            }
            let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?.len();
            if bytes > MAX_SCHEMA_BYTES {
                return Err(format!(
                    "{helper} schema is {bytes} bytes; at most {MAX_SCHEMA_BYTES} are allowed"
                ));
            }
            Ok(Some(value.clone()))
        }
        Some(_) => Err(format!("{helper} schema must be a dict")),
    }
}

/// Checks a requested model slot; `helper` names the function in errors.
pub(super) fn check_model_slot(model: &str, helper: &str) -> Result<(), String> {
    if MODELS.contains(&model) {
        return Ok(());
    }
    Err(format!(
        "{helper} model must be one of {} or None, got '{model}'",
        MODELS.join(", ")
    ))
}

fn contains_repr(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.contains_key("__repr__") || map.values().any(contains_repr),
        Value::Array(items) => items.iter().any(contains_repr),
        _ => false,
    }
}

/// Removes one surrounding Markdown code fence.
pub fn strip_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let Some(body) = rest.strip_suffix("```") else {
        return trimmed;
    };
    match body.split_once('\n') {
        Some((lang, inner)) if !lang.trim().contains(' ') => inner.trim(),
        _ => body.trim(),
    }
}

/// Parses and validates a schema answer; `Err` lists the violations.
pub fn check_answer(schema: &Value, answer: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(strip_fence(answer))
        .map_err(|e| format!("answer is not valid JSON: {e}"))?;
    refact_tool_api::schema_validate::validate(schema, &value).map_err(|errors| {
        errors
            .iter()
            .map(|e| {
                if e.path.is_empty() {
                    e.message.clone()
                } else {
                    format!("{}: {}", e.path, e.message)
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    Ok(value)
}

pub fn schema_instruction(schema: &Value) -> String {
    format!(
        "Answer with exactly one JSON value that matches the JSON Schema below. Output only that JSON value, with no other text.\nJSON Schema:\n{}",
        serde_json::to_string(schema).unwrap_or_default()
    )
}

/// Lowest reasoning effort the model accepts, if it reasons at all.
pub fn lowest_effort(options: Option<&Vec<String>>) -> Option<ReasoningEffort> {
    let options = options.filter(|o| !o.is_empty())?;
    [
        ("none", ReasoningEffort::NoReasoning),
        ("noreasoning", ReasoningEffort::NoReasoning),
        ("minimal", ReasoningEffort::Minimal),
        ("low", ReasoningEffort::Low),
        ("medium", ReasoningEffort::Medium),
    ]
    .into_iter()
    .find(|(name, _)| options.iter().any(|o| o.eq_ignore_ascii_case(name)))
    .map(|(_, effort)| effort)
}

pub fn type_error(message: impl Into<String>) -> HostResult {
    HostResult::Err {
        exc_type: "TypeError".into(),
        message: message.into(),
    }
}

pub fn user_message(text: &str) -> ChatMessage {
    ChatMessage {
        role: "user".into(),
        content: ChatContent::SimpleText(text.into()),
        ..Default::default()
    }
}

pub fn abort_flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

/// Output tokens requested when the script gives no `max_tokens`.
pub const DEFAULT_MAX_TOKENS: usize = 8192;

/// `max_tokens`, or the default, capped at the model's output limit.
pub fn output_tokens(requested: Option<usize>, model: &crate::caps::ChatModelRecord) -> usize {
    let wanted = requested.unwrap_or(DEFAULT_MAX_TOKENS);
    match model.max_output_tokens.filter(|limit| *limit > 0) {
        Some(limit) => wanted.min(limit),
        None => wanted,
    }
}

/// Usage the provider reported for the attempt in flight.
pub type UsageSink = Arc<Mutex<crate::call_validation::ChatUsage>>;

/// Takes the in-flight usage as (input, output) tokens and clears it.
fn take_partial(sink: &UsageSink) -> (u64, u64) {
    let usage = std::mem::take(&mut *sink.lock().unwrap());
    (
        (usage.prompt_tokens
            + usage.cache_read_tokens.unwrap_or(0)
            + usage.cache_creation_tokens.unwrap_or(0)) as u64,
        usage.completion_tokens as u64,
    )
}

struct AbortOnDrop(Arc<AtomicBool>, tokio_util::sync::CancellationToken);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arguments_are_checked_like_python() {
        let ok = parse_args(
            &json!({"prompt":"q","schema":{"type":"object"},"model":"light","max_tokens":5}),
            None,
        )
        .unwrap();
        assert_eq!(ok.model.as_deref(), Some("light"));
        for bad in [
            json!({}),
            json!({"prompt":"  "}),
            json!({"prompt":1}),
            json!({"prompt":"q","temperature":1}),
            json!({"prompt":"q","model":"gpt"}),
            json!({"prompt":"q","schema":[1]}),
            json!({"prompt":"q","schema":{"x":{"__repr__":"<object>"}}}),
            json!({"prompt":"q","schema":{"d":"x".repeat(MAX_SCHEMA_BYTES)}}),
            json!({"prompt":"q","max_tokens":0}),
            json!({"prompt":"x".repeat(MAX_PROMPT_CHARS),"system":"y"}),
        ] {
            assert!(parse_args(&bad, None).is_err(), "{bad}");
        }
        assert_eq!(
            parse_args(
                &json!({"prompt":"q"}),
                Some("at least 9 bytes, over the 8-byte limit")
            )
            .unwrap_err(),
            "llm() arguments are too large to send: at least 9 bytes, over the 8-byte limit; pass a file path or a smaller value"
        );
    }
    #[test]
    fn fenced_answers_are_parsed_and_validated() {
        let schema =
            json!({"type":"object","required":["n"],"properties":{"n":{"type":"integer"}}});
        assert_eq!(
            check_answer(&schema, "```json\n{\"n\": 3}\n```").unwrap(),
            json!({"n":3})
        );
        assert!(check_answer(&schema, "{\"n\": \"x\"}").is_err());
        assert!(check_answer(&schema, "not json").is_err());
        assert_eq!(
            lowest_effort(Some(&vec!["low".into(), "minimal".into(), "high".into()])),
            Some(ReasoningEffort::Minimal)
        );
        assert_eq!(lowest_effort(None), None);
    }
    #[test]
    fn shared_argument_checks_name_their_helper() {
        assert_eq!(
            parse_args(&json!({"prompt":"q","schema":[1]}), None).unwrap_err(),
            "llm() schema must be a dict"
        );
        assert_eq!(
            parse_args(&json!({"prompt":"q","model":"gpt"}), None).unwrap_err(),
            "llm() model must be one of light, default, thinking, chat or None, got 'gpt'"
        );
        let big = json!({"d": "x".repeat(MAX_SCHEMA_BYTES)});
        let bytes = serde_json::to_vec(&big).unwrap().len();
        assert_eq!(
            parse_args(&json!({"prompt":"q","schema":big}), None).unwrap_err(),
            format!("llm() schema is {bytes} bytes; at most {MAX_SCHEMA_BYTES} are allowed")
        );
        assert_eq!(
            parse_schema(Some(&json!({"x":{"__repr__":"<o>"}})), "frame.ask()").unwrap_err(),
            "frame.ask() schema must be a JSON-serializable dict"
        );
        assert_eq!(parse_schema(Some(&Value::Null), "frame.ask()"), Ok(None));
        assert_eq!(
            check_model_slot("gpt", "frame.ocr()").unwrap_err(),
            "frame.ocr() model must be one of light, default, thinking, chat or None, got 'gpt'"
        );
        assert!(check_model_slot("thinking", "frame.ocr()").is_ok());
    }
    #[test]
    fn unset_slots_fall_back_to_the_chat_model() {
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.defaults.chat_light_model = "cheap/light".into();
        caps.defaults.chat_thinking_model = "  ".into();
        assert_eq!(slot_model_id(&caps, "chat/model", "light"), "cheap/light");
        assert_eq!(slot_model_id(&caps, "chat/model", "thinking"), "chat/model");
        assert_eq!(slot_model_id(&caps, "chat/model", "default"), "chat/model");
        assert_eq!(slot_model_id(&caps, "chat/model", "chat"), "chat/model");
    }
    #[test]
    fn questions_send_their_images_before_the_text() {
        let mut question = Question {
            prompt: "q".into(),
            images: Vec::new(),
            system: None,
            schema: None,
            model: None,
            max_tokens: None,
            stream_id: "stream".into(),
            python: true,
        };
        assert_eq!(question.content("q"), ChatContent::SimpleText("q".into()));
        let image = MultimodalElement {
            m_type: "image/png".into(),
            m_content: "AAAA".into(),
        };
        question.images = vec![image.clone()];
        let text = MultimodalElement {
            m_type: "text".into(),
            m_content: "again".into(),
        };
        assert_eq!(
            question.content("again"),
            ChatContent::Multimodal(vec![image, text])
        );
        let messages = request_messages(Some("rules"), question.content("q"));
        let roles: Vec<_> = messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["cd_instruction", "user"]);
        assert_eq!(messages[0].content.content_text_only(), "rules");
        assert_eq!(request_messages(Some("  "), question.content("q")).len(), 1);
    }
}

struct CallMeter<'a> {
    inflight: &'a UsageSink,
    budget: &'a LlmBudget,
    record: &'a mut refact_chat_api::PythonCallRecord,
}

impl CallMeter<'_> {
    fn finish_turn(&mut self, usage: Option<&crate::call_validation::ChatUsage>) -> usize {
        let partial = take_partial(self.inflight);
        let (input, output) = usage.map_or(partial, |usage| {
            (
                (usage.prompt_tokens
                    + usage.cache_read_tokens.unwrap_or(0)
                    + usage.cache_creation_tokens.unwrap_or(0)) as u64,
                usage.completion_tokens as u64,
            )
        });
        self.record.tokens_in = Some(self.record.tokens_in.unwrap_or(0) + input);
        self.record.tokens_out = Some(self.record.tokens_out.unwrap_or(0) + output);
        self.budget.input_tokens.fetch_add(input, Ordering::AcqRel);
        self.budget
            .output_tokens
            .fetch_add(output, Ordering::AcqRel);
        output as usize
    }

    fn exhausted(&self) -> bool {
        self.budget.input_tokens.load(Ordering::Acquire)
            + self.budget.output_tokens.load(Ordering::Acquire)
            >= self.budget.max_tokens
    }
}

/// Why a model call ended without a value: `Raise(exception type, message, stopped)` raises in
/// the script (`stopped` when Stop ended the run); `Soft` becomes an `ok: false` result.
pub(super) enum Failure {
    Raise(&'static str, String, bool),
    Soft(String),
}

fn timeout_message(timeout: Duration) -> String {
    format!("model call timed out after {} s", timeout.as_secs_f64())
}

fn soft_error(error: String) -> Failure {
    Failure::Soft(refact_chat_api::diagnostics::safe_provider_error_diagnostic(&error))
}

impl Failure {
    pub(super) fn cancelled() -> Self {
        Self::Raise("RuntimeError", "python run cancelled".into(), true)
    }

    fn timeout(timeout: Duration) -> Self {
        Self::Soft(timeout_message(timeout))
    }
}

fn calls_exhausted(budget: &LlmBudget) -> Failure {
    Failure::Raise(
        "RuntimeError",
        format!(
            "llm call budget exhausted ({} calls per run)",
            budget.max_calls
        ),
        false,
    )
}

/// Refuses another model call once the run's token or call budget is spent.
pub(super) fn check_budget(budget: &LlmBudget) -> Result<(), Failure> {
    let used =
        budget.input_tokens.load(Ordering::Acquire) + budget.output_tokens.load(Ordering::Acquire);
    if used >= budget.max_tokens {
        return Err(Failure::Raise(
            "RuntimeError",
            format!(
                "llm token budget exhausted ({used} of {} tokens used in this run)",
                budget.max_tokens
            ),
            false,
        ));
    }
    if budget.started.load(Ordering::Acquire) >= budget.max_calls {
        return Err(calls_exhausted(budget));
    }
    Ok(())
}

/// One question a script helper puts to a chat model: `llm()`'s prompt or a frame-vision
/// question about an image. Both spend the run's `llm()` budget and share its deadline and Stop.
pub(super) struct Question {
    /// Text of the user message; a schema retry repeats it with the violations.
    pub prompt: String,
    /// Images sent before the text: frame vision sends one, `llm()` none.
    pub images: Vec<MultimodalElement>,
    pub system: Option<String>,
    pub schema: Option<Value>,
    /// Requested slot; `None` and `light` ask for the model's lowest reasoning effort.
    pub model: Option<String>,
    pub max_tokens: Option<usize>,
    /// Internal stream id: no chat session or trajectory has it.
    pub stream_id: String,
    /// Whether a tool-capable model may compute with isolated pure Python, as `llm()` allows.
    /// Without it nothing runs and a reply that calls a tool fails the question.
    pub python: bool,
}

impl Question {
    fn content(&self, text: &str) -> ChatContent {
        if self.images.is_empty() {
            return ChatContent::SimpleText(text.into());
        }
        let mut parts = self.images.clone();
        parts.push(MultimodalElement {
            m_type: "text".into(),
            m_content: text.into(),
        });
        ChatContent::Multimodal(parts)
    }
}

/// The messages of one attempt: the task context as an instruction, then the question.
fn request_messages(task_context: Option<&str>, content: ChatContent) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    if let Some(task_context) = task_context.filter(|s| !s.trim().is_empty()) {
        messages.push(ChatMessage::new(
            "cd_instruction".into(),
            task_context.into(),
        ));
    }
    messages.push(ChatMessage {
        role: "user".into(),
        content,
        ..Default::default()
    });
    messages
}

/// The model id of a slot: `light`, `default` and `thinking` are configured slots (unset means
/// the chat's model); any other name is the chat's model.
fn slot_model_id(caps: &crate::caps::CodeAssistantCaps, chat_model: &str, slot: &str) -> String {
    let id = match slot {
        "light" => &caps.defaults.chat_light_model,
        "default" => &caps.defaults.chat_default_model,
        "thinking" => &caps.defaults.chat_thinking_model,
        _ => return chat_model.to_string(),
    };
    if id.trim().is_empty() {
        chat_model.to_string()
    } else {
        id.clone()
    }
}

/// Keeps a model call's log as RUN_DIR/calls/<name>; a failed write is only logged.
pub(super) async fn persist_call_log(run_dir: &std::path::Path, name: &str, log: &Value) {
    let dir = run_dir.join("calls");
    if let Err(error) = async {
        tokio::fs::create_dir_all(&dir).await?;
        tokio::fs::write(dir.join(name), serde_json::to_vec(log)?).await
    }
    .await
    {
        tracing::warn!(%error, "cannot persist python model call {name}");
    }
}

impl super::dispatcher::NestedDispatcher {
    pub async fn dispatch_llm(
        &self,
        seq: u32,
        kwargs: Value,
        too_large: Option<String>,
        site: (Option<u32>, Option<u32>),
    ) -> super::dispatcher::NestedOutcome {
        use refact_chat_api::{PythonCallApproval, PythonCallRecord, PythonCallStatus};
        let c = &self.config;
        let start = std::time::Instant::now();
        let preview_args = json!({
            "prompt": kwargs.get("prompt").cloned().unwrap_or(Value::Null),
            "model": kwargs.get("model").cloned().unwrap_or(Value::Null),
            "schema": kwargs.get("schema").is_some_and(|s| !s.is_null()),
        });
        let mut record = PythonCallRecord {
            seq,
            call_id: format!("py_{}_{}", c.run_id, seq),
            tool: "llm".into(),
            args_preview: super::approvals::args_preview(&preview_args.to_string(), 1000, 200),
            status: PythonCallStatus::Running,
            summary: String::new(),
            started_at_ms: crate::agents::approval::now_ms(),
            duration_ms: None,
            approval: PythonCallApproval::NotNeeded,
            diffs: Vec::new(),
            native: None,
            changed_files: Vec::new(),
            line: site.0,
            col: site.1,
            model: None,
            tokens_in: None,
            tokens_out: None,
        };
        c.sink.call_started(&record);
        let mut log = json!({"seq":seq,"call_id":record.call_id,"tool":"llm"});
        let inflight = UsageSink::default();
        let outcome = self
            .llm_inner(
                kwargs,
                too_large.as_deref(),
                &mut record,
                &mut log,
                &inflight,
            )
            .await;
        if self.charge_partial(&inflight, &mut record) {
            log["usage"] =
                json!({"input_tokens":record.tokens_in,"output_tokens":record.tokens_out});
        }
        let (result, stop_run) = match outcome {
            Ok(value) => {
                record.status = if value["ok"] == true {
                    PythonCallStatus::Ok
                } else {
                    PythonCallStatus::Failed
                };
                (HostResult::Ok(value), false)
            }
            Err(Failure::Soft(_)) => unreachable!(),
            Err(Failure::Raise(exc_type, message, stopped)) => {
                record.status = if stopped {
                    PythonCallStatus::Cancelled
                } else if exc_type == "PermissionError" {
                    PythonCallStatus::Denied
                } else {
                    PythonCallStatus::Failed
                };
                record.summary = super::envelope::preview(&message);
                log["error"] = json!({"exception":exc_type,"message":message});
                (
                    HostResult::Err {
                        exc_type: exc_type.into(),
                        message,
                    },
                    stopped,
                )
            }
        };
        record.duration_ms = Some(start.elapsed().as_millis().min(u64::MAX as u128) as u64);
        log["record"] = json!(record);
        persist_call_log(&c.run_dir, &format!("{seq}_llm.json"), &log).await;
        c.sink.call_finished(&record);
        super::dispatcher::NestedOutcome {
            pending_reads: Vec::new(),
            browser_project: None,
            result,
            record,
            images: Vec::new(),
            stop_run,
        }
    }

    /// Charges what an interrupted stream reported (Stop, the deadline or a provider error) to
    /// the run's budget and `record`; false when it reported nothing.
    pub(super) fn charge_partial(
        &self,
        inflight: &UsageSink,
        record: &mut refact_chat_api::PythonCallRecord,
    ) -> bool {
        let (input, output) = take_partial(inflight);
        if input + output == 0 {
            return false;
        }
        if let Some(budget) = &self.config.llm {
            budget.input_tokens.fetch_add(input, Ordering::AcqRel);
            budget.output_tokens.fetch_add(output, Ordering::AcqRel);
        }
        record.tokens_in = Some(record.tokens_in.unwrap_or(0) + input);
        record.tokens_out = Some(record.tokens_out.unwrap_or(0) + output);
        true
    }

    async fn llm_inner(
        &self,
        kwargs: Value,
        too_large: Option<&str>,
        record: &mut refact_chat_api::PythonCallRecord,
        log: &mut Value,
        inflight: &UsageSink,
    ) -> Result<Value, Failure> {
        let c = &self.config;
        let budget = c.llm.clone().ok_or_else(|| {
            Failure::Raise(
                "RuntimeError",
                "llm() is switched off for this project (python_max_llm_calls is 0)".into(),
                false,
            )
        })?;
        let args =
            parse_args(&kwargs, too_large).map_err(|e| Failure::Raise("TypeError", e, false))?;
        log["prompt"] = json!(args.prompt);
        log["system"] = json!(args.system);
        log["schema"] = json!(args.schema);
        log["requested_model"] = json!(args.model);
        check_budget(&budget)?;
        let model = tokio::select! {
            biased;
            _ = c.cancel.cancelled() => return Err(Failure::cancelled()),
            result = self.llm_model(args.model.as_deref()) => result?,
        };
        let question = Question {
            prompt: args.prompt,
            images: Vec::new(),
            system: args.system,
            schema: args.schema,
            model: args.model,
            max_tokens: args.max_tokens,
            stream_id: llm_stream_id(&c.chat_id, &c.run_id, record.seq),
            python: true,
        };
        self.ask(&budget, &model, &question, record, log, inflight)
            .await
    }

    /// Asks `question` with the resolved `model`: takes a call from `budget` and a parallel
    /// slot, validates a schema answer and retries a mismatch once. Returns `llm()`'s result
    /// value; `record` gets the model, the token counts and a summary.
    pub(super) async fn ask(
        &self,
        budget: &LlmBudget,
        model: &crate::caps::ChatModelRecord,
        question: &Question,
        record: &mut refact_chat_api::PythonCallRecord,
        log: &mut Value,
        inflight: &UsageSink,
    ) -> Result<Value, Failure> {
        let c = &self.config;
        if budget
            .started
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < budget.max_calls).then_some(n + 1)
            })
            .is_err()
        {
            return Err(calls_exhausted(budget));
        }
        let model_id = model.base.id.clone();
        record.model = Some(model_id.clone());
        log["model"] = json!(model_id);
        let _permit = tokio::select! {
            biased;
            _ = c.cancel.cancelled() => return Err(Failure::cancelled()),
            permit = self.parallel.acquire() => permit.map_err(|_| Failure::Raise("RuntimeError", "dispatcher closed".into(), true))?,
        };
        budget.calls.fetch_add(1, Ordering::AcqRel);
        budget.models.lock().unwrap().insert(model_id.clone());
        let mut task_context = question.system.clone();
        if let Some(schema) = &question.schema {
            let instruction = schema_instruction(schema);
            task_context = Some(match task_context {
                Some(text) if !text.trim().is_empty() => format!("{text}\n\n{instruction}"),
                _ => instruction,
            });
        }
        let effort = (question.model.is_none() || question.model.as_deref() == Some("light"))
            .then(|| lowest_effort(model.reasoning_effort_options.as_ref()))
            .flatten();
        let mut prompt = question.prompt.clone();
        let timeout = call_timeout(&c.chat_id);
        let deadline = tokio::time::Instant::now() + timeout;
        let mut meter = CallMeter {
            inflight,
            budget,
            record,
        };
        let mut answers = Vec::new();
        let mut outcome: Result<(String, Option<Value>), String> = Err(String::new());
        for attempt in 0..2 {
            let text = match self
                .llm_request(
                    model,
                    request_messages(task_context.as_deref(), question.content(&prompt)),
                    output_tokens(question.max_tokens, model),
                    effort.clone(),
                    &mut meter,
                    question,
                    (deadline, timeout),
                )
                .await
            {
                Ok(text) => text,
                Err(Failure::Soft(error)) => {
                    meter.finish_turn(None);
                    outcome = Err(error);
                    break;
                }
                Err(raise) => return Err(raise),
            };
            answers.push(text.clone());
            let Some(schema) = &question.schema else {
                outcome = Ok((text, None));
                break;
            };
            // Validation can be costly for hostile schemas; keep Stop able to end the run.
            let checked = {
                let (schema, text) = (schema.clone(), text.clone());
                let task = tokio::task::spawn_blocking(move || check_answer(&schema, &text));
                tokio::select! {
                    biased;
                    _ = c.cancel.cancelled() => return Err(Failure::cancelled()),
                    _ = tokio::time::sleep_until(deadline) => {
                        outcome = Err(timeout_message(timeout));
                        break;
                    }
                    result = task => result.unwrap_or_else(|e| Err(format!("validation failed: {e}"))),
                }
            };
            match checked {
                Ok(data) => {
                    outcome = Ok((text, Some(data)));
                    break;
                }
                Err(violations) if attempt == 0 => {
                    if meter.exhausted() {
                        outcome = Err(format!(
                            "response did not match schema: {violations} (no retry: llm token budget exhausted)"
                        ));
                        break;
                    }
                    prompt = format!(
                        "{}\n\nYour previous answer did not match the JSON Schema:\n{}\nViolations: {violations}\nAnswer again with exactly one JSON value that matches the schema.",
                        question.prompt, text
                    );
                }
                Err(violations) => {
                    outcome = Err(format!("response did not match schema: {violations}"));
                    break;
                }
            }
        }
        let tokens = (
            record.tokens_in.unwrap_or(0),
            record.tokens_out.unwrap_or(0),
        );
        let usage = json!({"input_tokens":tokens.0,"output_tokens":tokens.1});
        log["answers"] = json!(answers);
        log["usage"] = usage.clone();
        let text = answers.last().cloned().unwrap_or_default();
        let value = match outcome {
            Ok((text, data)) => {
                record.summary = format!("{model_id} · {} in / {} out tokens", tokens.0, tokens.1);
                json!({"ok":true,"text":text,"data":data,"model":model_id,"usage":usage,"error":null})
            }
            Err(error) => {
                record.summary = super::envelope::preview(&format!("{model_id}: {error}"));
                log["error"] = json!(error);
                json!({"ok":false,"text":text,"data":null,"model":model_id,"usage":usage,"error":error})
            }
        };
        log["answer"] = json!(text);
        Ok(value)
    }

    /// Resolves the selected model.
    async fn llm_model(
        &self,
        requested: Option<&str>,
    ) -> Result<Arc<crate::caps::ChatModelRecord>, Failure> {
        let c = &self.config;
        let caps =
            crate::global_context::try_load_caps_quickly_if_not_present(c.app.gcx.clone(), 0)
                .await
                .map_err(|e| {
                    Failure::Raise(
                        "RuntimeError",
                        format!("llm(): model capabilities unavailable: {}", e.message),
                        false,
                    )
                })?;
        let chat_model = c.model_id.clone().unwrap_or_default();
        let id = slot_model_id(&caps, &chat_model, requested.unwrap_or("light"));
        crate::caps::resolve_chat_model(caps, &id).map_err(|e| {
            Failure::Raise(
                "RuntimeError",
                format!("llm(): model `{id}` is not available: {e}"),
                false,
            )
        })
    }

    /// Resolves a model that accepts images: the requested slot strictly, otherwise the first
    /// of the light, chat, default and thinking models that does.
    pub(super) async fn vision_model(
        &self,
        requested: Option<&str>,
    ) -> Result<Arc<crate::caps::ChatModelRecord>, Failure> {
        let c = &self.config;
        let caps =
            crate::global_context::try_load_caps_quickly_if_not_present(c.app.gcx.clone(), 0)
                .await
                .map_err(|e| {
                    Failure::Raise(
                        "RuntimeError",
                        format!("model capabilities unavailable: {}", e.message),
                        false,
                    )
                })?;
        let chat_model = c.model_id.clone().unwrap_or_default();
        let slots = match requested {
            Some(slot) => vec![slot],
            None => vec!["light", "chat", "default", "thinking"],
        };
        let mut text_only: Vec<(&str, String)> = Vec::new();
        for slot in slots {
            let id = slot_model_id(&caps, &chat_model, slot);
            match crate::caps::resolve_chat_model(caps.clone(), &id) {
                Ok(model) if model.supports_vision => return Ok(model),
                Ok(model) => {
                    if !text_only.iter().any(|(_, seen)| *seen == model.base.id) {
                        text_only.push((slot, model.base.id.clone()));
                    }
                }
                Err(e) if requested.is_some() => {
                    return Err(Failure::Raise(
                        "RuntimeError",
                        format!("model `{id}` is not available: {e}"),
                        false,
                    ));
                }
                Err(_) => {}
            }
        }
        let message = match (requested, text_only.as_slice()) {
            (Some(slot), [(_, id)]) => {
                format!("model='{slot}' is `{id}`, which does not accept images")
            }
            (_, []) => "no chat model is available".to_string(),
            _ => format!(
                "no configured model accepts images ({} take text only)",
                text_only
                    .iter()
                    .map(|(slot, id)| format!("{slot} `{id}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        Err(Failure::Raise("RuntimeError", message, false))
    }

    async fn llm_request(
        &self,
        model: &crate::caps::ChatModelRecord,
        mut messages: Vec<ChatMessage>,
        max_tokens: usize,
        effort: Option<ReasoningEffort>,
        meter: &mut CallMeter<'_>,
        question: &Question,
        (deadline, timeout): (tokio::time::Instant, Duration),
    ) -> Result<String, Failure> {
        let c = &self.config;
        let abort = abort_flag();
        // Every exit, including this future being dropped on Stop, aborts the provider request.
        let cancellation = c.cancel.child_token();
        let _abort_on_exit = AbortOnDrop(abort.clone(), cancellation.clone());
        let stream_id = question.stream_id.clone();
        let setup = async {
            let (root, task_meta, execution_scope, subchat_scope) = {
                let context = c.ccx.lock().await;
                (
                    Some(context.root_chat_id.clone())
                        .filter(|id| !id.trim().is_empty())
                        .unwrap_or_else(|| c.chat_id.clone()),
                    context.task_meta.clone(),
                    context.execution_scope.clone(),
                    context.subchat_scope.clone(),
                )
            };
            let n_ctx = if model.base.n_ctx > 0 {
                model.base.n_ctx
            } else {
                128_000
            };
            let subchat_scope = subchat_scope.unwrap_or_else(|| {
                use crate::yaml_configs::mode_scope::ModeScope;
                match &execution_scope {
                    Some(scope) => ModeScope::for_detached_chat(&c.app.gcx, Some(scope.worktree())),
                    None => ModeScope::Project(c.project_root.clone()),
                }
            });
            let trace = refact_chat_api::ThreadParams {
                id: stream_id.clone(),
                root_chat_id: Some(root.clone()),
                task_meta: task_meta.clone(),
                worktree: execution_scope
                    .as_ref()
                    .map(|scope| scope.worktree().clone()),
                link_type: Some(crate::chat::trajectories::internal_trace_link_type(
                    "python_llm",
                )),
                admission_scope: Some(subchat_scope.to_admission()),
                ..Default::default()
            };
            let mut context = crate::at_commands::at_commands::AtCommandsContext::new_with_abort_and_execution_scope(
                c.app.clone(), n_ctx, 1, false, vec![], stream_id.clone(), Some(root),
                model.base.id.clone(), task_meta, execution_scope, Some(abort.clone()),
            ).await;
            context.execution_cancellation = cancellation.clone();
            context.child_tool_ceiling = Some(ToolsPolicy::None);
            context.subchat_scope = Some(subchat_scope);
            (Arc::new(tokio::sync::Mutex::new(context)), trace)
        };
        let (ccx, trace) = tokio::select! {
            biased;
            _ = c.cancel.cancelled() => return Err(Failure::cancelled()),
            _ = tokio::time::sleep_until(deadline) => return Err(Failure::timeout(timeout)),
            ccx = setup => ccx,
        };
        let result = async {
            let mut remaining_output = max_tokens;
            for step in 0..AUXILIARY_TEXT_STEPS {
                let stream = crate::subchat::with_stream_usage(
                    meter.inflight.clone(),
                    crate::subchat::subchat_stream(
                        ccx.clone(),
                        &model.base.id,
                        "agent",
                        messages,
                        vec![],
                        false,
                        None,
                        remaining_output,
                        effort.clone(),
                        crate::llm::params::CacheControl::Off,
                        false,
                        None,
                        false,
                    ),
                );
                let choices = tokio::select! {
                    biased;
                    _ = c.cancel.cancelled() => return Err(Failure::cancelled()),
                    _ = tokio::time::sleep_until(deadline) => return Err(Failure::timeout(timeout)),
                    response = stream => response.map_err(soft_error)?,
                };
                let no_answer = || Failure::Soft("model returned no answer".into());
                messages = choices.into_iter().next().ok_or_else(no_answer)?;
                let reply = messages
                    .last()
                    .filter(|m| m.role == "assistant")
                    .ok_or_else(no_answer)?;
                // Account for each completed turn before tool dispatch or another stream. Stop
                // can then record the interrupted stream's partial usage separately.
                let turn_output = meter.finish_turn(reply.usage.as_ref());
                if reply.tool_calls.as_ref().is_none_or(Vec::is_empty) {
                    return Ok(reply.content.content_text_only());
                }
                // Frame vision runs no tools: a reply that calls one ends the question.
                if !question.python || !model.supports_tools || step + 1 == AUXILIARY_TEXT_STEPS {
                    break;
                }
                remaining_output = remaining_output.saturating_sub(turn_output);
                if remaining_output == 0 || meter.exhausted() {
                    return Err(Failure::Soft(
                        "llm token budget exhausted before the final answer".into(),
                    ));
                }
                let tools = crate::subchat::execute_pending_tool_calls(
                    ccx.clone(),
                    &model.base.id,
                    "agent",
                    messages,
                    &ToolsPolicy::None,
                    step,
                    AUXILIARY_TEXT_STEPS,
                    true,
                    None,
                    false,
                    false,
                    false,
                    None,
                );
                tokio::pin!(tools);
                // A dropped submit future detaches the foreground job. Cancel its owner and
                // drain terminal dispatch before returning, using the outer Python run's tracked
                // llm call task rather than spawning another task.
                let (tool_result, interrupted) = tokio::select! {
                    biased;
                    _ = c.cancel.cancelled() => {
                        cancellation.cancel();
                        (tools.await, Some(Failure::cancelled()))
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        cancellation.cancel();
                        (tools.await, Some(Failure::timeout(timeout)))
                    }
                    result = &mut tools => (result, None),
                };
                // This detached id never points at the calling chat's worker or state.
                let retired = crate::python_tool::workspace::PythonWorkspace::delete_for_chat(
                    &c.app, &stream_id,
                )
                .await;
                if let Some(failure) = interrupted {
                    if let Err(error) = retired {
                        tracing::warn!(%error, "cannot retire interrupted llm() Python workspace");
                    }
                    return Err(failure);
                }
                retired.map_err(soft_error)?;
                messages = tool_result.map_err(soft_error)?;
            }
            Err(Failure::Soft(
                "model returned tool calls instead of a final answer".into(),
            ))
        };
        let result = crate::chat::trajectories::SUBCHAT_TRACE_THREAD
            .scope(Some(trace), result)
            .await;
        crate::chat::stream_core::clear_unbound_openai_codex_websocket_session(&stream_id).await;
        result
    }
}

/// Internal stream id of one `llm()` call: no chat session or trajectory has it.
pub fn llm_stream_id(chat_id: &str, run_id: &str, seq: u32) -> String {
    format!("{chat_id}-pyllm-{run_id}-{seq}")
}
