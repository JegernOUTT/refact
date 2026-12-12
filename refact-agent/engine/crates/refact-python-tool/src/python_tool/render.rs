use serde_json::Value;
pub use refact_lsp::python_tool::render::cut;
fn cut_title(text: &str, cap: usize) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    if text.chars().count() <= cap {
        return Some(text.into());
    }
    Some(text.chars().take(cap - 1).chain(['…']).collect())
}
pub fn run_description(description: Option<&str>) -> Option<String> {
    cut_title(
        &description?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        160,
    )
}
pub fn code_preview(code: &str) -> Option<String> {
    let lines: Vec<&str> = code
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .filter(|l| !l.trim().is_empty())
        .collect();
    let first = lines.first()?.trim();
    let title = if first.starts_with('#')
        && !first.starts_with("#!")
        && !first.trim_start_matches('#').trim().is_empty()
    {
        Some(first)
    } else {
        const SKIP: [&str; 9] = [
            "#",
            "import ",
            "from ",
            "def ",
            "async def ",
            "class ",
            "@",
            "\"\"\"",
            "'''",
        ];
        lines
            .iter()
            .find(|l| !l.starts_with(char::is_whitespace) && !SKIP.iter().any(|p| l.starts_with(p)))
            .or_else(|| lines.iter().find(|l| !l.trim().starts_with('#')))
            .map(|l| l.trim())
    };
    cut_title(title?, 120)
}
pub fn run_labels(description: Option<&str>, code: &str) -> Value {
    let mut labels = serde_json::Map::new();
    if let Some(d) = run_description(description) {
        labels.insert("description".into(), d.into());
    }
    if let Some(c) = code_preview(code) {
        labels.insert("code_preview".into(), c.into());
    }
    Value::Object(labels)
}
/// The chat layer decides whether the complete model text fits inline.
pub fn render(result: &str, stdout: &str, extra: &Value, notices: &str, displays: &str) -> String {
    let mut error = None;
    let mut hint = None;
    let mut rest = String::new();
    if !extra["error"].is_null() {
        let e = &extra["error"];
        error = Some(format!(
            "Error: {}: {}",
            e["type"].as_str().unwrap_or("Error"),
            e["message"].as_str().unwrap_or("")
        ));
        hint = e["hint"].as_str().map(|h| format!("Hint: {h}"));
        let traceback = e["traceback"].as_str().unwrap_or("");
        if !traceback.is_empty() {
            rest.push_str(traceback);
            rest.push('\n');
        }
    }
    if let Some(calls) = extra["calls"].as_array().filter(|a| !a.is_empty()) {
        rest.push_str("Nested tool calls:\n");
        let mut previous_scope = None;
        for c in calls {
            let summary = c["summary"].as_str().unwrap_or("");
            let (detail, scope) = summary.rsplit_once('\n').unwrap_or(("", summary));
            let summary = if is_scope_banner(scope) {
                if previous_scope.replace(scope) == Some(scope) {
                    detail
                } else {
                    summary
                }
            } else {
                summary
            };
            rest.push_str(&format!(
                "- {}: {} ({} ms) {}\n",
                c["tool"].as_str().unwrap_or(""),
                c["status"].as_str().unwrap_or(""),
                c["duration_ms"],
                summary.replace('\n', " ")
            ));
        }
    }
    if let Some(llm) = extra.get("llm").filter(|v| v.is_object()) {
        rest.push_str(&format!(
            "Model calls: {} ({} input / {} output tokens; {})\n",
            llm["calls"],
            llm["input_tokens"],
            llm["output_tokens"],
            llm["models"]
                .as_array()
                .map(|m| m
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default()
        ));
    }
    if let Some(files) = extra["files_written"].as_array().filter(|a| !a.is_empty()) {
        rest.push_str("Files written:\n");
        for f in files {
            rest.push_str(&format!(
                "- {} ({} bytes)\n",
                f["path"].as_str().unwrap_or(""),
                f["bytes"]
            ));
        }
    }
    if !displays.is_empty() {
        if !rest.is_empty() {
            rest.push('\n');
        }
        rest.push_str(displays);
    }
    let mut state = Vec::new();
    let s = &extra["state"];
    if s["restored"] == true {
        state.push("State: restored from disk".to_string());
    }
    let limit = extra["status"] == "limit_exceeded";
    if let Some(reason) = s["reset_reason"].as_str() {
        if limit {
            state.push(format!("State: {reason}"));
        } else {
            state.push(format!("State: reset ({reason})"));
        }
    }
    for note in s["notes"].as_array().into_iter().flatten() {
        if let Some(note) = note.as_str() {
            state.push(format!("State: {note}"));
        }
    }
    if let Some(text) = s["not_saved"].as_str() {
        state.push(format!("State: {text}"));
    } else if s["pending"] == true {
        state.push("State: save pending".to_string());
    } else if s["persisted"] != true && !limit {
        state.push("State: not persisted".to_string());
    }
    let counts = &extra["call_counts"];
    if ["failed", "denied", "cancelled", "incomplete"]
        .iter()
        .any(|key| counts[*key].as_u64().unwrap_or(0) > 0)
    {
        let mut line = format!(
            "Nested tools: {} ok, {} failed, {} denied, {} cancelled",
            counts["ok"], counts["failed"], counts["denied"], counts["cancelled"]
        );
        if counts["incomplete"].as_u64().unwrap_or(0) > 0 {
            line.push_str(&format!(", {} incomplete", counts["incomplete"]));
        }
        state.push(line);
    }
    if let Some(note) = s["note"].as_str() {
        state.push(format!("State: {note}"));
    }
    let lead = error
        .into_iter()
        .chain(hint)
        .chain(state)
        .collect::<Vec<_>>()
        .join("\n");
    let mut text = notices.to_owned();
    let mut separator = "";
    for (heading, body) in [
        ("", lead.as_str()),
        ("Result:\n", result),
        ("Printed output:\n", stdout),
        ("", rest.trim_end()),
    ] {
        if !body.is_empty() {
            text.push_str(separator);
            text.push_str(heading);
            text.push_str(body);
            separator = "\n\n";
        }
    }
    text
}

pub(super) fn is_scope_banner(line: &str) -> bool {
    ["shell", "process"].iter().any(|tool| {
        line.starts_with(&format!(
            "⚠️ Worktree scope: {tool} cwd/workdir is enforced as '"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_scope_is_suppressed_without_hiding_diagnostics_or_a_change() {
        let calls = ["a", "a", "b", "a"].map(|path| json!({
            "tool":"shell", "status":"failed", "duration_ms":1,
            "summary":format!("not found\n⚠️ Worktree scope: shell cwd/workdir is enforced as '{path}'"),
            "args_preview":"private args"
        }));
        let extra = json!({"calls":calls, "state":{"persisted":true}});
        let text = render("", "", &extra, "", "");
        assert_eq!(text.matches("not found").count(), 4);
        assert_eq!(text.matches("Worktree scope:").count(), 3);
        assert!(text.contains("as 'b'"));
        assert!(!text.contains("private args"));
    }

    #[test]
    fn small_run_has_exact_rendering() {
        assert_eq!(
            render(
                "3",
                "hello\n",
                &serde_json::json!({"error":null,"state":{"persisted":true}}),
                "",
                "",
            ),
            "Result:\n3\n\nPrinted output:\nhello\n"
        );
    }
    #[test]
    fn run_titles_are_collapsed_and_cut_on_char_boundaries() {
        assert_eq!(
            run_description(Some("  Count   TODO\n\tmarkers ")).as_deref(),
            Some("Count TODO markers")
        );
        assert_eq!(run_description(Some(" \n ")), None);
        assert_eq!(run_description(None), None);
        let long = run_description(Some(&"é".repeat(400))).unwrap();
        assert_eq!(long.chars().count(), 160);
        assert_eq!(long, format!("{}…", "é".repeat(159)));
        assert_eq!(
            code_preview("\n   \n  x = 1  \ny = 2").as_deref(),
            Some("y = 2")
        );
        assert_eq!(code_preview(" \n\t\n"), None);
        let preview = code_preview(&"ж".repeat(121)).unwrap();
        assert_eq!(preview, format!("{}…", "ж".repeat(119)));
        assert_eq!(code_preview(&"ж".repeat(120)).unwrap(), "ж".repeat(120));
        assert_eq!(
            run_labels(Some("d"), "c"),
            serde_json::json!({"description":"d","code_preview":"c"})
        );
        assert_eq!(run_labels(None, ""), serde_json::json!({}));
    }
    #[test]
    fn llm_calls_are_listed_with_a_totals_line() {
        let extra = serde_json::json!({"error":null,"state":{"persisted":true},"calls":[{"tool":"llm","status":"ok","duration_ms":5,"summary":"m · 3 in / 1 out tokens"}],"llm":{"calls":1,"input_tokens":3,"output_tokens":1,"models":["m"]}});
        let text = render("", "", &extra, "", "");
        assert!(
            text.contains("- llm: ok (5 ms) m · 3 in / 1 out tokens\n"),
            "{text}"
        );
        assert!(
            text.contains("Model calls: 1 (3 input / 1 output tokens; m)"),
            "{text}"
        );
    }
    #[test]
    fn notices_error_and_state_lines_lead_and_long_output_cannot_cut_them() {
        let calls: Vec<Value> = (0..200)
            .map(|i| serde_json::json!({"tool":"cat","status":"ok","duration_ms":i,"summary":"s"}))
            .collect();
        let extra = serde_json::json!({"status":"failed","error":{"type":"ValueError","message":"boom","traceback":"t".repeat(5000)},"calls":calls,"state":{"persisted":false,"reset_reason":"Python snapshot digest mismatch"}});
        let notes = "shown to the user: table \"t\" (1 row × 1 column)";
        let text = render(
            "",
            &"o".repeat(100_000),
            &extra,
            "Background runs are not available in this chat.\n",
            notes,
        );
        assert!(text.ends_with(notes));
        assert!(
            text.starts_with("Background runs are not available in this chat.\nError: ValueError: boom\nState: reset (Python snapshot digest mismatch)\nState: not persisted\n\nPrinted output:\nooo"),
            "{text}"
        );
        assert!(text.contains("\n\ntttt"), "{text}");
    }
    #[test]
    fn start_notes_and_a_refused_save_are_state_lines_and_not_resets() {
        let extra = serde_json::json!({"error":null,"state":{"restored":false,"reset_reason":null,"persisted":false,"bytes":2000000,"not_saved":"not saved (state is 2.0 MB, over the limit 1.0 MB)","notes":["variables were not copied from chat a: why","2 artifacts were not copied from chat a: why"]}});
        assert_eq!(
            render("1", "", &extra, "", ""),
            "State: variables were not copied from chat a: why\nState: 2 artifacts were not copied from chat a: why\nState: not saved (state is 2.0 MB, over the limit 1.0 MB)\n\nResult:\n1"
        );
    }
    #[test]
    fn large_output_and_errors_survive_together_verbatim() {
        let result = "é😀".repeat(30_000);
        let stdout = "ж\n".repeat(50_000);
        let message = "error 日".repeat(10_000);
        let extra = json!({"error":{"type":"ValueError","message":message,"traceback":"trace"},"state":{"persisted":true}});
        assert_eq!(
            render(&result, &stdout, &extra, "", ""),
            format!("Error: ValueError: {message}\n\nResult:\n{result}\n\nPrinted output:\n{stdout}\n\ntrace")
        );
    }
    #[test]
    fn code_preview_selects_the_title_line() {
        let vectors: &[(&str, Option<&str>)] = &[
            (
                "# Count TODO markers\nimport os\nx = 1",
                Some("# Count TODO markers"),
            ),
            (
                "#!/usr/bin/env python\nimport os\nfrom a import b\n\nx = compute()\n",
                Some("x = compute()"),
            ),
            (
                "import os\n\ndef f():\n    return 1\n\nresult = f()\nprint(result)",
                Some("result = f()"),
            ),
            ("import os\nimport json", Some("import os")),
            ("#\n#  \nvalue = 1", Some("value = 1")),
            ("   \n\t\n", None),
            ("# only a comment", Some("# only a comment")),
            ("## Heading style\nx=1", Some("## Heading style")),
            (
                "\"\"\"Docstring\"\"\"\nimport os\nrows = load()",
                Some("rows = load()"),
            ),
            ("@decorator\ndef f(): pass\nawait f()", Some("await f()")),
            ("if x:\n    y = 1", Some("if x:")),
            ("# Title\r\nx = 1\r\n", Some("# Title")),
            ("x = 1  # trailing", Some("x = 1  # trailing")),
            ("  # indented comment\nx = 1", Some("# indented comment")),
            (
                "async def main():\n    pass\nawait main()",
                Some("await main()"),
            ),
            ("# a\n# b", Some("# a")),
            ("#!/bin/sh\n# note", None),
        ];
        for (i, (code, expected)) in vectors.iter().enumerate() {
            assert_eq!(code_preview(code).as_deref(), *expected, "vector {}", i + 1);
        }
    }
}
