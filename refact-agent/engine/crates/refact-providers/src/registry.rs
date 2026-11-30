use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::ops::{Deref, DerefMut};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::config_store;
use crate::identity::provider_identity_from_yaml;
use crate::instance::ProviderInstance;
use crate::traits::ProviderTrait;
use crate::{
    anthropic::AnthropicProvider, openai::OpenAIProvider,
    openai_responses::OpenAIResponsesProvider, openai_codex::OpenAICodexProvider,
    openrouter::OpenRouterProvider, ollama::OllamaProvider, lmstudio::LMStudioProvider,
    vllm::VLLMProvider, groq::GroqProvider, deepseek::DeepseekProvider, doubao::DoubaoProvider,
    xai::XAIProvider, xai_responses::XAIResponsesProvider, xai_oauth::XAIOAuthProvider,
    google_gemini::GoogleGeminiProvider, google_antigravity::GoogleAntigravityProvider,
    qwen::QwenProvider, kimi::KimiProvider, zhipu::ZhipuProvider, minimax::MiniMaxProvider,
    github_copilot::GitHubCopilotProvider, custom::CustomProvider, claude_code::ClaudeCodeProvider,
    opencode::OpenCodeProvider, litellm::LiteLLMProvider,
};

pub const PROVIDER_NAMES: &[&str] = &[
    "anthropic",
    "openai",
    "openai_responses",
    "openai_codex",
    "openrouter",
    "ollama",
    "lmstudio",
    "vllm",
    "litellm",
    "groq",
    "deepseek",
    "doubao",
    "xai",
    "xai_responses",
    "xai_oauth",
    "google_gemini",
    "google_antigravity",
    "qwen",
    "kimi",
    "zhipu",
    "minimax",
    "opencode",
    "github_copilot",
    "custom",
    "claude_code",
];

pub fn create_provider(name: &str) -> Option<Box<dyn ProviderTrait>> {
    match name {
        "anthropic" => Some(Box::new(AnthropicProvider::default())),
        "openai" => Some(Box::new(OpenAIProvider::default())),
        "openai_responses" => Some(Box::new(OpenAIResponsesProvider::default())),
        "openai_codex" => Some(Box::new(OpenAICodexProvider::default())),
        "openrouter" => Some(Box::new(OpenRouterProvider::default())),
        "ollama" => Some(Box::new(OllamaProvider::default())),
        "lmstudio" => Some(Box::new(LMStudioProvider::default())),
        "vllm" => Some(Box::new(VLLMProvider::default())),
        "litellm" => Some(Box::new(LiteLLMProvider::default())),
        "groq" => Some(Box::new(GroqProvider::default())),
        "deepseek" => Some(Box::new(DeepseekProvider::default())),
        "doubao" => Some(Box::new(DoubaoProvider::default())),
        "xai" => Some(Box::new(XAIProvider::default())),
        "xai_responses" => Some(Box::new(XAIResponsesProvider::default())),
        "xai_oauth" => Some(Box::new(XAIOAuthProvider::default())),
        "google_gemini" => Some(Box::new(GoogleGeminiProvider::default())),
        "google_antigravity" => Some(Box::new(GoogleAntigravityProvider::default())),
        "qwen" => Some(Box::new(QwenProvider::default())),
        "kimi" => Some(Box::new(KimiProvider::default())),
        "zhipu" => Some(Box::new(ZhipuProvider::default())),
        "minimax" => Some(Box::new(MiniMaxProvider::default())),
        "opencode" => Some(Box::new(OpenCodeProvider::default())),
        "github_copilot" => Some(Box::new(GitHubCopilotProvider::default())),
        "custom" => Some(Box::new(CustomProvider::default())),
        "claude_code" => Some(Box::new(ClaudeCodeProvider::default())),
        _ => None,
    }
}

#[derive(Clone, Copy, Default)]
pub struct ProviderInstanceAuthority {
    pub revision: Option<u64>,
    pub caps_revision: Option<u64>,
    pub auth_epoch: Option<u64>,
}

/// Only the access credential needed to dispatch; never holds a refresh token.
/// Intentionally not serializable or printable.
pub struct OAuthDispatchCredential {
    pub base: &'static str,
    pub access_token: String,
    pub expires_at: i64,
    pub claude_console: bool,
}

impl OAuthDispatchCredential {
    fn from_provider(provider: &dyn ProviderTrait) -> Option<Self> {
        let any = provider.as_any();
        let (base, access_token, expires_at, claude_console) =
            if let Some(provider) = any.downcast_ref::<OpenAICodexProvider>() {
                let tokens = &provider.oauth_tokens;
                ("openai_codex", &tokens.access_token, tokens.expires_at, false)
            } else if let Some(provider) = any.downcast_ref::<XAIOAuthProvider>() {
                let tokens = &provider.oauth_tokens;
                ("xai_oauth", &tokens.access_token, tokens.expires_at, false)
            } else if let Some(provider) = any.downcast_ref::<GoogleAntigravityProvider>() {
                let tokens = &provider.oauth_tokens;
                ("google_antigravity", &tokens.access_token, tokens.expires_at, false)
            } else if let Some(provider) = any.downcast_ref::<ClaudeCodeProvider>() {
                let mode = provider.oauth_mode()?;
                let tokens = provider.active_oauth_tokens();
                if tokens.oauth_mode.as_ref().is_some_and(|saved| saved != &mode) {
                    return None;
                }
                ("claude_code", &tokens.access_token, tokens.expires_at, provider.is_console_oauth())
            } else {
                return None;
            };
        (provider.base_provider_name() == base).then(|| Self {
            base,
            access_token: access_token.clone(),
            expires_at,
            claude_console,
        })
    }
}

struct ProviderDispatchEntry {
    authority: ProviderInstanceAuthority,
    oauth: Option<OAuthDispatchCredential>,
}

#[derive(Default)]
pub struct ProviderDispatchSnapshot(HashMap<String, ProviderDispatchEntry>);

impl ProviderDispatchSnapshot {
    pub fn instance(&self, id: &str) -> ProviderInstanceAuthority {
        self.0.get(id).map(|entry| entry.authority).unwrap_or_default()
    }

    pub fn oauth_credential(&self, id: &str) -> Option<&OAuthDispatchCredential> {
        self.0.get(id)?.oauth.as_ref()
    }
}

/// Live dispatch authority, independent of the lock protecting provider objects.
/// Revisions and OAuth access credentials are published together; observers
/// never acquire the provider registry lock.
#[derive(Clone)]
pub struct ProviderDispatchAuthority(tokio::sync::watch::Receiver<ProviderDispatchSnapshot>);

impl ProviderDispatchAuthority {
    pub fn snapshot(&self) -> tokio::sync::watch::Ref<'_, ProviderDispatchSnapshot> {
        self.0.borrow()
    }

    pub fn is_closed(&self) -> bool {
        self.0.has_changed().is_err()
    }

    pub async fn changed(&mut self) -> bool {
        self.0.changed().await.is_ok()
    }
}

pub struct ProviderRegistry {
    providers: Vec<Box<dyn ProviderTrait>>,
    revision: u64,
    caps_revision: u64,
    instance_revisions: HashMap<String, u64>,
    instance_caps_revisions: HashMap<String, u64>,
    disk_digests: HashMap<String, [u8; 32]>,
    oauth_file_transactions: HashMap<String, std::sync::Weak<()>>,
    auth_epochs: HashMap<String, u64>,
    changes: tokio::sync::watch::Sender<u64>,
    dispatch: tokio::sync::watch::Sender<ProviderDispatchSnapshot>,
    quota_observed: std::sync::Arc<tokio::sync::Notify>,
}

#[derive(Clone, Copy)]
enum ProviderMutationKind {
    Structural,
    OAuthRotation,
    AuthRevocation,
}

/// Publishes the updated provider and its revision together when the edit ends.
pub struct ProviderMutation<'a> {
    registry: &'a mut ProviderRegistry,
    index: usize,
    id: String,
    kind: ProviderMutationKind,
}

impl Deref for ProviderMutation<'_> {
    type Target = dyn ProviderTrait;

    fn deref(&self) -> &Self::Target {
        self.registry.providers[self.index].as_ref()
    }
}

impl DerefMut for ProviderMutation<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.registry.providers[self.index].as_mut()
    }
}

impl Drop for ProviderMutation<'_> {
    fn drop(&mut self) {
        // An interrupted mutation is not a completed same-identity rotation.
        let kind = if std::thread::panicking() {
            ProviderMutationKind::AuthRevocation
        } else {
            self.kind
        };
        self.registry.finish_mutation(&self.id, kind);
    }
}

fn same_oauth_settings(current: &dyn ProviderTrait, next: &dyn ProviderTrait) -> bool {
    if current.base_provider_name() != next.base_provider_name() {
        return false;
    }
    macro_rules! same_tokens {
        ($ty:ty) => {
            if let Some(current) = current.as_any().downcast_ref::<$ty>() {
                return next
                    .as_any()
                    .downcast_ref::<$ty>()
                    .is_some_and(|next| current.oauth_tokens == next.oauth_tokens);
            }
        };
    }
    same_tokens!(OpenAICodexProvider);
    same_tokens!(XAIOAuthProvider);
    same_tokens!(GoogleAntigravityProvider);
    if let Some(current) = current.as_any().downcast_ref::<ClaudeCodeProvider>() {
        return next
            .as_any()
            .downcast_ref::<ClaudeCodeProvider>()
            .is_some_and(|next| {
                current.oauth_mode().is_some()
                    && current.oauth_mode() == next.oauth_mode()
                    && current.transport.base_url == next.transport.base_url
                    && current.transport.oauth_workspace_id == next.transport.oauth_workspace_id
                    && claude_oauth_tokens_match(current, next)
            });
    }
    false
}

fn claude_oauth_tokens_match(current: &ClaudeCodeProvider, next: &ClaudeCodeProvider) -> bool {
    let mode = current.oauth_mode();
    let mut current = current.active_oauth_tokens().clone();
    let mut next = next.active_oauth_tokens().clone();
    current.oauth_mode = current.oauth_mode.or_else(|| mode.clone());
    next.oauth_mode = next.oauth_mode.or(mode);
    current == next
}

pub fn same_claude_oauth_identity(current: &ClaudeCodeProvider, next: &ClaudeCodeProvider) -> bool {
    let (old, new) = (current.active_oauth_tokens(), next.active_oauth_tokens());
    let mode = current.oauth_mode();
    mode.is_some()
        && next.oauth_mode() == mode
        && old
            .oauth_mode
            .as_ref()
            .is_none_or(|saved| Some(saved) == mode.as_ref())
        && new
            .oauth_mode
            .as_ref()
            .is_none_or(|saved| Some(saved) == mode.as_ref())
        && current.transport.base_url == next.transport.base_url
        && current.transport.oauth_workspace_id == next.transport.oauth_workspace_id
        && !old.access_token.is_empty()
        && !new.access_token.is_empty()
        && old.workspace_id == new.workspace_id
        && (old.workspace_id.as_ref().is_some_and(|id| !id.is_empty())
            || (!old.refresh_token.is_empty() && old.refresh_token == new.refresh_token))
}

pub fn same_claude_settings_except_active_oauth(
    current: &ClaudeCodeProvider,
    next: &ClaudeCodeProvider,
) -> bool {
    let mut next = next.clone();
    next.set_active_oauth_tokens(current.active_oauth_tokens().clone());
    let mut current = current.clone();
    current.set_active_oauth_tokens(current.active_oauth_tokens().clone());
    serde_yaml::to_value(current)
        .ok()
        .zip(serde_yaml::to_value(next).ok())
        .is_some_and(|(disk, live)| disk == live)
}

impl ProviderRegistry {
    pub fn new() -> Self {
        Self {
            providers: Vec::new(),
            revision: 0,
            caps_revision: 0,
            instance_revisions: HashMap::new(),
            instance_caps_revisions: HashMap::new(),
            disk_digests: HashMap::new(),
            oauth_file_transactions: HashMap::new(),
            auth_epochs: HashMap::new(),
            changes: tokio::sync::watch::channel(0).0,
            dispatch: tokio::sync::watch::channel(ProviderDispatchSnapshot::default()).0,
            quota_observed: Default::default(),
        }
    }

    pub fn dispatch_authority(&self) -> ProviderDispatchAuthority {
        ProviderDispatchAuthority(self.dispatch.subscribe())
    }

    fn publish_dispatch(&self, id: &str) {
        let revision = self.instance_revisions.get(id).copied();
        let authority = ProviderInstanceAuthority {
            revision,
            caps_revision: self.instance_caps_revision(id),
            auth_epoch: self.auth_epoch(id),
        };
        let oauth = self.get(id).and_then(OAuthDispatchCredential::from_provider);
        self.dispatch.send_modify(|snapshot| {
            if revision.is_some() {
                snapshot.0.insert(id.to_owned(), ProviderDispatchEntry { authority, oauth });
            } else {
                snapshot.0.remove(id);
            }
        });
        self.changes.send_replace(self.revision);
    }

    pub fn add(&mut self, mut provider: Box<dyn ProviderTrait>) {
        let name = provider.name().to_string();
        let index = self
            .providers
            .iter()
            .position(|current| current.name() == name);
        let same_auth = index.is_some_and(|index| {
            same_oauth_settings(self.providers[index].as_ref(), provider.as_ref())
        });
        self.revision = self.revision.wrapping_add(1);
        self.caps_revision = self.revision;
        if !same_auth {
            self.auth_epochs.insert(name.clone(), self.revision);
        }
        self.instance_caps_revisions
            .insert(name.clone(), self.revision);
        self.instance_revisions.insert(name.clone(), self.revision);
        if let Some(provider) = provider.as_any_mut().downcast_mut::<XAIOAuthProvider>() {
            provider.notify_quota_observed(self.quota_observed.clone());
        }
        if let Some(index) = index {
            self.providers[index] = provider;
        } else {
            self.providers.push(provider);
        }
        self.publish_dispatch(&name);
    }

    pub fn remove(&mut self, instance_id: &str) -> Option<Box<dyn ProviderTrait>> {
        let index = self
            .providers
            .iter()
            .position(|provider| provider.name() == instance_id)?;
        self.revision = self.revision.wrapping_add(1);
        self.caps_revision = self.revision;
        self.instance_revisions.remove(instance_id);
        self.instance_caps_revisions.remove(instance_id);
        self.oauth_file_transactions.remove(instance_id);
        self.auth_epochs.remove(instance_id);
        let removed = self.providers.remove(index);
        self.publish_dispatch(instance_id);
        Some(removed)
    }

    pub fn has_instance(&self, instance_id: &str) -> bool {
        self.providers
            .iter()
            .any(|provider| provider.name() == instance_id)
    }

    #[allow(dead_code)]
    pub fn instances_for_base(&self, base_provider: &str) -> Vec<&dyn ProviderTrait> {
        self.iter()
            .filter(|(_, provider)| provider.base_provider_name() == base_provider)
            .map(|(_, provider)| provider)
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<&dyn ProviderTrait> {
        self.providers
            .iter()
            .find(|p| p.name() == name)
            .map(|p| p.as_ref())
    }

    fn finish_mutation(&mut self, id: &str, kind: ProviderMutationKind) {
        self.revision = self.revision.wrapping_add(1);
        if !matches!(kind, ProviderMutationKind::OAuthRotation) {
            self.caps_revision = self.revision;
            self.instance_caps_revisions.insert(id.to_owned(), self.revision);
        }
        if matches!(kind, ProviderMutationKind::AuthRevocation) {
            self.auth_epochs.insert(id.to_owned(), self.revision);
        }
        self.instance_revisions.insert(id.to_owned(), self.revision);
        self.publish_dispatch(id);
    }

    fn mutation(&mut self, name: &str, kind: ProviderMutationKind) -> Option<ProviderMutation<'_>> {
        let index = self.providers.iter().position(|p| p.name() == name)?;
        Some(ProviderMutation { registry: self, index, id: name.to_owned(), kind })
    }

    pub fn get_mut(&mut self, name: &str) -> Option<ProviderMutation<'_>> {
        self.mutation(name, ProviderMutationKind::Structural)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &dyn ProviderTrait)> {
        self.providers.iter().map(|p| (p.name(), p.as_ref()))
    }

    pub fn get_mut_for_oauth_rotation(
        &mut self,
        name: &str,
        same_identity: bool,
    ) -> Option<ProviderMutation<'_>> {
        self.mutation(name, if same_identity {
            ProviderMutationKind::OAuthRotation
        } else {
            ProviderMutationKind::AuthRevocation
        })
    }

    pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn quota_observed(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.quota_observed.clone()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn caps_revision(&self) -> u64 {
        self.caps_revision
    }

    pub fn instance_caps_revision(&self, id: &str) -> Option<u64> {
        self.instance_caps_revisions.get(id).copied()
    }

    pub fn record_disk_digest(&mut self, id: &str, digest: [u8; 32]) {
        self.disk_digests.insert(id.to_owned(), digest);
    }

    pub fn begin_oauth_file_transaction(&mut self, id: &str) -> std::sync::Arc<()> {
        let transaction = std::sync::Arc::new(());
        self.oauth_file_transactions
            .insert(id.to_owned(), std::sync::Arc::downgrade(&transaction));
        transaction
    }

    pub fn instance_revisions(&self) -> &HashMap<String, u64> {
        &self.instance_revisions
    }

    pub fn disk_instance_ids(&self) -> impl Iterator<Item = &String> {
        self.disk_digests.keys()
    }

    pub fn auth_epoch(&self, id: &str) -> Option<u64> {
        self.auth_epochs.get(id).copied()
    }

    pub fn advance_auth_epoch(&mut self, id: &str) {
        if self.auth_epochs.contains_key(id) {
            self.finish_mutation(id, ProviderMutationKind::AuthRevocation);
        }
    }

    pub fn acknowledge_oauth_rotation(
        &mut self,
        id: &str,
        previous: [u8; 32],
        written: [u8; 32],
    ) -> bool {
        if self.disk_digests.get(id) != Some(&previous) {
            return false;
        }
        self.record_disk_digest(id, written);
        true
    }

    fn disk_provider_needs_update(&self, id: &str, digest: &[u8; 32]) -> bool {
        self.disk_digests.get(id) != Some(digest) || !self.has_instance(id)
    }

    pub fn disk_reconcile_needs_write(&self, observed: &LocalProviderConfig) -> bool {
        observed.providers.iter().any(|(id, candidate)| {
            candidate.as_ref().is_some_and(|(digest, _)| self.disk_provider_needs_update(id, digest))
        }) || observed.deleted.iter().any(|id| {
            self.disk_digests.contains_key(id) || self.has_instance(id)
        })
    }

    pub fn reconcile_disk(
        &mut self,
        observed: LocalProviderConfig,
        observed_revision: u64,
        expected: &HashMap<String, u64>,
    ) -> Option<bool> {
        let conflicted = |id: &str| {
            self.oauth_file_transactions
                .get(id)
                .is_some_and(|transaction| transaction.strong_count() != 0)
                || match (self.instance_revisions.get(id), expected.get(id)) {
                    (None, None) => self.revision != observed_revision,
                    (current, previous) => current != previous,
                }
        };
        if observed.providers.iter().any(|(id, candidate)| {
            candidate
                .as_ref()
                .is_some_and(|(digest, _)| self.disk_provider_needs_update(id, digest))
                && conflicted(id)
        }) || observed
            .deleted
            .iter()
            .any(|id| self.has_instance(id) && conflicted(id))
        {
            return None;
        }
        let mut changed = false;
        for (id, candidate) in observed.providers {
            let Some((digest, provider)) = candidate else {
                continue;
            };
            if !self.disk_provider_needs_update(&id, &digest) {
                continue;
            }
            let mut visible_change = true;
            if let Some(tokens) = self.get(&id).and_then(|current| {
                if current.display_name() != provider.display_name() {
                    return None;
                }
                let current = current.as_any().downcast_ref::<ClaudeCodeProvider>()?;
                let next = provider.as_any().downcast_ref::<ClaudeCodeProvider>()?;
                (same_claude_oauth_identity(current, next)
                    && same_claude_settings_except_active_oauth(current, next))
                .then(|| {
                    (
                        next.active_oauth_tokens().clone(),
                        current.active_oauth_tokens().is_expired()
                            != next.active_oauth_tokens().is_expired(),
                    )
                })
            }) {
                let (tokens, visibility_changed) = tokens;
                let mut entry = if visibility_changed {
                    self.get_mut(&id)
                } else {
                    self.get_mut_for_oauth_rotation(&id, true)
                }
                .expect("Claude provider checked immediately before mutation");
                let current = entry
                    .as_any_mut()
                    .downcast_mut::<ClaudeCodeProvider>()
                    .expect("Claude provider checked immediately before mutation");
                current.set_active_oauth_tokens(tokens);
                visible_change = visibility_changed;
            } else {
                self.add(provider);
            }
            self.record_disk_digest(&id, digest);
            changed |= visible_change;
        }
        for id in observed.deleted {
            self.disk_digests.remove(&id);
            changed |= self.remove(&id).is_some();
        }
        Some(changed)
    }
}

pub struct LocalProviderConfig {
    providers: HashMap<String, Option<([u8; 32], Box<dyn ProviderTrait>)>>,
    deleted: Vec<String>,
    pub defaults: io::Result<Option<String>>,
}

pub fn local_provider_config(
    mut files: BTreeMap<String, io::Result<String>>,
    known: &[String],
) -> LocalProviderConfig {
    let defaults = files.remove("defaults.yaml").transpose();
    let mut providers = HashMap::new();
    for (name, content) in files {
        let Some(id) = Path::new(&name).file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if crate::identity::validate_provider_instance_id(id).is_err() {
            continue;
        }
        if providers.get(id).is_some_and(Option::is_some) {
            continue;
        }
        let candidate = match content {
            Ok(content) => local_provider(id, &content)
                .ok()
                .map(|provider| (Sha256::digest(content).into(), provider)),
            Err(_) => None,
        };
        providers.insert(id.to_owned(), candidate);
    }
    let deleted = known
        .iter()
        .filter(|id| !providers.contains_key(*id))
        .cloned()
        .collect();
    LocalProviderConfig {
        providers,
        deleted,
        defaults,
    }
}

fn local_provider(id: &str, content: &str) -> Result<Box<dyn ProviderTrait>, String> {
    let mut yaml = serde_yaml::from_str(content).map_err(|_| "Invalid provider YAML")?;
    let identity = provider_identity_from_yaml(id, &yaml)?;
    if yaml.get("credential").is_some()
        && !matches!(identity.base_provider.as_str(), "custom" | "litellm")
    {
        return Err("Unsupported provider credential".to_owned());
    }
    crate::config_store::strip_legacy_litellm_fields(id, &mut yaml);
    let mut provider = create_provider(&identity.base_provider).ok_or("Unknown provider kind")?;
    provider.provider_settings_apply(yaml)?;
    if identity.wrap_instance {
        provider = match identity.display_name {
            Some(display_name) => Box::new(ProviderInstance::new(
                identity.instance_id,
                identity.base_provider,
                display_name,
                provider,
            )),
            None => Box::new(ProviderInstance::from_inner(identity.instance_id, provider)),
        };
    }
    Ok(provider)
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

pub async fn load_providers_from_config(
    config_dir: &Path,
    http_client: &reqwest::Client,
) -> Result<ProviderRegistry, String> {
    let mut registry = ProviderRegistry::new();

    let providers_dir = config_dir.join("providers.d");
    if !providers_dir.exists() {
        return Ok(registry);
    }

    let mut entries = match tokio::fs::read_dir(&providers_dir).await {
        Ok(e) => e,
        Err(_) => return Ok(registry),
    };
    let mut paths = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        paths.push(entry.path());
    }
    paths.sort();
    let mut seen_stems = HashSet::new();

    for path in paths {
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str());
        if ext != Some("yaml") && ext != Some("yml") {
            continue;
        }
        let instance_id = match path.file_stem().and_then(|s| s.to_str()) {
            Some(n) => n,
            None => continue,
        };

        let content = match tokio::fs::read_to_string(&path).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Failed to read provider config {}: {}", path.display(), e);
                continue;
            }
        };

        let mut yaml: serde_yaml::Value = match serde_yaml::from_str(&content) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("Failed to parse provider config {}: {}", path.display(), e);
                continue;
            }
        };

        let identity = match provider_identity_from_yaml(instance_id, &yaml) {
            Ok(identity) => identity,
            Err(e) => {
                tracing::warn!("Ignoring provider config {}: {}", path.display(), e);
                continue;
            }
        };
        if crate::config_store::strip_legacy_litellm_fields(instance_id, &mut yaml) {
            if let Err(e) = crate::config_store::migrate_legacy_litellm_config_at(
                config_dir,
                instance_id,
                &path,
            )
            .await
            {
                tracing::warn!(
                    "Failed to remove legacy LiteLLM admin fields from {}: {}",
                    path.display(),
                    e
                );
            }
        }
        let duplicate_key = identity.instance_id.to_ascii_lowercase();
        if !seen_stems.insert(duplicate_key) {
            tracing::warn!(
                "Ignoring duplicate provider config stem '{}' at {}",
                instance_id,
                path.display()
            );
            continue;
        }

        if yaml.get("credential").is_some()
            && !matches!(identity.base_provider.as_str(), "custom" | "litellm")
        {
            tracing::warn!(
                "Ignoring provider config {}: credential is only supported by custom and litellm providers",
                path.display()
            );
            continue;
        }

        let mut provider = match create_provider(&identity.base_provider) {
            Some(provider) => provider,
            None => {
                tracing::warn!(
                    "Ignoring provider config {}: unknown base provider '{}'",
                    path.display(),
                    identity.base_provider
                );
                continue;
            }
        };

        if let Err(e) = provider.provider_settings_apply(yaml) {
            tracing::warn!("Failed to apply provider config {}: {}", path.display(), e);
            continue;
        }

        if identity.wrap_instance {
            provider = match identity.display_name {
                Some(display_name) => Box::new(ProviderInstance::new(
                    identity.instance_id,
                    identity.base_provider,
                    display_name,
                    provider,
                )),
                None => Box::new(ProviderInstance::from_inner(identity.instance_id, provider)),
            };
        }

        let instance_id = provider.name().to_string();
        if let Err(e) = provider
            .startup_refresh_and_sync(http_client, config_dir, &instance_id)
            .await
        {
            tracing::warn!(
                "Provider '{}' startup refresh failed: {}",
                provider.name(),
                e
            );
        }
        registry
            .disk_digests
            .insert(instance_id, Sha256::digest(content).into());
        registry.add(provider);
    }

    Ok(registry)
}

#[allow(dead_code)]
pub async fn save_provider_config(
    config_dir: &Path,
    name: &str,
    settings: serde_yaml::Value,
) -> Result<(), String> {
    config_store::write_provider_config(config_dir, name, settings).await
}

pub async fn delete_provider_config(config_dir: &Path, name: &str) -> Result<(), String> {
    config_store::delete_provider_config(config_dir, name).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn write_provider_config(temp: &TempDir, file_name: &str, yaml: &str) {
        let providers_dir = temp.path().join("providers.d");
        tokio::fs::create_dir_all(&providers_dir).await.unwrap();
        tokio::fs::write(providers_dir.join(file_name), yaml)
            .await
            .unwrap();
    }

    async fn load_registry(temp: &TempDir) -> ProviderRegistry {
        load_providers_from_config(temp.path(), &reqwest::Client::new())
            .await
            .unwrap()
    }

    #[test]
    fn oauth_settings_re_add_preserves_epoch_until_authentication_changes() {
        let mut registry = ProviderRegistry::new();
        let mut provider = OpenAICodexProvider::default();
        provider.oauth_tokens.access_token = "first".into();
        provider.oauth_tokens.chatgpt_account_id = "workspace-a".into();
        registry.add(Box::new(provider.clone()));
        let epoch = registry.auth_epoch("openai_codex").unwrap();
        let caps_revision = registry.caps_revision();
        provider.enabled_models.push("model".into());
        registry.add(Box::new(provider.clone()));
        assert_eq!(registry.auth_epoch("openai_codex"), Some(epoch));
        assert_ne!(registry.caps_revision(), caps_revision);
        provider.oauth_tokens.chatgpt_account_id = "workspace-b".into();
        registry.add(Box::new(provider));
        assert_ne!(registry.auth_epoch("openai_codex"), Some(epoch));
    }

    #[tokio::test]
    async fn loads_multiple_openai_instances_from_config_files() {
        let temp = tempfile::tempdir().unwrap();
        write_provider_config(
            &temp,
            "openai.yaml",
            "api_key: sk-main\nenabled: true\nenabled_models:\n  - gpt-4.1\n",
        )
        .await;
        write_provider_config(
            &temp,
            "openai_2.yaml",
            "base_provider: openai\ndisplay_name: OpenAI 2\napi_key: sk-two\nenabled: true\nenabled_models:\n  - gpt-4.1-mini\n",
        )
        .await;
        write_provider_config(
            &temp,
            "openai_work.yaml",
            "base_provider: openai\ndisplay_name: Work OpenAI\napi_key: sk-work\nenabled: true\nenabled_models:\n  - gpt-4.1\n",
        )
        .await;

        let registry = load_registry(&temp).await;

        assert!(registry.has_instance("openai"));
        assert!(registry.has_instance("openai_2"));
        assert!(registry.has_instance("openai_work"));
        let openai_2 = registry.get("openai_2").unwrap();
        assert_eq!(openai_2.base_provider_name(), "openai");
        assert_eq!(openai_2.display_name(), "OpenAI 2");
        let openai_work = registry.get("openai_work").unwrap();
        assert_eq!(openai_work.base_provider_name(), "openai");
        assert_eq!(openai_work.display_name(), "Work OpenAI");
        assert_eq!(registry.instances_for_base("openai").len(), 3);
    }

    #[tokio::test]
    async fn yml_litellm_admin_fields_are_purged_from_disk_on_load() {
        let temp = tempfile::tempdir().unwrap();
        write_provider_config(
            &temp,
            "work_proxy.yml",
            "base_provider: litellm\nadmin_url: https://admin\nadmin_api_key: admin-secret\napi_key: keep-me\nendpoint: http://localhost:4000\nenabled: true\n",
        )
        .await;

        let registry = load_registry(&temp).await;

        assert!(registry.has_instance("work_proxy"));
        let path = temp.path().join("providers.d").join("work_proxy.yml");
        let text = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(!text.contains("admin_url") && !text.contains("admin-secret"));
        assert!(text.contains("keep-me") && text.contains("endpoint"));
        assert!(!temp
            .path()
            .join("providers.d")
            .join("work_proxy.yaml")
            .exists());
    }

    #[tokio::test]
    async fn credential_is_rejected_for_unsupported_base_provider() {
        let temp = tempfile::tempdir().unwrap();
        write_provider_config(
            &temp,
            "openai.yaml",
            "credential:\n  type: command\n  command: helper\nenabled: true\n",
        )
        .await;

        let registry = load_registry(&temp).await;

        assert!(!registry.has_instance("openai"));
    }

    #[tokio::test]
    async fn invalid_instance_ids_are_ignored() {
        let temp = tempfile::tempdir().unwrap();
        write_provider_config(
            &temp,
            "openai.bad.yaml",
            "base_provider: openai\napi_key: sk-bad\n",
        )
        .await;
        write_provider_config(
            &temp,
            "_openai.yaml",
            "base_provider: openai\napi_key: sk-bad\n",
        )
        .await;
        write_provider_config(
            &temp,
            "refact.yaml",
            "base_provider: openai\napi_key: sk-bad\n",
        )
        .await;

        let registry = load_registry(&temp).await;

        assert_eq!(registry.iter().count(), 0);
    }
}
