//! Offline trigger-fixture comparison for Skill Author.
//!
//! The caller supplies in-memory skill indexes and a local evaluator, or supplies
//! recorded observations. This module does not discover skills, run the matcher,
//! execute skill content, call tools or providers, or write files. A pass means only
//! that the observed trigger decision matched the fixture expectation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::SkillIndex;

pub const MAX_CASES: usize = 128;
pub const MAX_CASE_ID_BYTES: usize = 64;
pub const MAX_PROMPT_BYTES: usize = 8 * 1024;
pub const MAX_TOTAL_PROMPT_BYTES: usize = 256 * 1024;
pub const MAX_SKILL_NAME_BYTES: usize = 256;
pub const MAX_SKILL_DESCRIPTION_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureCase {
    /// A unique, case-sensitive label using ASCII letters, digits, `.`, `_` or `-`.
    pub id: String,
    /// The message supplied unchanged to the evaluator.
    pub prompt: String,
    /// `true` for a positive trigger case, `false` for a negative case.
    pub should_trigger: bool,
    /// Optional literal substring assertion, scored only in the model lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_contains: Option<String>,
    /// Optional trusted workflow startup mode; otherwise test automatic prompt matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_mode: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Variant {
    Draft,
    Installed,
    Baseline,
}

/// The caller decides which revisions to compare. Neither comparison requires
/// that the indexes have the same name. Omit `installed` for a brand-new skill.
/// Only the name and description are validated; provenance comes from the caller.
#[derive(Debug, Clone, Copy)]
pub struct EvaluationInput<'a> {
    pub cases: &'a [FixtureCase],
    pub draft: &'a SkillIndex,
    pub installed: Option<&'a SkillIndex>,
    pub baseline: Option<&'a SkillIndex>,
}

impl<'a> EvaluationInput<'a> {
    fn variants(self) -> impl Iterator<Item = (Variant, &'a SkillIndex)> {
        [
            (Variant::Draft, Some(self.draft)),
            (Variant::Installed, self.installed),
            (Variant::Baseline, self.baseline),
        ]
        .into_iter()
        .filter_map(|(variant, skill)| Some((variant, skill?)))
    }

    pub fn validate(self) -> Result<(), InvalidInput> {
        if self.cases.is_empty() || self.cases.len() > MAX_CASES {
            return Err(InvalidInput::CaseCount);
        }
        let mut ids = BTreeSet::new();
        let mut prompt_bytes = 0;
        for (index, case) in self.cases.iter().enumerate() {
            if !valid_case_id(&case.id) {
                return Err(InvalidInput::CaseId {
                    index,
                });
            }
            if !ids.insert(&case.id) {
                return Err(InvalidInput::DuplicateCaseId {
                    index,
                });
            }
            if !bounded_text(&case.prompt, MAX_PROMPT_BYTES) {
                return Err(InvalidInput::Prompt {
                    index,
                });
            }
            if case
                .output_contains
                .as_ref()
                .is_some_and(|s| !bounded_text(s, 512))
                || case
                    .workflow_mode
                    .as_ref()
                    .is_some_and(|s| !valid_case_id(s))
            {
                return Err(InvalidInput::FixtureOption {
                    index,
                });
            }
            prompt_bytes += case.prompt.len();
            if prompt_bytes > MAX_TOTAL_PROMPT_BYTES {
                return Err(InvalidInput::TotalPromptBytes);
            }
        }
        for (variant, skill) in self.variants() {
            if !bounded_text(&skill.name, MAX_SKILL_NAME_BYTES) {
                return Err(InvalidInput::SkillName {
                    variant,
                });
            }
            if !bounded_text(&skill.description, MAX_SKILL_DESCRIPTION_BYTES) {
                return Err(InvalidInput::SkillDescription {
                    variant,
                });
            }
        }
        Ok(())
    }
}

fn bounded_text(value: &str, max_bytes: usize) -> bool {
    value.len() <= max_bytes && !value.trim().is_empty()
}

fn valid_case_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CASE_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// Caller-provided telemetry. The core measures nothing itself, and metrics
/// never affect pass/fail. Missing measurements are not counted as zeros.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metrics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerObservation {
    pub triggered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_passed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<Metrics>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedObservation {
    pub variant: Variant,
    pub case_id: String,
    pub observation: TriggerObservation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvaluationReport {
    /// Ordered draft, installed (if supplied), baseline (if supplied).
    pub variants: Vec<VariantReport>,
    /// Ordered installed then baseline. Each comparison treats draft as the candidate.
    pub comparisons: Vec<DraftComparison>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VariantReport {
    pub variant: Variant,
    pub passed: usize,
    pub failed: usize,
    /// In fixture order. Prompts and skill descriptions are not echoed into reports.
    pub cases: Vec<CaseResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<MetricsSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CaseResult {
    pub id: String,
    pub should_trigger: bool,
    pub triggered: bool,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_passed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<Metrics>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MetricsSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<MetricTotal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<MetricTotal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<MetricTotal>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MetricTotal {
    pub samples: usize,
    pub total: u64,
}

impl MetricsSummary {
    fn add(&mut self, metrics: Metrics) {
        fn add_sample(total: &mut Option<MetricTotal>, sample: Option<u32>) {
            if let Some(sample) = sample {
                let total = total.get_or_insert_with(MetricTotal::default);
                total.samples += 1;
                total.total += u64::from(sample);
            }
        }
        add_sample(&mut self.latency_ms, metrics.latency_ms);
        add_sample(&mut self.input_tokens, metrics.input_tokens);
        add_sample(&mut self.output_tokens, metrics.output_tokens);
    }
}

/// A diff of fixture outcomes. Lists retain fixture order and omit unchanged cases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DraftComparison {
    pub reference: Variant,
    /// Failed in the reference, passed in the draft.
    pub improved: Vec<String>,
    /// Passed in the reference, failed in the draft.
    pub regressed: Vec<String>,
}

/// Validation failures report bounded indices/labels, not raw prompt contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidInput {
    CaseCount,
    CaseId { index: usize },
    DuplicateCaseId { index: usize },
    Prompt { index: usize },
    TotalPromptBytes,
    FixtureOption { index: usize },
    SkillName { variant: Variant },
    SkillDescription { variant: Variant },
    ObservationCount,
    UnexpectedObservation { index: usize },
    DuplicateObservation { index: usize },
    MissingObservation { variant: Variant, case_index: usize },
}

impl fmt::Display for InvalidInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CaseCount => write!(f, "expected between 1 and {MAX_CASES} fixture cases"),
            Self::CaseId { index } => write!(f, "invalid id for fixture case at index {index}"),
            Self::DuplicateCaseId { index } => write!(f, "duplicate fixture id at index {index}"),
            Self::Prompt { index } => write!(f, "fixture prompt at index {index} is blank or exceeds {MAX_PROMPT_BYTES} bytes"),
            Self::FixtureOption { index } => write!(f, "invalid output assertion or workflow mode at fixture index {index}"),
            Self::TotalPromptBytes => write!(f, "fixture prompts exceed {MAX_TOTAL_PROMPT_BYTES} total bytes"),
            Self::SkillName { variant } => write!(f, "{variant:?} skill name is blank or exceeds {MAX_SKILL_NAME_BYTES} bytes"),
            Self::SkillDescription { variant } => write!(f, "{variant:?} skill description is blank or exceeds {MAX_SKILL_DESCRIPTION_BYTES} bytes"),
            Self::ObservationCount => write!(f, "more observations than enabled variant/case pairs"),
            Self::UnexpectedObservation { index } => write!(f, "observation at index {index} does not refer to an enabled variant and fixture case"),
            Self::DuplicateObservation { index } => write!(f, "duplicate observation at index {index}"),
            Self::MissingObservation { variant, case_index } => write!(f, "missing {variant:?} observation for fixture case at index {case_index}"),
        }
    }
}

impl std::error::Error for InvalidInput {}

#[derive(Debug)]
pub enum EvaluationError<E> {
    InvalidInput(InvalidInput),
    Evaluator {
        variant: Variant,
        case_index: usize,
        source: E,
    },
}

impl<E: fmt::Display> fmt::Display for EvaluationError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(error) => error.fmt(f),
            Self::Evaluator {
                variant,
                case_index,
                source,
            } => write!(
                f,
                "{variant:?} evaluator failed for fixture case at index {case_index}: {source}"
            ),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for EvaluationError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidInput(error) => Some(error),
            Self::Evaluator {
                source, ..
            } => Some(source),
        }
    }
}

/// Validate all inputs before calling the evaluator. Call it once per variant/case,
/// in variant order then fixture order, and stop at its first error. Only the prompt
/// (not the expected outcome) is passed as test data. The evaluator is responsible
/// for isolating each variant from the other versions and for remaining offline.
pub fn evaluate<E>(
    input: EvaluationInput<'_>,
    mut evaluator: impl FnMut(Variant, &SkillIndex, &str) -> Result<TriggerObservation, E>,
) -> Result<EvaluationReport, EvaluationError<E>> {
    input.validate().map_err(EvaluationError::InvalidInput)?;
    build_report(input, |variant, skill, index, case| {
        evaluator(variant, skill, &case.prompt).map_err(|source| EvaluationError::Evaluator {
            variant,
            case_index: index,
            source,
        })
    })
}

/// Compare precomputed observations. Provide exactly one observation per enabled
/// variant/case; explicit `triggered: false` is distinct from missing data. The
/// observation order need not match the fixture order. The core bounds in-memory
/// input; callers that deserialize fixtures should limit raw payload sizes too.
pub fn report_from_observations(
    input: EvaluationInput<'_>,
    observations: &[RecordedObservation],
) -> Result<EvaluationReport, InvalidInput> {
    input.validate()?;
    let variants: BTreeSet<_> = input.variants().map(|(variant, _)| variant).collect();
    if observations.len() > variants.len() * input.cases.len() {
        return Err(InvalidInput::ObservationCount);
    }
    let ids: BTreeSet<_> = input.cases.iter().map(|case| case.id.as_str()).collect();
    let mut indexed = BTreeMap::new();
    for (index, row) in observations.iter().enumerate() {
        if !variants.contains(&row.variant)
            || row.case_id.len() > MAX_CASE_ID_BYTES
            || !ids.contains(row.case_id.as_str())
        {
            return Err(InvalidInput::UnexpectedObservation {
                index,
            });
        }
        if indexed
            .insert((row.variant, row.case_id.as_str()), row.observation)
            .is_some()
        {
            return Err(InvalidInput::DuplicateObservation {
                index,
            });
        }
    }
    build_report(input, |variant, _, case_index, case| {
        indexed
            .get(&(variant, case.id.as_str()))
            .copied()
            .ok_or(InvalidInput::MissingObservation {
                variant,
                case_index,
            })
    })
}

fn build_report<E>(
    input: EvaluationInput<'_>,
    mut observe: impl FnMut(Variant, &SkillIndex, usize, &FixtureCase) -> Result<TriggerObservation, E>,
) -> Result<EvaluationReport, E> {
    let mut variants = Vec::new();
    for (variant, skill) in input.variants() {
        let mut cases = Vec::with_capacity(input.cases.len());
        let mut passed = 0;
        let mut metrics = MetricsSummary::default();
        for (index, case) in input.cases.iter().enumerate() {
            let observation = observe(variant, skill, index, case)?;
            let output_passed = case.output_contains.as_ref().and(observation.output_passed);
            let case_passed =
                observation.triggered == case.should_trigger && output_passed != Some(false);
            passed += usize::from(case_passed);
            if let Some(measured) = observation.metrics {
                metrics.add(measured);
            }
            cases.push(CaseResult {
                id: case.id.clone(),
                should_trigger: case.should_trigger,
                triggered: observation.triggered,
                passed: case_passed,
                output_passed,
                metrics: observation.metrics,
            });
        }
        variants.push(VariantReport {
            variant,
            passed,
            failed: cases.len() - passed,
            cases,
            metrics: (metrics != MetricsSummary::default()).then_some(metrics),
        });
    }
    let draft = &variants[0]; // EvaluationInput always has a draft and enumerates it first.
    let comparisons = variants[1..]
        .iter()
        .map(|reference| {
            let mut diff = DraftComparison {
                reference: reference.variant,
                improved: Vec::new(),
                regressed: Vec::new(),
            };
            for (draft_case, reference_case) in draft.cases.iter().zip(&reference.cases) {
                match (draft_case.passed, reference_case.passed) {
                    (true, false) => diff.improved.push(draft_case.id.clone()),
                    (false, true) => diff.regressed.push(draft_case.id.clone()),
                    _ => (),
                }
            }
            diff
        })
        .collect();
    Ok(EvaluationReport {
        variants,
        comparisons,
    })
}
