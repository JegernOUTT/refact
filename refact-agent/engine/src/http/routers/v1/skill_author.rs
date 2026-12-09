//! Isolated editor evaluation. No chat, no skill writes, no tool loop.
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
    Json,
};
use hyper::{Body, StatusCode};
use refact_core::recovery::{RecoveryBudget, RecoveryMode, RecoveryPolicy};
use refact_skills::{
    builtin, CommandSource, SkillFull,
    fixture_eval::{
        self, EvaluationInput, EvaluationReport, FixtureCase, Metrics, RecordedObservation,
        TriggerObservation, Variant,
    },
};
use refact_buddy_core::drafts::DraftTarget;
use refact_buddy_core::types::DraftKind;
use serde::{Deserialize, Serialize};

use crate::{
    app_state::AppState,
    call_validation::{ChatMessage, ChatUsage},
    chat::{
        stream_core::{run_llm_stream, LlmStreamOutcome, StreamCollector, StreamRunParams},
        types::DeltaOp,
    },
    custom_error::ScratchError,
    ext::{
        config_dirs::get_skill_roots,
        skill_activation::{fixture_activation, supports_fixture_workflow},
    },
    llm::{LlmRequest, WireFormat},
};
use super::ext_management::{render_skill_form, validate_draft_for_target, SaveSkillRequest};

pub(super) const MAX_REQUEST_BYTES: usize = 512 * 1024;
const MAX_LIVE_CALLS: usize = 12;
const MAX_LIVE_TEXT_BYTES: usize = 48 * 1024;
const MAX_CALL_TIME: Duration = Duration::from_secs(30);
const MAX_RUN_TIME: Duration = Duration::from_secs(90);
static LIVE_RUNS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    cases: Vec<FixtureCase>,
    include_baseline: bool,
    draft: DraftInput,
    draft_id: Option<String>,
    live: Option<LiveConfig>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum DraftInput {
    Raw {
        content: String,
    },
    Form {
        fields: SaveSkillRequest,
        base_content: String,
    },
    // Compare an immutable shipped pack (including workflow startup fixtures).
    Shipped,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveConfig {
    model: String,
    max_output_tokens: usize,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ResultBody {
    Report { report: EvaluationReport },
    Failure { detail: String },
}

fn invalid(message: impl Into<String>) -> ScratchError {
    ScratchError::new(StatusCode::BAD_REQUEST, message.into())
}

struct Snapshots {
    draft: SkillFull,
    installed: Option<SkillFull>,
    baseline: bool,
}

impl Snapshots {
    fn input<'a>(&'a self, cases: &'a [FixtureCase]) -> EvaluationInput<'a> {
        EvaluationInput {
            cases,
            draft: &self.draft.index,
            installed: self.installed.as_ref().map(|s| &s.index),
            // The core uses this only to mark a variant present. Actual baseline
            // activation below receives None, never the draft metadata/body.
            baseline: self.baseline.then_some(&self.draft.index),
        }
    }

    fn variants(&self) -> impl Iterator<Item = (Variant, Option<&SkillFull>)> {
        [(Variant::Draft, Some(&self.draft))]
            .into_iter()
            .chain(
                self.installed
                    .as_ref()
                    .map(|skill| (Variant::Installed, Some(skill))),
            )
            .chain(self.baseline.then_some((Variant::Baseline, None)))
    }
}

fn snapshot(
    name: &str,
    input: DraftInput,
    installed: Option<&SkillFull>,
) -> Result<SkillFull, ScratchError> {
    if matches!(input, DraftInput::Shipped) {
        return installed
            .filter(|s| matches!(s.index.source, CommandSource::BuiltinRefact))
            .cloned()
            .ok_or_else(|| invalid("Shipped snapshot unavailable"));
    }
    if builtin::get(name).is_some() {
        return Err(invalid(
            "Shipped skill identities cannot be used for editable drafts",
        ));
    }
    let slug = name.rsplit(':').next().unwrap_or(name);
    let source = installed
        .map(|s| &s.index.source)
        .unwrap_or(&CommandSource::GlobalRefact);
    let content = match input {
        DraftInput::Raw {
            content,
        } => content,
        DraftInput::Form {
            fields,
            base_content,
        } => {
            if base_content.len() as u64 > refact_skills::MAX_SKILL_BYTES {
                return Err(invalid("Draft exceeds 100 KiB"));
            }
            render_skill_form(&base_content, slug, &fields).map_err(invalid)?
        }
        DraftInput::Shipped => unreachable!(),
    };
    refact_skills::metadata::parse_skill_snapshot(&content, slug, source)
        .map_err(|err| invalid(err.message))
}

pub(super) async fn evaluate_skill(
    State(app): State<AppState>,
    Path(name): Path<String>,
    body: hyper::body::Bytes,
) -> Result<Response, ScratchError> {
    let request: Request =
        serde_json::from_slice(&body).map_err(|_| invalid("Invalid Skill Author request"))?;
    refact_skills::validate_available_skill_id(&name).map_err(invalid)?;
    if let Some(id) = &request.draft_id {
        validate_draft_for_target(
            app.gcx.clone(),
            id,
            DraftKind::Skill,
            DraftTarget::Id(&name),
        )
        .await
        .map_err(|_| invalid("Buddy draft is expired or does not match this skill"))?;
    }
    let roots = if builtin::get(&name).is_some() {
        refact_skills::SkillRoots::default()
    } else {
        get_skill_roots(app.clone(), None).await
    };
    let installed = refact_skills::resolve_skill(&roots, &name)
        .await
        .map(|pack| pack.full);
    let draft = snapshot(&name, request.draft, installed.as_ref())?;
    let snapshots = Snapshots {
        draft,
        installed,
        baseline: request.include_baseline,
    };
    let cases = request.cases;
    let selections = selections(&snapshots, &cases)?;
    let Some(config) = request.live else {
        let observations = selections
            .into_iter()
            .map(|row| row.observation(None, None))
            .collect::<Vec<_>>();
        let report = fixture_eval::report_from_observations(snapshots.input(&cases), &observations)
            .map_err(|err| invalid(err.to_string()))?;
        return Ok(Json(ResultBody::Report {
            report,
        })
        .into_response());
    };
    if config.model.trim().is_empty()
        || config.model.len() > 256
        || !(32..=1024).contains(&config.max_output_tokens)
        || selections.len() > MAX_LIVE_CALLS
        || selections
            .iter()
            .map(|row| row.case.prompt.len() + row.instructions.as_deref().map_or(0, str::len))
            .sum::<usize>()
            > MAX_LIVE_TEXT_BYTES
    {
        return Err(invalid("Live evaluation requires a configured model, 32–1024 output tokens per reply, at most 12 replies, and at most 48 KiB of total prompt and instruction text"));
    }
    let permit = LIVE_RUNS.try_acquire().map_err(|_| {
        ScratchError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Another live Skill Author run is active".into(),
        )
    })?;
    // The response body owns the evaluator future. Closing or aborting the HTTP
    // response drops it, including the active provider request and run permit.
    // Rebuild borrowed rows inside the future from the immutable snapshots.
    drop(selections);
    let stream = futures::stream::once(async move {
        let _permit = permit;
        let result =
            match tokio::time::timeout(MAX_RUN_TIME, live(app, config, &snapshots, &cases)).await {
                Ok(Ok(report)) => ResultBody::Report {
                    report,
                },
                Ok(Err(detail)) => ResultBody::Failure {
                    detail,
                },
                Err(_) => ResultBody::Failure {
                    detail: "Live evaluation timed out".into(),
                },
            };
        Ok::<_, Infallible>(serde_json::to_vec(&result).expect("serializable report"))
    });
    Ok((
        [(hyper::header::CONTENT_TYPE, "application/json")],
        axum::body::boxed(Body::wrap_stream(stream)),
    )
        .into_response())
}

struct Selection<'a> {
    variant: Variant,
    case: &'a FixtureCase,
    instructions: Option<String>,
}

impl Selection<'_> {
    fn observation(self, output: Option<&str>, metrics: Option<Metrics>) -> RecordedObservation {
        RecordedObservation {
            variant: self.variant,
            case_id: self.case.id.clone(),
            observation: TriggerObservation {
                triggered: self.instructions.is_some(),
                output_passed: output
                    .zip(self.case.output_contains.as_deref())
                    .map(|(text, expected)| text.contains(expected)),
                metrics,
            },
        }
    }
}

fn selections<'a>(
    snapshots: &Snapshots,
    cases: &'a [FixtureCase],
) -> Result<Vec<Selection<'a>>, ScratchError> {
    snapshots
        .input(cases)
        .validate()
        .map_err(|err| invalid(err.to_string()))?;
    for case in cases {
        if case
            .workflow_mode
            .as_deref()
            .is_some_and(|mode| !supports_fixture_workflow(mode))
        {
            return Err(invalid(
                "Workflow fixture mode has no shipped startup skill",
            ));
        }
    }
    snapshots
        .variants()
        .flat_map(|(variant, skill)| {
            cases.iter().map(move |case| {
                let instructions = skill
                    .map(|skill| {
                        fixture_activation(skill, &case.prompt, case.workflow_mode.as_deref())
                    })
                    .transpose()
                    .map_err(invalid)?
                    .flatten();
                Ok(Selection {
                    variant,
                    case,
                    instructions,
                })
            })
        })
        .collect()
}

#[derive(Default)]
struct TextOnly;
impl StreamCollector for TextOnly {
    fn on_delta_ops(&mut self, _: usize, _: Vec<DeltaOp>) {}
    fn on_usage(&mut self, _: &ChatUsage) {}
    fn on_finish(&mut self, _: usize, _: Option<String>) {}
}

fn model_request(model: String, config: &LiveConfig, row: &Selection<'_>) -> LlmRequest {
    let mut system = "This is an isolated Skill Author test. Answer the prompt with text only. Tools, browsing, workspace files, and command execution are unavailable. Do not claim to have used them.".to_owned();
    if let Some(instructions) = &row.instructions {
        system.push_str("\n\nSelected skill instructions:\n");
        system.push_str(instructions);
    }
    let mut request = LlmRequest::new(
        model,
        vec![
            ChatMessage::new("system".into(), system),
            ChatMessage::new("user".into(), row.case.prompt.clone()),
        ],
    );
    request.params.n = Some(1);
    request.params.max_tokens = config.max_output_tokens;
    request.output_token_room = Some(config.max_output_tokens);
    request
}

async fn live(
    app: AppState,
    config: LiveConfig,
    snapshots: &Snapshots,
    cases: &[FixtureCase],
) -> Result<EvaluationReport, String> {
    // Use existing published configuration, without starting model discovery or a
    // background refresh as a side effect of evaluation.
    let caps = app
        .gcx
        .published_chat_caps
        .load_full()
        .map(|published| published.caps.clone());
    let caps = match caps {
        Some(caps) => caps,
        None => app
            .gcx
            .caps_state
            .read()
            .await
            .caps
            .clone()
            .ok_or("Configured model capabilities are unavailable")?,
    };
    let model = caps
        .chat_models
        .get(&config.model)
        .filter(|model| model.base.enabled)
        .ok_or("The selected model is not configured or enabled")?;
    // This adapter's ChatGPT backend omits max_output_tokens; do not send
    // a live evaluation over a transport that cannot apply the chosen limit.
    if model.base.wire_format == WireFormat::OpenaiResponses
        && model.base.endpoint.contains("chatgpt.com/backend-api")
    {
        return Err("The selected model transport does not support a reply token limit; choose another model".into());
    }
    if model.base.credential.is_some()
        || model
            .base
            .extra_headers
            .contains_key(refact_core::claude_backend::CLAUDE_TRANSPORT_HEADER)
    {
        return Err("Live evaluation requires a direct model transport without command credentials or managed Claude transport".into());
    }
    let mut observations = Vec::new();
    for row in selections(snapshots, cases).map_err(|err| err.message)? {
        let abort = tokio_util::sync::CancellationToken::new();
        let _cancel_on_drop = abort.clone().drop_guard();
        let budget = RecoveryBudget::new(RecoveryPolicy {
            mode: RecoveryMode::Off,
            max_retries: 0,
            delay_ms: 0,
            total_timeout_ms: MAX_CALL_TIME.as_millis() as u64,
        });
        budget.start_recovery();
        let params = StreamRunParams {
            llm_request: model_request(model.base.id.clone(), &config, &row),
            model_rec: model.base.clone(),
            chat_id: None,
            allow_websocket: false,
            abort_flag: None,
            abort_token: Some(abort),
            supports_tools: false,
            supports_reasoning: false,
            reasoning_type: None,
            supports_temperature: false,
            recovery_budget: Some(Arc::new(budget)),
            goal_run: None,
        };
        let started = Instant::now();
        let outcome = tokio::time::timeout(
            MAX_CALL_TIME,
            run_llm_stream(app.clone(), params, &mut TextOnly),
        )
        .await
        .map_err(|_| "Model reply timed out")?
        .map_err(|_| "The configured model could not complete the evaluation reply")?;
        let LlmStreamOutcome::Choices(choices) = outcome else {
            return Err("No model reply".into());
        };
        let choice = choices.first().ok_or("No model reply")?;
        if !choice.tool_calls_raw.is_empty() || !choice.server_content_blocks.is_empty() {
            return Err(
                "Model returned a tool request or server action in a text-only evaluation".into(),
            );
        }
        let metrics = Metrics {
            latency_ms: u32::try_from(started.elapsed().as_millis()).ok(),
            input_tokens: choice
                .usage
                .as_ref()
                .and_then(|u| u32::try_from(u.prompt_tokens).ok()),
            output_tokens: choice
                .usage
                .as_ref()
                .and_then(|u| u32::try_from(u.completion_tokens).ok()),
        };
        observations.push(row.observation(Some(&choice.content), Some(metrics)));
    }
    fixture_eval::report_from_observations(snapshots.input(cases), &observations)
        .map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    async fn offline(app: &AppState, name: &str, body: Value) -> Value {
        let response = evaluate_skill(
            State(app.clone()),
            Path(name.into()),
            serde_json::to_vec(&body).unwrap().into(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = hyper::body::to_bytes(response.into_body()).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn skill_author_offline_compares_unsaved_draft_against_independent_snapshots() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let name = "skill-author-test-pack";
        let dir = app.paths.config_dir.join("skills").join(name);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let file = dir.join("SKILL.md");
        let installed =
            format!("---\nname: {name}\ndescription: write fiction\n---\nInstalled instructions");
        let draft =
            format!("---\nname: {name}\ndescription: review rust code\n---\nDraft instructions");
        tokio::fs::write(&file, &installed).await.unwrap();
        let sessions = app.chat.sessions.read().await.len();

        let report = offline(&app, name, json!({
            "draft": { "kind": "raw", "content": draft },
            "cases": [
                { "id": "rust", "prompt": "review rust code", "should_trigger": true, "output_contains": "Result" },
                { "id": "prose", "prompt": "write fiction", "should_trigger": false }
            ],
            "include_baseline": true
        })).await;
        let variants = report["report"]["variants"].as_array().unwrap();
        assert_eq!(
            variants
                .iter()
                .map(|v| v["variant"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["draft", "installed", "baseline"]
        );
        assert_eq!(variants[0]["passed"], 2);
        assert_eq!(variants[1]["passed"], 0);
        assert_eq!(variants[2]["passed"], 1);
        assert_eq!(variants[0]["cases"][0]["triggered"], true);
        assert_eq!(variants[1]["cases"][1]["triggered"], true);
        assert_eq!(variants[2]["cases"][0]["triggered"], false);
        assert!(variants[0]["cases"][0].get("output_passed").is_none());
        assert!(variants[0].get("metrics").is_none());
        assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), installed);
        assert_eq!(app.chat.sessions.read().await.len(), sessions);
    }

    #[tokio::test]
    async fn skill_author_shipped_workflow_fixtures_use_the_existing_startup_selector() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        for (mode, other) in [("review", "task_planner"), ("task_planner", "review")] {
            let id = builtin::startup_skill_id(mode).unwrap();
            let report = offline(&app, id, json!({
                "draft": { "kind": "shipped" }, "include_baseline": true,
                "cases": [
                    { "id": "startup", "prompt": "unrelated to skill description", "should_trigger": true, "workflow_mode": mode },
                    { "id": "other-mode", "prompt": "unrelated to skill description", "should_trigger": false, "workflow_mode": other }
                ]
            })).await;
            let variants = &report["report"]["variants"];
            assert_eq!(variants[0]["passed"], 2);
            assert_eq!(variants[0]["cases"][0]["triggered"], true);
            assert_eq!(variants[1]["cases"], variants[0]["cases"]);
            assert_eq!(variants[2]["cases"][0]["triggered"], false);
        }
    }

    #[test]
    fn skill_author_live_request_is_text_only_and_asserts_literal_output() {
        let case = FixtureCase {
            id: "test".into(),
            prompt: "Hello".into(),
            should_trigger: true,
            output_contains: Some("<plain>".into()),
            workflow_mode: None,
        };
        let config = LiveConfig {
            model: "configured".into(),
            max_output_tokens: 64,
        };
        let row = Selection {
            variant: Variant::Draft,
            case: &case,
            instructions: Some("Draft body".into()),
        };
        let request = model_request(config.model.clone(), &config, &row);
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.params.max_tokens, 64);
        assert_eq!(request.output_token_room, Some(64));
        assert!(request.tools.is_none());
        assert!(request.previous_response_id.is_none());
        assert!(request.extra_body.is_none());
        assert!(!request.native_web_search_enabled);
        let recorded = row.observation(
            Some("reply <plain>"),
            Some(Metrics {
                latency_ms: Some(5),
                ..Metrics::default()
            }),
        );
        assert_eq!(recorded.observation.output_passed, Some(true));
        assert_eq!(recorded.observation.metrics.unwrap().latency_ms, Some(5));
    }
}
