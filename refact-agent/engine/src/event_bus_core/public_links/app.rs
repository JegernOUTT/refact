use std::path::Path;

use html5ever::{parse_document, tendril::TendrilSink};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use refact_apps_core::AppStore;
use uuid::Uuid;

use super::{blocking, Material, Result, MAX_BYTES, MISSING, UNSUPPORTED};

pub(super) async fn published(root: &Path, id: Uuid) -> Result<Material> {
    let store = AppStore::open(root).await.map_err(|_| MISSING)?;
    let record = store.get_by_id(id).await.map_err(|_| MISSING)?;
    let bundle = store.published(&record.slug).await.map_err(|_| MISSING)?;
    if bundle.manifest.app_id != id || record.active_revision.as_ref() != Some(&bundle.revision) {
        return Err(MISSING);
    }
    blocking(move || {
        let manifest = bundle.manifest;
        if !manifest.sources.is_empty()
            || !manifest.actions.is_empty()
            || !manifest.permissions.is_empty()
        {
            return Err(UNSUPPORTED);
        }
        let bytes = bundle.files.get(&manifest.entrypoint).ok_or(MISSING)?;
        let html = inert_html(std::str::from_utf8(bytes).map_err(|_| UNSUPPORTED)?)?;
        Ok(Material::App {
            revision: bundle.revision,
            title: manifest.name,
            html,
        })
    })
    .await
}

// Emit fresh, attribute-free structural markup, never the entrypoint or an App runtime document.
fn inert_html(input: &str) -> Result<String> {
    if input.len() > MAX_BYTES || input.matches('<').count() > 8192 {
        return Err(UNSUPPORTED);
    }
    let dom = parse_document(RcDom::default(), Default::default()).one(input);
    let mut html = String::new();
    emit(&dom.document, &mut html, 0)?;
    if html.trim().is_empty() || html.len() > MAX_BYTES {
        return Err(UNSUPPORTED);
    }
    Ok(html)
}

fn emit(node: &Handle, html: &mut String, depth: usize) -> Result<()> {
    if depth > 64 {
        return Err(UNSUPPORTED);
    }
    let tag = match &node.data {
        NodeData::Document => None,
        NodeData::Doctype {
            ..
        }
        | NodeData::Comment {
            ..
        } => return Ok(()),
        NodeData::Text {
            contents,
        } => {
            html.push_str(
                &contents
                    .borrow()
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;"),
            );
            return Ok(());
        }
        NodeData::Element {
            name,
            attrs,
            ..
        } if name.ns.as_ref() == "http://www.w3.org/1999/xhtml" => {
            let tag: &str = name.local.as_ref();
            let attrs = attrs.borrow();
            if tag == "meta"
                && attrs.len() == 1
                && attrs[0].name.local.as_ref() == "charset"
                && attrs[0].value.eq_ignore_ascii_case("utf-8")
            {
                return Ok(());
            }
            if attrs
                .iter()
                .any(|attr| !matches!(attr.name.local.as_ref(), "id" | "class" | "lang"))
            {
                return Err(UNSUPPORTED);
            }
            match tag {
                "html" | "head" | "body" => None,
                "title" => return Ok(()),
                "main" | "section" | "article" | "header" | "footer" | "div" | "span" | "h1"
                | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "br" | "hr" | "strong" | "em" | "b"
                | "i" | "small" | "blockquote" | "pre" | "code" | "ul" | "ol" | "li" | "dl"
                | "dt" | "dd" | "table" | "caption" | "thead" | "tbody" | "tfoot" | "tr" | "th"
                | "td" => Some(tag),
                _ => return Err(UNSUPPORTED),
            }
        }
        _ => return Err(UNSUPPORTED),
    };
    if let Some(tag) = tag {
        html.push_str(&format!("<{tag}>"));
    }
    for child in node.children.borrow().iter() {
        emit(child, html, depth + 1)?;
    }
    if let Some(tag) = tag.filter(|tag| !matches!(*tag, "br" | "hr")) {
        html.push_str(&format!("</{tag}>"));
    }
    Ok(())
}
