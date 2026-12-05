// SK-19 owns the public module and matcher adapter. Test by path so this card
// does not modify lib.rs while the shared crate tree is being integrated.
#[path = "../src/fixture_eval.rs"]
mod fixture_eval;

use std::convert::Infallible;

use fixture_eval::*;
use refact_skills::{select_relevant_skills, CommandSource, SkillIndex};

fn fixtures() -> Vec<FixtureCase> {
    serde_json::from_str(include_str!("fixtures/skill_author_trigger_cases.json")).unwrap()
}

fn skills() -> [SkillIndex; 3] {
    [
        "review rust code inspect changelog",
        "polish prose review rust",
        "summarize markdown",
    ]
    .map(|description| SkillIndex {
        name: "review".into(),
        description: description.into(),
        argument_hint: None,
        user_invocable: true,
        disable_model_invocation: false,
        source: CommandSource::GlobalRefact,
    })
}

fn input<'a>(cases: &'a [FixtureCase], skills: &'a [SkillIndex; 3]) -> EvaluationInput<'a> {
    EvaluationInput {
        cases,
        draft: &skills[0],
        installed: Some(&skills[1]),
        baseline: Some(&skills[2]),
    }
}

fn observed(triggered: bool) -> TriggerObservation {
    TriggerObservation {
        triggered,
        metrics: None,
    }
}

#[test]
fn compares_versions_independently_with_the_existing_matcher() {
    let cases = fixtures();
    let skills = skills();
    let mut calls = Vec::new();
    let report = evaluate(input(&cases, &skills), |variant, skill, prompt| {
        calls.push((variant, prompt.to_owned()));
        // Test adapter: one in-memory snapshot, the same production library matcher.
        let matches = select_relevant_skills(std::slice::from_ref(skill), prompt, 1, 0.39);
        Ok::<_, Infallible>(observed(matches.contains(&skill.name)))
    })
    .unwrap();
    let expected_calls: Vec<_> = [Variant::Draft, Variant::Installed, Variant::Baseline]
        .into_iter()
        .flat_map(|variant| cases.iter().map(move |case| (variant, case.prompt.clone())))
        .collect();
    assert_eq!(calls, expected_calls);
    assert_eq!(
        report
            .variants
            .iter()
            .map(|row| (row.variant, row.passed, row.failed))
            .collect::<Vec<_>>(),
        [
            (Variant::Draft, 5, 2),
            (Variant::Installed, 4, 3),
            (Variant::Baseline, 3, 4)
        ]
    );
    assert_eq!(
        report.comparisons,
        [
            DraftComparison {
                reference: Variant::Installed,
                improved: vec!["unrelated-prose".into(), "changelog".into()],
                regressed: vec!["prose-review".into()],
            },
            DraftComparison {
                reference: Variant::Baseline,
                improved: vec!["z-review".into(), "changelog".into(), "a-rust".into()],
                regressed: vec!["markdown".into()],
            },
        ]
    );
    let result = &report.variants[1].cases[0];
    assert_eq!(result.id, "unrelated-prose");
    assert!(!result.should_trigger);
    assert!(result.triggered);
    assert!(!result.passed);
    assert!(report
        .variants
        .iter()
        .all(|variant| variant.metrics.is_none()));
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains("polish prose"));
    assert!(!json.contains("metrics"));
}

#[test]
fn supports_draft_only_and_baseline_without_installed() {
    let cases = fixtures();
    let skills = skills();
    let draft = EvaluationInput {
        installed: None,
        baseline: None,
        ..input(&cases, &skills)
    };
    let evaluate_inputs =
        |inputs| evaluate(inputs, |_, _, _| Ok::<_, Infallible>(observed(false))).unwrap();
    let report = evaluate_inputs(draft);
    assert_eq!(report.variants.len(), 1);
    assert_eq!(report.variants[0].passed, 2);
    assert!(report.comparisons.is_empty());
    let report = evaluate_inputs(EvaluationInput {
        baseline: Some(&skills[2]),
        ..draft
    });
    assert_eq!(report.variants[1].variant, Variant::Baseline);
    assert_eq!(
        report.comparisons,
        [DraftComparison {
            reference: Variant::Baseline,
            improved: vec![],
            regressed: vec![],
        }]
    );
}

#[test]
fn playback_agrees_with_callback_and_metrics_are_optional_and_exact() {
    let cases = fixtures();
    let skills = skills();
    let inputs = EvaluationInput {
        baseline: None,
        ..input(&cases[..3], &skills)
    };
    let mut rows = Vec::new();
    let report = evaluate(inputs, |variant, _, prompt| {
        let case = inputs.cases.iter().find(|c| c.prompt == prompt).unwrap();
        let metrics = match (variant, case.id.as_str()) {
            (Variant::Draft, "unrelated-prose") => Some(Metrics {
                latency_ms: Some(u32::MAX),
                input_tokens: Some(0),
                output_tokens: None,
            }),
            (Variant::Draft, "changelog") => Some(Metrics {
                latency_ms: Some(u32::MAX),
                input_tokens: None,
                output_tokens: Some(3),
            }),
            _ => None,
        };
        let observation = TriggerObservation {
            triggered: case.id == "z-review",
            metrics,
        };
        rows.push(RecordedObservation {
            variant,
            case_id: case.id.clone(),
            observation,
        });
        Ok::<_, Infallible>(observation)
    })
    .unwrap();
    rows.reverse();
    let replay = report_from_observations(inputs, &rows).unwrap();
    assert_eq!(report, replay);
    assert_eq!(
        serde_json::to_string(&report).unwrap(),
        serde_json::to_string(&replay).unwrap()
    );
    assert_eq!(report.variants[0].passed, 2);
    assert_eq!(
        report.variants[0].metrics,
        Some(MetricsSummary {
            latency_ms: Some(MetricTotal {
                samples: 2,
                total: 2 * u64::from(u32::MAX)
            }),
            input_tokens: Some(MetricTotal {
                samples: 1,
                total: 0
            }),
            output_tokens: Some(MetricTotal {
                samples: 1,
                total: 3
            }),
        })
    );
    assert_eq!(report.variants[1].metrics, None);
    assert!(report.comparisons[0].improved.is_empty());
    assert!(report.comparisons[0].regressed.is_empty());
}

#[test]
fn rejects_incomplete_or_inconsistent_observation_matrix() {
    let cases = fixtures();
    let skills = skills();
    let inputs = EvaluationInput {
        installed: None,
        baseline: None,
        ..input(&cases[..2], &skills)
    };
    let entry = RecordedObservation {
        variant: Variant::Draft,
        case_id: cases[0].id.clone(),
        observation: observed(false),
    };
    assert_eq!(
        report_from_observations(inputs, std::slice::from_ref(&entry)),
        Err(InvalidInput::MissingObservation {
            variant: Variant::Draft,
            case_index: 1
        })
    );
    assert_eq!(
        report_from_observations(inputs, &[entry.clone(), entry.clone()]),
        Err(InvalidInput::DuplicateObservation {
            index: 1
        })
    );
    assert_eq!(
        report_from_observations(inputs, &[entry.clone(), entry.clone(), entry.clone()]),
        Err(InvalidInput::ObservationCount)
    );
    for unexpected in [
        RecordedObservation {
            variant: Variant::Installed,
            ..entry.clone()
        },
        RecordedObservation {
            case_id: "not-in-fixture".into(),
            ..entry.clone()
        },
        RecordedObservation {
            case_id: "a".repeat(MAX_CASE_ID_BYTES + 1),
            ..entry.clone()
        },
    ] {
        assert_eq!(
            report_from_observations(inputs, &[entry.clone(), unexpected]),
            Err(InvalidInput::UnexpectedObservation {
                index: 1
            })
        );
    }
}

#[test]
fn checks_inputs_before_invoking_evaluator() {
    let cases = fixtures();
    let mut snapshots = skills();
    fn reject(inputs: EvaluationInput<'_>, expected: InvalidInput) {
        let result = evaluate(
            inputs,
            |_, _, _| -> Result<TriggerObservation, Infallible> {
                panic!("invalid input must not call the evaluator")
            },
        );
        assert!(matches!(result, Err(EvaluationError::InvalidInput(actual)) if actual == expected));
    }
    reject(input(&[], &snapshots), InvalidInput::CaseCount);
    reject(
        input(&vec![cases[0].clone(); MAX_CASES + 1], &snapshots),
        InvalidInput::CaseCount,
    );
    reject(
        input(&[cases[0].clone(), cases[0].clone()], &snapshots),
        InvalidInput::DuplicateCaseId {
            index: 1,
        },
    );
    for id in [
        String::new(),
        "with space".into(),
        "a".repeat(MAX_CASE_ID_BYTES + 1),
    ] {
        let invalid = [FixtureCase {
            id,
            ..cases[0].clone()
        }];
        reject(
            input(&invalid, &snapshots),
            InvalidInput::CaseId {
                index: 0,
            },
        );
    }
    for prompt in [" \t\n".into(), "🦊".repeat(MAX_PROMPT_BYTES / 4 + 1)] {
        let invalid = [FixtureCase {
            prompt,
            ..cases[0].clone()
        }];
        reject(
            input(&invalid, &snapshots),
            InvalidInput::Prompt {
                index: 0,
            },
        );
    }
    let over_total: Vec<_> = (0..=MAX_TOTAL_PROMPT_BYTES / MAX_PROMPT_BYTES)
        .map(|i| FixtureCase {
            id: format!("case-{i}"),
            prompt: "a".repeat(MAX_PROMPT_BYTES),
            should_trigger: false,
        })
        .collect();
    reject(
        input(&over_total, &snapshots),
        InvalidInput::TotalPromptBytes,
    );
    snapshots[2].description = "a".repeat(MAX_SKILL_DESCRIPTION_BYTES + 1);
    reject(
        input(&cases, &snapshots),
        InvalidInput::SkillDescription {
            variant: Variant::Baseline,
        },
    );
    snapshots[1].name = " ".into();
    reject(
        input(&cases, &snapshots),
        InvalidInput::SkillName {
            variant: Variant::Installed,
        },
    );
}

#[test]
fn evaluator_failure_is_not_a_negative_observation() {
    let cases = fixtures();
    let skills = skills();
    let mut count = 0;
    let result = evaluate(input(&cases, &skills), |_, _, _| {
        count += 1;
        if count == cases.len() + 1 {
            Err("fixture unavailable")
        } else {
            Ok(observed(false))
        }
    });
    assert_eq!(count, cases.len() + 1);
    assert!(matches!(
        result,
        Err(EvaluationError::Evaluator {
            variant: Variant::Installed,
            case_index: 0,
            source: "fixture unavailable",
        })
    ));
}
