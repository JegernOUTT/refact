use crate::{invalid, Result, Review};
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::Value;
use std::collections::HashSet;

fn strip_intake(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        object.remove("context_intake");
    }
}

fn strip_step(value: &mut Value) {
    if let Some(current) = value.get_mut("current") {
        strip_intake(current);
    }
    if let Some(history) = value.get_mut("history").and_then(Value::as_array_mut) {
        for version in history {
            strip_intake(version);
        }
    }
}

fn is_review(value: &Value) -> bool {
    value.get("tour").is_some() && value.get("owner_chat_id").is_some()
}

fn strip_review(value: &mut Value) -> Result<()> {
    strip_intake(value);
    value
        .as_object_mut()
        .ok_or_else(|| invalid("invalid review"))?
        .remove("tour_revision_proposals");
    for item in value
        .get_mut("tour")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| invalid("invalid tour"))?
    {
        strip_step(item);
    }
    Ok(())
}

fn rows(c: &Connection, sql: &str) -> Result<Vec<(i64, String, String)>> {
    let mut q = c.prepare(sql)?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

pub(crate) fn migrate(c: &mut Connection) -> Result<()> {
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS review_data_migrations(name TEXT PRIMARY KEY);")?;
    // Keep the original marker: those databases already cleaned up the retired receipts.
    let done: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM review_data_migrations WHERE name='retained_privacy')",
        [],
        |r| r.get(0),
    )?;
    if done {
        return Ok(());
    }
    let mut reviews = HashSet::new();
    for (_, id, document) in rows(&tx, "SELECT rowid,id,document FROM reviews")? {
        let mut value: Value = serde_json::from_str(&document)?;
        strip_review(&mut value)?;
        let review: Review = serde_json::from_value(value)?;
        if review.id != id {
            return Err(invalid("review identity mismatch"));
        }
        tx.execute(
            "UPDATE reviews SET document=?1 WHERE id=?2",
            params![serde_json::to_string(&review)?, id],
        )?;
        reviews.insert(id);
    }
    for (rowid, id, document) in rows(&tx, "SELECT rowid,review_id,document FROM object_revisions")?
    {
        if !reviews.contains(&id) {
            return Err(invalid("orphan object history"));
        }
        let mut value: Value = serde_json::from_str(&document)?;
        if value.pointer("/object/kind").and_then(Value::as_str) == Some("tour_step") {
            strip_step(
                value
                    .pointer_mut("/object/value")
                    .ok_or_else(|| invalid("invalid historical tour"))?,
            );
            tx.execute(
                "UPDATE object_revisions SET document=?1 WHERE rowid=?2",
                params![serde_json::to_string(&value)?, rowid],
            )?;
        }
    }
    let has_stack_requests: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='stack_requests')",
        [],
        |r| r.get(0),
    )?;
    for table in ["requests", "stack_requests"] {
        if table == "stack_requests" && !has_stack_requests {
            continue;
        }
        for (rowid, _, response) in rows(&tx, &format!("SELECT rowid,scope,response FROM {table}"))?
        {
            if table == "requests" && response.starts_with("review:") {
                continue;
            }
            let mut value: Value = serde_json::from_str(&response)?;
            if !is_review(&value) {
                continue;
            }
            strip_review(&mut value)?;
            let review: Review = serde_json::from_value(value.clone())?;
            if !reviews.contains(&review.id) {
                return Err(invalid("orphan cached review"));
            }
            tx.execute(
                &format!("UPDATE {table} SET response=?1 WHERE rowid=?2"),
                params![serde_json::to_string(&value)?, rowid],
            )?;
        }
    }
    tx.execute_batch(
        "DROP TABLE IF EXISTS request_intakes;
         DROP TABLE IF EXISTS proposal_turn_completions;
         DROP TABLE IF EXISTS stack_request_intakes;
         INSERT INTO review_data_migrations VALUES('retained_privacy');",
    )?;
    tx.commit()?;
    Ok(())
}
