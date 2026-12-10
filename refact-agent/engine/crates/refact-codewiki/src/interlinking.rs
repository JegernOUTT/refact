use std::collections::HashMap;

use refact_core::path_classifier;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedPage {
    pub page_id: String,
    pub title: String,
    pub page_type: String,
    pub target_path: String,
    pub content: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkIndex {
    by_path: HashMap<String, String>,
    by_basename: HashMap<String, String>,
    by_symbol_qname: HashMap<String, String>,
    by_target: HashMap<String, String>,
}

impl LinkIndex {
    pub fn build(pages: &[GeneratedPage]) -> LinkIndex {
        let mut index = LinkIndex::default();

        for page in pages {
            if page.target_path.is_empty() {
                continue;
            }

            index
                .by_target
                .insert(page.target_path.clone(), page.page_id.clone());

            if matches!(
                page.page_type.as_str(),
                "file_page" | "api_contract" | "infra_page"
            ) {
                index
                    .by_path
                    .insert(page.target_path.clone(), page.page_id.clone());
                index
                    .by_basename
                    .entry(basename(&page.target_path).to_string())
                    .or_insert_with(|| page.page_id.clone());
            }

            if page.page_type == "symbol_spotlight" && page.target_path.contains("::") {
                index
                    .by_symbol_qname
                    .entry(page.target_path.clone())
                    .or_insert_with(|| page.page_id.clone());
                if let Some(short_name) = page.target_path.rsplit("::").next() {
                    index
                        .by_symbol_qname
                        .entry(short_name.to_string())
                        .or_insert_with(|| page.page_id.clone());
                }
            }
        }

        index
    }

    pub fn resolve(&self, ref_: &str) -> Option<&String> {
        if is_file_ref(ref_) {
            if let Some(page_id) = self.by_path.get(ref_) {
                return Some(page_id);
            }
        }

        if let Some(page_id) = self.by_target.get(ref_) {
            return Some(page_id);
        }

        if let Some(page_id) = self.by_path.get(ref_) {
            return Some(page_id);
        }

        if !path_classifier::has_path_separator(ref_) && ref_.contains('.') {
            if let Some(page_id) = self.by_basename.get(ref_) {
                return Some(page_id);
            }
        }

        self.by_symbol_qname.get(ref_)
    }
}

fn basename(path: &str) -> &str {
    path_classifier::basename(path)
}

fn is_file_ref(ref_: &str) -> bool {
    path_classifier::has_path_separator(ref_)
        || [".py", ".ts", ".tsx", ".js", ".jsx", ".go", ".rs", ".java"]
            .iter()
            .any(|suffix| ref_.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(
        page_id: &str,
        title: &str,
        page_type: &str,
        target_path: &str,
        content: &str,
    ) -> GeneratedPage {
        GeneratedPage {
            page_id: page_id.to_string(),
            title: title.to_string(),
            page_type: page_type.to_string(),
            target_path: target_path.to_string(),
            content: content.to_string(),
        }
    }

    #[test]
    fn resolve_priority_prefers_path_for_path_like_refs() {
        let pages = vec![
            page("target", "Target", "overview", "same.rs", ""),
            page("path", "Path", "file_page", "same.rs", ""),
            page("base", "Base", "file_page", "dir/base.rs", ""),
            page("symbol", "Symbol", "symbol_spotlight", "crate::Thing", ""),
        ];
        let index = LinkIndex::build(&pages);

        assert_eq!(index.resolve("same.rs"), Some(&"path".to_string()));
        assert_eq!(index.resolve("base.rs"), Some(&"base".to_string()));
        assert_eq!(index.resolve("Thing"), Some(&"symbol".to_string()));
    }
}
