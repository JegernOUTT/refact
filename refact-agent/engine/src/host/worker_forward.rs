use serde::Deserialize;

pub const WORKER_FORWARD_HEADER: &str = "x-refact-worker-forward";

pub const WORKER_FORWARD_ENV: &str = "REFACT_WORKER_FORWARD_TOKEN";

pub static WORKER_FORWARD_TOKEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

pub fn read_worker_forward_token_at_startup() {
    WORKER_FORWARD_TOKEN.get_or_init(|| {
        let token = std::env::var(WORKER_FORWARD_ENV).ok();
        std::env::remove_var(WORKER_FORWARD_ENV);
        token
            .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
    });
}

pub fn worker_forward_token_from_env() -> Option<&'static str> {
    WORKER_FORWARD_TOKEN
        .get()
        .and_then(|token| token.as_deref())
}

pub const RECOVERY_OPERATOR_HEADER: &str = "x-refact-owner-recovery-operator";

#[derive(Deserialize, serde::Serialize)]
pub struct RecoveryOperatorCheck {
    pub receipt: uuid::Uuid,
    pub project: String,
    pub operation: String,
}
