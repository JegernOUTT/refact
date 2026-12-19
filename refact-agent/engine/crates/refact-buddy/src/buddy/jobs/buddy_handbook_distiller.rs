use crate::buddy::slot::BuddySlotExt;
use chrono::Utc;
use refact_core::knowledge_index::{meaningful_knowledge_tag, KnowledgeCard};

use crate::app_state::AppState;
use crate::buddy::scheduler::{BuddyJob, BuddyJobContext, BuddyJobResult};
use crate::buddy::types::{
    BuddyAction, BuddyOpportunity, BuddyOpportunityKind, BuddyOpportunityLinks, BuddyPriority,
    OpportunityStatus,
};

pub struct BuddyHandbookDistillerJob;

const COOLDOWN_SECONDS: u64 = 24 * 60 * 60;
const PRIORITY: u32 = 28;
const MIN_CLUSTER_DOCS: usize = 3;
const MAX_SOURCE_DOCS: usize = 12;
const HANDBOOK_FRESH_DAYS: u64 = 7;
const CANDIDATE_TOPICS: usize = 8;
/// Memory kinds and origin labels the engine attaches on its own; a page per such tag would
/// distil unrelated notes. Structural tags are already rejected by `meaningful_knowledge_tag`.
const NON_TOPIC_TAGS: &[&str] = &[
    "fact",
    "bug",
    "inferred",
    "hotspot",
    "cochange",
    "code",
    "process",
    "research",
    "task-report",
    "completed",
    "buddy",
];

fn topic_clusters(
    clusters: Vec<(String, Vec<KnowledgeCard>)>,
) -> impl Iterator<Item = (String, Vec<KnowledgeCard>)> {
    clusters
        .into_iter()
        .filter(|(tag, _)| {
            let tag = tag.to_lowercase();
            meaningful_knowledge_tag(&tag) && !NON_TOPIC_TAGS.contains(&tag.as_str())
        })
        .take(CANDIDATE_TOPICS)
}

pub(crate) fn handbook_slug(tag: &str) -> String {
    let slug: String = tag
        .to_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    slug.trim_matches('-').to_string()
}

pub(crate) fn render_handbook_doc(tag: &str, cards: &[KnowledgeCard]) -> String {
    let mut out = vec![
        format!("# Handbook: {}", tag),
        String::new(),
        format!(
            "Distilled from {} recurring insight(s) tagged `{}`. Generated {}.",
            cards.len(),
            tag,
            Utc::now().format("%Y-%m-%d")
        ),
        String::new(),
    ];
    for card in cards.iter().take(MAX_SOURCE_DOCS) {
        out.push(format!("## {}", card.title));
        if let Some(summary) = card
            .summary
            .as_deref()
            .or(card.description.as_deref())
            .filter(|text| !text.trim().is_empty())
        {
            out.push(summary.trim().to_string());
        }
        out.push(format!("- source: `{}`", card.file_path.display()));
        out.push(String::new());
    }
    out.join("\n")
}

fn handbook_target_path(tag: &str) -> String {
    format!(".refact/knowledge/handbook/{}.md", handbook_slug(tag))
}

async fn handbook_doc_is_fresh(project_root: &std::path::Path, tag: &str) -> bool {
    let path = project_root.join(handbook_target_path(tag));
    let Ok(metadata) = tokio::fs::metadata(&path).await else {
        return false;
    };
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .map(|age| age.as_secs() < HANDBOOK_FRESH_DAYS * 24 * 60 * 60)
        .unwrap_or(true)
}

fn has_live_handbook_draft(
    drafts: &[crate::buddy::types::BuddyDraft],
    slug: &str,
    now: chrono::DateTime<Utc>,
) -> bool {
    let prefix = "Handbook: ";
    drafts.iter().any(|draft| {
        draft.kind == crate::buddy::types::DraftKind::PulseReport
            && draft.expires_at > now
            && draft
                .title
                .strip_prefix(prefix)
                .is_some_and(|tag| handbook_slug(tag) == slug)
    })
}

#[async_trait::async_trait]
impl BuddyJob for BuddyHandbookDistillerJob {
    fn id(&self) -> &str {
        "buddy_handbook_distiller"
    }

    fn cooldown_seconds(&self) -> u64 {
        COOLDOWN_SECONDS
    }

    fn priority(&self) -> u32 {
        PRIORITY
    }

    fn records_empty_result(&self) -> bool {
        false
    }

    async fn should_run(&self, _gcx: AppState, ctx: &BuddyJobContext) -> bool {
        ctx.settings.housekeeping_enabled
    }

    async fn execute(&self, gcx: AppState, ctx: BuddyJobContext) -> BuddyJobResult {
        let clusters = {
            let idx = gcx.gcx.knowledge_index.lock().await;
            idx.tag_clusters(MIN_CLUSTER_DOCS)
        };
        let mut chosen: Option<(String, Vec<KnowledgeCard>)> = None;
        for (tag, cards) in topic_clusters(clusters) {
            if !handbook_doc_is_fresh(&ctx.project_root, &tag).await {
                chosen = Some((tag, cards));
                break;
            }
        }
        let Some((tag, cards)) = chosen else {
            return BuddyJobResult::default();
        };
        let slug = handbook_slug(&tag);
        let buddy_arc = gcx.buddy.buddy.service().clone();
        let pending_handbook = {
            let buddy = buddy_arc.lock().await;
            buddy.as_ref().is_some_and(|service| {
                has_live_handbook_draft(&service.draft_store.snapshot(), &slug, Utc::now())
            })
        };
        if pending_handbook {
            tracing::debug!(slug, "buddy: handbook draft already pending");
            return BuddyJobResult::default();
        }
        let content = render_handbook_doc(&tag, &cards);
        let target_path = handbook_target_path(&tag);
        let draft = {
            match crate::buddy::actor::BuddyService::create_draft_durable(
                &buddy_arc,
                crate::buddy::types::DraftKind::PulseReport,
                format!("Handbook: {}", tag),
                content,
                format!(
                    "Distilled {} recurring '{}' insights into one handbook page.",
                    cards.len(),
                    tag
                ),
            )
            .await
            {
                Ok(draft) => draft,
                Err(err) => {
                    tracing::warn!("buddy: handbook draft failed: {}", err);
                    return BuddyJobResult::default();
                }
            }
        };
        let now = Utc::now();
        let mut opp = BuddyOpportunity {
            id: uuid::Uuid::new_v4().to_string(),
            kind: BuddyOpportunityKind::JobFinding,
            summary: format!(
                "Distill {} '{}' insights into the handbook",
                cards.len(),
                tag
            ),
            priority: BuddyPriority::Normal,
            confidence: 0.8,
            fact_keys: vec![],
            cooldown_key: format!("handbook:{}", handbook_slug(&tag)),
            cooldown_secs: COOLDOWN_SECONDS,
            status: OpportunityStatus::New,
            proposed_actions: vec![
                BuddyAction::ApplyConfigPatch {
                    draft_id: draft.id.clone(),
                    target_path: target_path.clone(),
                },
                BuddyAction::Dismiss,
            ],
            humor: None,
            humor_allowed: false,
            related: BuddyOpportunityLinks::default(),
            created_at: now,
            expires_at: now + chrono::Duration::hours(48),
            resolved_at: None,
        };
        opp.related.config_paths = vec![target_path];
        BuddyJobResult {
            opportunities: vec![(opp, COOLDOWN_SECONDS)],
            last_result: Some(format!("proposed:{}", tag)),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handbook_topics_skip_kind_and_origin_tags() {
        let clusters = [
            "memory",
            "Trajectory",
            "completed",
            "fact",
            "inferred",
            "hotspot",
            "cochange",
            "project",
            "kind:lesson",
            "protocol:sse",
            "task-report",
        ]
        .into_iter()
        .chain((0..10).map(|_| "language:rust"))
        .map(|tag| (tag.to_string(), Vec::<KnowledgeCard>::new()))
        .collect();
        let topics: Vec<String> = topic_clusters(clusters).map(|(tag, _)| tag).collect();
        assert_eq!(topics.len(), CANDIDATE_TOPICS);
        assert_eq!(topics[0], "protocol:sse");
        assert!(topics[1..].iter().all(|tag| tag == "language:rust"));
    }
}
