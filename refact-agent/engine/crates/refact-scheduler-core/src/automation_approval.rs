//! The human receipt behind an exact automation approval.
//!
//! The receipt lives on the chat session (core) while the approval flow lives in the scheduler
//! runtime, so the type sits here, below both.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

pub const HUMAN_AUTOMATION_APPROVAL: &str = "exact human automation approval required";

/// How long a receipt stays usable after the call it was issued for was shown.
const RECEIPT_TTL: Duration = Duration::from_secs(900);

// No Serialize/Deserialize: a restored trajectory cannot restore authority.
pub struct AutomationApprovalReceipt {
    chat_id: String,
    project: PathBuf,
    args: Value,
    created: Instant,
    accepted: bool,
}

impl AutomationApprovalReceipt {
    /// A receipt for one displayed approval call, not yet accepted by a human.
    pub fn new(chat_id: String, project: PathBuf, args: Value) -> Self {
        Self {
            chat_id,
            project,
            args,
            created: Instant::now(),
            accepted: false,
        }
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    /// Whether the receipt is still within its lifetime.
    pub fn is_fresh(&self) -> bool {
        self.created.elapsed() < RECEIPT_TTL
    }

    /// Records the actual user decision.
    pub fn accept(&mut self) {
        self.accepted = true;
    }

    pub fn validate(
        &self,
        chat_id: &str,
        project: &Path,
        args: &Value,
        accepted: bool,
    ) -> Result<(), String> {
        if self.created.elapsed() >= RECEIPT_TTL
            || self.chat_id != chat_id
            || self.project != project
            || self.args != *args
            || (accepted && !self.accepted)
        {
            return Err("fresh exact human automation approval required; call/project/arguments changed or expired".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn receipt_binds_chat_project_arguments_and_expiry() {
        let args = json!({"action":"automation","operation":"approve","id":"x","expected_catalog_revision":2,"expected_revision":1,"security_digest":"digest"});
        let mut receipt =
            AutomationApprovalReceipt::new("chat".into(), PathBuf::from("/project"), args.clone());
        assert!(receipt
            .validate("chat", Path::new("/project"), &args, true)
            .is_err());
        receipt.accept();
        assert!(receipt
            .validate("chat", Path::new("/project"), &args, true)
            .is_ok());
        assert!(receipt
            .validate("other", Path::new("/project"), &args, true)
            .is_err());
        assert!(receipt
            .validate("chat", Path::new("/other"), &args, true)
            .is_err());
        assert!(receipt.is_fresh());
        receipt.created = Instant::now() - Duration::from_secs(901);
        assert!(!receipt.is_fresh());
        assert!(receipt
            .validate("chat", Path::new("/project"), &args, true)
            .is_err());
    }
}
