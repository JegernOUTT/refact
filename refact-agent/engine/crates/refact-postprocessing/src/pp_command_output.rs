use std::collections::HashMap;
use serde_json::Value;
use regex::Regex;

pub use refact_core::chat_types::OutputFilter;

pub fn parse_output_filter_args(
    args: &HashMap<String, Value>,
    default: &OutputFilter,
) -> OutputFilter {
    let grep = args
        .get("output_filter")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let limit_lines = args.get("output_limit").and_then(|v| match v {
        Value::String(s) => s.parse().ok(),
        _ => v.as_u64().and_then(|n| usize::try_from(n).ok()),
    });
    OutputFilter {
        limit_lines: limit_lines.unwrap_or(usize::MAX),
        grep: grep.to_owned(),
        grep_context_lines: default.grep_context_lines,
        valuable_top_or_bottom: default.valuable_top_or_bottom.clone(),
        skip: grep.is_empty() && limit_lines.is_none(),
        ..OutputFilter::no_limits()
    }
}

pub fn output_mini_postprocessing(filter: &OutputFilter, output: &str) -> String {
    if filter.skip
        || (filter.limit_lines == usize::MAX
            && filter.limit_chars == usize::MAX
            && filter.limit_tokens.is_none()
            && filter.grep.is_empty()
            && filter.remove_from_output.is_empty())
    {
        return output.to_string();
    }

    let lines: Vec<&str> = output.lines().collect();
    if lines.is_empty() {
        return output.to_string();
    }

    let mut ratings: Vec<f64> = vec![0.0; lines.len()];
    let mut approve: Vec<bool> = vec![false; lines.len()];

    if filter.valuable_top_or_bottom == "bottom" {
        for i in 0..lines.len() {
            ratings[i] += 0.9 * ((i + 1) as f64) / lines.len() as f64;
        }
    } else {
        for i in 0..lines.len() {
            ratings[i] += 0.9 * (lines.len() - i) as f64 / lines.len() as f64;
        }
    }

    if !filter.grep.is_empty() {
        if let Ok(re) = Regex::new(&filter.grep) {
            ratings.fill(0.0);
            for (i, line) in lines.iter().enumerate() {
                if re.is_match(line) {
                    // A requested match must survive before its surrounding context
                    // consumes the output budget.
                    ratings[i] = 2.0;
                    for j in 1..=filter.grep_context_lines.min(lines.len()) {
                        if i >= j {
                            ratings[i - j] = ratings[i - j].max(1.0);
                        }
                        if i + j < lines.len() {
                            ratings[i + j] = ratings[i + j].max(1.0);
                        }
                    }
                }
            }
        }
    }

    let mut line_indices: Vec<usize> = (0..lines.len()).collect();
    line_indices.sort_by(|&a, &b| {
        ratings[b]
            .partial_cmp(&ratings[a])
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let remove_re = if !filter.remove_from_output.is_empty() {
        Regex::new(&filter.remove_from_output).ok()
    } else {
        None
    };

    let byte_limit = filter
        .limit_tokens
        .map(|tokens| tokens.saturating_mul(4))
        .unwrap_or(usize::MAX)
        .min(filter.limit_chars);
    let has_matches = ratings.iter().any(|rating| *rating >= 2.0);
    let mut selected_lengths = vec![0; lines.len()];
    let mut current_lines = 0;
    let mut current_chars = 0;

    for &index in &line_indices {
        if current_lines >= filter.limit_lines || current_chars >= byte_limit {
            break;
        }
        let dominated = remove_re
            .as_ref()
            .map_or(false, |re| re.is_match(lines[index]));
        if !dominated && ratings[index] > 0.0 {
            // Do not spend the remaining budget on a partial context line:
            // rendering it before a later match could push that match out again.
            // Keep clipping for the highest-priority line, including single-line output.
            if has_matches
                && ratings[index] < 2.0
                && current_chars
                    .saturating_add(lines[index].len())
                    .saturating_add(1)
                    > byte_limit / 2
            {
                continue;
            }
            approve[index] = true;
            current_lines += 1;
            let mut end = lines[index]
                .len()
                .min(byte_limit.saturating_sub(current_chars));
            while !lines[index].is_char_boundary(end) {
                end -= 1;
            }
            selected_lengths[index] = end;
            current_chars += end.saturating_add(1);
        }
    }

    let mut result = String::new();
    let mut skipped_lines = 0;
    let mut total_skipped = 0;
    for (i, &line) in lines.iter().enumerate() {
        if approve[i] {
            if skipped_lines > 0 {
                result.push_str(&format!("...{} lines skipped...\n", skipped_lines));
                total_skipped += skipped_lines;
                skipped_lines = 0;
            }
            result.push_str(&line[..selected_lengths[i]]);
            result.push('\n');
        } else {
            skipped_lines += 1;
        }
    }
    if skipped_lines > 0 {
        result.push_str(&format!("...{} lines skipped...\n", skipped_lines));
        total_skipped += skipped_lines;
    }
    if total_skipped > 0 {
        let filter_desc = if !filter.grep.is_empty() {
            format!(
                "grep: '{}'",
                filter.grep.chars().take(30).collect::<String>()
            )
        } else {
            format!("keep: {}", filter.valuable_top_or_bottom)
        };
        result.push_str(&format!(
            "⚠️ {} lines filtered (limit: {}, {}). 💡 Use output_limit:'all' or adjust output_filter\n",
            total_skipped, filter.limit_lines, filter_desc
        ));
    }
    if result.len() > byte_limit
        || lines
            .iter()
            .enumerate()
            .any(|(i, line)| approve[i] && selected_lengths[i] < line.len())
    {
        let marker = "\n[truncated]\n";
        let mut end = result.len().min(byte_limit.saturating_sub(marker.len()));
        while !result.is_char_boundary(end) {
            end -= 1;
        }
        result.truncate(end);
        if marker.len() <= byte_limit {
            result.push_str(marker);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_long_line_respects_character_and_token_budgets() {
        let output = "界".repeat(42_000);
        let mut filter = OutputFilter {
            limit_lines: 40,
            limit_chars: 100,
            limit_tokens: None,
            skip: false,
            ..Default::default()
        };
        let result = output_mini_postprocessing(&filter, &output);
        assert!(result.len() <= 100);
        assert!(result.ends_with("[truncated]\n"));
        filter.limit_chars = 1000;
        filter.limit_tokens = Some(50);
        let result = output_mini_postprocessing(&filter, &output);
        assert!(result.len() > 50);
        assert!(result.len() <= 200);
        assert!(result.ends_with("[truncated]\n"));
    }

    #[test]
    fn explicit_line_or_regex_selection_has_no_hidden_character_budget() {
        let long = "界".repeat(40_000);
        let output = format!("{long}\n{}hit\n", "unrelated\n".repeat(100));
        let default = OutputFilter::default();
        let all = parse_output_filter_args(&HashMap::new(), &default);
        assert_eq!(output_mini_postprocessing(&all, &output), output);
        let first = parse_output_filter_args(
            &HashMap::from([("output_limit".into(), Value::from("1"))]),
            &default,
        );
        let selected = output_mini_postprocessing(&first, &output);
        assert!(selected.starts_with(&long));
        assert!(!selected.contains("hit"));
        let grep = parse_output_filter_args(
            &HashMap::from([("output_filter".into(), Value::from("hit"))]),
            &default,
        );
        let selected = output_mini_postprocessing(&grep, &output);
        assert!(selected.contains("hit\n"));
        assert!(!selected.contains(&long));
    }

    #[test]
    fn test_cmdline_output_filter() {
        let output_to_filter = r#"line1
line2
line3
line4
line5
line6
"#;

        let result = output_mini_postprocessing(
            &OutputFilter {
                limit_lines: 2,
                limit_chars: 1000,
                valuable_top_or_bottom: "top".to_string(),
                grep: "".to_string(),
                grep_context_lines: 1,
                remove_from_output: "".to_string(),
                limit_tokens: Some(8000),
                skip: false,
            },
            output_to_filter,
        );
        assert!(result.contains("line1\nline2\n"));
        assert!(result.contains("4 lines"));
        assert!(result.contains("⚠️"));

        let result = output_mini_postprocessing(
            &OutputFilter {
                limit_lines: 2,
                limit_chars: 1000,
                valuable_top_or_bottom: "bottom".to_string(),
                grep: "".to_string(),
                grep_context_lines: 1,
                remove_from_output: "".to_string(),
                limit_tokens: Some(8000),
                skip: false,
            },
            output_to_filter,
        );
        assert!(result.contains("line5\nline6\n"));
        assert!(result.contains("4 lines"));

        let result = output_mini_postprocessing(
            &OutputFilter {
                limit_lines: 3,
                limit_chars: 1000,
                valuable_top_or_bottom: "".to_string(),
                grep: "line4".to_string(),
                grep_context_lines: 1,
                remove_from_output: "".to_string(),
                limit_tokens: Some(8000),
                skip: false,
            },
            output_to_filter,
        );
        assert!(result.contains("line3\nline4\nline5\n"));
        assert!(result.contains("⚠️"));

        let result = output_mini_postprocessing(
            &OutputFilter {
                limit_lines: 100,
                limit_chars: 8000,
                skip: false,
                valuable_top_or_bottom: "bottom".to_string(),
                ..Default::default()
            },
            output_to_filter,
        );
        assert_eq!(result, "line1\nline2\nline3\nline4\nline5\nline6\n");
    }
}
