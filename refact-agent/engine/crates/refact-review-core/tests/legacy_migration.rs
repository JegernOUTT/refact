use refact_review_core::*;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

fn receipt(source: &str) -> Value {
    json!({"summary": source})
}

fn legacy(root: &std::path::Path) -> (String, Value, BlobRef) {
    let store = ReviewStore::open(root).unwrap();
    let review = store
        .create("owner", "Title", Origin::Local, "create")
        .unwrap();
    let blob = store.put_blob(b"immutable source\n<&>").unwrap();
    drop(store);
    let c = Connection::open(root.join(".refact/reviews/reviews.sqlite")).unwrap();
    c.execute_batch("DELETE FROM review_data_migrations; CREATE TABLE request_intakes(scope TEXT,key TEXT,document TEXT); CREATE TABLE proposal_turn_completions(document TEXT); CREATE TABLE stack_request_intakes(scope TEXT,key TEXT,document TEXT);").unwrap();
    let mut value = serde_json::to_value(review).unwrap();
    value["context_intake"] = receipt("review");
    value["tour_revision_proposals"] = json!([{"id":"retired"}]);
    let version = json!({"version":1,"title":"Old","body":"saved","html":"<p>Exact &lt; bytes</p>","anchors":[],"context_intake":receipt("history")});
    let mut current = version.clone();
    current["version"] = json!(2);
    current["context_intake"] = receipt("current");
    value["tour"] = json!([{"id":"page","current":current,"history":[version]}]);
    value["threads"] = json!([{"id":"thread","anchors":[],"annotation_id":null,"resolved":false,"contributions":[{"id":"proposal-content","thread_id":"thread","actor":{"kind":"agent","id":"owner"},"body":"Saved proposal remains ordinary discussion","created_at_ms":7,"chat_message_id":null}]}]);
    value["materials"] = json!([{"id":"material","kind":"imported","candidate_id":"c","agent_id":null,"description":"saved","content_digest":"digest","input_digests":{"context_intake":"literal","tour_revision_proposals":"literal2"},"environment":null,"worktree_id":null,"worktree_root":null,"artifacts":[blob]}]);
    let id = value["id"].as_str().unwrap().to_owned();
    c.execute(
        "UPDATE reviews SET document=?1 WHERE id=?2",
        params![value.to_string(), id],
    )
    .unwrap();
    let mut object_step = value["tour"][0].clone();
    object_step["current"]["context_intake"] = receipt("object");
    c.execute("INSERT INTO object_revisions VALUES(?1,0,?2)", params![id, json!({"review_id":id,"revision":0,"actor":{"kind":"user","id":"owner"},"at_ms":1,"object":{"kind":"tour_step","value":object_step}}).to_string()]).unwrap();
    let mut response = value.clone();
    response["context_intake"] = receipt("response");
    c.execute("UPDATE requests SET response=?1", [response.to_string()])
        .unwrap();
    c.execute(
        "INSERT INTO request_intakes VALUES('create:owner','create',?1)",
        [receipt("request").to_string()],
    )
    .unwrap();
    (id, value, blob)
}

#[test]
fn legacy_migration_preserves_content_and_direct_identity() {
    let root = tempfile::tempdir().unwrap();
    let (id, before, blob) = legacy(root.path());
    let store = ReviewStore::open(root.path()).unwrap();
    let review = store.load(&id).unwrap();
    assert_eq!(
        serde_json::to_value(&review.threads).unwrap(),
        before["threads"]
    );
    assert_eq!(
        serde_json::to_value(&review.materials).unwrap(),
        before["materials"]
    );
    assert_eq!(store.read_blob(&blob).unwrap(), b"immutable source\n<&>");
    assert_eq!(
        review.tour[0].current.html.as_deref(),
        Some("<p>Exact &lt; bytes</p>")
    );
    assert_eq!(review.tour[0].history[0].body, "saved");
    assert_eq!(store.object_history(&id).unwrap().len(), 1);
    let retry = store
        .create("owner", "Title", Origin::Local, "create")
        .unwrap();
    assert_eq!(retry.id, id);
    let c = Connection::open(root.path().join(".refact/reviews/reviews.sqlite")).unwrap();
    for table in [
        "request_intakes",
        "proposal_turn_completions",
        "stack_request_intakes",
    ] {
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name=?1",
                [table],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }
    for sql in [
        "SELECT document FROM reviews",
        "SELECT document FROM object_revisions",
        "SELECT response FROM requests",
    ] {
        let text: String = c.query_row(sql, [], |r| r.get(0)).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("context_intake").is_none());
        assert!(value.get("tour_revision_proposals").is_none());
        assert!(value.pointer("/tour/0/current/context_intake").is_none());
        assert!(value
            .pointer("/object/value/current/context_intake")
            .is_none());
    }
    assert_eq!(
        ReviewStore::open(root.path()).unwrap().load(&id).unwrap(),
        review
    );
}

#[test]
fn stack_cached_review_migration_preserves_manifest_bytes_and_tour_history() {
    let root = tempfile::tempdir().unwrap();
    let (id, before, _) = legacy(root.path());
    let db = Connection::open(root.path().join(".refact/reviews/reviews.sqlite")).unwrap();
    let mut cached = before.clone();
    cached["context_intake"] = receipt("stack-cache-only");
    cached["tour"][0]["history"][0]["context_intake"] = receipt("stack-history-only");
    db.execute(
        "INSERT INTO stack_requests VALUES('member','cached','identity',?1)",
        [cached.to_string()],
    )
    .unwrap();
    let manifest = " { \"id\": \"stack\", \"owner_chat_id\": \"owner\", \"members\": [] } ";
    db.execute(
        "INSERT INTO stack_requests VALUES('manifest','cached','manifest-identity',?1)",
        [manifest],
    )
    .unwrap();
    let store = ReviewStore::open(root.path()).unwrap();
    let current = store.load(&id).unwrap();
    let text: String = db
        .query_row(
            "SELECT response FROM stack_requests WHERE scope='member'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let value: Value = serde_json::from_str(&text).unwrap();
    assert!(value.get("context_intake").is_none());
    assert!(value.get("tour_revision_proposals").is_none());
    assert!(value.pointer("/tour/0/history/0/context_intake").is_none());
    let response: Review = serde_json::from_value(value).unwrap();
    assert_eq!(
        response.tour[0].history[0].html,
        current.tour[0].history[0].html
    );
    assert_eq!(
        db.query_row(
            "SELECT response FROM stack_requests WHERE scope='manifest'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        manifest
    );
}
