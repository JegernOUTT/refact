//! Relevance scoring for the current skill index.

use std::collections::HashSet;

use crate::metadata::SkillIndex;

fn terms(text: &str) -> Vec<String> {
    const STOP_WORDS: &[&str] = &[
        "and", "the", "for", "this", "that", "with", "from", "can", "you", "please", "when", "use",
        "skill", "user", "asks",
    ];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|&t| t.len() >= 3 || matches!(t, "ui" | "ux" | "pr"))
        .filter(|t| !STOP_WORDS.contains(t))
        .map(str::to_owned)
        .collect()
}

struct Prompt<'a> {
    unique: HashSet<&'a String>,
    pairs: HashSet<&'a [String]>,
}

impl<'a> Prompt<'a> {
    fn new(words: &'a [String]) -> Self {
        Self {
            unique: words.iter().collect(),
            pairs: words.windows(2).filter(|p| p[0] != p[1]).collect(),
        }
    }

    fn score(&self, fields: &[Vec<String>]) -> (f32, usize) {
        let metadata: HashSet<_> = fields.iter().flatten().collect();
        let shared = metadata.intersection(&self.unique).count();
        if shared < 2
            || metadata.intersection(&self.unique).all(|word| {
                matches!(
                    word.as_str(),
                    "find"
                        | "fix"
                        | "check"
                        | "review"
                        | "update"
                        | "make"
                        | "create"
                        | "improve"
                        | "polish"
                )
            })
        {
            return (0.0, metadata.len());
        }
        let mut coverage = shared as f32 / self.unique.len() as f32;
        // Discount partial matches made of scattered keywords rather than a shared phrase.
        if shared < self.unique.len()
            && !fields
                .iter()
                .any(|field| field.windows(2).any(|pair| self.pairs.contains(pair)))
        {
            coverage *= 0.5;
        }
        (coverage, metadata.len())
    }
}

pub fn skill_relevance_score(skill_description: &str, user_message: &str) -> f32 {
    Prompt::new(&terms(user_message))
        .score(&[terms(skill_description)])
        .0
}

pub fn select_relevant_skills(
    skills: &[SkillIndex],
    user_message: &str,
    max_skills: usize,
    threshold: f32,
) -> Vec<String> {
    let words = terms(user_message);
    let prompt = Prompt::new(&words);
    if prompt.unique.len() < 2 || max_skills == 0 {
        return Vec::new();
    }
    let mut scored: Vec<_> = skills
        .iter()
        .filter(|s| !s.disable_model_invocation)
        .filter_map(|s| {
            // Plugin namespaces are routing information, not trigger terms.
            let name = s.name.rsplit(':').next().unwrap_or_default();
            let (score, size) = prompt.score(&[
                terms(&s.description),
                terms(name),
                terms(s.when_to_use.as_deref().unwrap_or_default()),
            ]);
            (score > 0.0 && score >= threshold).then_some((score, size, &s.name))
        })
        .collect();
    // At equal coverage, prefer the more specific match (smaller token union).
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(max_skills);
    scored
        .into_iter()
        .map(|(_, _, name)| name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::CommandSource;

    fn make_skill_index(name: &str, description: &str) -> SkillIndex {
        SkillIndex {
            name: name.to_string(),
            description: description.to_string(),
            when_to_use: None,
            argument_hint: None,
            user_invocable: true,
            disable_model_invocation: false,
            source: CommandSource::GlobalRefact,
        }
    }

    #[test]
    fn short_prompts_match_only_the_relevant_long_description() {
        let skills = [
            make_skill_index(
                "code-review",
                "Reviews code changes and provides actionable feedback. Use when the user asks \
                 to review a PR, diff, commit, or code changes. Triggers on review this PR, \
                 review my changes, code review.",
            ),
            make_skill_index(
                "pdf",
                "Use this skill whenever the user wants to do anything with PDF files. This \
                 includes reading or extracting text and tables, combining or merging multiple \
                 PDFs into one, splitting PDFs apart, rotating pages, adding watermarks, \
                 filling PDF forms, extracting images and OCR on scanned PDFs.",
            ),
            make_skill_index(
                "unslop-anything",
                "Find and fix AI-generated, vibe-coded, or template-looking UI and UX in mobile \
                 apps, web apps, and websites. Supports SwiftUI, UIKit, React Native, Vue and \
                 plain HTML and CSS. Use when a site looks generic or when asked to review, \
                 audit, critique, polish, unslop, or make screens feel native or designed.",
            ),
        ];
        for (prompt, expected) in [
            ("review my changes", "code-review"),
            ("merge two PDF files", "pdf"),
            ("review and polish this UI", "unslop-anything"),
        ] {
            assert_eq!(
                select_relevant_skills(&skills, prompt, 2, 0.5),
                [expected],
                "{prompt}"
            );
        }
        for prompt in [
            "review",
            "please review this review",
            "use this skill",
            "review my essay",
            "merge two CSV files",
            "polish this paragraph",
            "find and fix deadlock",
        ] {
            assert!(
                select_relevant_skills(&skills, prompt, 2, 0.5).is_empty(),
                "{prompt}"
            );
        }
    }

    #[test]
    fn scattered_partial_matches_do_not_activate_related_packs() {
        let skills = [
            make_skill_index("portable-model", "Owned portable-model fixture"),
            make_skill_index("portable-path", "Owned portable-path fixture"),
        ];
        assert!(
            select_relevant_skills(&skills, "Use the owned model activation fixture.", 2, 0.5,)
                .is_empty()
        );
        assert_eq!(
            select_relevant_skills(&skills, "portable model", 2, 0.5),
            ["portable-model"]
        );
        assert!(
            skill_relevance_score(
                "Owned portable-model fixture",
                "owned model activation fixture"
            ) < 0.5
        );
    }

    #[test]
    fn matches_trigger_text_and_name_without_using_plugin_namespace() {
        let mut skill = make_skill_index("team:release-notes", "Summarize repository history");
        skill.when_to_use = Some("Prepare a changelog for publication".into());
        let skills = [skill];
        for prompt in ["prepare changelog", "release notes", "summarize release"] {
            assert_eq!(
                select_relevant_skills(&skills, prompt, 2, 0.5),
                ["team:release-notes"]
            );
        }
        assert!(select_relevant_skills(&skills, "team history", 2, 0.5).is_empty());
    }

    #[test]
    fn ranks_by_coverage_then_specificity_before_applying_cap() {
        let skills = [
            make_skill_index("review", "Review Rust"),
            make_skill_index(
                "general",
                "Review Rust code and documentation for regressions",
            ),
            make_skill_index("rust", "Review Rust code"),
        ];
        assert_eq!(
            select_relevant_skills(&skills, "review Rust code", 2, 0.5),
            ["rust", "general"]
        );
    }

    #[test]
    fn test_skills_select_matching() {
        let skills = vec![
            make_skill_index(
                "security-review",
                "reviews code for security vulnerabilities",
            ),
            make_skill_index("code-explainer", "explains code using analogies"),
        ];
        let selected = select_relevant_skills(&skills, "security vulnerability review", 2, 0.1);
        assert!(selected.contains(&"security-review".to_string()));
    }

    #[test]
    fn test_skills_select_no_match_above_threshold() {
        let skills = vec![make_skill_index(
            "security-review",
            "reviews security vulnerabilities",
        )];
        let selected = select_relevant_skills(&skills, "breakfast cereal", 2, 0.5);
        assert!(selected.is_empty());
    }

    #[test]
    fn test_skills_select_respects_max_skills() {
        let skills = vec![
            make_skill_index("skill1", "rust code review analysis checks"),
            make_skill_index("skill2", "rust code analysis review checks"),
            make_skill_index("skill3", "rust review code analysis checks"),
        ];
        let selected = select_relevant_skills(&skills, "rust code review analysis", 2, 0.1);
        assert!(selected.len() <= 2, "Should not exceed max_skills");
    }

    #[test]
    fn test_skills_select_returns_highest_scoring() {
        let skills = vec![
            make_skill_index("low-scorer", "completely unrelated topic"),
            make_skill_index("high-scorer", "security review vulnerabilities code"),
        ];
        let selected = select_relevant_skills(&skills, "security review vulnerabilities", 1, 0.1);
        assert_eq!(selected, vec!["high-scorer"]);
    }

    #[test]
    fn test_skills_select_disabled_model_invocation_prevents_auto_trigger() {
        let skills = vec![SkillIndex {
            name: "security-review".to_string(),
            description: "reviews security vulnerabilities code".to_string(),
            when_to_use: None,
            argument_hint: None,
            user_invocable: true,
            disable_model_invocation: true,
            source: CommandSource::GlobalRefact,
        }];
        let selected = select_relevant_skills(&skills, "security review vulnerabilities", 2, 0.1);
        assert!(
            selected.is_empty(),
            "disable_model_invocation=true should prevent auto-trigger"
        );
    }
}
