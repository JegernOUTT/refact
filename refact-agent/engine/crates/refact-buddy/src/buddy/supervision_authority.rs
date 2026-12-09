//! Durable supervision mandates in the operator store: grant, load, historical load and
//! revocation. The live supervision authority they install and invalidate moved to
//! `crate::supervision::authority` and is re-exported here under the old path.

use chrono::{DateTime, Utc};
use refact_buddy_core::operator_types::{
    AuthorityClass, Mandate, NativeSourceIdentity, OperatorContract, ProjectIdentity,
};

use super::operator_store::{OperatorStoreError, Stored};
use super::outcome_runtime::OutcomeRuntime;

// moved to crate::supervision::authority
#[doc(hidden)]
pub use crate::supervision::authority::*;

pub const MANDATES: &str = "supervision_mandates";
pub const MAX_MANDATES: usize = 64;
// The owner permits 100 archived deliveries plus one current delivery.
pub(crate) const MAX_QUESTION_DELIVERIES: usize = 101;
pub(crate) const LINK_RESERVED_WRITES: usize = 3 * MAX_QUESTION_DELIVERIES + 4;
pub(crate) fn reservation_slots(id: &str) -> [(&'static str, String, usize); 2] {
    [
        (MANDATES, id.to_owned(), 2),
        (
            super::supervision::LINKS,
            id.to_owned(),
            LINK_RESERVED_WRITES,
        ),
    ]
}

pub(crate) fn ensure_terminal_reservation(
    store: &mut super::operator_store::OperatorStore,
    id: &str,
) -> Result<(), OperatorStoreError> {
    match store.reserve_native_documents("supervision", id, &reservation_slots(id)) {
        Ok(()) => Ok(()),
        Err(OperatorStoreError::Conflict(reason))
            if matches!(reason, "global document capacity reached; reserved completion retained; explicitly raise policy capacity" | "terminal ledger admission capacity reached" | "terminal document admission capacity reached") =>
        {
            store.reserve_grandfathered_terminal_documents("supervision", id, &reservation_slots(id))
        }
        Err(error) => Err(error),
    }
}

pub fn validate_record(record: &MandateRecord, runtime: &OutcomeRuntime) -> Result<(), String> {
    if record.project != runtime.project() || record.worker != runtime.worker() {
        return Err("mandate project or worker epoch changed; explicit grant required".into());
    }
    validate_mandate(
        &record.mandate,
        record.max_workers,
        &record.project,
        Utc::now(),
    )?;
    validate_command_guard(&guard(record))
}

fn validate_mandate(
    mandate: &Mandate,
    workers: u32,
    project: &ProjectIdentity,
    now: DateTime<Utc>,
) -> Result<(), String> {
    mandate.validate().map_err(|e| e.to_string())?;
    if mandate.project != *project
        || mandate.owner_epoch == 0
        || mandate.revoked_at.is_some()
        || !(1..=2).contains(&workers)
    {
        return Err("invalid mandate identity, revocation, or concurrency bound".into());
    }
    let expiry = mandate
        .expires_at
        .as_deref()
        .ok_or("mandate expiry required")?;
    let expiry = DateTime::parse_from_rfc3339(expiry).map_err(|_| "invalid mandate expiry")?;
    if expiry <= now || expiry.timestamp() - now.timestamp() > 86_400 {
        return Err("mandate must expire within 24 hours".into());
    }
    // Read-only remains the only default. Mutating is admitted exclusively as
    // the exact pair [ReadOnly, Mutating] together with engineer_project; no
    // egress, credential, publication or deployment class is representable.
    let engineering = mandate
        .allowed_operations
        .iter()
        .any(|op| op == "engineer_project");
    let classes_ok = if engineering {
        mandate.allowed_authority_classes
            == vec![AuthorityClass::ReadOnly, AuthorityClass::Mutating]
            && mandate
                .allowed_operations
                .iter()
                .any(|op| op == "read_project")
            && mandate
                .allowed_operations
                .iter()
                .any(|op| op == "spawn_worker")
    } else {
        mandate.allowed_authority_classes == vec![AuthorityClass::ReadOnly]
    };
    if !classes_ok
        || mandate.allowed_operations.is_empty()
        || mandate.allowed_operations.iter().any(|op| {
            ![
                "create_goal",
                "spawn_worker",
                "answer_question",
                "read_project",
                "engineer_project",
                "steer_worker",
            ]
            .contains(&op.as_str())
        })
        || mandate
            .allowed_operations
            .iter()
            .enumerate()
            .any(|(i, op)| mandate.allowed_operations[..i].contains(op))
        || mandate.resource_scopes.len() != 1
        || mandate.resource_scopes[0].resource_kind != "project"
        || mandate.resource_scopes[0].resource_id != project.project_id
        || mandate.model_constraints.len() != 1
        || mandate.model_constraints[0].trim().is_empty()
    {
        return Err("only explicit single-project read-only supervision with one selected model is supported".into());
    }
    let budget = mandate
        .budget_limit
        .as_ref()
        .ok_or("finite budget required")?;
    if !matches!(budget.max_turns, Some(1..=100))
        || !matches!(budget.max_tokens, Some(1..=1_000_000))
        || !matches!(budget.max_duration_seconds, Some(60..=86_400))
        || budget.max_duration_seconds.unwrap() % 60 != 0
        || budget
            .max_cost_micros
            .is_some_and(|v| v == 0 || v % 10_000 != 0)
    {
        return Err(
            "unsupported budget: finite turns/tokens/whole minutes and exact cent cost required"
                .into(),
        );
    }
    Ok(())
}

pub(crate) async fn create(
    runtime: &OutcomeRuntime,
    requester: NativeSourceIdentity,
    request: MandateRequest,
) -> Result<Stored<MandateRecord>, String> {
    validate_mandate(
        &request.mandate,
        request.max_workers,
        &runtime.project(),
        Utc::now(),
    )?;
    if request.mandate.owner != requester {
        return Err("mandate owner must match authenticated HTTP origin".into());
    }
    if request.routine_choices.len() > 12
        || request.routine_choices.iter().any(|choice| {
            choice.question_id.is_empty()
                || choice.question_text.is_empty()
                || choice.options.is_empty()
                || choice.options.len() > 12
                || !choice.options.contains(&choice.selected)
        })
    {
        return Err("routine choices must be explicit bounded single-select choices".into());
    }
    validate_steering_notes(&request.steering_notes)?;
    let record = MandateRecord {
        schema_version: 1,
        project: runtime.project(),
        worker: runtime.worker(),
        granted_by: requester,
        mandate: request.mandate,
        max_workers: request.max_workers,
        routine_choices: request.routine_choices,
        worker_tools: request.worker_tools,
        worker_target_files: request.worker_target_files,
        steering_notes: request.steering_notes,
    };
    // The exact tool/target grant is validated at grant time, so a stored
    // engineering mandate can never exist without an enforceable edit scope.
    worker_tools(&record)?;
    worker_target_files(&record)?;
    let stored = runtime
        .with_store(move |store| {
            if store
                .get_document::<MandateRecord>(MANDATES, &record.mandate.mandate_id)?
                .is_some()
            {
                return Err(OperatorStoreError::Conflict(
                    "mandate identity already consumed; create a new explicit grant",
                ));
            }
            if store
                .list_documents::<MandateRecord>(MANDATES, None, MAX_MANDATES)?
                .entries
                .len()
                >= MAX_MANDATES
            {
                return Err(OperatorStoreError::Conflict("mandate capacity reached"));
            }
            let id = &record.mandate.mandate_id;
            store.reserve_native_documents("supervision", id, &reservation_slots(id))?;
            store.put_native_ordinary_document("supervision", id, MANDATES, id, &record, None)
        })
        .await
        .map_err(|e| e.to_string())?;
    let expires_at = DateTime::parse_from_rfc3339(
        stored
            .value
            .mandate
            .expires_at
            .as_deref()
            .ok_or("expiry missing")?,
    )
    .map_err(|e| e.to_string())?
    .timestamp();
    insert_live_grant(LiveGrant::new(guard(&stored.value), expires_at, vec![]))?;
    Ok(stored)
}

pub async fn load(runtime: &OutcomeRuntime, id: String) -> Result<Stored<MandateRecord>, String> {
    let stored = runtime
        .with_store(move |store| store.get_document::<MandateRecord>(MANDATES, &id))
        .await
        .map_err(|e| e.to_string())?
        .ok_or("mandate not found")?;
    if stored.value.schema_version != 1
        || stored.value.project != runtime.project()
        || stored.value.worker != runtime.worker()
    {
        return Err("mandate source project or worker binding mismatch".into());
    }
    Ok(stored)
}

/// Read only a durably retained mandate for historical completion publication.
/// Unlike `load`, this deliberately preserves the admitted worker identity
/// instead of accepting a new runtime epoch. It is not an authority loader:
/// callers must additionally bind a retained link and proof, and must never
/// use this record to mint a guard, dispatch, or control a worker.
pub(crate) async fn load_historical(
    runtime: &OutcomeRuntime,
    id: String,
) -> Result<Stored<MandateRecord>, String> {
    let expected_id = id.clone();
    let stored = runtime
        .with_store(move |store| store.get_document::<MandateRecord>(MANDATES, &id))
        .await
        .map_err(|e| e.to_string())?
        .ok_or("mandate not found")?;
    if stored.value.schema_version != 1
        || stored.value.project != runtime.project()
        || stored.value.mandate.schema_version != 1
        || stored.value.mandate.mandate_id != expected_id
        || stored.value.mandate.project != stored.value.project
        || stored.value.worker.worker_id.trim().is_empty()
        || stored.value.worker.engine_instance_id.trim().is_empty()
        || stored.value.worker.epoch == 0
    {
        return Err("historical mandate project, schema, or worker binding mismatch".into());
    }
    Ok(stored)
}

pub(crate) async fn revoke(
    runtime: &OutcomeRuntime,
    id: String,
) -> Result<Stored<MandateRecord>, String> {
    load(runtime, id.clone()).await?;
    invalidate(&id)?;
    runtime
        .with_store(move |store| {
            let mut record = store
                .get_document::<MandateRecord>(MANDATES, &id)?
                .ok_or(OperatorStoreError::Conflict("mandate not found"))?;
            if record.value.mandate.revoked_at.is_some() {
                return Ok(record);
            }
            ensure_terminal_reservation(store, &id)?;
            record.value.mandate.revoked_at = Some(Utc::now().to_rfc3339());
            record.value.mandate.owner_epoch = record
                .value
                .mandate
                .owner_epoch
                .checked_add(1)
                .ok_or(OperatorStoreError::Conflict("owner epoch exhausted"))?;
            store.put_reserved_document(
                "supervision",
                &id,
                MANDATES,
                &id,
                &record.value,
                Some(record.revision),
            )
        })
        .await
        .map_err(|e| e.to_string())
}
