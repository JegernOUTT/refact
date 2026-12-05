//! Inputs for source resolution. The caller supplies local extension roots
//! and owns any future network or credential adapter used to resolve sources.

pub(crate) use refact_ext_common::config_dirs::source_for_dir;
pub use refact_ext_common::config_dirs::ExtDirs;
