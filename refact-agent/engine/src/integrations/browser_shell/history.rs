use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, Weak};
use std::time::Duration;

use refact_browser::shell::events::{now_ms, Actor};
use refact_browser::shell::tab_state::{set_history_sink, CommitTransition, HistoryEvent};
use refact_browser::RuntimeOwnership;
use rusqlite::{params, Connection, Transaction};
use serde::Serialize;

pub use refact_browser::shell::tab_state::Transition;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const RETENTION_MS: u64 = 90 * DAY_MS;

#[derive(Debug, Clone, Serialize)]
pub struct Visit {
    pub url: String,
    pub title: String,
    pub visit_ms: u64,
    pub transition: Transition,
    pub actor: Actor,
}

#[derive(Debug, Clone, Serialize)]
pub struct Suggestion {
    pub url: String,
    pub title: String,
    pub score: f64,
    pub typed: bool,
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct VisitPage {
    pub items: Vec<Visit>,
    pub next_before_ms: Option<u64>,
}

#[derive(Clone)]
pub enum Delete {
    Urls(Vec<String>),
    Range { from_ms: u64, to_ms: u64 },
    All,
}

pub struct HistoryStore(Mutex<Connection>);

impl HistoryStore {
    pub fn exists(profile_dir: &Path) -> bool {
        profile_dir.join("refact-shell/history.sqlite").is_file()
    }

    pub fn open(profile_dir: &Path) -> Result<Self, String> {
        let dir = profile_dir.join("refact-shell");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let connection = Connection::open(dir.join("history.sqlite")).map_err(db_error)?;
        connection
            .busy_timeout(Duration::from_millis(500))
            .map_err(db_error)?;
        connection.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS urls(id INTEGER PRIMARY KEY, url TEXT NOT NULL UNIQUE, title TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS visits(id INTEGER PRIMARY KEY AUTOINCREMENT, url_id INTEGER NOT NULL REFERENCES urls(id) ON DELETE CASCADE,
                 visit_ms INTEGER NOT NULL UNIQUE, transition TEXT NOT NULL, actor TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS visits_url ON visits(url_id, visit_ms DESC);
             CREATE TABLE IF NOT EXISTS maintenance(id INTEGER PRIMARY KEY CHECK(id=1), purge_day INTEGER NOT NULL);
             CREATE VIRTUAL TABLE IF NOT EXISTS url_search USING fts5(url, title, content='urls', content_rowid='id', prefix='2 3 4', tokenize='unicode61');
             CREATE TRIGGER IF NOT EXISTS urls_insert AFTER INSERT ON urls BEGIN
                 INSERT INTO url_search(rowid,url,title) VALUES(new.id,new.url,new.title);
             END;
             CREATE TRIGGER IF NOT EXISTS urls_delete AFTER DELETE ON urls BEGIN
                 INSERT INTO url_search(url_search,rowid,url,title) VALUES('delete',old.id,old.url,old.title);
             END;
             CREATE TRIGGER IF NOT EXISTS urls_update AFTER UPDATE OF title ON urls WHEN new.title<>old.title BEGIN
                 INSERT INTO url_search(url_search,rowid,url,title) VALUES('delete',old.id,old.url,old.title);
                 INSERT INTO url_search(rowid,url,title) VALUES(new.id,new.url,new.title);
             END;",
        ).map_err(db_error)?;
        let store = Self(Mutex::new(connection));
        store.purge(now_ms())?;
        Ok(store)
    }

    fn transaction<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        let mut db = self.0.lock().map_err(|e| e.to_string())?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let value = f(&tx).map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        Ok(value)
    }

    fn purge(&self, now: u64) -> Result<(), String> {
        self.transaction(|db| {
            let changed = db.execute(
                "INSERT INTO maintenance VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET purge_day=excluded.purge_day WHERE purge_day<excluded.purge_day",
                [sqlite_ms(now / DAY_MS)],
            )?;
            if changed > 0 {
                db.execute("DELETE FROM visits WHERE visit_ms < ?", [sqlite_ms(now.saturating_sub(RETENTION_MS))])?;
                remove_empty_urls(db)?;
            }
            Ok(())
        })
    }

    pub fn record(&self, visit: &Visit) -> Result<(), String> {
        self.record_id(visit).map(|_| ())
    }

    fn record_id(&self, visit: &Visit) -> Result<Option<i64>, String> {
        let Some(url) = recordable_url(&visit.url) else {
            return Ok(None);
        };
        let title: String = visit.title.chars().take(1024).collect();
        let transition = db_tag(visit.transition);
        let actor = db_tag(visit.actor);
        self.transaction(|db| {
            db.execute("INSERT INTO urls(url,title) VALUES(?1,?2) ON CONFLICT(url) DO UPDATE SET title=excluded.title WHERE excluded.title<>''", params![url,title])?;
            let mut ms = sqlite_ms(visit.visit_ms);
            loop {
                let inserted = db.execute("INSERT INTO visits(url_id,visit_ms,transition,actor) VALUES((SELECT id FROM urls WHERE url=?1),?2,?3,?4) ON CONFLICT(visit_ms) DO NOTHING", params![url,ms,transition,actor])?;
                if inserted > 0 { return Ok(Some(db.last_insert_rowid())); }
                ms = ms.checked_add(1).ok_or(rusqlite::Error::InvalidQuery)?;
            }
        })
    }

    fn title(&self, id: i64, title: &str) -> Result<(), String> {
        if title.is_empty() {
            return Ok(());
        }
        let db = self.0.lock().map_err(|e| e.to_string())?;
        db.execute(
            "UPDATE urls SET title=?1 WHERE id=(SELECT url_id FROM visits WHERE id=?2)
              AND ?2=(SELECT id FROM visits WHERE url_id=urls.id ORDER BY visit_ms DESC LIMIT 1)",
            params![title.chars().take(1024).collect::<String>(), id],
        )
        .map_err(db_error)?;
        Ok(())
    }

    pub fn suggest(&self, q: &str, limit: usize) -> Result<Vec<Suggestion>, String> {
        let Some(query) = search_query(q) else {
            return Ok(Vec::new());
        };
        let db = self.0.lock().map_err(|e| e.to_string())?;
        let mut statement = db.prepare(
            "SELECT u.url,u.title,
             SUM((CASE WHEN v.transition='typed' THEN 2.0 ELSE 1.0 END) *
                 (CASE WHEN v.actor='agent' THEN 0.5 ELSE 1.0 END) /
                 (1.0+MAX(0,?1-v.visit_ms)/604800000.0)) AS score,
             MAX(v.transition='typed' AND v.actor='user') AS typed
             FROM urls u JOIN visits v ON v.url_id=u.id
             WHERE u.id IN (SELECT rowid FROM url_search WHERE url_search MATCH ?2)
             GROUP BY u.id ORDER BY score DESC,MAX(v.visit_ms) DESC,MIN(v.actor='agent'),u.url LIMIT ?3",
        ).map_err(db_error)?;
        let rows = statement
            .query_map(params![sqlite_ms(now_ms()), query, limit.min(12)], |r| {
                Ok(Suggestion {
                    url: r.get(0)?,
                    title: r.get(1)?,
                    score: r.get(2)?,
                    typed: r.get(3)?,
                    source: "history",
                })
            })
            .map_err(db_error)?;
        rows.collect::<Result<_, _>>().map_err(db_error)
    }

    pub fn list(
        &self,
        q: Option<&str>,
        before_ms: Option<u64>,
        limit: usize,
    ) -> Result<VisitPage, String> {
        let query = q.filter(|q| !q.trim().is_empty()).map(search_query);
        if matches!(query, Some(None)) {
            return Ok(VisitPage {
                items: Vec::new(),
                next_before_ms: None,
            });
        }
        let limit = limit.min(200);
        let db = self.0.lock().map_err(|e| e.to_string())?;
        let mut statement = db.prepare(
            "SELECT u.url,u.title,v.visit_ms,v.transition,v.actor FROM visits v JOIN urls u ON u.id=v.url_id
             WHERE v.visit_ms < ?1 AND (?2 IS NULL OR u.id IN (SELECT rowid FROM url_search WHERE url_search MATCH ?2))
             ORDER BY v.visit_ms DESC LIMIT ?3",
        ).map_err(db_error)?;
        let rows = statement
            .query_map(
                params![
                    before_ms.map_or(i64::MAX, sqlite_ms),
                    query.flatten(),
                    limit + 1
                ],
                |r| {
                    Ok(Visit {
                        url: r.get(0)?,
                        title: r.get(1)?,
                        visit_ms: r.get(2)?,
                        transition: read_tag(r, 3)?,
                        actor: read_tag(r, 4)?,
                    })
                },
            )
            .map_err(db_error)?;
        let mut items: Vec<Visit> = rows.collect::<Result<_, _>>().map_err(db_error)?;
        let next_before_ms = if items.len() > limit {
            items.pop();
            items.last().map(|item| item.visit_ms)
        } else {
            None
        };
        Ok(VisitPage {
            items,
            next_before_ms,
        })
    }

    pub fn delete(&self, request: Delete) -> Result<usize, String> {
        self.transaction(|db| {
            let count = match request {
                Delete::All => db.execute("DELETE FROM visits", [])?,
                Delete::Range {
                    from_ms,
                    to_ms,
                } => db.execute(
                    "DELETE FROM visits WHERE visit_ms BETWEEN ? AND ?",
                    [sqlite_ms(from_ms), sqlite_ms(to_ms)],
                )?,
                Delete::Urls(urls) => {
                    let mut count = 0;
                    let mut statement = db.prepare(
                        "DELETE FROM visits WHERE url_id=(SELECT id FROM urls WHERE url=?)",
                    )?;
                    for url in urls {
                        count += statement.execute([url])?;
                    }
                    count
                }
            };
            remove_empty_urls(db)?;
            Ok(count)
        })
    }
}

fn db_error(err: rusqlite::Error) -> String {
    err.to_string()
}
fn sqlite_ms(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
fn db_tag(tag: impl Serialize) -> String {
    serde_json::to_value(tag)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}
fn read_tag<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<T> {
    let tag: String = row.get(index)?;
    serde_json::from_value(serde_json::Value::String(tag)).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(e))
    })
}
fn remove_empty_urls(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM urls WHERE NOT EXISTS(SELECT 1 FROM visits WHERE url_id=urls.id)",
        [],
    )?;
    Ok(())
}
fn search_query(q: &str) -> Option<String> {
    let terms: Vec<_> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|term| format!("\"{term}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" AND "))
}
fn recordable_url(url: &str) -> Option<&str> {
    let parsed = url::Url::parse(url).ok()?;
    (url.chars().count() <= 8192
        && matches!(parsed.scheme(), "http" | "https")
        && parsed.username().is_empty()
        && parsed.password().is_none())
    .then_some(url)
}

pub(crate) fn start(
    owner: Weak<RuntimeOwnership>,
    shutdown: std::sync::Arc<AtomicBool>,
) -> Option<tokio::task::JoinHandle<()>> {
    let runtime = owner.upgrade()?;
    let profile = runtime.profile_dir().to_path_buf();
    if profile.as_os_str().is_empty() {
        return None;
    }
    let capture_profile = profile.clone();
    let runtime_id = runtime.runtime_id().to_owned();
    let capture_runtime = runtime_id.clone();
    set_history_sink(
        &runtime,
        Box::new(move |event, transition| {
            HISTORY.capture_from(&capture_profile, &capture_runtime, event, transition);
        }),
    );
    drop(runtime);
    Some(tokio::task::spawn_blocking(move || {
        let mut recorder = Recorder::default();
        let mut last_day = None;
        while !shutdown.load(Ordering::Acquire)
            && owner.upgrade().is_some_and(|o| o.is_current_generation())
        {
            let day = now_ms() / DAY_MS;
            if last_day != Some(day) {
                last_day = Some(day);
                if HistoryStore::exists(&profile) {
                    if let Err(error) = recorder
                        .ensure(&profile)
                        .and_then(|store| store.purge(now_ms()))
                    {
                        tracing::warn!("Browser history retention failed: {error}");
                    }
                }
            }
            match HISTORY.drain(&profile, &mut recorder) {
                Ok(true) => continue,
                Ok(false) => (),
                Err(error) => tracing::warn!("Browser history recording failed: {error}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = HISTORY.drain(&profile, &mut recorder);
    }))
}

#[derive(Default)]
struct Recorder {
    store: Option<HistoryStore>,
    tabs: HashMap<(String, String), (u64, i64)>,
    generation: Option<u64>,
}

impl Recorder {
    fn ensure(&mut self, profile: &Path) -> Result<&HistoryStore, String> {
        if self.store.is_none() {
            self.store = Some(HistoryStore::open(profile)?);
        }
        Ok(self.store.as_ref().unwrap())
    }

    fn apply(
        &mut self,
        profile: &Path,
        runtime_id: String,
        event: HistoryEvent,
    ) -> Result<(), String> {
        match event {
            HistoryEvent::Commit {
                tab_id,
                navigation,
                url,
                title,
                visit_ms,
                transition,
                actor,
            } => {
                let key = (runtime_id, tab_id);
                self.tabs.remove(&key);
                if recordable_url(&url).is_none() {
                    return Ok(());
                }
                if let Some(id) = self.ensure(profile)?.record_id(&Visit {
                    url,
                    title,
                    visit_ms,
                    transition,
                    actor,
                })? {
                    self.tabs.insert(key, (navigation, id));
                }
            }
            HistoryEvent::Title {
                tab_id,
                navigation,
                title,
            } => {
                if let Some((_, id)) = self
                    .tabs
                    .get(&(runtime_id, tab_id))
                    .filter(|(current, _)| *current == navigation)
                {
                    self.store.as_ref().unwrap().title(*id, &title)?;
                }
            }
            HistoryEvent::Closed {
                tab_id,
            } => {
                self.tabs.remove(&(runtime_id, tab_id));
            }
        }
        Ok(())
    }
}

static HISTORY: LazyLock<HistoryOrder> = LazyLock::new(HistoryOrder::default);

pub(crate) fn set_enabled(enabled: bool) {
    HISTORY.set_enabled(enabled);
}

pub(crate) fn ordered_delete(profile: &Path, request: Delete) -> Result<usize, String> {
    HISTORY.delete(profile, request)
}

#[derive(Default)]
struct HistoryOrder {
    writer: Mutex<()>,
    admission: Mutex<Admission>,
}

#[derive(Default)]
struct Admission {
    disabled: bool,
    generation: u64,
    profiles: HashMap<PathBuf, PendingProfile>,
}

#[derive(Default)]
struct PendingProfile {
    generation: u64,
    events: VecDeque<CapturedVisit>,
}

struct CapturedVisit {
    generation: u64,
    runtime_id: String,
    event: HistoryEvent,
    transition: Option<CommitTransition>,
}

impl HistoryOrder {
    fn set_enabled(&self, enabled: bool) {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let mut admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        if admission.disabled == !enabled {
            return;
        }
        admission.disabled = !enabled;
        admission.generation += 1;
        let generation = admission.generation;
        for profile in admission.profiles.values_mut() {
            profile.generation = generation;
            profile.events.clear();
        }
    }

    #[cfg(test)]
    fn capture(&self, profile: &Path, event: HistoryEvent) {
        self.capture_from(profile, "test", event, None);
    }

    fn capture_from(
        &self,
        profile: &Path,
        runtime_id: &str,
        event: HistoryEvent,
        transition: Option<CommitTransition>,
    ) {
        if matches!(&event, HistoryEvent::Commit { url, .. } if recordable_url(url).is_none()) {
            return;
        }
        let mut admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        if admission.disabled {
            return;
        }
        let generation = admission.generation;
        let pending = admission
            .profiles
            .entry(profile.into())
            .or_insert_with(|| PendingProfile {
                generation,
                events: VecDeque::new(),
            });
        pending.events.push_back(CapturedVisit {
            generation: pending.generation,
            runtime_id: runtime_id.into(),
            event,
            transition,
        });
        if pending.events.len() > 512 {
            pending.events.pop_front();
        }
    }

    fn drain(&self, profile: &Path, recorder: &mut Recorder) -> Result<bool, String> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let work = {
            let mut admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
            let Some(pending) = admission.profiles.get_mut(profile) else {
                return Ok(false);
            };
            let Some(front) = pending.events.front() else {
                return Ok(false);
            };
            let transition = match &front.transition {
                Some(receipt) => match receipt.resolved() {
                    Some(kind) => Some(kind),
                    None => return Ok(false),
                },
                None => None,
            };
            let Some(mut captured) = pending
                .events
                .pop_front()
                .filter(|record| record.generation == pending.generation)
            else {
                return Ok(true);
            };
            if let (
                Some(kind),
                HistoryEvent::Commit {
                    transition, ..
                },
            ) = (transition, &mut captured.event)
            {
                *transition = kind;
            }
            captured
        };
        if recorder.generation != Some(work.generation) {
            recorder.tabs.clear();
            recorder.generation = Some(work.generation);
        }
        recorder.apply(profile, work.runtime_id, work.event)?;
        Ok(true)
    }

    fn delete(&self, profile: &Path, request: Delete) -> Result<usize, String> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let deleted = if HistoryStore::exists(profile) {
            HistoryStore::open(profile)?.delete(request.clone())?
        } else {
            0
        };
        let queued = {
            let mut admission = self.admission.lock().unwrap_or_else(|e| e.into_inner());
            admission.generation += 1;
            let generation = admission.generation;
            admission
                .profiles
                .get_mut(profile)
                .map_or_else(VecDeque::new, |pending| {
                    pending.generation = generation;
                    std::mem::take(&mut pending.events)
                })
        };
        let queued_matches = queued
            .iter()
            .filter(|captured| {
                let HistoryEvent::Commit {
                    url,
                    visit_ms,
                    ..
                } = &captured.event
                else {
                    return false;
                };
                match &request {
                    Delete::All => true,
                    Delete::Urls(urls) => urls.contains(url),
                    Delete::Range {
                        from_ms,
                        to_ms,
                    } => (from_ms..=to_ms).contains(&visit_ms),
                }
            })
            .count();
        Ok(deleted + queued_matches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_browser::shell::events::now_ms;
    fn queued_commit() -> HistoryEvent {
        HistoryEvent::Commit {
            tab_id: "tab".into(),
            navigation: 1,
            url: "https://queued.test/".into(),
            title: "Queued visit".into(),
            visit_ms: now_ms(),
            transition: Transition::Link,
            actor: Actor::User,
        }
    }

    #[test]
    fn history_clear_fences_a_stalled_recorder() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let order = HistoryOrder::default();
        order.capture(dir.path(), queued_commit());
        order.delete(dir.path(), Delete::All).unwrap();
        order.drain(dir.path(), &mut Recorder::default()).unwrap();
        assert!(
            store.list(None, None, 10).unwrap().items.is_empty(),
            "queued visit was reinserted after DELETE"
        );
    }

    #[test]
    fn history_disable_fences_commits_even_if_reenabled_before_dequeue() {
        let dir = tempfile::tempdir().unwrap();
        let order = HistoryOrder::default();
        order.set_enabled(false);
        order.capture(dir.path(), queued_commit());
        order.set_enabled(true);
        order.drain(dir.path(), &mut Recorder::default()).unwrap();
        assert!(
            !HistoryStore::exists(dir.path()),
            "visit made while disabled was persisted after reenable"
        );
    }

    #[test]
    fn history_first_use_delete_counts_queued_matching_visits() {
        let dir = tempfile::tempdir().unwrap();
        let order = HistoryOrder::default();
        assert!(!HistoryStore::exists(dir.path()));
        order.capture(dir.path(), queued_commit());
        assert_eq!(order.delete(dir.path(), Delete::All).unwrap(), 1);
        order.drain(dir.path(), &mut Recorder::default()).unwrap();
        assert!(
            !HistoryStore::exists(dir.path())
                || HistoryStore::open(dir.path())
                    .unwrap()
                    .list(None, None, 10)
                    .unwrap()
                    .items
                    .is_empty()
        );
    }

    #[test]
    fn history_ranks_typed_and_indexes_title_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let at = now_ms();
        for (url, transition, actor) in [
            ("https://typed.test/", Transition::Typed, Actor::User),
            ("https://agent.test/", Transition::Typed, Actor::Agent),
            ("https://link.test/", Transition::Link, Actor::User),
        ] {
            store
                .record(&Visit {
                    url: url.into(),
                    title: "Mortar Handbook".into(),
                    visit_ms: at,
                    transition,
                    actor,
                })
                .unwrap();
        }
        let items = store.suggest(r#""MO" hand"#, 8).unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://typed.test/",
                "https://link.test/",
                "https://agent.test/"
            ]
        );
        assert!(items[0].score > items[1].score);
        assert!(items[0].typed, "user-typed visits can autocomplete");
        assert!(!items[1].typed, "user link clicks cannot autocomplete");
        assert!(!items[2].typed, "agent-typed visits cannot autocomplete");
    }

    #[test]
    fn history_deletes_visits_fts_and_paginates_equal_clock_ticks() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let at = now_ms();
        for page in ["a", "b", "c"] {
            store
                .record(&Visit {
                    url: format!("https://pages.test/{page}"),
                    title: "Sample Page".into(),
                    visit_ms: at,
                    transition: Transition::Link,
                    actor: Actor::User,
                })
                .unwrap();
        }
        let first = store.list(Some("sam"), None, 2).unwrap();
        let second = store.list(Some("sam"), first.next_before_ms, 2).unwrap();
        assert_eq!(first.items.len(), 2);
        assert_eq!(second.items.len(), 1);
        assert!(first
            .items
            .iter()
            .all(|visit| visit.url != second.items[0].url));
        assert_eq!(
            store
                .delete(Delete::Urls(vec![second.items[0].url.clone()]))
                .unwrap(),
            1
        );
        assert_eq!(store.suggest("sam", 8).unwrap().len(), 2);
        assert_eq!(store.delete(Delete::All).unwrap(), 2);
        assert!(store.suggest("sam", 8).unwrap().is_empty());
    }
}
