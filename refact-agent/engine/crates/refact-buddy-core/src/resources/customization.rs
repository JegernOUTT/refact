//! Customization resource helpers core shares with Buddy (moved from
//! `buddy::resources::customization`).

use sha2::{Digest, Sha256};

/// The version token of a customization file's content: its SHA-256, in lowercase hex.
pub fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
