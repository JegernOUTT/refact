//! Manifest templates for apps built on typed datasets and domain tools.

use crate::AppManifest;
use serde_json::json;
use uuid::Uuid;

/// The project recipe the Test Explorer proposes to run. The host registry decides what it
/// runs; it takes no arguments.
pub const TEST_EXPLORER_RECIPE_ID: &str = "tests.run";

/// The Test Explorer manifest: a `tests` dataset holding the latest result of each test,
/// query tools to list, rank and summarize them, transforms that record reported results,
/// and a proposal-only tool for the project's test recipe. UI files are not included.
pub fn test_explorer_manifest(app_id: Uuid, name: &str) -> Result<AppManifest, String> {
    let status_map = json!({
        "passed": "passed", "pass": "passed", "ok": "passed", "success": "passed",
        "failed": "failed", "fail": "failed", "failure": "failed",
        "skipped": "skipped", "skip": "skipped", "ignored": "skipped",
        "error": "error", "errored": "error"
    });
    let result_map = json!({
        "id": {"from": "id"},
        "suite": {"from": "suite"},
        "name": {"from": "name"},
        "status": {"from": "status", "values": status_map},
        "duration_ms": {"from": "duration_ms"},
        "file": {"from": "file"},
        "line": {"from": "line"},
        "message": {"from": "message"},
        "updated_at": {"param": "reported_at"}
    });
    let reported_at = json!({
        "name": "reported_at", "type": "integer",
        "description": "When the results were produced, in Unix epoch milliseconds"
    });
    let statuses = json!(["passed", "failed", "skipped", "error"]);
    let manifest: AppManifest = serde_json::from_value(json!({
        "schema_version": 1,
        "app_id": app_id,
        "name": name,
        "description": "Browse, filter and summarize the project's test results.",
        "icon": "lucide:check-square",
        "sources": [{"source_id":"results", "channel":"test_reports",
            "driver":{"type":"internal", "topic":"tests.results"},
            "permissions":[{"type":"internal","topic":"tests.results"}]}],
        "datasets": [{
            "dataset_id": "tests",
            "description": "The latest known result of each test",
            "primary_key": "id",
            "max_rows": 20000,
            "fields": [
                {"name": "id", "type": "string", "required": true, "max_length": 1024,
                    "description": "Stable test identifier, such as suite::name"},
                {"name": "suite", "type": "string", "max_length": 512},
                {"name": "name", "type": "string", "required": true, "max_length": 1024},
                {"name": "status", "type": "enum", "required": true, "values": statuses},
                {"name": "duration_ms", "type": "integer", "min": 0},
                {"name": "file", "type": "string", "max_length": 1024},
                {"name": "line", "type": "integer", "min": 0},
                {"name": "message", "type": "string", "max_length": 8192,
                    "description": "Failure, error or skip message"},
                {"name": "updated_at", "type": "timestamp"}
            ]
        }],
        "tools": [
            {
                "tool_id": "list_tests",
                "description": "List recorded tests, failures first, optionally by status, suite or name text.",
                "parameters": [
                    {"name": "status", "type": "enum", "values": statuses},
                    {"name": "suite", "type": "string", "max_length": 512},
                    {"name": "search", "type": "string", "max_length": 256,
                        "description": "Case-insensitive text within the test name"}
                ],
                "operation": {"type": "query", "dataset_id": "tests", "query": {
                    "filter": {"op": "and", "filters": [
                        {"op": "eq", "field": "status", "value": {"param": "status"}},
                        {"op": "eq", "field": "suite", "value": {"param": "suite"}},
                        {"op": "contains", "field": "name", "value": {"param": "search"}}
                    ]},
                    "sort": [
                        {"field": "status"}, {"field": "suite"}, {"field": "name"}
                    ],
                    "limit": 100
                }}
            },
            {
                "tool_id": "slowest_tests",
                "description": "Rank tests with a recorded duration from slowest, optionally by status.",
                "parameters": [{"name": "status", "type": "enum", "values": statuses}],
                "operation": {"type": "query", "dataset_id": "tests", "query": {
                    "filter": {"op": "and", "filters": [
                        {"op": "exists", "field": "duration_ms"},
                        {"op": "eq", "field": "status", "value": {"param": "status"}}
                    ]},
                    "sort": [{"field": "duration_ms", "direction": "desc"}],
                    "fields": ["suite", "name", "status", "duration_ms", "file", "line"],
                    "limit": 20
                }}
            },
            {
                "tool_id": "test_summary",
                "description": "Count tests and total their duration by status, optionally within one suite.",
                "parameters": [{"name": "suite", "type": "string", "max_length": 512}],
                "operation": {"type": "query", "dataset_id": "tests", "query": {
                    "filter": {"op": "eq", "field": "suite", "value": {"param": "suite"}},
                    "aggregate": {"group_by": ["status"], "metrics": [
                        {"op": "count", "as": "tests"},
                        {"op": "sum", "field": "duration_ms", "as": "total_duration_ms"},
                        {"op": "max", "field": "duration_ms", "as": "slowest_ms"}
                    ]}
                }}
            },
            {
                "tool_id": "record_results",
                "description": "Record reported test results, updating tests by id and keeping all others.",
                "parameters": [reported_at],
                "operation": {"type": "transform", "dataset_id": "tests", "mode": "upsert",
                    "map": result_map}
            },
            {
                "tool_id": "replace_results",
                "description": "Replace every recorded result with a complete reported test run.",
                "parameters": [reported_at],
                "operation": {"type": "transform", "dataset_id": "tests", "mode": "replace",
                    "map": result_map}
            },
            {
                "tool_id": "run_tests",
                "description": "Propose running the project's registered test recipe. The user confirms it; results are recorded with record_results.",
                "operation": {"type": "recipe", "recipe_id": TEST_EXPLORER_RECIPE_ID,
                    "output_tool": "record_results"}
            }
        ]
    }))
    .map_err(|e| e.to_string())?;
    manifest.validate()?;
    Ok(manifest)
}
