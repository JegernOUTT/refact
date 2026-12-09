//! The legacy RAG status shape (`ast`/`vecdb` fields kept flat for old clients) around the
//! CodeGraph status.

use serde::{Deserialize, Serialize};

use crate::global_context::SharedGlobalContext;
use refact_core::ast_types::AstStatus;

#[derive(Serialize, Deserialize, Debug)]
pub struct RagStatus {
    pub ast: Option<AstStatus>,
    pub ast_alive: String,
    #[serde(flatten)]
    pub legacy_vecdb: LegacyVecdbStatus,
    pub codegraph: Option<crate::codegraph::cg_status::CodeGraphStatus>,
    pub codegraph_alive: String,
    pub codegraph_error: String,
}

const LEGACY_AST_ALIVE: &str = "turned_off";

#[derive(Serialize, Deserialize, Debug)]
pub struct LegacyVecdbStatus {
    pub vecdb: Option<()>,
    pub vecdb_alive: String,
    pub vec_db_error: String,
}

impl Default for LegacyVecdbStatus {
    fn default() -> Self {
        Self {
            vecdb: None,
            vecdb_alive: "turned_off".into(),
            vec_db_error: String::new(),
        }
    }
}

pub(crate) async fn get_rag_status(gcx: SharedGlobalContext) -> RagStatus {
    let codegraph_status = crate::codegraph::cg_status::get_codegraph_status(gcx.clone()).await;
    let codegraph_error = codegraph_status.error.clone();
    let codegraph_message = codegraph_status.state.clone();

    RagStatus {
        ast: None,
        ast_alive: LEGACY_AST_ALIVE.to_string(),
        legacy_vecdb: LegacyVecdbStatus::default(),
        codegraph: Some(codegraph_status),
        codegraph_alive: codegraph_message,
        codegraph_error,
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn rag_status_preserves_flat_legacy_client_fields() {
        let status = RagStatus {
            ast: None,
            ast_alive: LEGACY_AST_ALIVE.into(),
            legacy_vecdb: LegacyVecdbStatus::default(),
            codegraph: None,
            codegraph_alive: "turned_off".into(),
            codegraph_error: String::new(),
        };
        let json = serde_json::to_value(status).unwrap();
        assert_eq!(json["vecdb"], serde_json::Value::Null);
        assert_eq!(json["vecdb_alive"], "turned_off");
        assert_eq!(json["vec_db_error"], "");
        assert!(json.get("legacy_vecdb").is_none());
        assert_eq!(json["codegraph_alive"], "turned_off");
    }
}
