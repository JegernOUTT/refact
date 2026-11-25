use std::sync::{Arc, Weak};

use headless_chrome::Tab;

use super::events::{Dialog, DialogClosedBy, ShellEvent, ShellEvents};
use super::journal::HumanActivityKind;
use super::{PromptError, TabInstall};
use crate::dialogs::{AnswerError, DialogAnswer, DialogShell, ShellFacts};
use crate::RuntimeOwnership;

struct OwnershipShell {
    ownership: Weak<RuntimeOwnership>,
    epoch: u64,
    tab: Weak<Tab>,
}

impl DialogShell for OwnershipShell {
    fn current(&self) -> bool {
        self.tab.strong_count() > 0
            && self
                .ownership
                .upgrade()
                .is_some_and(|ownership| ownership.is_connection_epoch(self.epoch))
    }

    fn facts(&self, tab_id: &str) -> ShellFacts {
        self.ownership
            .upgrade()
            .map_or_else(ShellFacts::default, |ownership| ShellFacts {
                agent_active: ownership.shell_journal().agent_active(tab_id),
                viewer_attached: viewer_watches(
                    ownership.viewer_attached(tab_id),
                    ownership.shell_events().map(|events| &**events),
                    tab_id,
                ),
            })
    }

    fn publish(&self, event: ShellEvent) {
        if let Some(events) = self
            .ownership
            .upgrade()
            .and_then(|ownership| ownership.shell_events().cloned())
        {
            events.publish_in_epoch(self.epoch, event);
        }
    }

    fn unload_answered(&self, tab_id: &str, leave: bool) {
        if let Some(ownership) = self.ownership.upgrade() {
            if leave {
                super::tab_state::refresh_close(&ownership, tab_id);
            } else {
                super::tab_state::clear_close(&ownership, tab_id);
            }
        }
    }

    fn user_closing(&self, tab_id: &str) -> bool {
        self.ownership.upgrade().is_some_and(|ownership| {
            super::tab_state::pending_user_close_ids(&ownership)
                .iter()
                .any(|id| id == tab_id)
        })
    }
}

struct TabAnswer(Weak<Tab>);

impl DialogAnswer for TabAnswer {
    fn answer(&self, accept: bool, prompt_text: Option<String>) -> Result<(), AnswerError> {
        let tab = self.0.upgrade().ok_or(AnswerError::NotShowing)?;
        tab.get_dialog().answer(accept, prompt_text)
    }
}

pub fn install(context: &TabInstall<'_>) -> Result<(), String> {
    context.ownership.dialogs.attach(
        context.tab.get_target_id(),
        Arc::new(OwnershipShell {
            ownership: Arc::downgrade(context.ownership),
            epoch: context.epoch,
            tab: Arc::downgrade(context.tab),
        }),
        Arc::new(TabAnswer(Arc::downgrade(context.tab))),
    );
    Ok(())
}

pub fn pending(ownership: &RuntimeOwnership, tab_id: &str) -> Option<Dialog> {
    let dialog = ownership.shell_events()?.tab(tab_id)?.dialog?;
    (!ownership.dialogs.answering(tab_id, &dialog.dialog_id)).then_some(dialog)
}

pub fn has_tab(ownership: &RuntimeOwnership, tab_id: &str) -> bool {
    ownership.dialogs.has_tab(tab_id)
}

pub(crate) fn viewer_watches(lease: bool, events: Option<&ShellEvents>, tab_id: &str) -> bool {
    lease
        && events
            .is_some_and(|events| events.subscriber_count() > 0 && events.tab(tab_id).is_some())
}

pub fn respond(
    ownership: &RuntimeOwnership,
    tab_id: &str,
    dialog_id: &str,
    accept: bool,
    prompt_text: Option<String>,
    suppress_further: bool,
    by: DialogClosedBy,
) -> Result<(), PromptError> {
    ownership
        .dialogs
        .respond(tab_id, dialog_id, accept, prompt_text, suppress_further, by)?;
    if by == DialogClosedBy::User {
        ownership
            .shell_journal()
            .record_human(tab_id, HumanActivityKind::Dialog);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::events::{CreationInitiator, Disposition, TabState};
    use super::*;

    #[test]
    fn a_viewer_needs_a_live_subscriber_that_knows_the_tab() {
        let hub = Arc::new(ShellEvents::new("runtime", 0));
        hub.publish(ShellEvent::TabCreated {
            tab: TabState::new("tab"),
            opener_tab_id: None,
            disposition: Disposition::Foreground,
            initiator: CreationInitiator::User,
        });
        assert!(
            !viewer_watches(true, Some(&hub), "tab"),
            "a frame lease without any event subscriber cannot answer"
        );
        let listener = hub.listen();
        assert!(viewer_watches(true, Some(&hub), "tab"));
        assert!(!viewer_watches(false, Some(&hub), "tab"));
        assert!(!viewer_watches(true, Some(&hub), "unknown-tab"));
        assert!(!viewer_watches(true, None, "tab"));
        drop(listener);
        assert!(!viewer_watches(true, Some(&hub), "tab"));
    }

    fn page(_: &str) -> live::Page {
        ("200 OK", "", "<title>page</title>page")
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn a_frame_lease_alone_does_not_hold_a_dialog_with_real_chrome() {
        let base = live::serve(page);
        let mut project = live::Project::start();
        let tab = project.tab(&format!("{base}/"));
        let tab_id = tab.get_target_id().to_string();
        let ask =
            "setTimeout(() => { document.title = confirm('Discard?') ? 'kept' : 'dismissed' }, 0)";
        let frames = project.lease(&tab);
        tab.evaluate(ask, false).unwrap();
        live::until("the unanswerable confirm to be dismissed", || {
            (live::title(&tab) == "dismissed").then_some(())
        });
        assert!(pending(&project.ownership, &tab_id).is_none());
        let subscriber = project.subscriber();
        tab.evaluate(ask, false).unwrap();
        let dialog = live::until("a dialog held for the subscriber", || {
            pending(&project.ownership, &tab_id)
        });
        respond(
            &project.ownership,
            &tab_id,
            &dialog.dialog_id,
            true,
            None,
            false,
            DialogClosedBy::User,
        )
        .unwrap();
        live::until("the answered confirm", || {
            (live::title(&tab) == "kept").then_some(())
        });
        drop((frames, subscriber));
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn a_srcdoc_frame_dialog_shows_its_parents_origin_with_real_chrome() {
        let base = live::serve(page);
        let mut project = live::Project::start();
        let tab = project.tab(&format!("{base}/"));
        let tab_id = tab.get_target_id().to_string();
        let _subscriber = project.subscriber();
        let _viewer = project.lease(&tab);
        tab.evaluate(
            "setTimeout(() => { const frame = document.createElement('iframe'); frame.srcdoc = '<script>alert(\"from srcdoc\")</script>'; document.body.append(frame) }, 0)",
            false,
        )
        .unwrap();
        let dialog = live::until("a held srcdoc dialog", || {
            pending(&project.ownership, &tab_id)
        });
        assert_eq!(dialog.message, "from srcdoc");
        assert_eq!(dialog.frame_origin, base);
        respond(
            &project.ownership,
            &tab_id,
            &dialog.dialog_id,
            true,
            None,
            false,
            DialogClosedBy::User,
        )
        .unwrap();
    }
}

#[cfg(test)]
pub(crate) mod live {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use headless_chrome::Tab;

    use super::super::events::Listener;
    use crate::visibility::{LeaseKind, VisibilityLease};
    use crate::{BrowserRuntime, RuntimeOwnership};

    pub(crate) type Page = (&'static str, &'static str, &'static str);

    pub(crate) fn serve(page: fn(&str) -> Page) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    return;
                };
                let mut buffer = [0u8; 4096];
                let read = std::io::Read::read(&mut stream, &mut buffer).unwrap_or(0);
                let (status, extra, body) = page(&String::from_utf8_lossy(&buffer[..read]));
                let response = format!(
                    "HTTP/1.1 {status}\r\n{extra}Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
            }
        });
        base
    }

    pub(crate) fn title(tab: &Tab) -> String {
        let _deadline = headless_chrome::browser::transport::CommandDeadlineGuard::local(
            Instant::now() + Duration::from_millis(500),
        );
        tab.evaluate("document.title", false)
            .ok()
            .and_then(|result| result.value)
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    pub(crate) fn until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(value) = probe() {
                return value;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub(crate) struct Project {
        pub(crate) runtime: BrowserRuntime,
        pub(crate) ownership: Arc<RuntimeOwnership>,
        _profile: tempfile::TempDir,
    }

    impl Project {
        pub(crate) fn start() -> Self {
            assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
            let profile = tempfile::tempdir().unwrap();
            let mut runtime = BrowserRuntime::launch(
                profile.path().to_path_buf(),
                crate::BrowserLaunchOptions::headless(true),
            )
            .unwrap();
            let shutdown = Arc::new(AtomicBool::new(false));
            runtime.enable_project_visibility(shutdown.clone(), || {});
            runtime
                .start_project_shell(shutdown, Arc::new(tokio::sync::Notify::new()))
                .unwrap();
            crate::setup_recording_for_runtime(&mut runtime).unwrap();
            let ownership = runtime.ownership.clone();
            Self {
                runtime,
                ownership,
                _profile: profile,
            }
        }

        pub(crate) fn tab(&mut self, url: &str) -> Arc<Tab> {
            let tab = self.runtime.open_tab().unwrap();
            crate::setup_recording_for_tab(&mut self.runtime, tab.clone()).unwrap();
            tab.navigate_to(url)
                .unwrap()
                .wait_until_navigated()
                .unwrap();
            let events = self.ownership.shell_events().unwrap().clone();
            until("the shell to know the tab", || {
                events.tab(tab.get_target_id()).map(drop)
            });
            tab
        }

        pub(crate) fn lease(&self, tab: &Arc<Tab>) -> VisibilityLease {
            let lease = self
                .ownership
                .acquire_visibility(
                    self.ownership.connection_epoch(),
                    tab,
                    LeaseKind::Viewer,
                    Instant::now() + Duration::from_secs(5),
                )
                .unwrap()
                .unwrap();
            assert!(self.ownership.viewer_attached(tab.get_target_id()));
            lease
        }

        pub(crate) fn subscriber(&self) -> Listener {
            self.ownership.shell_events().unwrap().listen()
        }
    }

    pub(crate) fn navigate_in_background(
        tab: &Arc<Tab>,
        url: String,
    ) -> std::thread::JoinHandle<()> {
        let tab = tab.clone();
        std::thread::spawn(move || {
            let _ = tab.call_method(headless_chrome::protocol::cdp::Page::Navigate {
                url,
                referrer: None,
                transition_Type: None,
                frame_id: None,
                referrer_policy: None,
            });
        })
    }
}
