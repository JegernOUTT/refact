//! The engine's v1 routes (`v1::routes`). Core assembles the router (`make_refact_http_server`,
//! `v1::make_v1_router`) and keeps the GUI and build-info handlers; their old paths stay valid here.

pub mod v1;

pub use refact_lsp::http::routers::{gui, info, make_refact_http_server};
