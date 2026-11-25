use std::collections::HashMap;
use std::ops::AsyncFn;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use tokio::sync::{Mutex as AMutex, MutexGuard};

use crate::chat::types::ChatSession;
use crate::global_context::GlobalContext;

async fn canonical_dir(path: &Path) -> Option<PathBuf> {
    let canonical = tokio::fs::canonicalize(path).await.ok()?;
    tokio::fs::metadata(&canonical)
        .await
        .is_ok_and(|metadata| metadata.is_dir())
        .then(|| dunce::simplified(&canonical).to_path_buf())
}

pub(crate) struct BuddyRootFilter {
    root: Option<PathBuf>,
    rootless_owned: bool,
    sources: StdMutex<HashMap<PathBuf, bool>>,
}

pub(crate) enum SessionClaim<'a> {
    Own(MutexGuard<'a, ChatSession>),
    NotOwn,
    Busy,
}

impl BuddyRootFilter {
    pub(crate) async fn new(gcx: Arc<GlobalContext>, root: &Path) -> Self {
        let root = canonical_dir(root).await;
        let workspace = crate::files_correction::get_unscoped_project_dirs(gcx).await;
        let rootless_owned = match (workspace.as_slice(), root.as_ref()) {
            ([only], Some(root)) => canonical_dir(only).await.as_ref() == Some(root),
            _ => false,
        };
        Self {
            root,
            rootless_owned,
            sources: StdMutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn attributes(&self, source: Option<&Path>) -> bool {
        let Some(source) = source else {
            return self.rootless_owned;
        };
        let Some(root) = self.root.as_ref() else {
            return false;
        };
        if let Some(known) = self
            .sources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(source)
        {
            return *known;
        }
        let owned = canonical_dir(source).await.as_ref() == Some(root);
        self.sources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source.to_path_buf(), owned);
        owned
    }

    pub(crate) async fn attributes_session(&self, session: &ChatSession) -> bool {
        self.attributes(crate::coordination::scope::session_source_root(session).as_deref())
            .await
    }

    pub(crate) async fn attributes_hint(
        &self,
        sessions: &crate::chat::SessionsMap,
        chat_id: &str,
    ) -> Option<bool> {
        let hint = sessions.1.source_root_hint(chat_id)?;
        Some(self.attributes(hint.as_deref()).await)
    }

    pub(crate) async fn claim<'a>(
        &self,
        sessions: &crate::chat::SessionsMap,
        chat_id: &str,
        session: &'a Arc<AMutex<ChatSession>>,
        wait: std::time::Duration,
    ) -> SessionClaim<'a> {
        let guard = match session.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                if self.attributes_hint(sessions, chat_id).await == Some(false) {
                    return SessionClaim::NotOwn;
                }
                if wait.is_zero() {
                    return SessionClaim::Busy;
                }
                match tokio::time::timeout(wait, session.lock()).await {
                    Ok(guard) => guard,
                    Err(_) => return SessionClaim::Busy,
                }
            }
        };
        if self.attributes_session(&guard).await {
            SessionClaim::Own(guard)
        } else {
            SessionClaim::NotOwn
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KnownSource {
    Root(PathBuf),
    Rootless,
    Unknown,
}

pub(crate) async fn known_source(
    sessions: &crate::chat::SessionsMap,
    chat_id: &str,
) -> KnownSource {
    let session = sessions.read().await.get(chat_id).cloned();
    let observed = match session.as_ref().map(|session| session.try_lock()) {
        Some(Ok(session)) => Some(crate::coordination::scope::session_source_root(&session)),
        _ => sessions.1.source_root_hint(chat_id),
    };
    match observed {
        Some(Some(root)) => KnownSource::Root(root),
        Some(None) => KnownSource::Rootless,
        None => KnownSource::Unknown,
    }
}

const SINK_SOURCE_CACHE: usize = 256;

struct SinkCache {
    key: (PathBuf, Vec<PathBuf>),
    root: OnceLock<(Option<PathBuf>, bool)>,
    sources: StdMutex<HashMap<PathBuf, Option<PathBuf>>>,
}

#[derive(Default)]
pub(crate) struct SinkAttribution(StdMutex<Option<Arc<SinkCache>>>);

impl SinkAttribution {
    pub(crate) async fn admits(
        &self,
        gcx: &GlobalContext,
        buddy_root: &Path,
        chat_id: Option<&str>,
    ) -> bool {
        let Some(chat_id) = chat_id else {
            return true;
        };
        let source = known_source(&gcx.chat_sessions, chat_id).await;
        let folders = gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.admits_source((buddy_root.to_path_buf(), folders), source, canonical_dir)
            .await
    }

    async fn admits_source(
        &self,
        key: (PathBuf, Vec<PathBuf>),
        source: KnownSource,
        canonicalize: impl AsyncFn(&Path) -> Option<PathBuf>,
    ) -> bool {
        let cache = {
            let mut current = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cache) = current.as_ref().filter(|cache| cache.key == key) {
                Arc::clone(cache)
            } else {
                let cache = Arc::new(SinkCache {
                    key,
                    root: OnceLock::new(),
                    sources: StdMutex::new(HashMap::new()),
                });
                *current = Some(Arc::clone(&cache));
                cache
            }
        };
        let (root, rootless_owned) = if let Some(resolved) = cache.root.get() {
            resolved
        } else {
            let root = canonicalize(&cache.key.0).await;
            let rootless_owned = match (cache.key.1.as_slice(), root.as_ref()) {
                ([only], Some(root)) => canonicalize(only).await.as_ref() == Some(root),
                _ => false,
            };
            cache.root.get_or_init(|| (root, rootless_owned))
        };
        match source {
            KnownSource::Unknown => false,
            KnownSource::Rootless => *rootless_owned,
            KnownSource::Root(source) => {
                let Some(root) = root.as_ref() else {
                    return false;
                };
                {
                    let sources = cache.sources.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(canonical) = sources.get(&source) {
                        return canonical.as_ref() == Some(root);
                    }
                }
                let canonical = canonicalize(&source).await;
                let mut sources = cache.sources.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(published) = sources.get(&source) {
                    return published.as_ref() == Some(root);
                }
                if sources.len() >= SINK_SOURCE_CACHE {
                    sources.clear();
                }
                let owned = canonical.as_ref() == Some(root);
                sources.insert(source, canonical);
                owned
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn slow_sink_resolution_does_not_block_or_overwrite_a_new_scope() {
        let attribution = SinkAttribution::default();
        let old_key = (PathBuf::from("old"), vec![PathBuf::from("old")]);
        let new_key = (PathBuf::from("new"), vec![PathBuf::from("new")]);
        let started = Notify::new();
        let release = Notify::new();
        let old = attribution.admits_source(old_key, KnownSource::Rootless, async |_| {
            started.notify_one();
            release.notified().await;
            None
        });
        tokio::pin!(old);
        tokio::select! {
            _ = started.notified() => {}
            _ = &mut old => panic!("old scope did not wait for canonicalization"),
        }

        let new = attribution.admits_source(new_key.clone(), KnownSource::Rootless, async |p| {
            Some(p.to_path_buf())
        });
        assert!(tokio::time::timeout(Duration::from_secs(5), new)
            .await
            .unwrap());
        release.notify_one();
        assert!(!old.await);
        assert!(
            attribution
                .admits_source(new_key, KnownSource::Rootless, async |_| {
                    panic!("late old result displaced the new scope")
                })
                .await
        );
    }

    #[tokio::test]
    async fn slow_sink_source_does_not_block_another_attribution_in_the_same_scope() {
        let attribution = SinkAttribution::default();
        let root = PathBuf::from("root");
        let key = (root.clone(), vec![root.clone()]);
        assert!(
            attribution
                .admits_source(key.clone(), KnownSource::Rootless, async |p| {
                    Some(p.to_path_buf())
                })
                .await
        );

        let started = Notify::new();
        let release = Notify::new();
        let slow = attribution.admits_source(
            key.clone(),
            KnownSource::Root(PathBuf::from("slow")),
            async |_| {
                started.notify_one();
                release.notified().await;
                None
            },
        );
        tokio::pin!(slow);
        tokio::select! {
            _ = started.notified() => {}
            _ = &mut slow => panic!("source did not wait for canonicalization"),
        }

        let live = attribution.admits_source(key, KnownSource::Root(root), async |p| {
            Some(p.to_path_buf())
        });
        assert!(tokio::time::timeout(Duration::from_secs(5), live)
            .await
            .unwrap());
        release.notify_one();
        assert!(!slow.await);
    }
}
