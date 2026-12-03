use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{from_tokio, lease_refusal, lease_refused, CoordinationStore, ProjectAccess, StoreError};
use crate::{IntentState, LeaseAuthority, ProjectKey, RunKey, RuntimeKind, WorkKey};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalWorkRevision {
    pub custody: i64,
    pub state: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalWork {
    pub key: WorkKey,
    pub origin_chat_id: String,
    pub controller_chat_id: Option<String>,
    pub revision: GoalWorkRevision,
    pub last_attempt: u64,
    pub state: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalWorkCustody {
    pub key: WorkKey,
    pub origin_chat_id: String,
    pub controller_chat_id: Option<String>,
    pub revision: GoalWorkRevision,
}

/// An internal capability, not part of a chat command or a persisted goal snapshot.
pub struct GoalRunPermit {
    project: ProjectKey,
    controller: String,
    custody_revision: i64,
    fence: GoalRunFence,
}

impl GoalRunPermit {
    pub fn controller(&self) -> &str {
        &self.controller
    }
}

#[derive(Clone)]
struct GoalRunFence {
    run: RunKey,
    lease: LeaseAuthority,
}

impl GoalRunFence {
    fn verify_lease(
        &self,
        tx: &rusqlite::Transaction<'_>,
        project: &str,
    ) -> Result<Result<(), GoalWorkError>, tokio_rusqlite::Error> {
        let now_ms = crate::now_ms();
        Ok(match lease_refusal(tx, project, &self.lease, now_ms)? {
            Some(refusal) => Err(lease_refused(
                refusal,
                self.lease.lease_key.clone(),
                self.lease.fencing_generation,
                now_ms,
            )
            .into()),
            None => Ok(()),
        })
    }
}

impl CoordinationStore {
    pub async fn read_goal_custody(
        path: &std::path::Path,
        project: &crate::ProjectKey,
        key: &WorkKey,
        busy_timeout_ms: u64,
    ) -> Result<Option<GoalWorkCustody>, GoalWorkError> {
        validate_key(key)?;
        let key = key.clone();
        read_goal_record(path, project, busy_timeout_ms, move |conn, project| {
            conn.query_row(
                "SELECT goal_id, origin_chat_id, controller_chat_id, custody_revision, state_revision
                 FROM goal_work WHERE project = ?1 AND goal_id = ?2",
                params![project, key.id],
                decode_custody,
            )
            .optional()
        })
        .await
    }

    /// Every goal of a project, active, unassigned or finished, newest state first; at most
    /// `limit` records. Read-only: it never opens or migrates the store.
    pub async fn list_goal_work(
        path: &std::path::Path,
        project: &crate::ProjectKey,
        limit: usize,
        busy_timeout_ms: u64,
    ) -> Result<Vec<GoalWork>, GoalWorkError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        read_goal_record(path, project, busy_timeout_ms, move |conn, project| {
            let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
            let mut rows = Vec::new();
            if version >= super::schema::SCHEMA_VERSION {
                let mut statement = conn.prepare(&format!(
                    "SELECT {GOAL_COLUMNS} FROM goal_work WHERE project = ?1
                     ORDER BY state_revision DESC LIMIT ?2"
                ))?;
                for row in statement.query_map(params![project, limit], decode_row)? {
                    rows.push(row?);
                }
            } else {
                let mut statement = conn.prepare(
                    "SELECT goal_id, origin_chat_id, controller_chat_id, custody_revision,
                            state_revision, state_json
                     FROM goal_work WHERE project = ?1 ORDER BY state_revision DESC LIMIT ?2",
                )?;
                for row in statement.query_map(params![project, limit], decode_legacy_row)? {
                    rows.push(row?);
                }
            }
            Ok(Some(rows))
        })
        .await
        .map(Option::unwrap_or_default)
    }

    pub async fn has_retained_legacy_goal(
        path: &std::path::Path,
        project: &crate::ProjectKey,
        origin: &str,
        busy_timeout_ms: u64,
    ) -> Result<bool, GoalWorkError> {
        validate_controller(origin)?;
        let origin = origin.to_owned();
        // Legacy keys use `origin:base-id`; the range uses the existing primary key.
        let start = format!("{origin}:");
        let end = format!("{origin};");
        Ok(
            read_goal_record(path, project, busy_timeout_ms, move |conn, project| {
                conn.query_row(
                    "SELECT 1 FROM goal_work WHERE project = ?1 AND goal_id >= ?2 AND goal_id < ?3
                 AND origin_chat_id = ?4 AND controller_chat_id IS NOT ?4 LIMIT 1",
                    params![project, start, end, origin],
                    |_| Ok(()),
                )
                .optional()
            })
            .await?
            .is_some(),
        )
    }

    pub async fn read_goal_custody_for_controller(
        path: &std::path::Path,
        project: &crate::ProjectKey,
        controller: &str,
        busy_timeout_ms: u64,
    ) -> Result<Option<GoalWorkCustody>, GoalWorkError> {
        validate_controller(controller)?;
        let controller = controller.to_owned();
        read_goal_record(path, project, busy_timeout_ms, move |conn, project| {
            conn.query_row(
                "SELECT goal_id, origin_chat_id, controller_chat_id, custody_revision, state_revision
                 FROM goal_work WHERE project = ?1 AND controller_chat_id = ?2",
                params![project, controller],
                decode_custody,
            )
            .optional()
        })
        .await
    }

    /// One goal of a project by its key. Read-only: it never opens or migrates the store.
    pub async fn read_goal_work(
        path: &std::path::Path,
        project: &crate::ProjectKey,
        key: &WorkKey,
        busy_timeout_ms: u64,
    ) -> Result<Option<GoalWork>, GoalWorkError> {
        validate_key(key)?;
        let key = key.clone();
        read_goal_record(path, project, busy_timeout_ms, move |conn, project| {
            let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version >= super::schema::SCHEMA_VERSION {
                load(conn, project, &key.id)
            } else {
                conn.query_row(
                    "SELECT goal_id, origin_chat_id, controller_chat_id, custody_revision,
                            state_revision, state_json
                     FROM goal_work WHERE project = ?1 AND goal_id = ?2",
                    params![project, key.id],
                    decode_legacy_row,
                )
                .optional()
            }
        })
        .await
    }

    pub async fn read_goal_for_controller(
        path: &std::path::Path,
        project: &crate::ProjectKey,
        controller: &str,
        busy_timeout_ms: u64,
    ) -> Result<Option<GoalWork>, GoalWorkError> {
        validate_controller(controller)?;
        let controller = controller.to_owned();
        read_goal_record(path, project, busy_timeout_ms, move |conn, project| {
            let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version >= super::schema::SCHEMA_VERSION {
                load_for_controller(conn, project, &controller)
            } else {
                conn.query_row(
                    "SELECT goal_id, origin_chat_id, controller_chat_id, custody_revision,
                            state_revision, state_json
                     FROM goal_work WHERE project = ?1 AND controller_chat_id = ?2",
                    params![project, controller],
                    decode_legacy_row,
                )
                .optional()
            }
        })
        .await
    }
}

async fn read_goal_record<T: Send + 'static>(
    path: &std::path::Path,
    project: &crate::ProjectKey,
    busy_timeout_ms: u64,
    read: impl FnOnce(&Connection, &str) -> rusqlite::Result<Option<T>> + Send + 'static,
) -> Result<Option<T>, GoalWorkError> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let conn = tokio_rusqlite::Connection::open_with_flags(path, flags)
        .await
        .map_err(|error| from_tokio(path, error))?;
    let project = project.as_str().to_owned();
    conn.call(move |conn| {
        conn.busy_timeout(std::time::Duration::from_millis(busy_timeout_ms))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > super::schema::SCHEMA_VERSION {
            return Ok(Err(StoreError::SchemaTooNew {
                found: version,
                supported: super::schema::SCHEMA_VERSION,
            }
            .into()));
        }
        if version < super::schema::GOAL_WORK_SCHEMA_VERSION {
            return Ok(Ok(None));
        }
        Ok(Ok(read(conn, &project)?))
    })
    .await
    .map_err(|error| from_tokio(path, error))?
}

#[derive(Debug, PartialEq, Eq)]
pub enum GoalWorkError {
    Store(StoreError),
    Invalid(&'static str),
    Missing,
    OriginMismatch,
    ControllerOccupied,
    StaleRun {
        last_attempt: u64,
    },
    RunNotPersisted,
    RunNotAcknowledged,
    RunRevoked,
    PreviousRunUnsettled(RunKey),
    RunIntentExists(RunKey),
    Stale {
        observed: GoalWorkRevision,
        controller_chat_id: Option<String>,
    },
}

impl std::fmt::Display for GoalWorkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => error.fmt(f),
            Self::Invalid(message) => f.write_str(message),
            Self::Missing => f.write_str("goal work not found in this project"),
            Self::OriginMismatch => f.write_str("goal identity already belongs to a different origin"),
            Self::ControllerOccupied => f.write_str("target chat already controls another goal"),
            Self::StaleRun { last_attempt } => write!(f, "goal attempt is not current (last claimed attempt: {last_attempt}); reconcile before retrying"),
            Self::RunNotPersisted => f.write_str("a new goal attempt requires a persisted, undispatched run intent"),
            Self::RunNotAcknowledged => f.write_str("goal attempt is not acknowledged or has already settled"),
            Self::RunRevoked => f.write_str("goal attempt no longer has authority to write"),
            Self::PreviousRunUnsettled(run) => write!(f, "goal attempt {run} is unsettled; reconcile it before starting another"),
            Self::RunIntentExists(run) => write!(f, "goal attempt {run} already has an intent; inspect it before retrying"),
            Self::Stale { observed, controller_chat_id } => write!(f,
                "goal changed: custody revision {}, state revision {}, controller {}; reload the goal before retrying",
                observed.custody, observed.state, controller_chat_id.as_deref().unwrap_or("unassigned")),
        }
    }
}

impl std::error::Error for GoalWorkError {}

impl From<StoreError> for GoalWorkError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

fn validate_key(key: &WorkKey) -> Result<(), GoalWorkError> {
    if key.runtime != RuntimeKind::Goal || key.id.trim().is_empty() {
        return Err(GoalWorkError::Invalid("expected a non-empty goal WorkKey"));
    }
    Ok(())
}

fn validate_controller(controller: &str) -> Result<(), GoalWorkError> {
    if controller.trim().is_empty() {
        return Err(GoalWorkError::Invalid(
            "controller chat ID must not be blank",
        ));
    }
    Ok(())
}

fn decode_custody(row: &rusqlite::Row<'_>) -> rusqlite::Result<GoalWorkCustody> {
    Ok(GoalWorkCustody {
        key: WorkKey::goal(row.get::<_, String>(0)?),
        origin_chat_id: row.get(1)?,
        controller_chat_id: row.get(2)?,
        revision: GoalWorkRevision {
            custody: row.get(3)?,
            state: row.get(4)?,
        },
    })
}

fn decode_legacy_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GoalWork> {
    let json: String = row.get(5)?;
    let state = serde_json::from_str(&json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(GoalWork {
        key: WorkKey::goal(row.get::<_, String>(0)?),
        origin_chat_id: row.get(1)?,
        controller_chat_id: row.get(2)?,
        revision: GoalWorkRevision {
            custody: row.get(3)?,
            state: row.get(4)?,
        },
        last_attempt: 0,
        state,
    })
}

fn decode_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GoalWork> {
    let json: String = row.get(6)?;
    let state = serde_json::from_str(&json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(GoalWork {
        key: WorkKey::goal(row.get::<_, String>(0)?),
        origin_chat_id: row.get(1)?,
        controller_chat_id: row.get(2)?,
        revision: GoalWorkRevision {
            custody: row.get(3)?,
            state: row.get(4)?,
        },
        last_attempt: row.get::<_, i64>(5)?.try_into().unwrap_or(0),
        state,
    })
}

const GOAL_COLUMNS: &str =
    "goal_id, origin_chat_id, controller_chat_id, custody_revision, state_revision, last_attempt, state_json";

fn load(conn: &Connection, project: &str, goal_id: &str) -> rusqlite::Result<Option<GoalWork>> {
    conn.query_row(
        &format!("SELECT {GOAL_COLUMNS} FROM goal_work WHERE project = ?1 AND goal_id = ?2"),
        params![project, goal_id],
        decode_row,
    )
    .optional()
}

fn load_for_controller(
    conn: &Connection,
    project: &str,
    controller: &str,
) -> rusqlite::Result<Option<GoalWork>> {
    conn.query_row(
        &format!(
            "SELECT {GOAL_COLUMNS} FROM goal_work WHERE project = ?1 AND controller_chat_id = ?2"
        ),
        params![project, controller],
        decode_row,
    )
    .optional()
}

fn controller_conflict(
    conn: &Connection,
    project: &str,
    controller: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_work WHERE project = ?1 AND controller_chat_id = ?2)",
        params![project, controller],
        |row| row.get(0),
    )
}

fn check_goal_run(
    tx: &rusqlite::Transaction<'_>,
    project: &str,
    fence: &GoalRunFence,
    expected: Option<IntentState>,
) -> Result<Result<(), GoalWorkError>, tokio_rusqlite::Error> {
    let run = &fence.run;
    let (last_attempt, claimed_custody, custody): (i64, Option<i64>, i64) = tx.query_row(
        "SELECT last_attempt, attempt_custody_revision, custody_revision
         FROM goal_work WHERE project = ?1 AND goal_id = ?2",
        params![project, run.work.id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let attempt = run.attempt as i64;
    let claiming = expected != Some(IntentState::Acknowledged);
    let current = if claiming {
        last_attempt.checked_add(1) == Some(attempt)
    } else {
        last_attempt == attempt
    };
    if !current {
        return Ok(Err(GoalWorkError::StaleRun {
            last_attempt: last_attempt as u64,
        }));
    }

    if !claiming && claimed_custody != Some(custody) {
        return Ok(Err(GoalWorkError::RunRevoked));
    }

    if let Some(expected) = expected {
        let intent: Option<String> = tx.query_row(
            "SELECT state FROM run_intents WHERE project = ?1 AND runtime = ?2 AND work_id = ?3 AND attempt = ?4",
            params![project, run.work.runtime.as_str(), run.work.id, attempt],
            |row| row.get(0),
        ).optional()?;
        if intent.as_deref() != Some(expected.as_str()) {
            return Ok(Err(if claiming {
                GoalWorkError::RunNotPersisted
            } else {
                GoalWorkError::RunNotAcknowledged
            }));
        }
    }
    fence.verify_lease(tx, project)
}

enum Change {
    State(Value),
    Stop(Value),
    ClaimRun {
        fence: GoalRunFence,
        persist_at_ms: Option<i64>,
    },
    RunState {
        fence: GoalRunFence,
        state: Value,
    },
    Custody {
        next: Option<String>,
        state: Option<Value>,
    },
}

impl CoordinationStore {
    pub async fn get_goal_work(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
    ) -> Result<Option<GoalWork>, GoalWorkError> {
        validate_key(key)?;
        let project = self.scope(access)?;
        let id = key.id.clone();
        self.conn
            .call(move |conn| Ok(load(conn, &project, &id)?))
            .await
            .map_err(|err| from_tokio(&self.path, err).into())
    }

    pub async fn goal_work_for_controller(
        &self,
        access: &ProjectAccess,
        controller: &str,
    ) -> Result<Option<GoalWork>, GoalWorkError> {
        validate_controller(controller)?;
        let project = self.scope(access)?;
        let controller = controller.to_string();
        self.conn
            .call(move |conn| Ok(load_for_controller(conn, &project, &controller)?))
            .await
            .map_err(|error| from_tokio(&self.path, error).into())
    }

    /// A replay of the same legacy import returns the current record, including
    /// any newer custody. Import never reassigns or overwrites existing work.
    pub async fn import_goal_work(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        origin_chat_id: &str,
        state: Value,
    ) -> Result<GoalWork, GoalWorkError> {
        self.import_goal_work_with_custody(access, key, origin_chat_id, state, true, ())
            .await
    }

    pub async fn retain_unassigned_goal_work(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        origin_chat_id: &str,
        state: Value,
    ) -> Result<GoalWork, GoalWorkError> {
        self.retain_unassigned_goal_work_guarded(access, key, origin_chat_id, state, ())
            .await
    }

    pub async fn retain_unassigned_goal_work_guarded(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        origin_chat_id: &str,
        state: Value,
        guard: impl Send + 'static,
    ) -> Result<GoalWork, GoalWorkError> {
        self.import_goal_work_with_custody(access, key, origin_chat_id, state, false, guard)
            .await
    }

    async fn import_goal_work_with_custody(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        origin_chat_id: &str,
        state: Value,
        assigned: bool,
        guard: impl Send + 'static,
    ) -> Result<GoalWork, GoalWorkError> {
        validate_key(key)?;
        validate_controller(origin_chat_id)?;
        let project = self.scope(access)?;
        let origin = origin_chat_id.to_string();
        let key = key.clone();
        self.conn.call(move |conn| {
            let _guard = guard;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(current) = load(&tx, &project, &key.id)? {
                return Ok(if current.origin_chat_id == origin { Ok(current) } else { Err(GoalWorkError::OriginMismatch) });
            }
            if assigned && controller_conflict(&tx, &project, &origin)? {
                return Ok(Err(GoalWorkError::ControllerOccupied));
            }
            let controller = assigned.then(|| origin.clone());
            tx.execute(
                "INSERT INTO goal_work (project, goal_id, origin_chat_id, controller_chat_id, custody_revision, state_revision, state_json)
                 VALUES (?1, ?2, ?3, ?4, 1, 1, ?5)",
                params![project, key.id, origin, controller, state.to_string()],
            )?;
            tx.commit()?;
            Ok(Ok(GoalWork {
                key,
                origin_chat_id: origin.clone(),
                controller_chat_id: controller,
                revision: GoalWorkRevision { custody: 1, state: 1 },
                last_attempt: 0,
                state,
            }))
        }).await.map_err(|err| from_tokio(&self.path, err))?
    }

    pub async fn update_goal_work(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        revision: GoalWorkRevision,
        controller: &str,
        state: Value,
    ) -> Result<GoalWork, GoalWorkError> {
        self.update_goal_work_guarded(access, key, revision, controller, state, ())
            .await
    }

    pub async fn update_goal_work_guarded(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        revision: GoalWorkRevision,
        controller: &str,
        state: Value,
        guard: impl Send + 'static,
    ) -> Result<GoalWork, GoalWorkError> {
        validate_controller(controller)?;
        self.change_goal_work(
            access,
            key,
            revision,
            Some(controller),
            Change::State(state),
            guard,
        )
        .await
    }

    /// Save the caller's stopped projection and revoke the current attempt without
    /// settling its intent or assuming its effects have finished.
    pub async fn stop_goal_work_guarded(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        revision: GoalWorkRevision,
        controller: &str,
        state: Value,
        guard: impl Send + 'static,
    ) -> Result<GoalWork, GoalWorkError> {
        validate_controller(controller)?;
        self.change_goal_work(
            access,
            key,
            revision,
            Some(controller),
            Change::Stop(state),
            guard,
        )
        .await
    }

    /// Claim a new attempt before dispatch. The caller must authorize the controller
    /// and reconcile any previous attempt's uncertain effects before replacing it.
    pub async fn claim_goal_run(
        &self,
        access: &ProjectAccess,
        run: &RunKey,
        revision: GoalWorkRevision,
        controller: &str,
        lease: &LeaseAuthority,
    ) -> Result<GoalRunPermit, GoalWorkError> {
        self.claim_goal_run_inner(access, run, revision, controller, lease, None)
            .await
            .map(|(permit, _)| permit)
    }

    /// Persist and claim a fresh attempt only if all earlier intents have settled.
    /// Pruned terminal intents do not prevent new attempts.
    pub async fn persist_and_claim_goal_run(
        &self,
        access: &ProjectAccess,
        run: &RunKey,
        revision: GoalWorkRevision,
        controller: &str,
        lease: &LeaseAuthority,
        at_ms: i64,
    ) -> Result<(GoalRunPermit, crate::RunIntentRecord, GoalWork), GoalWorkError> {
        let (permit, goal) = self
            .claim_goal_run_inner(access, run, revision, controller, lease, Some(at_ms))
            .await?;
        Ok((
            permit,
            crate::RunIntentRecord {
                project: access.project().clone(),
                run: run.clone(),
                state: IntentState::Persisted,
                generation: 0,
                updated_at_ms: at_ms,
            },
            goal,
        ))
    }

    async fn claim_goal_run_inner(
        &self,
        access: &ProjectAccess,
        run: &RunKey,
        revision: GoalWorkRevision,
        controller: &str,
        lease: &LeaseAuthority,
        persist_at_ms: Option<i64>,
    ) -> Result<(GoalRunPermit, GoalWork), GoalWorkError> {
        validate_controller(controller)?;
        if run.attempt == 0
            || i64::try_from(run.attempt).is_err()
            || lease.lease_key != run.lease_key()
        {
            return Err(GoalWorkError::Invalid(
                "expected a positive goal attempt and its exact run lease",
            ));
        }
        let fence = GoalRunFence {
            run: run.clone(),
            lease: lease.clone(),
        };
        let goal = self
            .change_goal_work(
                access,
                &run.work,
                revision,
                Some(controller),
                Change::ClaimRun {
                    fence: fence.clone(),
                    persist_at_ms,
                },
                (),
            )
            .await?;
        Ok((
            GoalRunPermit {
                project: access.project().clone(),
                controller: controller.to_owned(),
                custody_revision: revision.custody,
                fence,
            },
            goal,
        ))
    }

    /// Validate the acknowledged attempt at an effect-admission boundary. A later
    /// revocation fences subsequent admissions; it cannot undo an admitted effect.
    pub async fn validate_goal_run(
        &self,
        access: &ProjectAccess,
        permit: &GoalRunPermit,
    ) -> Result<(), GoalWorkError> {
        let project = self.scope_for(access, &permit.project)?;
        let controller = permit.controller.clone();
        let custody = permit.custody_revision;
        let fence = permit.fence.clone();
        self.conn
            .call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
                let owns_goal: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM goal_work
                 WHERE project = ?1 AND goal_id = ?2
                   AND controller_chat_id = ?3 AND custody_revision = ?4)",
                    params![project, fence.run.work.id, controller, custody],
                    |row| row.get(0),
                )?;
                if !owns_goal {
                    return Ok(Err(GoalWorkError::RunRevoked));
                }
                check_goal_run(&tx, &project, &fence, Some(IntentState::Acknowledged))
            })
            .await
            .map_err(|err| from_tokio(&self.path, err))?
    }

    pub async fn update_goal_work_for_run(
        &self,
        access: &ProjectAccess,
        permit: &GoalRunPermit,
        state_revision: i64,
        state: Value,
        guard: impl Send + 'static,
    ) -> Result<GoalWork, GoalWorkError> {
        self.scope_for(access, &permit.project)?;
        self.change_goal_work(
            access,
            &permit.fence.run.work,
            GoalWorkRevision {
                custody: permit.custody_revision,
                state: state_revision,
            },
            Some(&permit.controller),
            Change::RunState {
                fence: permit.fence.clone(),
                state,
            },
            guard,
        )
        .await
    }

    pub async fn upgrade_unassigned_goal_work(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        revision: GoalWorkRevision,
        state: Value,
        guard: impl Send + 'static,
    ) -> Result<GoalWork, GoalWorkError> {
        self.change_goal_work(access, key, revision, None, Change::State(state), guard)
            .await
    }

    /// The caller authorizes the transition. The store atomically fences the
    /// observed controller and revisions; this is not a permission grant.
    pub async fn change_goal_custody(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        revision: GoalWorkRevision,
        expected_controller: Option<&str>,
        next_controller: Option<&str>,
    ) -> Result<GoalWork, GoalWorkError> {
        if let Some(next) = next_controller {
            validate_controller(next)?;
        }
        self.change_goal_work(
            access,
            key,
            revision,
            expected_controller,
            Change::Custody {
                next: next_controller.map(str::to_owned),
                state: None,
            },
            (),
        )
        .await
    }

    /// Install a prepared goal projection and its new controller together. The
    /// caller authorizes adoption and prepares the state from the observed revision.
    pub async fn adopt_goal_work(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        revision: GoalWorkRevision,
        controller: &str,
        state: Value,
    ) -> Result<GoalWork, GoalWorkError> {
        self.adopt_goal_work_guarded(access, key, revision, controller, state, ())
            .await
    }

    /// The SQLite callback owns `guard` so a dropped caller cannot release the receiver
    /// while an accepted adoption is still queued or committing.
    pub async fn adopt_goal_work_guarded(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        revision: GoalWorkRevision,
        controller: &str,
        state: Value,
        guard: impl Send + 'static,
    ) -> Result<GoalWork, GoalWorkError> {
        validate_controller(controller)?;
        self.change_goal_work(
            access,
            key,
            revision,
            None,
            Change::Custody {
                next: Some(controller.to_owned()),
                state: Some(state),
            },
            guard,
        )
        .await
    }

    /// Hands goal work from the chat directing it to `to` in one step. Only the exact revision
    /// that `from` directs can move, so of two concurrent transfers exactly one wins.
    pub async fn transfer_goal_work_guarded(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        revision: GoalWorkRevision,
        from: &str,
        to: &str,
        state: Value,
        guard: impl Send + 'static,
    ) -> Result<GoalWork, GoalWorkError> {
        validate_controller(from)?;
        validate_controller(to)?;
        self.change_goal_work(
            access,
            key,
            revision,
            Some(from),
            Change::Custody {
                next: Some(to.to_owned()),
                state: Some(state),
            },
            guard,
        )
        .await
    }

    async fn change_goal_work(
        &self,
        access: &ProjectAccess,
        key: &WorkKey,
        revision: GoalWorkRevision,
        controller: Option<&str>,
        change: Change,
        guard: impl Send + 'static,
    ) -> Result<GoalWork, GoalWorkError> {
        validate_key(key)?;
        let project = self.scope(access)?;
        let id = key.id.clone();
        let controller = controller.map(str::to_owned);
        self.conn.call(move |conn| {
            let _guard = guard;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let Some(mut current) = load(&tx, &project, &id)? else { return Ok(Err(GoalWorkError::Missing)) };
            if current.revision != revision || current.controller_chat_id != controller {
                return Ok(Err(GoalWorkError::Stale { observed: current.revision, controller_chat_id: current.controller_chat_id }));
            }
            let change = match change {
                Change::Stop(state) => {
                    tx.execute(
                        "UPDATE goal_work SET attempt_custody_revision = NULL
                         WHERE project = ?1 AND goal_id = ?2 AND attempt_custody_revision IS NOT NULL",
                        params![project, id],
                    )?;
                    Change::State(state)
                }
                Change::ClaimRun { fence, persist_at_ms } => {
                    let expected = persist_at_ms.is_none().then_some(IntentState::Persisted);
                    if let Err(error) = check_goal_run(&tx, &project, &fence, expected)? {
                        return Ok(Err(error));
                    }
                    let attempt = fence.run.attempt as i64;
                    if let Some(at_ms) = persist_at_ms {
                        let runtime = RuntimeKind::Goal.as_str();
                        let previous: Option<i64> = tx.query_row(
                            "SELECT attempt FROM run_intents
                             WHERE project = ?1 AND runtime = ?2 AND work_id = ?3
                               AND attempt < ?4 AND state != ?5
                             ORDER BY attempt DESC LIMIT 1",
                            params![project, runtime, id, attempt, IntentState::Terminal.as_str()],
                            |row| row.get(0),
                        ).optional()?;
                        if let Some(previous) = previous {
                            return Ok(Err(GoalWorkError::PreviousRunUnsettled(fence.run.work.run(previous as u64))));
                        }
                        let inserted = tx.execute(
                            "INSERT INTO run_intents (project, runtime, work_id, attempt, generation, state, updated_at_ms)
                             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)
                             ON CONFLICT(project, runtime, work_id, attempt) DO NOTHING",
                            params![project, runtime, id, attempt, IntentState::Persisted.as_str(), at_ms],
                        )?;
                        if inserted == 0 {
                            return Ok(Err(GoalWorkError::RunIntentExists(fence.run)));
                        }
                    }
                    tx.execute("UPDATE goal_work SET last_attempt = ?3, attempt_custody_revision = ?4
                        WHERE project = ?1 AND goal_id = ?2",
                        params![project, id, fence.run.attempt as i64, revision.custody])?;
                    current.last_attempt = fence.run.attempt;
                    tx.commit()?;
                    return Ok(Ok(current));
                }
                Change::RunState { fence, state } => {
                    if let Err(error) = check_goal_run(&tx, &project, &fence, Some(IntentState::Acknowledged))? {
                        return Ok(Err(error));
                    }
                    Change::State(state)
                }
                change => change,
            };
            let assigned_state = match &change {
                Change::State(state) if controller.is_some() => Some(state),
                Change::Custody { state, .. } => state.as_ref(),
                _ => None,
            };
            if assigned_state.is_some_and(|state| state.get("source_paths") != current.state.get("source_paths")) {
                return Ok(Err(GoalWorkError::Invalid("goal source provenance cannot change while assigned")));
            }
            match change {
                Change::State(state) if state != current.state => {
                    let Some(next) = revision.state.checked_add(1) else { return Ok(Err(GoalWorkError::Invalid("goal state revision exhausted"))) };
                    tx.execute("UPDATE goal_work SET state_revision = ?3, state_json = ?4 WHERE project = ?1 AND goal_id = ?2",
                        params![project, id, next, state.to_string()])?;
                    current.revision.state = next;
                    current.state = state;
                }
                Change::Custody { next, state } if next != current.controller_chat_id => {
                    if let Some(chat) = &next {
                        if controller_conflict(&tx, &project, chat)? {
                            return Ok(Err(GoalWorkError::ControllerOccupied));
                        }
                    }
                    let Some(next_revision) = revision.custody.checked_add(1) else { return Ok(Err(GoalWorkError::Invalid("goal custody revision exhausted"))) };
                    let next_state = match state {
                        Some(state) if state != current.state => {
                            let Some(next) = revision.state.checked_add(1) else { return Ok(Err(GoalWorkError::Invalid("goal state revision exhausted"))) };
                            current.state = state;
                            next
                        }
                        _ => revision.state,
                    };
                    tx.execute("UPDATE goal_work SET custody_revision = ?3, controller_chat_id = ?4,
                         state_revision = ?5, state_json = ?6 WHERE project = ?1 AND goal_id = ?2",
                        params![project, id, next_revision, next, next_state, current.state.to_string()])?;
                    current.revision = GoalWorkRevision { custody: next_revision, state: next_state };
                    current.controller_chat_id = next;
                }
                _ => {}
            }
            tx.commit()?;
            Ok(Ok(current))
        }).await.map_err(|err| from_tokio(&self.path, err))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_retention_keeps_its_guard_until_the_queued_write_finishes() {
        let store = CoordinationStore::open_in_memory(&crate::CoordinationSettings::default())
            .await
            .unwrap();
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        let connection = store.conn.clone();
        let blocker = tokio::spawn(async move {
            connection
                .call(move |_| {
                    entered.send(()).unwrap();
                    let _ = release_rx.blocking_recv();
                    Ok(())
                })
                .await
                .unwrap();
        });
        entered_rx.await.unwrap();

        let access = store.authorize(crate::ProjectKey::new("workspace"));
        let key = WorkKey::goal("retained");
        let guard = std::sync::Arc::new(());
        let witness = std::sync::Arc::downgrade(&guard);
        let mut retain = Box::pin(store.retain_unassigned_goal_work_guarded(
            &access,
            &key,
            "origin",
            serde_json::json!({"stage":"waiting"}),
            guard,
        ));
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(retain.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(retain);
        let kept_guard = witness.upgrade().is_some();

        release.send(()).unwrap();
        blocker.await.unwrap();
        let record = store.get_goal_work(&access, &key).await.unwrap().unwrap();
        assert!(kept_guard);
        assert!(witness.upgrade().is_none());
        assert_eq!(record.state, serde_json::json!({"stage":"waiting"}));
    }

    #[tokio::test]
    async fn cancelled_adoption_keeps_receiver_guard_and_commits_recoverable_custody() {
        let store = CoordinationStore::open_in_memory(&crate::CoordinationSettings::default())
            .await
            .unwrap();
        let access = store.authorize(crate::ProjectKey::new("workspace"));
        let key = WorkKey::goal("retained");
        let original = store
            .retain_unassigned_goal_work(
                &access,
                &key,
                "origin",
                serde_json::json!({"status":"active"}),
            )
            .await
            .unwrap();

        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        let connection = store.conn.clone();
        let blocker = tokio::spawn(async move {
            connection
                .call(move |_| {
                    entered.send(()).unwrap();
                    let _ = release_rx.blocking_recv();
                    Ok(())
                })
                .await
                .unwrap();
        });
        entered_rx.await.unwrap();

        let guard = std::sync::Arc::new(());
        let witness = std::sync::Arc::downgrade(&guard);
        let prepared = serde_json::json!({"status":"paused"});
        let mut adoption = Box::pin(store.adopt_goal_work_guarded(
            &access,
            &key,
            original.revision,
            "replacement",
            prepared.clone(),
            guard,
        ));
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(adoption.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(adoption);
        let guarded_until_commit = witness.upgrade().is_some();

        release.send(()).unwrap();
        blocker.await.unwrap();
        let recovered = store
            .goal_work_for_controller(&access, "replacement")
            .await
            .unwrap()
            .unwrap();
        assert!(guarded_until_commit);
        assert!(witness.upgrade().is_none());
        assert_eq!(recovered.key, key);
        assert_eq!(recovered.revision.custody, original.revision.custody + 1);
        assert_eq!(recovered.revision.state, original.revision.state + 1);
        assert_eq!(recovered.state, prepared);
    }
}
