//! Whether the verifier's record lets a planner's merge pass without a warning. Moved down from
//! `tools::tool_task_merge_agent` (now in `refact-agents-rt`): the verifier's tests pin this
//! contract too.

use super::verifier::outcome_is_infrastructure;

fn render_concern_list(concerns: &[String]) -> String {
    if concerns.is_empty() {
        "- verifier did not pass and recorded no concerns".to_string()
    } else {
        concerns
            .iter()
            .map(|concern| format!("- {}", concern))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn verifier_failed_warning(card_id: &str, concerns: &[String]) -> String {
    format!(
        "**Verification FAILED** for card {}: the verifier recorded genuine verification failures, but the work was merged anyway because merges are never blocked by verification. Review and fix these failures (for example with a follow-up card). Concerns:\n{}",
        card_id,
        render_concern_list(concerns)
    )
}

fn verifier_unverified_warning(card_id: &str, reason: &str, concerns: &[String]) -> String {
    format!(
        "Card {} was not verified ({}); the work was merged anyway because merges are never blocked by verification. Review the merged code. Concerns:\n{}",
        card_id,
        reason,
        render_concern_list(concerns)
    )
}

fn concern_is_infrastructure_only(concern: &str, infrastructure_commands: &[&str]) -> bool {
    concern.starts_with("Verifier failed to launch; human review recommended:")
        || concern.starts_with("Verifier review subchat unavailable; human review recommended:")
        || infrastructure_commands
            .iter()
            .any(|command| concern.strip_prefix("Verification command failed: ") == Some(*command))
}

pub fn ensure_verifier_allows_merge(
    card: &crate::tasks::types::BoardCard,
    _force: bool,
) -> Result<Option<String>, String> {
    use crate::tasks::types::{VerificationOutcome, VerifierReportClassification};

    let Some(report) = card.verifier_report.as_ref() else {
        return Ok(Some(verifier_unverified_warning(
            &card.id,
            "no verifier report was recorded",
            &["Verification evidence is unavailable".to_string()],
        )));
    };
    let deterministic_failure = report.classification
        == VerifierReportClassification::VerificationFailed
        || report
            .command_results
            .iter()
            .any(|result| result.outcome == VerificationOutcome::CommandFailed);
    if deterministic_failure {
        return Ok(Some(verifier_failed_warning(&card.id, &report.concerns)));
    }
    let consistent_pass = report.passed
        && report.classification == VerifierReportClassification::Passed
        && !report.command_results.is_empty()
        && report
            .command_results
            .iter()
            .all(|result| result.passed && result.outcome == VerificationOutcome::Passed);
    if consistent_pass {
        return Ok(None);
    }
    if matches!(
        report.classification,
        VerifierReportClassification::HumanReview | VerifierReportClassification::Unavailable
    ) {
        return Ok(Some(verifier_unverified_warning(
            &card.id,
            "the verifier requested human review or verification evidence was unavailable",
            &report.concerns,
        )));
    }
    let infrastructure_commands = report
        .command_results
        .iter()
        .filter(|result| outcome_is_infrastructure(&result.outcome))
        .map(|result| result.command.as_str())
        .collect::<Vec<_>>();
    let genuine_failure = report.concerns.is_empty()
        || report
            .concerns
            .iter()
            .any(|concern| !concern_is_infrastructure_only(concern, &infrastructure_commands));
    if genuine_failure {
        return Ok(Some(verifier_failed_warning(&card.id, &report.concerns)));
    }
    Ok(Some(verifier_unverified_warning(
        &card.id,
        "verification could not run because of infrastructure problems",
        &report.concerns,
    )))
}
