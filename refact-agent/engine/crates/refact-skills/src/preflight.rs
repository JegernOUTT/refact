//! Declarative skill checks against a snapshot supplied by the engine.
//!
//! This is not a permission decision. It does not probe the host, execute
//! commands, resolve credentials, or interpret installation/config directives.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_yaml::Value;

/// An environment variable identifier, never an assignment or value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct EnvName(String);

impl EnvName {
    /// Accepts portable identifiers (`[A-Za-z_][A-Za-z0-9_]*`).
    pub fn new(name: &str) -> Option<Self> {
        let mut bytes = name.bytes();
        let first = bytes.next()?;
        ((first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_'))
        .then(|| Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Requirements {
    /// Informational, untrusted author prose. Never used to derive checks.
    pub compatibility: Option<String>,
    /// Alternative platforms; keys are exact, e.g. OpenClaw uses `win32`.
    pub platforms: Vec<String>,
    pub all_binaries: Vec<String>,
    pub any_binaries: Vec<String>,
    /// All named runtimes are required. These are identifiers, not commands or version rules.
    pub runtimes: Vec<String>,
    pub environment: Vec<EnvName>,
}

/// Identifies an invalid supported declaration without echoing the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct InvalidDeclaration {
    pub field: &'static str,
}

impl std::fmt::Display for InvalidDeclaration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Invalid prerequisite declaration: {}", self.field)
    }
}

impl std::error::Error for InvalidDeclaration {}

/// Read standard compatibility prose and the supported OpenClaw fields from
/// already-parsed `SKILL.md` frontmatter. Runtime declarations may be supplied
/// via the typed API or the Refact extension `requires.runtimes`.
/// `always`, `primaryEnv`, config checks, and installers are not preflight inputs.
/// A malformed supported check fails rather than silently becoming optional.
pub fn requirements_from_frontmatter(
    frontmatter: &Value,
) -> Result<Requirements, InvalidDeclaration> {
    let compatibility = frontmatter
        .get("compatibility")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);
    let metadata = mapping(Some(frontmatter), "metadata", "metadata")?;
    let openclaw = mapping(metadata, "openclaw", "metadata.openclaw")?;
    let requires = mapping(openclaw, "requires", "metadata.openclaw.requires")?;
    Ok(Requirements {
        compatibility,
        platforms: name_list(openclaw, "os", "metadata.openclaw.os", identifier)?,
        all_binaries: name_list(
            requires,
            "bins",
            "metadata.openclaw.requires.bins",
            identifier,
        )?,
        any_binaries: name_list(
            requires,
            "anyBins",
            "metadata.openclaw.requires.anyBins",
            identifier,
        )?,
        environment: name_list(
            requires,
            "env",
            "metadata.openclaw.requires.env",
            EnvName::new,
        )?,
        runtimes: name_list(
            requires,
            "runtimes",
            "metadata.openclaw.requires.runtimes",
            identifier,
        )?,
    })
}

fn mapping<'a>(
    parent: Option<&'a Value>,
    key: &str,
    field: &'static str,
) -> Result<Option<&'a Value>, InvalidDeclaration> {
    match parent.and_then(|value| value.get(key)) {
        None => Ok(None),
        Some(value) if value.is_mapping() => Ok(Some(value)),
        Some(_) => Err(InvalidDeclaration {
            field,
        }),
    }
}

fn name_list<T>(
    parent: Option<&Value>,
    key: &str,
    field: &'static str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Vec<T>, InvalidDeclaration> {
    let Some(value) = parent.and_then(|value| value.get(key)) else {
        return Ok(Vec::new());
    };
    value
        .as_sequence()
        .ok_or(InvalidDeclaration {
            field,
        })?
        .iter()
        .map(|value| {
            value.as_str().and_then(&parse).ok_or(InvalidDeclaration {
                field,
            })
        })
        .collect()
}

fn identifier(name: &str) -> Option<String> {
    (!name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.+".contains(&c)))
    .then(|| name.to_owned())
}

/// A fact about the intended execution environment, not necessarily the host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Observation {
    Present,
    Absent,
    #[default]
    Unknown,
}

/// Facts supplied by the caller. A key not supplied is `Unknown`, not `Absent`.
/// In particular, the environment map accepts only identifiers and presence states.
#[derive(Debug, Clone, Default)]
pub struct Observations {
    pub platforms: BTreeMap<String, Observation>,
    pub binaries: BTreeMap<String, Observation>,
    pub runtimes: BTreeMap<String, Observation>,
    pub environment: BTreeMap<EnvName, Observation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Met,
    Missing,
    Unknown,
}

/// Stable reason category for branch-specific diagnostics (e.g. a platform mismatch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    PlatformAnyOf,
    Binary,
    BinaryAnyOf,
    Runtime,
    Environment,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ObservedName {
    pub name: String,
    pub observation: Observation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub kind: CheckKind,
    pub status: Status,
    /// A singleton for an atomic check, or the alternatives in declaration order.
    pub names: Vec<ObservedName>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// `Missing` if any check is missing; otherwise `Unknown` if any is unknown.
    pub status: Status,
    pub checks: Vec<Check>,
    /// Display only. Not evaluated or parsed for prerequisite names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
}

/// Evaluate in stable order: platform alternatives, all-of binaries, any-of
/// binaries, runtimes, then environment. Within a check kind, the first
/// occurrence of each name wins. Empty lists impose no requirement.
pub fn evaluate(requirements: &Requirements, observations: &Observations) -> Report {
    let mut checks = Vec::new();
    let platforms = observe(
        &requirements.platforms,
        &observations.platforms,
        String::as_str,
    );
    if !platforms.is_empty() {
        checks.push(any_of(CheckKind::PlatformAnyOf, platforms));
    }
    checks.extend(individual(
        CheckKind::Binary,
        observe(
            &requirements.all_binaries,
            &observations.binaries,
            String::as_str,
        ),
    ));
    let any_binaries = observe(
        &requirements.any_binaries,
        &observations.binaries,
        String::as_str,
    );
    if !any_binaries.is_empty() {
        checks.push(any_of(CheckKind::BinaryAnyOf, any_binaries));
    }
    checks.extend(individual(
        CheckKind::Runtime,
        observe(
            &requirements.runtimes,
            &observations.runtimes,
            String::as_str,
        ),
    ));
    checks.extend(individual(
        CheckKind::Environment,
        observe(
            &requirements.environment,
            &observations.environment,
            EnvName::as_str,
        ),
    ));
    let status = if checks.iter().any(|check| check.status == Status::Missing) {
        Status::Missing
    } else if checks.iter().any(|check| check.status == Status::Unknown) {
        Status::Unknown
    } else {
        Status::Met
    };
    Report {
        status,
        checks,
        compatibility: requirements.compatibility.clone(),
    }
}

fn observe<T: Ord>(
    names: &[T],
    observations: &BTreeMap<T, Observation>,
    label: impl Fn(&T) -> &str,
) -> Vec<ObservedName> {
    let mut seen = BTreeSet::new();
    names
        .iter()
        .filter(|name| seen.insert(*name))
        .map(|name| ObservedName {
            name: label(name).to_owned(),
            observation: observations.get(name).copied().unwrap_or_default(),
        })
        .collect()
}

fn individual(kind: CheckKind, names: Vec<ObservedName>) -> impl Iterator<Item = Check> {
    names.into_iter().map(move |observed| Check {
        kind,
        status: match observed.observation {
            Observation::Present => Status::Met,
            Observation::Absent => Status::Missing,
            Observation::Unknown => Status::Unknown,
        },
        names: vec![observed],
    })
}

fn any_of(kind: CheckKind, names: Vec<ObservedName>) -> Check {
    let status = if names
        .iter()
        .any(|name| name.observation == Observation::Present)
    {
        Status::Met
    } else if names
        .iter()
        .any(|name| name.observation == Observation::Unknown)
    {
        Status::Unknown
    } else {
        Status::Missing
    };
    Check {
        kind,
        status,
        names,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_ext_common::frontmatter::parse_frontmatter_and_body;
    use serde_json::json;

    #[test]
    fn standard_compatibility_prose_is_informational() {
        let (frontmatter, _) = parse_frontmatter_and_body(
            "---\nname: example\ncompatibility: Requires Linux and cat\n\
             metadata: {author: example}\n---\nBody.",
        );
        let requirements = requirements_from_frontmatter(&frontmatter).unwrap();
        let report = evaluate(&requirements, &Observations::default());
        assert_eq!(report.status, Status::Met);
        assert!(report.checks.is_empty());
        assert_eq!(
            report.compatibility.as_deref(),
            Some("Requires Linux and cat")
        );
    }

    #[test]
    fn openclaw_metadata_and_typed_runtime_evaluate_in_declaration_order() {
        let (frontmatter, _) = parse_frontmatter_and_body(
            r#"---
name: example
compatibility: Optional network access
metadata:
  openclaw:
    os: [win32, linux, win32]
    requires:
      bins: [zeta, alpha, zeta]
      anyBins: [wget, curl, wget]
      env: [API_TOKEN, API_TOKEN]
      config: [option.enabled]
    always: true
    primaryEnv: ANOTHER_NAME
    install: [{kind: brew, formula: curl}]
---
Body."#,
        );
        let mut requirements = requirements_from_frontmatter(&frontmatter).unwrap();
        requirements.runtimes = vec!["python3".into(), "node".into()];
        let mut observations = Observations {
            platforms: [
                ("linux".into(), Observation::Absent),
                ("win32".into(), Observation::Absent),
            ]
            .into(),
            binaries: [
                ("alpha".into(), Observation::Present),
                ("curl".into(), Observation::Present),
                ("unrelated".into(), Observation::Absent),
            ]
            .into(),
            runtimes: [
                ("node".into(), Observation::Unknown),
                ("python3".into(), Observation::Present),
            ]
            .into(),
            environment: [(EnvName::new("API_TOKEN").unwrap(), Observation::Present)].into(),
        };
        let report = evaluate(&requirements, &observations);
        assert_eq!(report.status, Status::Missing);
        let actual: Vec<_> = report
            .checks
            .iter()
            .map(|check| {
                (
                    check.kind,
                    check.status,
                    check
                        .names
                        .iter()
                        .map(|entry| entry.name.as_str())
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            actual,
            vec![
                (
                    CheckKind::PlatformAnyOf,
                    Status::Missing,
                    vec!["win32", "linux"]
                ),
                (CheckKind::Binary, Status::Unknown, vec!["zeta"]),
                (CheckKind::Binary, Status::Met, vec!["alpha"]),
                (CheckKind::BinaryAnyOf, Status::Met, vec!["wget", "curl"]),
                (CheckKind::Runtime, Status::Met, vec!["python3"]),
                (CheckKind::Runtime, Status::Unknown, vec!["node"]),
                (CheckKind::Environment, Status::Met, vec!["API_TOKEN"]),
            ]
        );
        observations
            .platforms
            .insert("linux".into(), Observation::Present);
        assert_eq!(
            evaluate(&requirements, &observations).status,
            Status::Unknown
        );
        observations
            .binaries
            .insert("zeta".into(), Observation::Present);
        observations
            .runtimes
            .insert("node".into(), Observation::Present);
        assert_eq!(evaluate(&requirements, &observations).status, Status::Met);
    }

    #[test]
    fn alternatives_use_three_valued_or() {
        use Observation::{Absent, Present, Unknown};
        let requirements = Requirements {
            platforms: vec!["darwin".into(), "linux".into()],
            any_binaries: vec!["curl".into(), "wget".into()],
            ..Requirements::default()
        };
        for (a, b, expected) in [
            (Absent, Absent, Status::Missing),
            (Absent, Unknown, Status::Unknown),
            (Absent, Present, Status::Met),
            (Unknown, Absent, Status::Unknown),
            (Unknown, Unknown, Status::Unknown),
            (Unknown, Present, Status::Met),
            (Present, Absent, Status::Met),
            (Present, Unknown, Status::Met),
            (Present, Present, Status::Met),
        ] {
            let observations = Observations {
                platforms: [("darwin".into(), a), ("linux".into(), b)].into(),
                binaries: [("curl".into(), a), ("wget".into(), b)].into(),
                ..Observations::default()
            };
            let report = evaluate(&requirements, &observations);
            assert_eq!(report.status, expected, "{a:?}, {b:?}");
            for check in report.checks {
                assert_eq!(check.status, expected, "{a:?}, {b:?}");
                assert_eq!(check.names[0].observation, a);
                assert_eq!(check.names[1].observation, b);
            }
        }
    }

    #[test]
    fn absent_runtime_and_binary_are_actionable_even_with_unknown_platform() {
        let requirements = Requirements {
            platforms: vec!["linux".into()],
            all_binaries: vec!["pwd".into()],
            runtimes: vec!["node".into()],
            ..Requirements::default()
        };
        // Even names common to the test host are unknown unless observed by the caller.
        let report = evaluate(&requirements, &Observations::default());
        assert_eq!(report.status, Status::Unknown);
        assert!(report
            .checks
            .iter()
            .all(|check| check.status == Status::Unknown));

        let observations = Observations {
            binaries: [("pwd".into(), Observation::Absent)].into(),
            runtimes: [("node".into(), Observation::Absent)].into(),
            ..Observations::default()
        };
        let report = evaluate(&requirements, &observations);
        assert_eq!(report.status, Status::Missing);
        assert_eq!(report.checks[0].status, Status::Unknown);
        assert_eq!(report.checks[1].status, Status::Missing);
        assert_eq!(report.checks[2].status, Status::Missing);
    }

    #[test]
    fn environment_reports_only_declared_names_and_presence_states() {
        let name = |s| EnvName::new(s).unwrap();
        let requirements = Requirements {
            environment: vec![
                name("API_TOKEN"),
                name("MISSING_TOKEN"),
                name("UNCHECKED_TOKEN"),
            ],
            ..Requirements::default()
        };
        let observations = Observations {
            environment: [
                (name("API_TOKEN"), Observation::Present),
                (name("MISSING_TOKEN"), Observation::Absent),
                (name("UNRELATED_TOKEN"), Observation::Present),
            ]
            .into(),
            ..Observations::default()
        };
        let report = serde_json::to_value(evaluate(&requirements, &observations)).unwrap();
        assert_eq!(
            report,
            json!({
                "status": "missing",
                "checks": [
                    {"kind": "environment", "status": "met", "names": [{"name": "API_TOKEN", "observation": "present"}]},
                    {"kind": "environment", "status": "missing", "names": [{"name": "MISSING_TOKEN", "observation": "absent"}]},
                    {"kind": "environment", "status": "unknown", "names": [{"name": "UNCHECKED_TOKEN", "observation": "unknown"}]}
                ]
            })
        );
    }

    #[test]
    fn malformed_requirements_do_not_leak_values_or_become_optional() {
        let secret = "test-value-only";
        let assignment = format!("API_TOKEN={secret}");
        assert!(EnvName::new(&assignment).is_none());
        for (body, field) in [
            (format!("env: [{assignment}]"), "env"),
            (format!("env: {{API_TOKEN: {secret}}}"), "env"),
            (format!("bins: [{secret}, 42]"), "bins"),
            (format!("anyBins: {secret}"), "anyBins"),
        ] {
            let yaml = format!("metadata: {{openclaw: {{requires: {{{body}}}}}}}");
            let invalid =
                requirements_from_frontmatter(&serde_yaml::from_str(&yaml).unwrap()).unwrap_err();
            let expected = format!("metadata.openclaw.requires.{field}");
            assert_eq!(
                serde_json::to_value(invalid).unwrap(),
                json!({ "field": expected })
            );
            assert!(!format!("{invalid} {invalid:?}").contains(secret));
        }
    }
}
