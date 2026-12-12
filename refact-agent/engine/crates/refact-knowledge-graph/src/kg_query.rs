use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::kg_structs::{KgEdge, KgNode, KnowledgeDoc, KnowledgeGraph};
use refact_core::knowledge_index::meaningful_knowledge_tag;

fn tag_similarity_weight(tag: &str) -> f64 {
    let tag = tag.trim().to_lowercase();
    if tag.starts_with("entity:") || tag.starts_with("symbol:") {
        2.5
    } else if tag.starts_with("component:") || tag.starts_with("workflow:") {
        2.0
    } else if tag.starts_with("domain:")
        || tag.starts_with("tool:")
        || tag.starts_with("verification:")
    {
        1.5
    } else if tag.starts_with("language:")
        || tag.starts_with("framework:")
        || tag.starts_with("state:")
        || tag.starts_with("protocol:")
    {
        1.0
    } else {
        0.5
    }
}

#[derive(Debug, Clone)]
pub struct RelatedDoc {
    pub id: String,
    pub score: f64,
}

impl KnowledgeGraph {
    pub fn find_related(&self, doc_id: &str, max_results: usize) -> Vec<RelatedDoc> {
        let Some(doc) = self.docs.get(doc_id) else {
            return vec![];
        };

        let mut scores = self.similarity_scores(
            &doc.frontmatter.tags,
            &doc.frontmatter.filenames,
            &doc.entities,
        );
        if let Some(&node) = self.doc_index.get(doc_id) {
            let mut linked = HashSet::new();
            for neighbor in self.graph.neighbors_undirected(node) {
                let KgNode::Doc {
                    id,
                } = &self.graph[neighbor]
                else {
                    continue;
                };
                if linked.insert(id)
                    && self
                        .graph
                        .edges_connecting(node, neighbor)
                        .chain(self.graph.edges_connecting(neighbor, node))
                        .any(|edge| matches!(edge.weight(), KgEdge::LinksTo))
                {
                    *scores.entry(id.clone()).or_default() += 5.0;
                }
            }
        }
        scores.remove(doc_id);
        let mut results: Vec<_> = scores
            .into_iter()
            .filter(|(id, _)| self.docs.get(id).is_some_and(|d| d.frontmatter.is_active()))
            .map(|(id, score)| RelatedDoc {
                id,
                score,
            })
            .collect();
        results.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
        results.truncate(max_results);
        results
    }

    pub fn expand_search_results(
        &self,
        initial_doc_ids: &[String],
        max_expansion: usize,
    ) -> Vec<String> {
        if max_expansion == 0 {
            return Vec::new();
        }
        let mut seen: HashSet<_> = initial_doc_ids.iter().cloned().collect();
        let mut candidates = Vec::new();
        for seed in initial_doc_ids {
            let related = self.find_related(seed, max_expansion.saturating_add(seen.len()));
            candidates.extend(
                related
                    .into_iter()
                    .filter(|doc| !seen.contains(&doc.id))
                    .take(max_expansion)
                    .enumerate(),
            );
        }
        // Compete best neighbors across seeds before spending slots on second choices.
        candidates.sort_unstable_by(|(i, a), (j, b)| {
            i.cmp(j)
                .then_with(|| b.score.total_cmp(&a.score))
                .then_with(|| a.id.cmp(&b.id))
        });
        candidates
            .into_iter()
            .map(|(_, doc)| doc.id)
            .filter(|id| seen.insert(id.clone()))
            .take(max_expansion)
            .collect()
    }

    fn similarity_scores(
        &self,
        tags: &[String],
        filenames: &[String],
        entities: &[String],
    ) -> BTreeMap<String, f64> {
        let mut scores = BTreeMap::new();
        let mut add = |ids: HashSet<String>, weight: f64| {
            let frequency = ids.len();
            if frequency == 0 || (frequency > 3 && frequency * 4 > self.docs.len()) {
                return;
            }
            let rarity = (2.0 / frequency as f64).min(1.0).sqrt();
            for id in ids {
                *scores.entry(id).or_default() += weight * rarity;
            }
        };
        for tag in tags
            .iter()
            .map(|tag| tag.trim().to_lowercase())
            .collect::<BTreeSet<_>>()
        {
            if meaningful_knowledge_tag(&tag) {
                add(self.docs_with_tag(&tag), tag_similarity_weight(&tag));
            }
        }
        for filename in filenames.iter().collect::<BTreeSet<_>>() {
            add(self.docs_referencing_file(filename), 2.0);
        }
        for entity in entities.iter().collect::<BTreeSet<_>>() {
            add(self.docs_mentioning_entity(entity), 1.5);
        }
        scores
    }

    pub fn find_similar_docs(
        &self,
        tags: &[String],
        filenames: &[String],
        entities: &[String],
    ) -> Vec<(String, f64)> {
        let mut results: Vec<_> = self
            .similarity_scores(tags, filenames, entities)
            .into_iter()
            .filter(|(id, _)| self.docs.get(id).is_some_and(|d| d.frontmatter.is_active()))
            .collect();
        results.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        results
    }

    pub fn get_deprecation_candidates(
        &self,
        new_doc_tags: &[String],
        new_doc_filenames: &[String],
        new_doc_entities: &[String],
        exclude_id: Option<&str>,
    ) -> Vec<&KnowledgeDoc> {
        let similar = self.find_similar_docs(new_doc_tags, new_doc_filenames, new_doc_entities);

        similar
            .into_iter()
            .filter(|(id, score)| *score >= 2.0 && exclude_id.map(|e| e != id).unwrap_or(true))
            .filter_map(|(id, _)| {
                let doc = self.docs.get(&id)?;
                if doc.frontmatter.is_deprecated() || doc.frontmatter.is_archived() {
                    return None;
                }
                if doc.frontmatter.kind_or_default() == "trajectory" {
                    return None;
                }
                Some(doc)
            })
            .take(10)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::kg_structs::KnowledgeFrontmatter;

    fn doc(id: &str, tags: &[&str]) -> KnowledgeDoc {
        KnowledgeDoc {
            path: format!("/k/{id}.md").into(),
            frontmatter: KnowledgeFrontmatter {
                id: Some(id.into()),
                tags: tags.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
            content: String::new(),
            entities: Vec::new(),
        }
    }

    #[test]
    fn related_docs_skip_structural_tags_and_hubs_but_rank_real_links_and_rare_evidence() {
        let mut graph = KnowledgeGraph::new();
        let mut seed = doc(
            "seed",
            &[
                "trajectory",
                "git",
                "pattern",
                "domain:busy",
                "component:relay",
            ],
        );
        seed.frontmatter.filenames.push("relay.rs".into());
        seed.frontmatter.links = vec!["linked".into(), "archived".into()];
        seed.entities.push("RelayState".into());
        graph.add_doc(seed);
        for n in 0..40 {
            graph.add_doc(doc(&format!("noise-{n}"), &["domain:busy", "trajectory"]));
        }
        graph.add_doc(doc("only-category", &["git", "pattern"]));
        graph.add_doc(doc("linked", &[]));
        let mut archived = doc("archived", &[]);
        archived.frontmatter.status = Some("archived".into());
        graph.add_doc(archived);
        graph.add_doc(doc("topic", &["component:relay"]));
        let mut evidence = doc("evidence", &[]);
        evidence.frontmatter.filenames.push("relay.rs".into());
        evidence.entities.push("RelayState".into());
        graph.add_doc(evidence);
        graph.link_docs();
        let related = graph.find_related("seed", 20);
        assert_eq!(
            related.into_iter().map(|r| r.id).collect::<Vec<_>>(),
            ["linked", "evidence", "topic"]
        );
        assert_eq!(graph.find_related("linked", 1)[0].id, "seed");
        assert!(graph
            .find_similar_docs(&["trajectory".into(), "domain:busy".into()], &[], &[])
            .is_empty());
    }

    #[test]
    fn expansion_competes_across_seeds_without_spending_budget_on_other_seeds() {
        let mut graph = KnowledgeGraph::new();
        let mut first = doc("first", &["component:mesh"]);
        first.frontmatter.links = vec!["second".into(), "alpha".into()];
        graph.add_doc(first);
        let mut second = doc("second", &[]);
        second.frontmatter.links.push("beta".into());
        graph.add_doc(second);
        graph.add_doc(doc("alpha", &[]));
        graph.add_doc(doc("beta", &[]));
        graph.add_doc(doc("gamma", &["component:mesh"]));
        graph.link_docs();
        for seeds in [
            ["first".into(), "second".into()],
            ["second".into(), "first".into()],
        ] {
            assert_eq!(graph.expand_search_results(&seeds, 2), ["alpha", "beta"]);
            assert!(graph.expand_search_results(&seeds, 0).is_empty());
        }
    }
}
