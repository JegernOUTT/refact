use std::path::PathBuf;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use tokio::io::AsyncReadExt;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::files_in_workspace::check_file_privacy_for_send;

use serde::Serialize;

use crate::knowledge_graph::kg_structs::{KnowledgeGraph, KnowledgeDoc};
use refact_lsp::http::resource_guard::workspace::safe_git_path;
use sha2::{Digest, Sha256};
use crate::knowledge_graph::{build_knowledge_graph, KnowledgeFrontmatter};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadMemoryRequest {
    file_path: PathBuf,
}

pub async fn read_memory(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ReadMemoryRequest>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let forbidden = || ScratchError::new(StatusCode::FORBIDDEN, "Memory read refused".into());
    if headers.contains_key("x-refact-observation")
        || super::work::authorize(&app, &headers).is_err()
    {
        return Err(forbidden());
    }

    let missing = || ScratchError::new(StatusCode::NOT_FOUND, "Memory not found".into());
    let mut roots: Vec<_> = crate::files_correction::get_project_dirs(app.gcx.clone())
        .await
        .into_iter()
        .map(|root| root.join(crate::file_filter::KNOWLEDGE_FOLDER_NAME))
        .collect();
    roots.push(crate::memories::get_global_knowledge_dir(app.gcx.clone()).await);
    let root = roots
        .iter()
        .find(|root| request.file_path.starts_with(root))
        .ok_or_else(missing)?;
    let path = super::knowledge_ops::validate_knowledge_path(&request.file_path, root).await?;
    for candidate in [&request.file_path, &path] {
        check_file_privacy_for_send(app.gcx.clone(), candidate)
            .await
            .map_err(|_| forbidden())?;
    }
    const MAX_BYTES: u64 = 1024 * 1024;
    let mut text = String::new();
    tokio::fs::File::open(&path)
        .await
        .map_err(|_| missing())?
        .take(MAX_BYTES + 1)
        .read_to_string(&mut text)
        .await
        .map_err(|_| {
            ScratchError::new(
                StatusCode::BAD_REQUEST,
                "Memory could not be read as text".into(),
            )
        })?;
    if text.len() as u64 > MAX_BYTES {
        return Err(ScratchError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Memory is too large".into(),
        ));
    }
    // Update and archive accept only the primary workspace's knowledge root.
    let writable = super::knowledge_ops::get_knowledge_root(&app.gcx)
        .await
        .is_ok_and(|workspace| workspace == *root);
    Ok(Json(memory_details(&text, writable)))
}

fn has_source(fm: &KnowledgeFrontmatter) -> bool {
    fm.source_trajectory_id.is_some()
        || fm.source_chat_id.is_some()
        || fm.source_message_range.is_some()
}

// Keep private references and free-form reasons behind the same guards as the body.
fn memory_details(text: &str, writable: bool) -> serde_json::Value {
    let (fm, content_start) = KnowledgeFrontmatter::parse(text);
    let superseded_by = fm
        .superseded_by
        .as_deref()
        .filter(|id| fm.is_deprecated() && !id.trim().is_empty());
    let reason = superseded_by.and_then(|_| fm.extra.get("supersession_reason")?.as_str());
    let curated = fm.source_trajectory_id.is_some()
        || fm.source_tool.as_deref() == Some("memories_add_enriched");
    serde_json::json!({
        "content": &text[content_start..],
        "source_trajectory_id": fm.source_trajectory_id,
        "source_chat_id": fm.source_chat_id,
        "source_message_range": fm.source_message_range,
        "superseded_by": superseded_by,
        "supersession_reason": reason,
        "can_restore": writable && superseded_by.is_some(),
        "can_undo_creation": writable && curated && matches!(fm.status.as_deref(), None | Some("active")),
    })
}

fn normalize_tag(tag: &str) -> String {
    tag.to_lowercase().trim().to_string()
}

#[derive(Serialize)]
pub(crate) struct KgNodeJson {
    id: String,
    node_type: String,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_source: Option<bool>,
}

#[derive(Serialize)]
pub(crate) struct KgEdgeJson {
    source: String,
    target: String,
    edge_type: String,
}

#[derive(Serialize)]
pub(crate) struct KgStatsJson {
    doc_count: usize,
    tag_count: usize,
    file_count: usize,
    entity_count: usize,
    edge_count: usize,
    active_docs: usize,
    deprecated_docs: usize,
    trajectory_count: usize,
}

#[derive(Serialize)]
pub struct KnowledgeGraphJson {
    nodes: Vec<KgNodeJson>,
    edges: Vec<KgEdgeJson>,
    stats: KgStatsJson,
    // Display only: never include these entries in the graph, search results, or stats.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    superseded: Vec<KgNodeJson>,
}

pub async fn knowledge_graph_json(
    gcx: std::sync::Arc<crate::global_context::GlobalContext>,
    include_content: bool,
) -> KnowledgeGraphJson {
    let kg = build_knowledge_graph(gcx).await;
    graph_json(&kg, include_content, false)
}

fn memory_key(path: &std::path::Path) -> String {
    format!(
        "memory:{:x}",
        Sha256::digest(path.as_os_str().as_encoded_bytes())
    )
}

pub(crate) async fn member_knowledge_graph(
    gcx: std::sync::Arc<crate::global_context::GlobalContext>,
) -> Result<KnowledgeGraphJson, ScratchError> {
    let root = super::files::member_root(gcx.clone()).await?;
    let kg = build_knowledge_graph(gcx).await;
    tokio::task::spawn_blocking(move || {
        let knowledge = root.join(crate::file_filter::KNOWLEDGE_FOLDER_NAME);
        let local = dunce::canonicalize(&knowledge).is_ok_and(|path| path == knowledge);
        let visible = |path: &std::path::Path, fm: &KnowledgeFrontmatter| {
            local
                && fm.kind.as_deref() != Some("trajectory")
                && path
                    .strip_prefix(&knowledge)
                    .is_ok_and(|rel| safe_git_path(&knowledge, rel))
        };
        // Rebuild indices and counts only from visible notes, not the shared graph's tags or edges.
        let mut projected = KnowledgeGraph::new();
        for doc in kg
            .docs
            .values()
            .filter(|doc| visible(&doc.path, &doc.frontmatter))
        {
            let mut fm = doc.frontmatter.clone();
            if fm.id.as_ref().is_none_or(|id| {
                id.contains(['/', '\\'])
                    || Some(id) == fm.source_chat_id.as_ref()
                    || Some(id) == fm.source_trajectory_id.as_ref()
            }) {
                fm.id = Some(memory_key(&doc.path));
            }
            fm.filenames.retain(|name| {
                let path = std::path::Path::new(name);
                safe_git_path(&root, path.strip_prefix(&root).unwrap_or(path))
            });
            projected.add_doc(KnowledgeDoc {
                path: doc.path.clone(),
                frontmatter: fm,
                content: String::new(),
                entities: doc.entities.clone(),
            });
        }
        projected.superseded.extend(
            kg.superseded
                .iter()
                .filter(|(path, fm)| visible(path, fm))
                .cloned(),
        );
        graph_json(&projected, false, true)
    })
    .await
    .map_err(|_| {
        ScratchError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Knowledge unavailable".into(),
        )
    })
}

fn graph_json(kg: &KnowledgeGraph, include_content: bool, member: bool) -> KnowledgeGraphJson {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();

    for (id, doc) in &kg.docs {
        let label = doc.frontmatter.title.clone().unwrap_or_else(|| {
            doc.path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| id.clone())
        });
        let node_type = match doc.frontmatter.status.as_deref() {
            Some("deprecated") => "doc_deprecated",
            Some("archived") => "doc_archived",
            _ => match doc.frontmatter.kind.as_deref() {
                Some("trajectory") => "doc_trajectory",
                Some("code") => "doc_code",
                Some("decision") => "doc_decision",
                _ => "doc",
            },
        };
        nodes.push(KgNodeJson {
            id: id.clone(),
            node_type: node_type.to_string(),
            label,
            title: doc.frontmatter.title.clone(),
            content: if include_content {
                Some(doc.content.clone())
            } else {
                None
            },
            tags: Some(doc.frontmatter.tags.clone()),
            created: doc.frontmatter.created.clone(),
            file_path: (!member).then(|| doc.path.to_string_lossy().to_string()),
            kind: doc.frontmatter.kind.clone(),
            has_source: (!member && has_source(&doc.frontmatter)).then_some(true),
        });
    }

    let superseded = kg
        .superseded
        .iter()
        .filter(|(_, fm)| fm.kind.as_deref() != Some("trajectory"))
        .map(|(path, fm)| KgNodeJson {
            // Separate identities also handle old notes sharing an ID with their replacement.
            id: if member {
                memory_key(path)
            } else {
                format!("superseded:{}", path.display())
            },
            node_type: "doc_deprecated".into(),
            label: fm.title.clone().unwrap_or_else(|| {
                path.file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            }),
            title: None,
            content: None,
            tags: Some(fm.tags.clone()),
            created: fm.created.clone(),
            file_path: (!member).then(|| path.to_string_lossy().into_owned()),
            kind: Some(fm.kind_or_default().to_string()),
            has_source: (!member && has_source(fm)).then_some(true),
        })
        .collect();

    for (tag, _) in &kg.tag_index {
        let normalized = normalize_tag(tag);
        nodes.push(KgNodeJson {
            id: format!("tag:{}", normalized),
            node_type: "tag".to_string(),
            label: tag.clone(),
            has_source: None,
            title: None,
            content: None,
            tags: None,
            created: None,
            file_path: None,
            kind: None,
        });
    }

    for (file, _) in &kg.file_index {
        let label = std::path::Path::new(file)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| file.clone());
        nodes.push(KgNodeJson {
            id: format!("file:{}", file),
            node_type: "file".to_string(),
            label,
            has_source: None,
            title: None,
            content: None,
            tags: None,
            created: None,
            file_path: None,
            kind: None,
        });
    }

    for (entity, _) in &kg.entity_index {
        nodes.push(KgNodeJson {
            id: format!("entity:{}", entity),
            node_type: "entity".to_string(),
            label: entity.clone(),
            has_source: None,
            title: None,
            content: None,
            tags: None,
            created: None,
            file_path: None,
            kind: None,
        });
    }

    for (id, doc) in &kg.docs {
        for tag in &doc.frontmatter.tags {
            edges.push(KgEdgeJson {
                source: id.clone(),
                target: format!("tag:{}", normalize_tag(tag)),
                edge_type: "tagged_with".to_string(),
            });
        }
        for file in &doc.frontmatter.filenames {
            edges.push(KgEdgeJson {
                source: id.clone(),
                target: format!("file:{}", file),
                edge_type: "references_file".to_string(),
            });
        }
        for entity in &doc.entities {
            edges.push(KgEdgeJson {
                source: id.clone(),
                target: format!("entity:{}", entity),
                edge_type: "mentions".to_string(),
            });
        }
        for link in &doc.frontmatter.links {
            if kg.docs.contains_key(link) {
                edges.push(KgEdgeJson {
                    source: id.clone(),
                    target: link.clone(),
                    edge_type: "links_to".to_string(),
                });
            }
        }
        if let Some(superseded_by) = &doc.frontmatter.superseded_by {
            if kg.docs.contains_key(superseded_by) {
                edges.push(KgEdgeJson {
                    source: id.clone(),
                    target: superseded_by.clone(),
                    edge_type: "superseded_by".to_string(),
                });
            }
        }
    }

    let active_docs = kg
        .docs
        .values()
        .filter(|d| d.frontmatter.is_active())
        .count();
    let deprecated_docs = kg
        .docs
        .values()
        .filter(|d| d.frontmatter.is_deprecated())
        .count();
    let trajectory_count = kg
        .docs
        .values()
        .filter(|d| d.frontmatter.kind.as_deref() == Some("trajectory"))
        .count();

    let stats = KgStatsJson {
        doc_count: kg.docs.len(),
        tag_count: kg.tag_index.len(),
        file_count: kg.file_index.len(),
        entity_count: kg.entity_index.len(),
        edge_count: edges.len(),
        active_docs,
        deprecated_docs,
        trajectory_count,
    };

    KnowledgeGraphJson {
        nodes,
        edges,
        stats,
        superseded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn superseded_is_display_only_and_evidence_requires_a_detail_read() {
        let dir = crate::test_paths::tempdir();
        let root = dir.path().join(crate::file_filter::KNOWLEDGE_FOLDER_NAME);
        tokio::fs::create_dir_all(&root).await.unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().to_path_buf()];
        let old = root.join("old.md");
        tokio::fs::write(&old, "---\nid: old\ntitle: Earlier\nstatus: deprecated\nsuperseded_by: new\nsupersession_reason: Changed policy\nsource_trajectory_id: chat-A\nsource_message_range: '0,3'\n---\nOld body").await.unwrap();
        tokio::fs::write(
            root.join("new.md"),
            "---\nid: new\nsource_trajectory_id: chat-B\n---\nNew body",
        )
        .await
        .unwrap();
        let graph = serde_json::to_value(knowledge_graph_json(gcx.clone(), false).await).unwrap();
        assert_eq!(graph["stats"]["doc_count"], 1);
        assert_eq!(graph["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(graph["nodes"][0]["id"], "new");
        assert_eq!(graph["nodes"][0]["has_source"], true);
        let history = &graph["superseded"][0];
        assert_eq!(history["label"], "Earlier");
        assert_eq!(history["file_path"], old.to_string_lossy().as_ref());
        for key in [
            "content",
            "supersession_reason",
            "source_trajectory_id",
            "source_message_range",
        ] {
            assert!(history.get(key).is_none());
        }
        let Json(details) = read_memory(
            State(AppState::from_gcx(gcx).await),
            HeaderMap::new(),
            Json(ReadMemoryRequest {
                file_path: old,
            }),
        )
        .await
        .unwrap();
        assert_eq!(details["content"], "Old body");
        assert_eq!(details["source_trajectory_id"], "chat-A");
        assert_eq!(details["source_message_range"], "0,3");
        assert_eq!(details["superseded_by"], "new");
        assert_eq!(details["supersession_reason"], "Changed policy");
        assert_eq!(details["can_restore"], true);
        assert_eq!(details["can_undo_creation"], false);
    }

    #[test]
    fn direct_undo_is_limited_to_active_curated_workspace_notes() {
        let note = "---\nsource_trajectory_id: chat-A\nstatus: active\n---\nBody";
        assert_eq!(memory_details(note, true)["can_undo_creation"], true);
        assert_eq!(memory_details(note, false)["can_undo_creation"], false);
        assert_eq!(
            memory_details(&note.replace("active", "pinned"), true)["can_undo_creation"],
            false
        );
        assert_eq!(memory_details("Manual", true)["can_undo_creation"], false);
    }
}
