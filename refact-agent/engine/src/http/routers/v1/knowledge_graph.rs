use std::net::SocketAddr;
use std::path::PathBuf;

use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use tokio::io::AsyncReadExt;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::files_in_workspace::check_file_privacy_for_send;

use serde::Serialize;

use crate::knowledge_graph::build_knowledge_graph;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadMemoryRequest {
    file_path: PathBuf,
}

pub async fn read_memory(
    State(app): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(request): Json<ReadMemoryRequest>,
) -> Result<Json<serde_json::Value>, ScratchError> {
    let forbidden = || ScratchError::new(StatusCode::FORBIDDEN, "Memory read refused".into());
    if !super::work::protected_origin_allowed(&headers)
        || headers.contains_key("x-refact-observation")
        || super::work::authorize(&app, &headers, peer.map(|peer| peer.0)).is_err()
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
    let (_, content_start) = crate::knowledge_graph::KnowledgeFrontmatter::parse(&text);
    Ok(Json(serde_json::json!({"content": &text[content_start..]})))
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
pub(crate) struct KnowledgeGraphJson {
    nodes: Vec<KgNodeJson>,
    edges: Vec<KgEdgeJson>,
    stats: KgStatsJson,
}

pub(crate) async fn knowledge_graph_json(
    gcx: std::sync::Arc<crate::global_context::GlobalContext>,
    include_content: bool,
) -> KnowledgeGraphJson {
    let kg = build_knowledge_graph(gcx).await;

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
            file_path: Some(doc.path.to_string_lossy().to_string()),
            kind: doc.frontmatter.kind.clone(),
        });
    }

    for (tag, _) in &kg.tag_index {
        let normalized = normalize_tag(tag);
        nodes.push(KgNodeJson {
            id: format!("tag:{}", normalized),
            node_type: "tag".to_string(),
            label: tag.clone(),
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
    }
}
