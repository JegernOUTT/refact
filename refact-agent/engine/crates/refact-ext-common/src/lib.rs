//! Shared extension root/source data and Markdown frontmatter parsing.
//!
//! Callers supply root paths. This crate does not discover workspaces, load
//! extension content, or decide which extensions may run.

pub mod config_dirs;
pub mod frontmatter;
pub mod yaml_util;
