//! Python recovery is an adapter, not a second chat state machine. Only the native chat
//! lifecycle can prove delivery or authorize a replay. These calls never prepare or send a turn.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use futures::future::BoxFuture;
use refact_chat_api::{
    PythonRecoveryConfigIssue as Issue, PythonRecoveryPublications,
    PythonRecoveryRefreshState as Refresh,
};
use serde_json::{json, Value};

use super::{
    EngineClass, EngineCtx, EngineError, EngineFn, EngineOutput, Handler, Plan, Preview, PreviewFn,
};
use crate::global_context::GlobalContext;
use crate::yaml_configs::mode_scope::ModeScope;

const NOT_BOUND: &str = "not_available_until_native_recovery_binding";
const OBSERVE: &str = "In a later call, run await engine(\"recovery.observe\", publication_receipt=receipt[\"data\"][\"publication_receipt\"]).";
const NEVER_REPLAY: &str = "Do not retry, regenerate, or rebind existing work unless native recovery explicitly confirms known-unsent delivery for that action.";

type ResultFuture<'a> = BoxFuture<'a, Result<EngineOutput, EngineError>>;

pub(super) fn functions() -> Vec<EngineFn> {
    let no_args = || json!({"type":"object","additionalProperties":false});
    vec![
        spec("recovery.status", "Inspect this chat's committed scope, mode, catalog, provider and privacy publication identifiers, degradation, and safe next actions. Never loads configuration or sends a request.", no_args, status, None),
        spec("recovery.validate", "Validate this chat's effective on-disk customization, provider and privacy inputs without applying them, contacting a provider, or returning secrets.", no_args, validate_config, None),
        spec("recovery.refresh", "Request a person-approved background modes and provider refresh. Returns a capabilities publication token immediately; does not wait or resend.", no_args, refresh, Some(refresh_preview)),
        spec("recovery.observe", "Read the current outcome of a capabilities publication token for this chat, and its current publication status. Does not wait.", || json!({"type":"object","additionalProperties":false,"required":["publication_receipt"],"properties":{"publication_receipt":{"type":"string","minLength":1,"maxLength":220}}}), observe, None),
        spec("recovery.retry", "Request native revision-bound retry only for known-unsent delivery. Unavailable until the native recovery binding is integrated.", no_args, unsupported, Some(unavailable_preview)),
        spec("recovery.rebind", "Request an explicit native atomic project and provider rebind of known-unsent work. Unavailable until the native recovery binding is integrated.", || json!({"type":"object","additionalProperties":false,"required":["project_root","provider"],"properties":{"project_root":{"type":"string","minLength":1},"provider":{"type":"string","minLength":1}}}), unsupported, Some(unavailable_preview)),
    ]
}

fn spec(
    name: &'static str,
    summary: &'static str,
    input: fn() -> Value,
    handler: Handler,
    preview: Option<PreviewFn>,
) -> EngineFn {
    EngineFn {
        name,
        summary,
        input,
        handler,
        preview,
        timeout: None,
        class: if preview.is_some() {
            EngineClass::Change
        } else {
            EngineClass::RedactedRead
        },
        output: || {
            Some(json!({"type":"object","properties":{
                "chat_id":{"type":"string"},"publications":{"type":"object"},"degradation_code":{"type":["string","null"]},
                "delivery_state":{"enum":["no_work","known_unsent","possibly_delivered","delivered"]},
                "safe_actions":{"type":"array","items":{"type":"string"}},
                "publication_receipt":{"type":"string"},"state":{"type":"string"},"valid":{"type":"boolean"},
                "issues":{"type":"array","items":{"type":"string"}},
                "recovery_instructions":{"type":"array","items":{"type":"string"}}
            }}))
        },
    }
}

struct Inspection {
    publications: PythonRecoveryPublications,
    worker: bool,
    native: crate::chat::notifications::ChatRecoveryStatus,
    mode_missing: bool,
}

async fn inspect(ctx: &EngineCtx) -> Result<Inspection, EngineError> {
    let session = super::chat::this_session(ctx).await?;
    let s = session.try_lock().map_err(|_| {
        EngineError::Failed(
            "Chat is busy. Call await engine(\"recovery.status\") again later.".into(),
        )
    })?;
    let thread = s.effective_thread();
    let catalog = s.tool_catalog.clone();
    let scope = s
        .thread
        .worktree
        .as_ref()
        .map(|w| ModeScope::Project(w.source_workspace_root.clone()))
        .or_else(|| s.work_project_root.clone().map(ModeScope::Project))
        .or_else(|| s.admission_scope.clone());
    let worker =
        thread.task_meta.is_some() || thread.parent_id.is_some() || thread.link_type.is_some();
    let native = s.recovery_status(&ctx.app.gcx);
    drop(s);

    let gcx = &ctx.app.gcx;
    let root = scope.as_ref().and_then(ModeScope::root).map(PathBuf::from);
    let modes = scope
        .as_ref()
        .and_then(|scope| crate::yaml_configs::mode_scope::captured_fresh_modes(gcx, scope))
        .or_else(|| {
            scope
                .as_ref()
                .and_then(|_| gcx.client_state_refresh.committed_chat_modes(root.as_ref()))
        });
    let mode_publication = modes.as_ref().map(|m| m.policy_id).or_else(|| {
        scope
            .as_ref()
            .and_then(|s| gcx.committed_registries.publication(s))
    });
    let mode_missing = modes.as_ref().is_some_and(|m| {
        !m.registry.modes.contains_key(&thread.mode)
            && crate::yaml_configs::customization_registry::map_legacy_mode_to_id(&thread.mode)
                == thread.mode
    });
    let model = thread.model;
    // A global publication is not a promise about a different project's defaults.
    // A named model may still use its exact published provider record. Never substitute a default.
    let (provider, provider_publication) = gcx
        .published_chat_caps
        .load_full()
        .and_then(|caps| {
            let record = caps.caps.chat_models.get(&model)?;
            let name = record.selected_provider.clone()?;
            let rev = caps.provider_revisions.get(&name).copied();
            Some((Some(name), rev))
        })
        .unwrap_or_default();
    Ok(Inspection {
        publications: PythonRecoveryPublications {
            project_root: root,
            scope_bound: scope.is_some(),
            mode: thread.mode,
            mode_publication,
            catalog_available: catalog.is_some(),
            catalog_registry_publication: gcx
                .tool_catalog_generations
                .registry_publication
                .load(Ordering::Acquire),
            model,
            provider,
            provider_publication,
            privacy_publication: gcx.privacy_commit.current(),
        },
        worker,
        native,
        mode_missing,
    })
}

fn status_data(ctx: &EngineCtx, i: Inspection) -> Value {
    let p = &i.publications;
    let (code, instruction) = if p.privacy_publication.is_none() {
        (Some("privacy_restricted"), "Ask a privacy administrator to correct the existing rules without broadening access; then wait for the native policy publication.")
    } else if !p.scope_bound {
        (Some("scope_unavailable"), "This chat has no committed scope. Use normal chat admission; do not select a different project's scope as a fallback.")
    } else if i.mode_missing || p.mode_publication.is_none() {
        (Some("mode_unavailable"), "Run await engine(\"recovery.validate\"); repair the existing mode using its authorized settings editor, then schedule recovery.refresh.")
    } else if p.provider.is_none() {
        (Some("provider_unavailable"), "Run await engine(\"recovery.validate\"); ask the operator to restore the named model's existing provider in Provider Settings, then schedule recovery.refresh.")
    } else if !p.catalog_available {
        (Some("catalog_unavailable"), "No tool catalog is attached to this session. Native chat preparation attaches it; do not substitute another scope's catalog.")
    } else {
        (
            None,
            "The selected publications are observable. This is not a dispatch or retry permit.",
        )
    };
    let mut safe_actions = vec!["recovery.status", "recovery.validate", "recovery.observe"];
    if !i.worker {
        safe_actions.push("recovery.refresh");
        if p.provider.is_some() {
            safe_actions.push("providers.set");
        }
    }
    let native_code = i
        .native
        .code
        .and_then(|code| serde_json::to_value(code).ok());
    let delivery_state = serde_json::to_value(i.native.delivery_state)
        .unwrap_or_else(|_| json!("possibly_delivered"));
    json!({"chat_id":ctx.chat_id,"publications":p,
        "degradation_code":native_code.or_else(|| code.map(|code| json!(code))),
        "delivery_state":delivery_state,
        "delivery_evidence":"native_revision_bound_status",
        "native_recovery_status":i.native,
        "safe_actions":safe_actions,"recovery_instructions":[instruction, NEVER_REPLAY]})
}

fn status<'a>(ctx: &'a EngineCtx, _: &'a Value) -> ResultFuture<'a> {
    Box::pin(async move {
        Ok(EngineOutput::new(
            status_data(ctx, inspect(ctx).await?),
            "Committed recovery status; no action taken.",
        ))
    })
}

/// Parse with the same reconciler as native provider publication, but in a scratch registry.
/// Errors are deliberately classified rather than printed: a parser can quote raw YAML secrets.
fn provider_issues(root: &std::path::Path) -> Vec<Issue> {
    let mut files =
        match crate::files_in_workspace::read_config_yaml_dir(root, "providers.d", |name| {
            name == "defaults.yaml"
                || std::path::Path::new(name)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|id| {
                        refact_providers::identity::validate_provider_instance_id(id).is_ok()
                    })
        }) {
            Ok(files) => files,
            Err(_) => return vec![Issue::ProviderFilesUnreadable],
        };
    let mut issues = Vec::new();
    if files
        .remove("defaults.yaml")
        .transpose()
        .ok()
        .and_then(|text| {
            refact_core::provider_types::ProviderDefaults::from_yaml_read_only(text.as_deref()).ok()
        })
        .is_none()
    {
        issues.push(Issue::ProviderDefaultsInvalidOrUnreadable);
    }
    for (name, file) in files {
        let mut scratch = refact_providers::ProviderRegistry::new();
        let candidate = refact_providers::local_provider_config([(name, file)].into(), &[]);
        if scratch.reconcile_disk(candidate, scratch.revision(), &Default::default()) != Some(true)
        {
            issues.push(Issue::ProviderInvalidOrUnreadable);
            break;
        }
    }
    issues
}

fn validate_config<'a>(ctx: &'a EngineCtx, _: &'a Value) -> ResultFuture<'a> {
    Box::pin(async move {
        let i = inspect(ctx).await?;
        let gcx = &ctx.app.gcx;
        let root = gcx.config_dir.clone();
        let mut issues = tokio::task::spawn_blocking(move || provider_issues(&root)).await
            .map_err(|_| EngineError::Failed("Provider validation could not complete. Call await engine(\"recovery.validate\") again later.".into()))?;
        let registry = crate::yaml_configs::customization_registry::load_merged_registry(
            &gcx.config_dir,
            i.publications.project_root.as_deref(),
        )
        .await;
        if !registry.errors.is_empty() {
            issues.push(Issue::CustomizationInvalidOrUnreadable);
        }
        let project_privacy = i
            .publications
            .project_root
            .as_ref()
            .map(|root| root.join(".refact/privacy.yaml"));
        let global_privacy = if gcx.cmdline.privacy_yaml.is_empty() {
            gcx.config_dir.join("privacy.yaml")
        } else {
            PathBuf::from(&gcx.cmdline.privacy_yaml)
        };
        if !privacy_input_valid(global_privacy).await
            || match project_privacy {
                Some(path) => !privacy_input_valid(path).await,
                None => false,
            }
        {
            issues.push(Issue::PrivacyInvalidOrUnavailable);
        }
        let valid = issues.is_empty();
        let instructions = if valid {
            vec!["Before sending a new turn, use await engine(\"recovery.refresh\") if configuration was repaired, then observe its publication." ]
        } else {
            vec!["Provider issue: correct the existing file in providers.d or use the authorized Provider Settings editor. Never enter credentials in a Python script.",
                "Customization issue: correct the applicable .refact/modes or customization inputs in the authorized editor. Privacy issue: ask the privacy administrator to correct privacy.yaml without broadening access.",
                "Run await engine(\"recovery.validate\") again before requesting refresh."]
        };
        Ok(EngineOutput::new(
            json!({"chat_id":ctx.chat_id,"valid":valid,"issues":issues,"recovery_instructions":instructions}),
            if valid {
                "Configuration inputs passed local parsing; no publication or dispatch was attempted."
            } else {
                "Invalid configuration inputs; no changes were made."
            },
        ))
    })
}

async fn privacy_input_valid(path: PathBuf) -> bool {
    match tokio::fs::read_to_string(path).await {
        Ok(raw) => refact_privacy::parse_policy_yaml(&raw).is_ok(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

async fn refresh_scope(ctx: &EngineCtx) -> Result<Inspection, EngineError> {
    let i = inspect(ctx).await?;
    if i.worker || !i.publications.scope_bound {
        return Err(EngineError::Permission("Recovery refresh requires a bound root chat. No task worker or other chat is authorized.".into()));
    }
    Ok(i)
}

fn refresh_preview<'a>(
    ctx: &'a EngineCtx,
    _: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async move {
        let i = refresh_scope(ctx).await?;
        Ok(Preview {
            title: "schedule background configuration refresh".into(),
            scope: Some("local engine modes and provider capabilities".into()),
            items: vec![super::mask::item("refresh", None, Some(json!("background configuration publication")))],
            class: EngineClass::Risky,
            warning: Some("Provider discovery can contact configured endpoints; this does not send any chat or retry a turn.".into()),
            plan: Plan::new(json!(i.publications), ()),
        })
    })
}

fn token(ctx: &EngineCtx, generation: u64) -> String {
    // Bind status-only tokens to this engine instance and chat. This is not an authorization token.
    let binding = super::digest(
        &serde_json::to_vec(&(&ctx.app.gcx.event_bus_instance_id, &ctx.chat_id))
            .expect("string tuple"),
    );
    format!("{binding}:{generation}")
}

fn refresh<'a>(ctx: &'a EngineCtx, _: &'a Value) -> ResultFuture<'a> {
    Box::pin(async move {
        let i = refresh_scope(ctx).await?;
        ctx.take_plan::<()>("recovery.refresh", &json!(i.publications))?;
        let refresh = &ctx.app.gcx.client_state_refresh;
        // Signal existing loops only. In particular do not invoke refresh_caps_if_needed here.
        refresh.provider_files_changed();
        refresh.modes_changed();
        refresh.caps_changed();
        let generation = refresh.caps_generation();
        Ok(EngineOutput::new(
            json!({"chat_id":ctx.chat_id,"state":Refresh::Queued,"publication_receipt":token(ctx, generation),
            "recovery_instructions":[OBSERVE, NEVER_REPLAY]}),
            "Background refresh requested; no refresh result was awaited.",
        ))
    })
}

fn refresh_state(gcx: &GlobalContext, generation: u64) -> Refresh {
    let current = gcx.client_state_refresh.caps_generation();
    if current != generation {
        return Refresh::Superseded;
    }
    let Ok(state) = gcx.caps_state.try_read() else {
        return Refresh::Pending;
    };
    let Ok(probe) = gcx.caps_config_probe.try_lock() else {
        return Refresh::Pending;
    };
    let observed = probe.as_ref().is_some_and(|p| p.generation == generation);
    if gcx.client_state_refresh.caps_generation() != generation {
        Refresh::Superseded
    } else if !observed {
        Refresh::Pending
    } else if !state.last_error.is_empty() {
        Refresh::Failed
    } else if state.caps.is_some() {
        Refresh::Published
    } else {
        Refresh::Pending
    }
}

fn observe<'a>(ctx: &'a EngineCtx, args: &'a Value) -> ResultFuture<'a> {
    Box::pin(async move {
        let supplied = args["publication_receipt"].as_str().unwrap_or_default();
        let generation = supplied
            .split_once(':')
            .and_then(|(_, g)| g.parse::<u64>().ok())
            .filter(|n| token(ctx, *n) == supplied)
            .ok_or_else(|| {
                EngineError::Type("Use this chat's recovery.refresh publication_receipt.".into())
            })?;
        let state = refresh_state(&ctx.app.gcx, generation);
        let instructions = match state {
            Refresh::Published => "Capabilities published. Check degradation and the separate modes and privacy publications with await engine(\"recovery.status\") before sending a new turn.",
            Refresh::Superseded => "A newer configuration generation replaced this request. Check await engine(\"recovery.status\"); if it is still degraded, validate and request a fresh token.",
            Refresh::Failed => "Capabilities could not be published. Call await engine(\"recovery.validate\"); correct the configuration or authentication using Provider Settings, then request a fresh token.",
            _ => OBSERVE,
        };
        let mut data = status_data(ctx, inspect(ctx).await?);
        data["state"] = json!(state);
        data["recovery_instructions"] = json!([instructions, NEVER_REPLAY]);
        Ok(EngineOutput::new(
            data,
            "Capabilities publication observed without waiting.",
        ))
    })
}

fn unavailable() -> (Value, &'static str) {
    (
        json!({"state":NOT_BOUND,"recovery_instructions":["No retry or rebind was attempted. Inspect the existing chat in the native recovery UI; after configuration is restored, send a new message only if you intend a new turn.", NEVER_REPLAY]}),
        "This deployment has no native delivery-proof binding for this recovery action.",
    )
}

// Intentionally no authority fallback. Integration must recheck a native revision/checkpoint
// under the session lock and use the native queue, not infer delivery from notices or history.
fn unavailable_preview<'a>(
    _: &'a EngineCtx,
    _: &'a Value,
) -> BoxFuture<'a, Result<Preview, EngineError>> {
    Box::pin(async {
        let (data, text) = unavailable();
        Ok(Preview {
            title: "leave delivery unchanged".into(),
            items: vec![],
            scope: None,
            class: EngineClass::Change,
            warning: None,
            plan: Plan::already_done(data, text),
        })
    })
}

fn unsupported<'a>(_: &'a EngineCtx, _: &'a Value) -> ResultFuture<'a> {
    Box::pin(async {
        let (data, text) = unavailable();
        Ok(EngineOutput::new(data, text))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_validation_detects_invalid_defaults_and_provider_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("providers.d");
        std::fs::create_dir(&dir).unwrap();
        let raw = "chat_model: [synthetic_secret\n";
        std::fs::write(dir.join("defaults.yaml"), raw).unwrap();
        std::fs::write(dir.join("custom.yaml"), "api_key: [bad\n").unwrap();
        assert_eq!(
            provider_issues(tmp.path()),
            vec![
                Issue::ProviderDefaultsInvalidOrUnreadable,
                Issue::ProviderInvalidOrUnreadable
            ]
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("defaults.yaml")).unwrap(),
            raw
        );
        std::fs::remove_file(dir.join("custom.yaml")).unwrap();
        std::fs::write(dir.join("defaults.yaml"), "{}\n").unwrap();
        assert!(provider_issues(tmp.path()).is_empty());
    }

    #[test]
    fn publication_receipt_survives_secret_scrubbing_and_delivery_fails_closed() {
        let mut data = json!({"publication_receipt":"test-fixture:17", "api_key":"sensitive"});
        super::super::mask::scrub(&mut data);
        assert_eq!(data["publication_receipt"], "test-fixture:17");
        assert_eq!(data["api_key"], "***");
        let (data, _) = unavailable();
        assert_eq!(data["state"], NOT_BOUND);
        assert!(data["recovery_instructions"][0]
            .as_str()
            .unwrap()
            .starts_with("No retry or rebind was attempted."));
    }
}
