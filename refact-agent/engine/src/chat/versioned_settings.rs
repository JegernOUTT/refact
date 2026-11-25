use std::collections::HashMap;

use refact_chat_api::versioned_settings::{SettingsIncarnation, SettingsMutationId, SettingsRevision};
use refact_chat_api::ThreadParams;
use serde_json::{Map, Number, Value};

use super::queue::apply_setparams_patch;

const MUTATION_CAPACITY: usize = 256;
const MAX_REASONING_EFFORT_BYTES: usize = 64;
const MAX_MODEL_BYTES: usize = 256;
const MAX_MODE_BYTES: usize = 128;
const MAX_TOOL_USE_BYTES: usize = 64;

pub(crate) const ORDINARY_FIELDS: &[&str] = &[
    "model",
    "mode",
    "tool_use",
    "parallel_tool_calls",
    "context_tokens_cap",
    "auto_compression_cap",
    "include_project_info",
    "auto_enrichment_enabled",
    "code_mode_enabled",
    "auto_compact_enabled",
    "boost_reasoning",
    "reasoning_effort",
    "thinking_budget",
    "temperature",
    "frequency_penalty",
    "max_tokens",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatchError {
    EmptyOrNotObject,
    DisallowedField,
    InvalidValue,
}

/// The exact allowlisted *delta*, not a diff against the current thread. In
/// particular, an omitted field and an explicit reset have different identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OrdinaryPatch(Map<String, Value>);

impl OrdinaryPatch {
    pub(crate) fn normalize(patch: &Value) -> Result<Self, PatchError> {
        let patch = patch
            .as_object()
            .filter(|obj| !obj.is_empty())
            .ok_or(PatchError::EmptyOrNotObject)?;
        if patch
            .keys()
            .any(|key| !ORDINARY_FIELDS.contains(&key.as_str()))
        {
            return Err(PatchError::DisallowedField);
        }
        let mut normalized = Map::new();
        for (key, raw) in patch {
            let value = match key.as_str() {
                "model" => bounded_string(raw, MAX_MODEL_BYTES)?,
                "mode" => {
                    let Value::String(mode) = bounded_string(raw, MAX_MODE_BYTES)? else {
                        unreachable!()
                    };
                    Value::String(
                        crate::yaml_configs::customization_registry::map_legacy_mode_to_id(&mode)
                            .to_string(),
                    )
                }
                "tool_use" => bounded_string(raw, MAX_TOOL_USE_BYTES)?,
                "boost_reasoning"
                | "parallel_tool_calls"
                | "auto_enrichment_enabled"
                | "code_mode_enabled"
                | "auto_compact_enabled" => {
                    if !(raw.is_null() || raw.is_boolean()) {
                        return Err(PatchError::InvalidValue);
                    }
                    raw.clone()
                }
                "include_project_info" => {
                    if !raw.is_boolean() {
                        return Err(PatchError::InvalidValue);
                    }
                    raw.clone()
                }
                "reasoning_effort" if raw.is_null() => Value::Null,
                "reasoning_effort" => match raw.as_str() {
                    Some("") => Value::Null,
                    Some(effort) if effort.len() <= MAX_REASONING_EFFORT_BYTES => raw.clone(),
                    _ => return Err(PatchError::InvalidValue),
                },
                "thinking_budget"
                | "max_tokens"
                | "context_tokens_cap"
                | "auto_compression_cap"
                    if raw.is_null() =>
                {
                    Value::Null
                }
                "thinking_budget" | "context_tokens_cap" | "auto_compression_cap" => {
                    let value = raw
                        .as_u64()
                        .filter(|n| usize::try_from(*n).is_ok())
                        .ok_or(PatchError::InvalidValue)?;
                    Value::from(value)
                }
                "max_tokens" => {
                    Value::from(raw.as_u64().ok_or(PatchError::InvalidValue)?.min(1_000_000))
                }
                "temperature" | "frequency_penalty" if raw.is_null() => Value::Null,
                "temperature" => bounded_float(raw, 0.0)?,
                "frequency_penalty" => bounded_float(raw, -2.0)?,
                _ => return Err(PatchError::DisallowedField),
            };
            normalized.insert(key.clone(), value);
        }
        Ok(Self(normalized))
    }

    /// Publish these canonical fields, rather than echoing the raw request.
    pub(crate) fn as_json(&self) -> Value {
        Value::Object(self.0.clone())
    }

    pub(crate) fn model(&self) -> Option<&str> {
        self.0.get("model").and_then(Value::as_str)
    }

    pub(crate) fn mode(&self) -> Option<&str> {
        self.0.get("mode").and_then(Value::as_str)
    }

    pub(crate) fn include_project_info(&self) -> Option<bool> {
        self.0.get("include_project_info").and_then(Value::as_bool)
    }

    pub(crate) fn sets_compression_cap(&self) -> bool {
        self.0.contains_key("auto_compression_cap")
    }
}

pub(crate) fn ordinary_fields_in(patch: &Value) -> Vec<String> {
    patch
        .as_object()
        .map(|fields| {
            fields
                .keys()
                .filter(|key| ORDINARY_FIELDS.contains(&key.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn bounded_string(raw: &Value, max_bytes: usize) -> Result<Value, PatchError> {
    match raw.as_str() {
        Some(value) if !value.trim().is_empty() && value.len() <= max_bytes => {
            Ok(Value::String(value.to_owned()))
        }
        _ => Err(PatchError::InvalidValue),
    }
}

fn bounded_float(raw: &Value, min: f32) -> Result<Value, PatchError> {
    let raw = raw.as_f64().ok_or(PatchError::InvalidValue)?;
    let value = (raw as f32).clamp(min, 2.0);
    let value = if value == 0.0 { 0.0 } else { f64::from(value) };
    Number::from_f64(value)
        .map(Value::Number)
        .ok_or(PatchError::InvalidValue)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingsMutation {
    id: SettingsMutationId,
    base: SettingsRevision,
    patch: OrdinaryPatch,
}

impl SettingsMutation {
    pub(crate) fn new(
        id: SettingsMutationId,
        base: SettingsRevision,
        patch: OrdinaryPatch,
    ) -> Self {
        Self {
            id,
            base,
            patch,
        }
    }

    pub(crate) fn patch(&self) -> &OrdinaryPatch {
        &self.patch
    }

    pub(crate) fn id(&self) -> SettingsMutationId {
        self.id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsConflict {
    WrongIncarnation,
    StaleRevision,
    MutationIdMismatch,
    MutationCapacity,
    RevisionExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MutationStatus {
    Applied { changed: bool },
    Replayed,
}

/// This reports a live settings result, not a prompt queue or save receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MutationOutcome {
    pub(crate) mutation_id: SettingsMutationId,
    pub(crate) status: MutationStatus,
    pub(crate) result_revision: SettingsRevision,
    /// May differ from `result_revision` on an exact standalone replay.
    pub(crate) current_revision: SettingsRevision,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum SendSettings<'a> {
    Revision(SettingsRevision),
    Pending(&'a SettingsMutation),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) struct SendAdmission {
    pub(crate) revision: SettingsRevision,
    pub(crate) mutation: Option<MutationOutcome>,
}

struct Receipt {
    mutation: SettingsMutation,
    result: Result<SettingsRevision, SettingsConflict>,
}

/// One per authoritative live session; keep under the same lock as `thread`.
/// Never bind an incarnation to two sessions. Replace on reopen/fork/reload.
pub(crate) struct SettingsCas {
    current: SettingsRevision,
    receipts: HashMap<SettingsMutationId, Receipt>,
}

impl SettingsCas {
    pub(crate) fn new(incarnation: SettingsIncarnation) -> Self {
        Self {
            current: SettingsRevision::initial(incarnation),
            receipts: HashMap::new(),
        }
    }

    pub(crate) fn current(&self) -> SettingsRevision {
        self.current
    }

    /// Call under the lock for an actual Send-relevant legacy/internal change,
    /// before publishing it. Never infer revision from settings value equality.
    pub(crate) fn advance(&mut self) -> Result<SettingsRevision, SettingsConflict> {
        self.current = self.next()?;
        Ok(self.current)
    }

    pub(crate) fn check_revision(
        &self,
        revision: SettingsRevision,
    ) -> Result<(), SettingsConflict> {
        self.check_incarnation(revision)?;
        if revision != self.current {
            return Err(SettingsConflict::StaleRevision);
        }
        Ok(())
    }

    /// Call only after the ordinary-settings eligibility and authority checks.
    #[cfg(test)]
    pub(crate) fn apply_standalone(
        &mut self,
        thread: &mut ThreadParams,
        mutation: &SettingsMutation,
    ) -> Result<MutationOutcome, SettingsConflict> {
        self.apply_standalone_with(thread, mutation, apply_ordinary_patch)
    }

    pub(crate) fn apply_standalone_with(
        &mut self,
        thread: &mut ThreadParams,
        mutation: &SettingsMutation,
        apply: impl FnOnce(&mut ThreadParams, &OrdinaryPatch) -> bool,
    ) -> Result<MutationOutcome, SettingsConflict> {
        self.compare_and_apply(thread, mutation, false, apply)
    }

    /// Call only after every fallible Send preflight (scope, content, IDs, queue
    /// capacity, app context). On success enqueue with the returned revision
    /// before unlocking; there must be no fallible work between apply and queue.
    /// Prompt dedupe belongs to that queue, not this settings-only ledger.
    #[cfg(test)]
    pub(crate) fn admit_send(
        &mut self,
        thread: &mut ThreadParams,
        settings: SendSettings<'_>,
    ) -> Result<SendAdmission, SettingsConflict> {
        self.admit_send_with(thread, settings, apply_ordinary_patch)
    }

    pub(crate) fn admit_send_with(
        &mut self,
        thread: &mut ThreadParams,
        settings: SendSettings<'_>,
        apply: impl FnOnce(&mut ThreadParams, &OrdinaryPatch) -> bool,
    ) -> Result<SendAdmission, SettingsConflict> {
        let mutation = match settings {
            SendSettings::Revision(revision) => {
                self.check_revision(revision)?;
                None
            }
            SendSettings::Pending(mutation) => {
                Some(self.compare_and_apply(thread, mutation, true, apply)?)
            }
        };
        Ok(SendAdmission {
            revision: self.current,
            mutation,
        })
    }

    /// The exact checks `admit_send_with` performs, without mutating anything.
    pub(crate) fn check_send(&self, settings: SendSettings<'_>) -> Result<(), SettingsConflict> {
        match settings {
            SendSettings::Revision(revision) => self.check_revision(revision),
            SendSettings::Pending(mutation) => match self.receipts.get(&mutation.id) {
                _ if mutation.base.incarnation() != self.current.incarnation() => {
                    Err(SettingsConflict::WrongIncarnation)
                }
                Some(receipt) if receipt.mutation != *mutation => {
                    Err(SettingsConflict::MutationIdMismatch)
                }
                Some(receipt) => self.check_revision(receipt.result?),
                None => {
                    if self.receipts.len() >= MUTATION_CAPACITY {
                        return Err(SettingsConflict::MutationCapacity);
                    }
                    self.check_revision(mutation.base)?;
                    self.next().map(|_| ())
                }
            },
        }
    }

    /// Whether a new (not replayed) mutation could apply now. Replays never re-run effects.
    pub(crate) fn would_apply(
        &self,
        mutation: &SettingsMutation,
    ) -> Result<bool, SettingsConflict> {
        self.check_incarnation(mutation.base)?;
        match self.receipts.get(&mutation.id) {
            Some(receipt) if receipt.mutation != *mutation => {
                Err(SettingsConflict::MutationIdMismatch)
            }
            Some(receipt) => receipt.result.map(|_| false),
            None => self.check_revision(mutation.base).map(|()| true),
        }
    }

    fn check_incarnation(&self, revision: SettingsRevision) -> Result<(), SettingsConflict> {
        if revision.incarnation() != self.current.incarnation() {
            return Err(SettingsConflict::WrongIncarnation);
        }
        Ok(())
    }

    fn next(&self) -> Result<SettingsRevision, SettingsConflict> {
        self.current
            .checked_next()
            .ok_or(SettingsConflict::RevisionExhausted)
    }

    fn compare_and_apply(
        &mut self,
        thread: &mut ThreadParams,
        mutation: &SettingsMutation,
        require_current_result: bool,
        apply: impl FnOnce(&mut ThreadParams, &OrdinaryPatch) -> bool,
    ) -> Result<MutationOutcome, SettingsConflict> {
        self.check_incarnation(mutation.base)?;
        let (status, result_revision) = if let Some(receipt) = self.receipts.get(&mutation.id) {
            if receipt.mutation != *mutation {
                return Err(SettingsConflict::MutationIdMismatch);
            }
            let result = receipt.result?;
            if require_current_result {
                self.check_revision(result)?;
            }
            (MutationStatus::Replayed, result)
        } else {
            // Evicting would let forgotten IDs silently acquire a new base or
            // payload. Keep exact replay available at capacity; refuse new IDs.
            if self.receipts.len() >= MUTATION_CAPACITY {
                return Err(SettingsConflict::MutationCapacity);
            }
            // Check revision capacity before mutating the thread. No wrapping.
            let result = self
                .check_revision(mutation.base)
                .and_then(|()| self.next())
                .map(|next| {
                    let changed = apply(thread, &mutation.patch);
                    if changed {
                        self.current = next;
                    }
                    (
                        MutationStatus::Applied {
                            changed,
                        },
                        self.current,
                    )
                });
            self.receipts.insert(
                mutation.id,
                Receipt {
                    mutation: mutation.clone(),
                    result: result.map(|(_, revision)| revision),
                },
            );
            result?
        };
        Ok(MutationOutcome {
            mutation_id: mutation.id,
            status,
            result_revision,
            current_revision: self.current,
        })
    }
}

pub(crate) fn apply_ordinary_patch(thread: &mut ThreadParams, patch: &OrdinaryPatch) -> bool {
    apply_setparams_patch(thread, &patch.as_json()).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    fn ledger(id: u128) -> SettingsCas {
        SettingsCas::new(SettingsIncarnation::from_uuid(Uuid::from_u128(id)).unwrap())
    }

    fn mutation(id: u128, base: SettingsRevision, patch: Value) -> SettingsMutation {
        SettingsMutation::new(
            SettingsMutationId::try_from(Uuid::from_u128(id)).unwrap(),
            base,
            OrdinaryPatch::normalize(&patch).unwrap(),
        )
    }

    #[test]
    fn normalizes_the_audited_sampling_delta_and_preserves_presence() {
        let raw: Value = serde_json::from_str(
            r#"{
            "reasoning_effort":"", "boost_reasoning":false, "temperature":3,
            "thinking_budget":1000, "max_tokens":2000000, "frequency_penalty":-0.0
        }"#,
        )
        .unwrap();
        let equivalent: Value = serde_json::from_str(
            r#"{
            "frequency_penalty":0, "max_tokens":1000000, "thinking_budget":1000,
            "temperature":2.0, "boost_reasoning":false, "reasoning_effort":null
        }"#,
        )
        .unwrap();
        let patch = OrdinaryPatch::normalize(&raw).unwrap();
        assert_eq!(patch, OrdinaryPatch::normalize(&equivalent).unwrap());
        let mut expected = ThreadParams::default();
        let mut normalized = expected.clone();
        let (raw_changed, _) = apply_setparams_patch(&mut expected, &raw);
        let (normalized_changed, _) = apply_setparams_patch(&mut normalized, &patch.as_json());
        assert!(raw_changed && normalized_changed);
        assert_eq!(expected.temperature, normalized.temperature);
        assert_eq!(expected.frequency_penalty, normalized.frequency_penalty);
        assert_eq!(expected.reasoning_effort, normalized.reasoning_effort);
        assert_eq!(expected.boost_reasoning, normalized.boost_reasoning);
        assert_eq!(expected.thinking_budget, normalized.thinking_budget);
        assert_eq!(expected.max_tokens, normalized.max_tokens);

        assert_ne!(
            OrdinaryPatch::normalize(&json!({"temperature":0})),
            OrdinaryPatch::normalize(&json!({"temperature":0,"thinking_budget":null})),
        );
    }

    #[test]
    fn normalizes_every_ordinary_field_including_model_mode_and_tool_use() {
        let patch = OrdinaryPatch::normalize(&json!({
            "model": "provider/model", "mode": "AGENT", "tool_use": "explore",
            "parallel_tool_calls": null, "context_tokens_cap": 4096, "auto_compression_cap": null,
            "include_project_info": false, "auto_enrichment_enabled": true, "auto_compact_enabled": null,
        }))
        .unwrap();
        assert_eq!(patch.model(), Some("provider/model"));
        assert_eq!(patch.mode(), Some("agent"));
        assert!(patch.sets_compression_cap());
        let mut thread = ThreadParams::default();
        thread.previous_response_id = Some("resp".into());
        assert!(apply_ordinary_patch(&mut thread, &patch));
        assert_eq!(thread.model, "provider/model");
        assert_eq!(thread.mode, "agent");
        assert_eq!(thread.tool_use, "explore");
        assert_eq!(thread.context_tokens_cap, Some(4096));
        assert!(!thread.include_project_info);
        assert_eq!(thread.auto_enrichment_enabled, Some(true));
        assert_eq!(thread.previous_response_id, None);
        assert_eq!(
            ordinary_fields_in(
                &json!({"title": "x", "model": "m", "worktree_id": "w", "mode": "a"})
            ),
            vec!["model".to_string(), "mode".to_string()]
        );
        assert!(ordinary_fields_in(&json!({"title": "x", "task_meta": null})).is_empty());
    }

    #[test]
    fn would_apply_reports_new_replayed_and_conflicting_mutations_without_side_effects() {
        let mut cas = ledger(1);
        let mut thread = ThreadParams::default();
        let base = cas.current();
        let edit = mutation(1, base, json!({"model": "a"}));
        assert_eq!(cas.would_apply(&edit), Ok(true));
        assert_eq!(cas.current(), base);
        cas.apply_standalone(&mut thread, &edit).unwrap();
        assert_eq!(cas.would_apply(&edit), Ok(false));
        let rebound = mutation(1, cas.current(), json!({"model": "b"}));
        assert_eq!(
            cas.would_apply(&rebound),
            Err(SettingsConflict::MutationIdMismatch)
        );
        let stale = mutation(2, base, json!({"model": "b"}));
        assert_eq!(
            cas.would_apply(&stale),
            Err(SettingsConflict::StaleRevision)
        );
        assert_eq!(
            cas.would_apply(&mutation(3, ledger(2).current(), json!({"mode": "x"}))),
            Err(SettingsConflict::WrongIncarnation)
        );
        assert_eq!(thread.model, "a");
    }

    #[test]
    fn check_send_predicts_admit_send_exactly_without_side_effects() {
        let foreign = ledger(9).current();
        for (setup, settings) in [
            (0, "revision-current"),
            (0, "revision-stale"),
            (0, "pending-new"),
            (1, "pending-replay"),
            (1, "pending-rebound"),
            (0, "pending-foreign"),
            (2, "pending-stale-result"),
        ] {
            let mut cas = ledger(1);
            let mut thread = ThreadParams::default();
            let base = cas.current();
            let edit = mutation(1, base, json!({"temperature": 0.5}));
            if setup >= 1 {
                cas.apply_standalone(&mut thread, &edit).unwrap();
            }
            if setup == 2 {
                cas.advance().unwrap();
            }
            let rebound = mutation(1, cas.current(), json!({"temperature": 0.7}));
            let foreign_edit = mutation(2, foreign, json!({"temperature": 0.7}));
            let current = cas.current();
            let send = match settings {
                "revision-current" => SendSettings::Revision(current),
                "revision-stale" => SendSettings::Revision(foreign),
                "pending-new" | "pending-replay" | "pending-stale-result" => {
                    SendSettings::Pending(&edit)
                }
                "pending-rebound" => SendSettings::Pending(&rebound),
                _ => SendSettings::Pending(&foreign_edit),
            };
            let predicted = cas.check_send(send);
            assert_eq!(cas.current(), current, "{settings}");
            let actual = cas.admit_send(&mut thread, send).map(|_| ());
            assert_eq!(predicted, actual, "{settings}");
        }
    }

    #[test]
    fn rejects_entire_mixed_or_ill_typed_patch() {
        for key in [
            "worktree",
            "worktree_id",
            "task_meta",
            "buddy_meta",
            "parent_id",
            "link_type",
            "root_chat_id",
            "title",
            "auto_approve_editing_tools",
            "auto_approve_dangerous_commands",
            "autonomous_no_confirm",
            "recovery_policy",
            "future_field",
        ] {
            let mut mixed = json!({"temperature":0.5});
            mixed[key] = Value::Null;
            assert_eq!(
                OrdinaryPatch::normalize(&mixed),
                Err(PatchError::DisallowedField),
                "{key}"
            );
        }
        for patch in [
            json!({"temperature":"0.5"}),
            json!({"boost_reasoning":1}),
            json!({"frequency_penalty":{}}),
            json!({"max_tokens":4.0}),
            json!({"thinking_budget":-1}),
            json!({"reasoning_effort":false}),
            json!({"reasoning_effort":"é".repeat(MAX_REASONING_EFFORT_BYTES)}),
            json!({"model":""}),
            json!({"model":"  "}),
            json!({"model":null}),
            json!({"model":"m".repeat(MAX_MODEL_BYTES + 1)}),
            json!({"mode":7}),
            json!({"mode":""}),
            json!({"tool_use":null}),
            json!({"tool_use":true}),
            json!({"include_project_info":null}),
            json!({"parallel_tool_calls":"yes"}),
            json!({"context_tokens_cap":-1}),
            json!({"auto_compression_cap":1.5}),
            json!({"auto_enrichment_enabled":0}),
        ] {
            assert_eq!(
                OrdinaryPatch::normalize(&patch),
                Err(PatchError::InvalidValue),
                "{patch}"
            );
        }
        for patch in [json!({}), json!([]), Value::Null] {
            assert_eq!(
                OrdinaryPatch::normalize(&patch),
                Err(PatchError::EmptyOrNotObject)
            );
        }
    }

    #[test]
    fn both_arrival_orders_apply_one_mutation_and_admit_the_same_result_revision() {
        for standalone_first in [true, false] {
            let mut cas = ledger(1);
            let mut thread = ThreadParams::default();
            let base = cas.current();
            let edit = mutation(1, base, json!({"temperature":1}));
            let pending = mutation(1, base, json!({"temperature":1.0}));
            let (standalone, admission) = if standalone_first {
                let standalone = cas.apply_standalone(&mut thread, &edit).unwrap();
                let admission = cas
                    .admit_send(&mut thread, SendSettings::Pending(&pending))
                    .unwrap();
                assert_eq!(
                    standalone.status,
                    MutationStatus::Applied {
                        changed: true
                    }
                );
                assert_eq!(admission.mutation.unwrap().status, MutationStatus::Replayed);
                (standalone, admission)
            } else {
                let admission = cas
                    .admit_send(&mut thread, SendSettings::Pending(&pending))
                    .unwrap();
                let standalone = cas.apply_standalone(&mut thread, &edit).unwrap();
                assert_eq!(
                    admission.mutation.unwrap().status,
                    MutationStatus::Applied {
                        changed: true
                    }
                );
                assert_eq!(standalone.status, MutationStatus::Replayed);
                (standalone, admission)
            };
            assert_eq!(thread.temperature, Some(1.0));
            assert_eq!(cas.current(), base.checked_next().unwrap());
            assert_eq!(standalone.result_revision, cas.current());
            assert_eq!(standalone.current_revision, cas.current());
            assert_eq!(admission.revision, cas.current());
            assert_eq!(admission.mutation.unwrap().mutation_id, edit.id);
            assert_eq!(cas.receipts.len(), 1);
            assert_eq!(
                cas.admit_send(&mut thread, SendSettings::Revision(base)),
                Err(SettingsConflict::StaleRevision)
            );
            assert_eq!(
                cas.admit_send(&mut thread, SendSettings::Revision(admission.revision)),
                Ok(SendAdmission {
                    revision: admission.revision,
                    mutation: None
                })
            );
        }
    }

    #[test]
    fn receipt_replay_is_not_permission_to_send_after_a_b_a() {
        let mut cas = ledger(1);
        let mut thread = ThreadParams::default();
        let edit = mutation(1, cas.current(), json!({"temperature":0.5}));
        let original = cas.apply_standalone(&mut thread, &edit).unwrap();
        thread.temperature = Some(1.0);
        cas.advance().unwrap();
        let replay = cas.apply_standalone(&mut thread, &edit).unwrap();
        assert_eq!(replay.status, MutationStatus::Replayed);
        assert_eq!(replay.result_revision, original.result_revision);
        assert_eq!(replay.current_revision, cas.current());
        assert_eq!(thread.temperature, Some(1.0));
        thread.temperature = Some(0.5);
        cas.advance().unwrap();
        assert_eq!(
            cas.admit_send(
                &mut thread,
                SendSettings::Revision(original.result_revision)
            ),
            Err(SettingsConflict::StaleRevision)
        );
        assert_eq!(
            cas.admit_send(&mut thread, SendSettings::Pending(&edit)),
            Err(SettingsConflict::StaleRevision)
        );
        assert_eq!(
            cas.apply_standalone(&mut thread, &edit),
            Ok(MutationOutcome {
                mutation_id: edit.id,
                status: MutationStatus::Replayed,
                result_revision: original.result_revision,
                current_revision: cas.current(),
            })
        );
        assert_eq!(thread.temperature, Some(0.5));
    }

    #[test]
    fn stale_or_foreign_base_cannot_apply_or_be_rebound() {
        let mut cas = ledger(1);
        let mut thread = ThreadParams::default();
        let foreign = ledger(2).current();
        let base = cas.current();
        let foreign_edit = mutation(1, foreign, json!({"temperature":1.5}));
        assert_eq!(
            cas.admit_send(&mut thread, SendSettings::Revision(foreign)),
            Err(SettingsConflict::WrongIncarnation)
        );
        assert_eq!(
            cas.admit_send(&mut thread, SendSettings::Pending(&foreign_edit)),
            Err(SettingsConflict::WrongIncarnation)
        );
        assert_eq!(
            cas.apply_standalone(&mut thread, &foreign_edit),
            Err(SettingsConflict::WrongIncarnation)
        );
        assert!(cas.receipts.is_empty());

        let actual = mutation(2, base, json!({"temperature":0.5}));
        cas.apply_standalone(&mut thread, &actual).unwrap();
        let stale = mutation(1, base, json!({"temperature":1.5}));
        assert_eq!(
            cas.admit_send(&mut thread, SendSettings::Pending(&stale)),
            Err(SettingsConflict::StaleRevision)
        );
        assert_eq!(
            cas.apply_standalone(&mut thread, &stale),
            Err(SettingsConflict::StaleRevision)
        );
        let rebound = mutation(1, cas.current(), json!({"temperature":1.5}));
        assert_eq!(
            cas.apply_standalone(&mut thread, &rebound),
            Err(SettingsConflict::MutationIdMismatch)
        );
        assert_eq!(thread.temperature, Some(0.5));
        assert_eq!(cas.current(), base.checked_next().unwrap());
    }

    #[test]
    fn payload_and_base_are_bound_even_for_a_noop() {
        let mut cas = ledger(1);
        let mut thread = ThreadParams::default();
        let base = cas.current();
        let edit = mutation(1, base, json!({"temperature":null}));
        let noop = cas.apply_standalone(&mut thread, &edit).unwrap();
        assert_eq!(
            noop.status,
            MutationStatus::Applied {
                changed: false
            }
        );
        assert_eq!(noop.result_revision, base);
        let different = mutation(1, base, json!({"temperature":null,"max_tokens":null}));
        assert_eq!(
            cas.admit_send(&mut thread, SendSettings::Pending(&different)),
            Err(SettingsConflict::MutationIdMismatch)
        );
        assert_eq!(
            cas.apply_standalone(&mut thread, &different),
            Err(SettingsConflict::MutationIdMismatch)
        );
        assert_eq!(
            cas.admit_send(&mut thread, SendSettings::Pending(&edit))
                .unwrap()
                .revision,
            base
        );
        cas.advance().unwrap();
        let different_base = mutation(1, cas.current(), edit.patch().as_json());
        assert_eq!(
            cas.apply_standalone(&mut thread, &different_base),
            Err(SettingsConflict::MutationIdMismatch)
        );
        assert_eq!(thread.temperature, None);
    }

    #[test]
    fn bounded_receipts_refuse_new_ids_instead_of_forgetting_old_ones() {
        let mut cas = ledger(1);
        let mut thread = ThreadParams::default();
        let base = cas.current();
        for id in 1..=MUTATION_CAPACITY as u128 {
            let noop = mutation(id, base, json!({"temperature":null}));
            cas.apply_standalone(&mut thread, &noop).unwrap();
        }
        let would_apply = mutation(
            MUTATION_CAPACITY as u128 + 1,
            base,
            json!({"temperature":0.5}),
        );
        assert_eq!(
            cas.admit_send(&mut thread, SendSettings::Pending(&would_apply)),
            Err(SettingsConflict::MutationCapacity)
        );
        assert_eq!(
            cas.apply_standalone(&mut thread, &would_apply),
            Err(SettingsConflict::MutationCapacity)
        );
        let rebound = mutation(1, base, json!({"temperature":0.5}));
        assert_eq!(
            cas.apply_standalone(&mut thread, &rebound),
            Err(SettingsConflict::MutationIdMismatch)
        );
        let original = mutation(1, base, json!({"temperature":null}));
        assert_eq!(
            cas.apply_standalone(&mut thread, &original).unwrap().status,
            MutationStatus::Replayed
        );
        assert!(cas
            .admit_send(&mut thread, SendSettings::Revision(base))
            .is_ok());
        assert_eq!(cas.current(), base);
        assert_eq!(thread.temperature, None);
        assert_eq!(cas.receipts.len(), MUTATION_CAPACITY);
    }

    #[test]
    fn revision_overflow_cannot_mutate_or_wrap() {
        let mut cas = ledger(1);
        let scope = String::from(cas.current());
        cas.current = format!("{}.ffffffffffffffff", &scope[..32])
            .parse()
            .unwrap();
        let exhausted = cas.current();
        let mut thread = ThreadParams::default();
        let would_apply = mutation(1, exhausted, json!({"temperature":0.5}));
        assert_eq!(cas.advance(), Err(SettingsConflict::RevisionExhausted));
        assert_eq!(
            cas.apply_standalone(&mut thread, &would_apply),
            Err(SettingsConflict::RevisionExhausted)
        );
        assert_eq!(
            cas.admit_send(&mut thread, SendSettings::Pending(&would_apply)),
            Err(SettingsConflict::RevisionExhausted)
        );
        assert_eq!(cas.current(), exhausted);
        assert_eq!(thread.temperature, None);
    }
}
