mod session;
mod store;
#[cfg(test)]
mod tests;
mod web;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::Instant;
use uuid::Uuid;

use crate::host::auth_tokens::token_matches;
use crate::host::clock::now_ms;
use store::{DeviceInfo, Store};

const COOKIE_PREFIX: &str = "__Host-refact-device-";
const TTL: Duration = Duration::from_secs(5 * 60);
const MAX_PENDING: usize = 16;
const MAX_DEVICES: usize = 64;
const DEVICE_LIFETIME: Duration = Duration::from_secs(365 * 24 * 60 * 60);

#[derive(Clone)]
pub(super) struct Pairing {
    cookie: Arc<str>,
    pending: Arc<Mutex<Pending>>,
    store: Store,
}

#[derive(Default)]
struct Pending {
    invites: Vec<Ticket>,
    claims: Vec<Claim>,
}

struct Ticket {
    origin: String,
    digest: String,
    deadline: Instant,
    expires_at_ms: u64,
}

enum Exchange {
    Denied,
    Waiting,
    Paired(String),
}

struct Claim {
    ticket: Ticket,
    id: String,
    name: String,
    code: String,
    approved_at_ms: Option<u64>,
}

fn secret() -> String {
    Uuid::new_v4().simple().to_string()
}

fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

impl Ticket {
    fn new(origin: String, secret: &str) -> Self {
        Self {
            origin,
            digest: digest(secret),
            deadline: Instant::now() + TTL,
            expires_at_ms: now_ms() + TTL.as_millis() as u64,
        }
    }

    fn valid(&self) -> bool {
        Instant::now() < self.deadline && now_ms() < self.expires_at_ms
    }

    fn matches(&self, origin: &str, hash: &str) -> bool {
        self.origin == origin && token_matches(hash, &self.digest)
    }
}

impl Claim {
    fn device(&self) -> Option<DeviceInfo> {
        Some(DeviceInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            paired_at_ms: self.approved_at_ms?,
            last_seen_ms: None,
        })
    }
}

impl Pairing {
    pub(super) fn new(dir: PathBuf, scope: &str) -> Self {
        assert!(
            !scope.is_empty()
                && scope
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        );
        Self {
            cookie: format!("{COOKIE_PREFIX}{scope}").into(),
            pending: Arc::default(),
            store: Store::new(dir.join(format!("devices-{scope}.json"))),
        }
    }

    pub(super) fn wrap(&self, router: Router) -> Router {
        web::wrap(self, router)
    }

    async fn pending(&self) -> MutexGuard<'_, Pending> {
        let mut pending = self.pending.lock().await;
        pending.invites.retain(Ticket::valid);
        pending.claims.retain(|c| c.ticket.valid());
        pending
    }

    pub(super) async fn cancel_pending(&self) {
        *self.pending.lock().await = Pending::default();
    }

    pub(super) async fn snapshot(&self) -> Result<(Value, Value), String> {
        let state = self.pending().await;
        let mut devices = self.store.list().await?;
        let mut pending = Vec::new();
        for claim in &state.claims {
            if let Some(device) = claim.device() {
                devices.push(device);
            } else {
                pending.push(json!({
                    "id": claim.id, "name": claim.name, "code": claim.code,
                    "expires_at_ms": claim.ticket.expires_at_ms,
                }));
            }
        }
        Ok((json!(devices), Value::Array(pending)))
    }

    pub(super) async fn invite(&self, origin: &str) -> Result<Value, String> {
        let origin = url::Url::parse(origin)
            .ok()
            .filter(|url| url.scheme() == "https" && url.has_host())
            .ok_or("Pairing requires an HTTPS origin")?
            .origin()
            .ascii_serialization();
        let mut state = self.pending().await;
        let count = state.invites.len() + state.claims.len();
        if count >= MAX_PENDING || count + self.store.list().await?.len() >= MAX_DEVICES {
            return Err("Too many devices or outstanding invitations".into());
        }
        let token = secret();
        let url = format!("{origin}/_refact/pair#{token}");
        let ticket = Ticket::new(origin, &token);
        let expires_at_ms = ticket.expires_at_ms;
        state.invites.push(ticket);
        Ok(json!({"url": url, "expires_at_ms": expires_at_ms}))
    }

    async fn claim(&self, origin: String, token: &str, name: &str) -> Option<Value> {
        let name = name.trim();
        if name.is_empty()
            || name.chars().count() > 64
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || " ._-'()".contains(c))
        {
            return None;
        }
        let mut state = self.pending().await;
        let hash = digest(token);
        let index = state
            .invites
            .iter()
            .position(|i| i.matches(&origin, &hash))?;
        state.invites.swap_remove(index);
        let secret = secret();
        let seed = Uuid::new_v4().as_u128() % 1_000_000;
        let code = (0..=state.claims.len())
            .map(|i| format!("{:06}", (seed + i as u128) % 1_000_000))
            .find(|code| !state.claims.iter().any(|c| &c.code == code))?;
        let claim = Claim {
            ticket: Ticket::new(origin, &secret),
            id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            code,
            approved_at_ms: None,
        };
        let result = json!({
            "id": claim.id, "code": claim.code, "secret": secret,
            "expires_at_ms": claim.ticket.expires_at_ms,
        });
        state.claims.push(claim);
        Some(result)
    }

    pub(super) async fn decide(&self, id: &str, code: Option<&str>) -> Result<(), String> {
        let mut state = self.pending().await;
        let index = state
            .claims
            .iter()
            .position(|c| c.id == id && c.approved_at_ms.is_none())
            .ok_or("Pairing request not found or expired")?;
        if let Some(code) = code {
            let claim = &mut state.claims[index];
            if !token_matches(code, &claim.code) {
                return Err("Device code does not match".into());
            }
            claim.approved_at_ms = Some(now_ms());
        } else {
            state.claims.swap_remove(index);
        }
        Ok(())
    }

    async fn exchange(&self, origin: &str, id: &str, proof: &str) -> Result<Exchange, String> {
        let mut state = self.pending().await;
        let hash = digest(proof);
        let Some(index) = state
            .claims
            .iter()
            .position(|c| c.id == id && c.ticket.matches(origin, &hash))
        else {
            return Ok(Exchange::Denied);
        };
        let Some(device) = state.claims[index].device() else {
            return Ok(Exchange::Waiting);
        };
        // Consume before awaiting persistence: a disconnected client cannot replay the approval.
        state.claims.swap_remove(index);
        let token = secret();
        self.store.add(device, digest(&token)).await?;
        Ok(Exchange::Paired(token))
    }

    pub(super) async fn revoke(&self, id: &str) -> Result<(), String> {
        let mut state = self.pending().await;
        if let Some(index) = state
            .claims
            .iter()
            .position(|c| c.id == id && c.approved_at_ms.is_some())
        {
            state.claims.swap_remove(index);
            return Ok(());
        }
        self.store.revoke(id.to_owned()).await
    }
}
