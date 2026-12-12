use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::knowledge_frontmatter::KnowledgeFrontmatter;

#[derive(Debug, Clone)]
pub struct KnowledgeCard {
    pub id: String,
    pub title: String,
    pub summary: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub filenames: Vec<String>,
    pub entities: Vec<String>,
    pub related_files: Vec<String>,
    pub related_entities: Vec<String>,
    pub kind: Option<String>,
    pub created: Option<String>,
    pub created_at: Option<String>,
    pub updated: Option<String>,
    pub file_path: PathBuf,
}

#[derive(Debug, Default)]
pub struct KnowledgeIndex {
    by_filename: HashMap<String, Vec<KnowledgeCard>>,
    by_tag: HashMap<String, Vec<KnowledgeCard>>,
    by_entity: HashMap<String, Vec<KnowledgeCard>>,
    by_related_filename: HashMap<String, Vec<KnowledgeCard>>,
    by_related_entity: HashMap<String, Vec<KnowledgeCard>>,
    by_content: HashMap<String, Vec<(PathBuf, f32)>>,
    standing_by_path: HashMap<PathBuf, bool>,
    by_path: HashMap<PathBuf, KnowledgeCard>,
    content_by_path: HashMap<PathBuf, String>,
    by_signature: HashMap<String, Vec<PathBuf>>,
    by_signal_key: HashMap<String, Vec<PathBuf>>,
    source_chat_by_path: HashMap<PathBuf, String>,
    links_by_path: HashMap<PathBuf, Vec<String>>,
    ready: bool,
}

#[derive(Debug, Clone, Default)]
pub struct KnowledgeSearchFilters {
    pub scope: Option<String>,
    pub kind: Option<String>,
    pub namespace: Option<String>,
    pub task_id: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct KnowledgeSearchHit {
    pub card: KnowledgeCard,
    pub snippet: String,
    pub score: f32,
}

fn normalize_key(s: &str) -> String {
    s.trim().to_lowercase()
}

fn normalized_contains(values: &[String], expected: &str) -> bool {
    let expected = normalize_key(expected);
    values.iter().any(|value| normalize_key(value) == expected)
}

fn push_unique(values: &mut Vec<String>, value: impl Into<String>) {
    let value = value.into();
    if !value.trim().is_empty() && !values.contains(&value) {
        values.push(value);
    }
}

fn stop_word(term: &str) -> bool {
    const STOP_WORDS: &[&str] = &[
        "a", "about", "an", "and", "are", "as", "at", "be", "by", "can", "could", "did", "do",
        "does", "doesn", "find", "for", "from", "has", "have", "how", "if", "in", "into", "is",
        "it", "look", "me", "my", "need", "of", "on", "or", "our", "please", "should", "so",
        "that", "the", "their", "there", "these", "they", "this", "to", "up", "us", "want", "was",
        "we", "what", "when", "where", "which", "who", "why", "will", "with", "work", "would",
        "you", "your",
    ];
    STOP_WORDS.contains(&term)
}

pub fn meaningful_knowledge_tag(tag: &str) -> bool {
    const STRUCTURAL: &[&str] = &[
        "",
        "trajectory",
        "trajectories",
        "memory",
        "knowledge",
        "lesson",
        "preference",
        "decision",
        "pattern",
        "insight",
        "git",
        "scope",
        "namespace",
        "kind",
        "status",
        "source",
        "origin",
        "task",
        "chat",
        "subchat",
        "auto",
        "auto-generated",
        "generated",
        "project",
        "global",
        "refact",
        "proposal",
        "pinned",
    ];
    let tag = normalize_key(tag);
    let (prefix, value) = tag.split_once(':').unwrap_or((&tag, &tag));
    !STRUCTURAL.contains(&prefix) && !value.is_empty() && !stop_word(value)
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | ':' | '.'))
        .map(|word| word.trim_matches(['-', ':', '.']))
        .filter(|word| word.len() >= 2 && word.chars().any(char::is_alphanumeric))
}

fn claim_body(body: &str) -> &str {
    body.rsplit_once("\n---\nSource: trajectory `")
        .map_or(body, |(claim, _)| claim.trim_end())
}

fn lexical_terms(card: &KnowledgeCard, body: &str) -> HashMap<String, f32> {
    let mut terms = HashMap::<String, f32>::new();
    let mut record = |token: &str, weight: f32| {
        let key = token.to_lowercase();
        if !stop_word(&key) {
            let entry = terms.entry(key).or_default();
            *entry = entry.max(weight);
        }
    };
    let mut field = |text: &str, weight: f32| {
        for token in words(text) {
            let identifier = token.contains(['_', '.', ':', '-'])
                || token.chars().skip(1).any(char::is_uppercase);
            record(token, if identifier { 2.0 } else { weight });
            if identifier {
                for part in token.split(['_', '.', ':', '-']) {
                    if part.len() >= 3 && part != token && meaningful_knowledge_tag(part) {
                        record(part, 0.8);
                    }
                }
            }
        }
    };
    let note_name = card.file_path.file_name().and_then(|s| s.to_str());
    let note_stem = card.file_path.file_stem().and_then(|s| s.to_str());
    field(claim_body(body), 1.0);
    if note_stem != Some(card.title.as_str()) {
        field(&card.title, 1.3);
    }
    for text in card.summary.iter().chain(&card.description) {
        field(text, 1.2);
    }
    for tag in &card.tags {
        if meaningful_knowledge_tag(tag) {
            field(
                tag.split_once(':').map_or(tag.as_str(), |(_, value)| value),
                1.4,
            );
        }
    }
    let referenced_files = card
        .filenames
        .iter()
        .filter(|file| Some(file.as_str()) != note_name && Some(file.as_str()) != note_stem);
    for text in card
        .entities
        .iter()
        .chain(&card.related_entities)
        .chain(referenced_files)
        .chain(&card.related_files)
    {
        field(text.rsplit(['/', '\\']).next().unwrap_or(text), 2.0);
    }
    terms
}

fn is_standing(fm: &KnowledgeFrontmatter) -> bool {
    if fm.review_needed == Some(true)
        || fm.superseded_by.is_some()
        || fm.extra.contains_key("task_id")
        || matches!(
            fm.kind.as_deref(),
            Some("proposal" | "subchat" | "trajectory" | "task-report")
        )
        || fm.tags.iter().any(|tag| {
            let tag = normalize_key(tag);
            tag.starts_with("namespace:agent:")
                || matches!(tag.as_str(), "proposal" | "subchat" | "scope:task")
        })
    {
        return false;
    }
    fm.is_pinned()
        || (fm.kind.as_deref() == Some("preference")
            && matches!(fm.status.as_deref(), None | Some("active"))
            && matches!(fm.source_tool.as_deref(), None | Some("manual" | "user"))
            && !fm.tags.iter().any(|tag| {
                matches!(
                    normalize_key(tag).as_str(),
                    "trajectory" | "git" | "auto-generated"
                )
            })
            && fm.source_commit.is_none()
            && fm.source_chat_id.is_none()
            && fm.source_trajectory_id.is_none()
            && fm.source_id.is_none())
}

fn kind_priority(kind: Option<&str>) -> i32 {
    match kind.unwrap_or("") {
        "preference" => 120,
        "memory" => 110,
        "lesson" => 105,
        "pattern" => 100,
        "insight" => 95,
        "decision" => 90,
        "process" => 80,
        "task-report" => 70,
        "research" => 60,
        "trajectory" => 20,
        _ => 50,
    }
}

fn recency_key(created_at: Option<&str>, created: Option<&str>) -> String {
    created_at.or(created).unwrap_or("").to_string()
}

fn card_recency(card: &KnowledgeCard) -> &str {
    card.updated
        .as_deref()
        .or(card.created_at.as_deref())
        .or(card.created.as_deref())
        .unwrap_or("")
}

fn card_is_task_scoped(card: &KnowledgeCard) -> bool {
    card.tags.iter().any(|tag| {
        let key = normalize_key(tag);
        key == "scope:task" || key.starts_with("scope:task:")
    })
}

fn rank_cards(mut cards: Vec<KnowledgeCard>, max_items: usize) -> Vec<KnowledgeCard> {
    cards.sort_by(rank_cards_order);
    cards.truncate(max_items);
    cards
}

fn rank_cards_order(a: &KnowledgeCard, b: &KnowledgeCard) -> std::cmp::Ordering {
    let ak = kind_priority(a.kind.as_deref());
    let bk = kind_priority(b.kind.as_deref());
    bk.cmp(&ak)
        .then_with(|| {
            let ar = recency_key(a.created_at.as_deref(), a.created.as_deref());
            let br = recency_key(b.created_at.as_deref(), b.created.as_deref());
            br.cmp(&ar)
        })
        .then_with(|| a.title.cmp(&b.title))
        .then_with(|| a.file_path.cmp(&b.file_path))
}

fn first_nonempty_line(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        return Some(trimmed.trim_start_matches('#').trim().to_string());
    }
    None
}

fn retain_cards_not_at_path(index: &mut HashMap<String, Vec<KnowledgeCard>>, file_path: &Path) {
    index.retain(|_, cards| {
        cards.retain(|card| card.file_path != file_path);
        !cards.is_empty()
    });
}

fn card_matches_filters(card: &KnowledgeCard, filters: &KnowledgeSearchFilters) -> bool {
    if let Some(scope) = &filters.scope {
        if !normalized_contains(&card.tags, &format!("scope:{}", scope)) {
            return false;
        }
    }
    if let Some(kind) = &filters.kind {
        if card.kind.as_deref().map(normalize_key) != Some(normalize_key(kind)) {
            return false;
        }
    }
    if let Some(namespace) = &filters.namespace {
        if !normalized_contains(&card.tags, &format!("namespace:{}", namespace)) {
            return false;
        }
    }
    if let Some(task_id) = &filters.task_id {
        if normalize_key(task_id) != "*"
            && !normalized_contains(&card.tags, &format!("scope:task:{}", task_id))
        {
            return false;
        }
    }
    filters
        .tags
        .iter()
        .all(|tag| normalized_contains(&card.tags, tag))
}

fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<_> = words(query)
        .filter_map(|word| {
            let term = match word.split_once(':') {
                Some((_, value)) if !value.starts_with(':') => {
                    meaningful_knowledge_tag(word).then_some(value)?
                }
                _ => word,
            }
            .to_lowercase();
            (!stop_word(&term)).then_some(term)
        })
        .collect();
    terms.sort_unstable();
    terms.dedup();
    terms
}

fn content_snippet(content: &str, terms: &[String]) -> String {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_lowercase();
    let start = terms
        .iter()
        .filter_map(|term| lower.find(term))
        .min()
        .unwrap_or(0);
    let prefix_chars = lower[..start].chars().count().saturating_sub(80);
    let snippet: String = trimmed.chars().skip(prefix_chars).take(240).collect();
    snippet.replace('\n', " ")
}

impl KnowledgeIndex {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn remove_path(&mut self, file_path: &Path) {
        retain_cards_not_at_path(&mut self.by_filename, file_path);
        retain_cards_not_at_path(&mut self.by_tag, file_path);
        retain_cards_not_at_path(&mut self.by_entity, file_path);
        retain_cards_not_at_path(&mut self.by_related_filename, file_path);
        retain_cards_not_at_path(&mut self.by_related_entity, file_path);
        self.by_content.retain(|_, postings| {
            postings.retain(|(path, _)| path != file_path);
            !postings.is_empty()
        });
        self.standing_by_path.remove(file_path);
        self.by_path.remove(file_path);
        self.content_by_path.remove(file_path);
        self.source_chat_by_path.remove(file_path);
        self.links_by_path.remove(file_path);
        self.by_signature.retain(|_, paths| {
            paths.retain(|path| path != file_path);
            !paths.is_empty()
        });
        self.by_signal_key.retain(|_, paths| {
            paths.retain(|path| path != file_path);
            !paths.is_empty()
        });
    }

    pub fn remove_paths_under(&mut self, root: &Path) {
        let paths = self
            .by_path
            .keys()
            .filter(|path| path.starts_with(root))
            .cloned()
            .collect::<Vec<_>>();
        for path in paths {
            self.remove_path(&path);
        }
    }

    pub fn add_signature(&mut self, signature: impl Into<String>, file_path: PathBuf) {
        let signature = signature.into();
        if signature.trim().is_empty() {
            return;
        }
        let entry = self.by_signature.entry(signature).or_default();
        if !entry.contains(&file_path) {
            entry.push(file_path);
        }
    }

    pub fn paths_for_signature(&self, signature: &str) -> &[PathBuf] {
        self.by_signature.get(signature).map_or(&[], Vec::as_slice)
    }

    pub fn add_signal_key(&mut self, signal_key: impl Into<String>, file_path: PathBuf) {
        let signal_key = normalize_key(&signal_key.into());
        if signal_key.is_empty() {
            return;
        }
        let entry = self.by_signal_key.entry(signal_key).or_default();
        if !entry.contains(&file_path) {
            entry.push(file_path);
        }
    }

    pub fn first_path_for_signal_key(&self, signal_key: &str) -> Option<&PathBuf> {
        self.by_signal_key
            .get(&normalize_key(signal_key))
            .and_then(|paths| paths.first())
    }

    pub fn content_for_path(&self, file_path: &Path) -> Option<&str> {
        self.content_by_path
            .get(file_path)
            .map(|content| content.as_str())
    }

    pub fn card_for_path(&self, file_path: &Path) -> Option<&KnowledgeCard> {
        self.by_path.get(file_path)
    }

    pub fn source_chat_id_for_path(&self, file_path: &Path) -> Option<&str> {
        self.source_chat_by_path.get(file_path).map(String::as_str)
    }

    pub fn mark_ready(&mut self) {
        self.ready = true;
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn is_empty(&self) -> bool {
        self.by_filename.is_empty()
            && self.by_tag.is_empty()
            && self.by_entity.is_empty()
            && self.by_related_filename.is_empty()
            && self.by_related_entity.is_empty()
            && self.by_content.is_empty()
            && self.by_path.is_empty()
    }

    pub fn all_cards(&self) -> Vec<KnowledgeCard> {
        let mut cards: Vec<_> = self.by_path.values().cloned().collect();
        cards.sort_by(rank_cards_order);
        cards
    }

    pub fn add_card_with_content(&mut self, card: KnowledgeCard, content: Option<&str>) {
        self.by_path.insert(card.file_path.clone(), card.clone());
        for filename in &card.filenames {
            self.by_filename
                .entry(filename.clone())
                .or_default()
                .push(card.clone());
            let normalized = normalize_key(filename);
            if normalized != *filename {
                self.by_filename
                    .entry(normalized)
                    .or_default()
                    .push(card.clone());
            }
        }
        for tag in &card.tags {
            self.by_tag
                .entry(normalize_key(tag))
                .or_default()
                .push(card.clone());
        }
        for ent in &card.entities {
            self.by_entity
                .entry(ent.clone())
                .or_default()
                .push(card.clone());
        }

        for filename in &card.related_files {
            self.by_related_filename
                .entry(filename.clone())
                .or_default()
                .push(card.clone());
        }
        for ent in &card.related_entities {
            self.by_related_entity
                .entry(ent.clone())
                .or_default()
                .push(card.clone());
        }

        let body = content.unwrap_or_default();
        for (term, weight) in lexical_terms(&card, body) {
            self.by_content
                .entry(term)
                .or_default()
                .push((card.file_path.clone(), weight));
        }
        self.content_by_path.insert(card.file_path, body.to_owned());
    }

    pub fn add_from_frontmatter(
        &mut self,
        file_path: PathBuf,
        fm: &KnowledgeFrontmatter,
        content: Option<&str>,
    ) {
        if self.by_path.contains_key(&file_path) {
            self.remove_path(&file_path);
        }
        if fm.is_archived() || fm.is_deprecated() {
            return;
        }
        let id = fm
            .id
            .clone()
            .unwrap_or_else(|| file_path.to_string_lossy().to_string());
        let title = fm.title.clone().unwrap_or_else(|| {
            file_path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        });
        let summary = fm
            .summary
            .clone()
            .or_else(|| content.and_then(first_nonempty_line));

        let description = fm.description.clone();
        let mut filenames = fm.filenames.clone();
        if let Some(file_name) = file_path.file_name().and_then(|name| name.to_str()) {
            push_unique(&mut filenames, file_name.to_string());
        }
        if let Some(stem) = file_path.file_stem().and_then(|name| name.to_str()) {
            push_unique(&mut filenames, stem.to_string());
        }

        if !fm.links.is_empty() {
            self.links_by_path
                .insert(file_path.clone(), fm.links.clone());
        }
        if is_standing(fm) {
            self.standing_by_path
                .insert(file_path.clone(), fm.is_pinned());
        }
        if let Some(signal_key) = fm.signal_key.as_deref() {
            self.add_signal_key(signal_key, file_path.clone());
        }
        if let Some(source_chat_id) = fm.source_chat_id.as_deref() {
            self.source_chat_by_path
                .insert(file_path.clone(), source_chat_id.to_string());
        }
        self.add_card_with_content(
            KnowledgeCard {
                id,
                title,
                summary,
                description,
                tags: fm.tags.clone(),
                filenames,
                entities: fm.entities.clone(),
                related_files: fm.related_files.clone(),
                related_entities: fm.related_entities.clone(),
                kind: fm.kind.clone(),
                created: fm.created.clone(),
                created_at: fm.created_at.clone(),
                updated: fm.updated.clone(),
                file_path,
            },
            content,
        );
    }

    pub fn related_for_files(&self, filenames: &[String], max_items: usize) -> Vec<KnowledgeCard> {
        let mut seen = HashSet::<String>::new();
        let mut out = Vec::new();
        for f in filenames {
            if let Some(cards) = self.by_filename.get(f) {
                for c in cards {
                    if seen.insert(c.id.clone()) {
                        out.push(c.clone());
                    }
                }
            }
        }
        rank_cards(out, max_items)
    }

    pub fn related_for_related_files(
        &self,
        filenames: &[String],
        max_items: usize,
    ) -> Vec<KnowledgeCard> {
        let mut seen = HashSet::<String>::new();
        let mut out = Vec::new();
        for f in filenames {
            if let Some(cards) = self.by_related_filename.get(f) {
                for c in cards {
                    if seen.insert(c.id.clone()) {
                        out.push(c.clone());
                    }
                }
            }
        }
        rank_cards(out, max_items)
    }

    pub fn related_for_entities(
        &self,
        entities: &[String],
        max_items: usize,
    ) -> Vec<KnowledgeCard> {
        let mut seen = HashSet::<String>::new();
        let mut out = Vec::new();
        for e in entities {
            if let Some(cards) = self.by_entity.get(e) {
                for c in cards {
                    if seen.insert(c.id.clone()) {
                        out.push(c.clone());
                    }
                }
            }
        }
        rank_cards(out, max_items)
    }

    pub fn related_for_related_entities(
        &self,
        entities: &[String],
        max_items: usize,
    ) -> Vec<KnowledgeCard> {
        let mut seen = HashSet::<String>::new();
        let mut out = Vec::new();
        for e in entities {
            if let Some(cards) = self.by_related_entity.get(e) {
                for c in cards {
                    if seen.insert(c.id.clone()) {
                        out.push(c.clone());
                    }
                }
            }
        }
        rank_cards(out, max_items)
    }

    pub fn related_for_tags(&self, tags: &[String], max_items: usize) -> Vec<KnowledgeCard> {
        let mut seen = HashSet::<String>::new();
        let mut out = Vec::new();
        for t in tags {
            let key = normalize_key(t);
            if let Some(cards) = self.by_tag.get(&key) {
                for c in cards {
                    if seen.insert(c.id.clone()) {
                        out.push(c.clone());
                    }
                }
            }
        }
        rank_cards(out, max_items)
    }

    pub fn lessons_for_pulse(&self, max_items: usize) -> Vec<KnowledgeCard> {
        let mut seen = HashSet::<PathBuf>::new();
        let mut handbook: Vec<&KnowledgeCard> = Vec::new();
        for (path, card) in &self.by_path {
            if path
                .components()
                .any(|component| component.as_os_str() == "handbook")
                && seen.insert(path.clone())
            {
                handbook.push(card);
            }
        }
        handbook.sort_by(|a, b| {
            card_recency(b)
                .cmp(card_recency(a))
                .then_with(|| a.title.cmp(&b.title))
        });
        let mut matched: Vec<&KnowledgeCard> = Vec::new();
        for tag in ["lesson", "convention"] {
            if let Some(cards) = self.by_tag.get(tag) {
                for card in cards {
                    if card_is_task_scoped(card) {
                        continue;
                    }
                    if seen.insert(card.file_path.clone()) {
                        matched.push(card);
                    }
                }
            }
        }
        matched.sort_by(|a, b| {
            card_recency(b)
                .cmp(card_recency(a))
                .then_with(|| a.title.cmp(&b.title))
        });
        handbook
            .into_iter()
            .chain(matched)
            .take(max_items)
            .cloned()
            .collect()
    }

    pub fn tag_clusters(&self, min_docs: usize) -> Vec<(String, Vec<KnowledgeCard>)> {
        let mut clusters: Vec<(String, Vec<KnowledgeCard>)> = self
            .by_tag
            .iter()
            .filter(|(tag, _)| {
                tag.len() >= 4
                    && !tag.starts_with("scope:")
                    && tag.chars().any(|ch| ch.is_ascii_alphabetic())
            })
            .filter_map(|(tag, cards)| {
                let mut seen = HashSet::<PathBuf>::new();
                let unique: Vec<KnowledgeCard> = cards
                    .iter()
                    .filter(|card| !card_is_task_scoped(card))
                    .filter(|card| {
                        !card
                            .file_path
                            .components()
                            .any(|component| component.as_os_str() == "handbook")
                    })
                    .filter(|card| seen.insert(card.file_path.clone()))
                    .cloned()
                    .collect();
                (unique.len() >= min_docs).then(|| (tag.clone(), unique))
            })
            .collect();
        clusters.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        clusters
    }

    /// Context memories are scoped to the selected project roots and the explicitly supplied
    /// global root. Apply that authority filter before ranking/truncation so a newer memory from
    /// another open project cannot crowd an eligible result out of the context budget.
    pub fn standing_memories(
        &self,
        roots: &[PathBuf],
        max_items: usize,
    ) -> Vec<(KnowledgeCard, String)> {
        let mut cards: Vec<_> = self
            .standing_by_path
            .iter()
            .filter_map(|(path, pinned)| {
                let card = self.by_path.get(path)?;
                (!card_is_task_scoped(card) && roots.iter().any(|root| path.starts_with(root)))
                    .then_some((card, *pinned))
            })
            .collect();
        cards.sort_by(|(a, ap), (b, bp)| {
            bp.cmp(ap)
                .then_with(|| card_recency(b).cmp(card_recency(a)))
                .then_with(|| a.file_path.cmp(&b.file_path))
        });
        cards
            .into_iter()
            .take(max_items)
            .map(|(card, _)| (card.clone(), self.content_by_path[&card.file_path].clone()))
            .collect()
    }

    pub fn memos_by_tag_or_kind_substring_in_roots(
        &self,
        allowed_tags: &[&str],
        allowed_roots: &[PathBuf],
        max_items: usize,
    ) -> Vec<(KnowledgeCard, String)> {
        self.memos_matching_path(allowed_tags, max_items, |path| {
            allowed_roots.iter().any(|root| path.starts_with(root))
        })
    }

    pub fn memos_by_tag_or_kind_substring(
        &self,
        allowed_tags: &[&str],
        max_items: usize,
    ) -> Vec<(KnowledgeCard, String)> {
        self.memos_matching_path(allowed_tags, max_items, |_| true)
    }

    /// Restrict eligible paths before ranking or spending the item budget.
    pub fn memos_matching_path(
        &self,
        allowed_tags: &[&str],
        max_items: usize,
        allows_path: impl Fn(&Path) -> bool,
    ) -> Vec<(KnowledgeCard, String)> {
        let allowed_lower: Vec<String> =
            allowed_tags.iter().map(|tag| tag.to_lowercase()).collect();
        let mut matched: Vec<&KnowledgeCard> = Vec::new();
        for card in self.by_path.values() {
            if card_is_task_scoped(card) || !allows_path(&card.file_path) {
                continue;
            }
            let tag_match = card.tags.iter().any(|tag| {
                let tag_lower = tag.to_lowercase();
                allowed_lower
                    .iter()
                    .any(|allowed| tag_lower.contains(allowed.as_str()))
            });
            let kind_match = card.kind.as_deref().map_or(false, |kind| {
                let kind_lower = kind.to_lowercase();
                allowed_lower
                    .iter()
                    .any(|allowed| kind_lower.contains(allowed.as_str()))
            });
            if tag_match || kind_match {
                matched.push(card);
            }
        }
        matched.sort_by(|a, b| {
            card_recency(b)
                .cmp(card_recency(a))
                .then_with(|| a.title.cmp(&b.title))
        });
        matched
            .into_iter()
            .take(max_items)
            .map(|card| {
                let content = self
                    .content_by_path
                    .get(&card.file_path)
                    .cloned()
                    .unwrap_or_default();
                (card.clone(), content)
            })
            .collect()
    }

    pub fn search(
        &self,
        query: &str,
        filters: &KnowledgeSearchFilters,
        max_items: usize,
    ) -> Vec<KnowledgeSearchHit> {
        self.search_bounded(query, filters, max_items, usize::MAX)
    }

    pub fn search_bounded(
        &self,
        query: &str,
        filters: &KnowledgeSearchFilters,
        max_items: usize,
        max_candidates_per_term: usize,
    ) -> Vec<KnowledgeSearchHit> {
        self.search_bounded_matching_path(
            query,
            filters,
            max_items,
            max_candidates_per_term,
            |_| true,
        )
    }

    pub fn search_bounded_matching_path(
        &self,
        query: &str,
        filters: &KnowledgeSearchFilters,
        max_items: usize,
        max_candidates_per_term: usize,
        allows_path: impl Fn(&Path) -> bool,
    ) -> Vec<KnowledgeSearchHit> {
        let limit = max_items.min(max_candidates_per_term.max(1));
        if limit == 0 {
            return Vec::new();
        }
        let terms = query_terms(query);
        let mut scores = HashMap::<&PathBuf, f32>::new();
        if query.trim().is_empty() {
            scores.extend(self.by_path.keys().map(|path| (path, 1.0)));
        }
        // Apply the budget to ranked claims, not insertion-ordered posting prefixes.
        let n = self.by_path.len() as f32 + 1.0;
        for term in &terms {
            if let Some(postings) = self.by_content.get(term) {
                let rarity = (n / postings.len() as f32).ln() / n.ln();
                for (path, weight) in postings {
                    *scores.entry(path).or_default() += weight * rarity;
                }
            }
        }
        let mut ranked: Vec<_> = scores
            .into_iter()
            .filter_map(|(path, score)| {
                let card = self.by_path.get(path)?;
                (allows_path(path) && card_matches_filters(card, filters)).then_some((card, score))
            })
            .collect();
        if !terms.is_empty() && !self.links_by_path.is_empty() {
            let ids: HashSet<_> = ranked.iter().map(|(card, _)| card.id.as_str()).collect();
            let mut linked = HashSet::new();
            for (card, _) in &ranked {
                if let Some(targets) = self.links_by_path.get(&card.file_path) {
                    for target in targets {
                        if target != &card.id && ids.contains(target.as_str()) {
                            linked.insert(card.id.as_str());
                            linked.insert(target.as_str());
                        }
                    }
                }
            }
            for (card, score) in &mut ranked {
                if linked.contains(card.id.as_str()) {
                    *score *= 1.25;
                }
            }
        }
        ranked.sort_unstable_by(|(a, sa), (b, sb)| {
            sb.total_cmp(sa).then_with(|| rank_cards_order(a, b))
        });
        let mut hits = Vec::new();
        let mut claims: Vec<HashSet<String>> = Vec::new();
        for (card, score) in ranked {
            let body = claim_body(&self.content_by_path[&card.file_path]).trim();
            let text = if body.is_empty() {
                card.summary.as_deref().unwrap_or_default()
            } else {
                body
            };
            if !terms.is_empty() && !card_is_task_scoped(card) {
                let claim: HashSet<_> = words(text).take(96).map(str::to_lowercase).collect();
                if claim.len() >= 3 {
                    if claims.iter().any(|other| {
                        claim.intersection(other).count() * 10 >= 9 * claim.len().max(other.len())
                    }) {
                        continue;
                    }
                    claims.push(claim);
                }
            }
            hits.push(KnowledgeSearchHit {
                card: card.clone(),
                snippet: content_snippet(text, &terms),
                score,
            });
            if hits.len() == limit {
                break;
            }
        }
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lesson_frontmatter(
        title: &str,
        tags: &[&str],
        kind: Option<&str>,
        created: &str,
        status: Option<&str>,
    ) -> KnowledgeFrontmatter {
        KnowledgeFrontmatter {
            title: Some(title.to_string()),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            kind: kind.map(|k| k.to_string()),
            created: Some(created.to_string()),
            status: status.map(|s| s.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn rewritten_note_slug_is_not_lexical_evidence_but_referenced_files_are() {
        let mut index = KnowledgeIndex::empty();
        let path = PathBuf::from("/k/2026_originalneedle.md");
        let fm = KnowledgeFrontmatter {
            filenames: vec!["src/module.rs".into()],
            ..Default::default()
        };
        index.add_from_frontmatter(path.clone(), &fm, Some("originalneedle"));
        let filters = KnowledgeSearchFilters::default();
        assert_eq!(index.search("originalneedle", &filters, 1).len(), 1);
        index.remove_path(&path);
        index.add_from_frontmatter(path, &fm, Some("replacementneedle"));
        assert!(index.search("originalneedle", &filters, 1).is_empty());
        assert_eq!(index.search("replacementneedle", &filters, 1).len(), 1);
        assert_eq!(index.search("src/module.rs", &filters, 1).len(), 1);
    }

    #[test]
    fn bounded_search_ranks_before_capping_and_is_stable_across_insert_orders() {
        let filters = KnowledgeSearchFilters::default();
        for reversed in [false, true] {
            let mut index = KnowledgeIndex::empty();
            for pos in 0..=100 {
                let id = if reversed { 100 - pos } else { pos };
                let mut fm = lesson_frontmatter(
                    "Routing",
                    &[
                        "trajectory",
                        "memory",
                        "pattern",
                        "insight",
                        "git",
                        "scope:task:board",
                    ],
                    None,
                    "2026-01-01",
                    None,
                );
                let body = if id == 100 {
                    fm.related_files.push("src/dispatch_map.rs".into());
                    fm.tags.push("component:dispatcher".into());
                    "Routing uses RelayCursor::flush_pending, memory::lookup and RareLatch"
                } else {
                    "Routing uses the default fallback"
                };
                index.add_from_frontmatter(format!("/k/{id}.md").into(), &fm, Some(body));
            }
            for query in [
                "trajectory routing RareLatch",
                "RelayCursor::flush_pending",
                "memory::lookup",
                "src/dispatch_map.rs",
                "component:dispatcher",
            ] {
                let hits = index.search_bounded(query, &filters, 1, 1);
                assert_eq!(hits.len(), 1, "{query}");
                assert_eq!(hits[0].card.file_path, Path::new("/k/100.md"), "{query}");
            }
            assert!(index.search("RareLatch", &filters, 1)[0].score >= 1.5);
            assert!(index.search("routing", &filters, 1)[0].score < 1.0);
            assert!(index
                .search(
                    "how does this work? trajectory memory pattern insight git scope:task:board",
                    &filters,
                    5
                )
                .is_empty());
            assert_eq!(
                index.search_bounded("routing", &filters, 1, 1)[0]
                    .card
                    .file_path,
                Path::new("/k/0.md")
            );
        }
    }

    #[test]
    fn bounded_search_applies_path_scope_and_diversifies_claims_without_source_footer() {
        let mut index = KnowledgeIndex::empty();
        let claim = "Restart RelayTable after updating the cluster lease token";
        for (path, body) in [
            ("/foreign/a.md", claim),
            ("/k/a.md", claim),
            ("/k/b.md", claim),
            ("/k/c.md", "RelayTable must store the primary key on disk"),
        ] {
            let fm = lesson_frontmatter("Same", &[], None, "2026-01-01", None);
            index.add_from_frontmatter(
                path.into(),
                &fm,
                Some(&format!(
                    "{body}\n\n---\nSource: trajectory `origin_{path}`"
                )),
            );
        }
        let filters = KnowledgeSearchFilters::default();
        let hits = index
            .search_bounded_matching_path("RelayTable", &filters, 2, 2, |p| p.starts_with("/k"));
        assert_eq!(
            hits.iter()
                .map(|h| h.card.file_path.as_path())
                .collect::<Vec<_>>(),
            [Path::new("/k/a.md"), Path::new("/k/c.md")]
        );
        assert!(index.search("trajectory", &filters, 4).is_empty());
        assert!(index
            .content_for_path(Path::new("/k/a.md"))
            .unwrap()
            .contains("Source: trajectory"));
    }

    #[test]
    fn explicit_links_rank_matching_claims_only_inside_the_eligible_set() {
        let mut index = KnowledgeIndex::empty();
        for (name, text) in [
            ("alpha", "relay_cursor transport"),
            ("beta", "relay_cursor scheduling"),
            ("seed", "relay_cursor journal"),
            ("unrelated", "sleep cadence"),
        ] {
            let mut fm = lesson_frontmatter(name, &[], None, "2026-01-01", None);
            fm.id = Some(name.into());
            if name == "seed" {
                fm.links = vec!["beta".into(), "unrelated".into()];
            }
            index.add_from_frontmatter(format!("/k/{name}").into(), &fm, Some(text));
        }
        let ranked = index.search("relay_cursor", &Default::default(), 10);
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked.last().unwrap().card.id, "alpha");
        let local =
            index.search_bounded_matching_path("relay_cursor", &Default::default(), 2, 2, |path| {
                path != Path::new("/k/seed")
            });
        assert_eq!(local[0].card.id, "alpha");
        assert_eq!(local[0].score, local[1].score);
        index.remove_path(Path::new("/k/seed"));
        assert_eq!(
            index.search("relay_cursor", &Default::default(), 1)[0]
                .card
                .id,
            "alpha"
        );
    }

    #[test]
    fn standing_memories_prefer_pins_and_exclude_proposals_tasks_and_generated_preferences() {
        let mut index = KnowledgeIndex::empty();
        let manual = lesson_frontmatter("Manual", &[], Some("preference"), "2026-02-02", None);
        let pin = lesson_frontmatter("Pin", &[], Some("lesson"), "2026-01-01", Some("pinned"));
        for (path, fm) in [
            ("/k/pin", pin.clone()),
            ("/foreign/pin", pin.clone()),
            (
                "/k/private",
                KnowledgeFrontmatter {
                    tags: vec!["namespace:agent:private".into()],
                    ..pin.clone()
                },
            ),
            ("/k/manual", manual.clone()),
            (
                "/k/proposal",
                KnowledgeFrontmatter {
                    status: Some("proposed".into()),
                    ..manual.clone()
                },
            ),
            (
                "/k/auto",
                KnowledgeFrontmatter {
                    source_tool: Some("buddy_memory_lifecycle:trajectory".into()),
                    ..manual.clone()
                },
            ),
            (
                "/k/review",
                KnowledgeFrontmatter {
                    review_needed: Some(true),
                    ..manual
                },
            ),
            (
                "/k/task",
                KnowledgeFrontmatter {
                    tags: vec!["scope:task:42".into()],
                    ..pin.clone()
                },
            ),
            (
                "/k/subchat",
                KnowledgeFrontmatter {
                    kind: Some("subchat".into()),
                    ..pin
                },
            ),
        ] {
            index.add_from_frontmatter(path.into(), &fm, Some(path));
        }
        let roots = [PathBuf::from("/k")];
        let notes = index.standing_memories(&roots, 10);
        assert_eq!(
            notes.into_iter().map(|(_, body)| body).collect::<Vec<_>>(),
            ["/k/pin", "/k/manual"]
        );
        let generated = lesson_frontmatter(
            "Auto",
            &["trajectory"],
            Some("preference"),
            "2026-03-01",
            None,
        );
        index.add_from_frontmatter("/k/pin".into(), &generated, Some("no longer pinned"));
        assert_eq!(index.standing_memories(&roots, 1)[0].1, "/k/manual");
        assert!(index.standing_memories(&[], 10).is_empty());
    }

    #[test]
    fn add_card_indexes_tags_filenames_and_content() {
        let mut index = KnowledgeIndex::empty();
        index.add_card_with_content(
            KnowledgeCard {
                id: "card-1".to_string(),
                title: "Routing Memo".to_string(),
                summary: Some("summary needle".to_string()),
                description: None,
                tags: vec!["Decision".to_string()],
                filenames: vec!["router.rs".to_string()],
                entities: Vec::new(),
                related_files: Vec::new(),
                related_entities: Vec::new(),
                kind: Some("decision".to_string()),
                created: Some("2026-01-01".to_string()),
                created_at: None,
                updated: None,
                file_path: PathBuf::from("/k/router.md"),
            },
            Some("content token"),
        );

        assert_eq!(
            index
                .related_for_tags(&vec!["decision".to_string()], 5)
                .len(),
            1
        );
        assert_eq!(
            index
                .related_for_files(&vec!["router.rs".to_string()], 5)
                .len(),
            1
        );

        let hits = index.search("token", &KnowledgeSearchFilters::default(), 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].card.id, "card-1");
        assert!(hits[0].snippet.contains("content token"));
    }

    #[test]
    fn memo_path_predicate_excludes_newer_foreign_cards_before_limit() {
        let mut index = KnowledgeIndex::empty();
        for (path, date, body) in [
            ("/a/lesson.md", "2026-01-01", "local"),
            ("/ab/lesson.md", "2026-01-02", "foreign"),
        ] {
            index.add_from_frontmatter(
                PathBuf::from(path),
                &lesson_frontmatter(body, &["lesson"], None, date, None),
                Some(body),
            );
        }
        let unrestricted = index.memos_by_tag_or_kind_substring(&["lesson"], 1);
        assert_eq!(unrestricted[0].1, "foreign");
        let scoped = index.memos_matching_path(&["lesson"], 1, |path| path.starts_with("/a"));
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].1, "local");
    }

    #[test]
    fn scoped_memory_filter_precedes_limit_and_includes_only_requested_roots() {
        let mut index = KnowledgeIndex::empty();
        for (path, title, created) in [
            ("/a/knowledge/a.md", "A", "2026-01-01"),
            ("/b/knowledge/b.md", "B newer", "2026-02-01"),
            ("/global/knowledge/g.md", "Global", "2025-01-01"),
        ] {
            index.add_from_frontmatter(
                PathBuf::from(path),
                &lesson_frontmatter(title, &["lesson"], None, created, None),
                Some(title),
            );
        }
        let got = index.memos_by_tag_or_kind_substring_in_roots(
            &["lesson"],
            &[
                PathBuf::from("/a/knowledge"),
                PathBuf::from("/global/knowledge"),
            ],
            1,
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0.title, "A", "excluded B must not occupy the limit");
        let got = index.memos_by_tag_or_kind_substring_in_roots(
            &["lesson"],
            &[PathBuf::from("/global/knowledge")],
            5,
        );
        assert_eq!(
            got.iter()
                .map(|(card, _)| card.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Global"]
        );
    }

    #[test]
    fn memos_by_tag_or_kind_substring_excludes_task_scoped_cards() {
        let mut index = KnowledgeIndex::empty();
        index.add_from_frontmatter(
            PathBuf::from("/k/knowledge.md"),
            &lesson_frontmatter("Knowledge Lesson", &["lesson"], None, "2026-01-02", None),
            Some("k body"),
        );
        index.add_from_frontmatter(
            PathBuf::from("/t/task.md"),
            &lesson_frontmatter(
                "Task Lesson",
                &["lesson", "scope:task", "scope:task:T-1"],
                None,
                "2026-01-09",
                None,
            ),
            Some("t body"),
        );

        let got = index.memos_by_tag_or_kind_substring(&["lesson"], 10);
        let titles: Vec<String> = got.iter().map(|(c, _)| c.title.clone()).collect();
        assert!(titles.contains(&"Knowledge Lesson".to_string()));
        assert!(!titles.contains(&"Task Lesson".to_string()));
    }
}
