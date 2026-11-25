use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use headless_chrome::protocol::cdp::Page;
use headless_chrome::Tab;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{BindingCall, RuntimeOwnership, WorldManager};

pub(super) struct PerOwner<K, T>(Mutex<Vec<(Weak<K>, Arc<T>)>>);

impl<K, T> PerOwner<K, T> {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    pub(super) fn get_or_init(&self, owner: &Arc<K>, init: impl FnOnce() -> Arc<T>) -> Arc<T> {
        let mut entries = self.0.lock().unwrap_or_else(|error| error.into_inner());
        entries.retain(|(weak, _)| weak.strong_count() > 0);
        if let Some((_, value)) = entries
            .iter()
            .find(|(weak, _)| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(owner)))
        {
            return value.clone();
        }
        let value = init();
        entries.push((Arc::downgrade(owner), value.clone()));
        value
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

pub(super) trait Epoch {
    fn current_epoch(&self) -> u64;
}

impl Epoch for RuntimeOwnership {
    fn current_epoch(&self) -> u64 {
        self.connection_epoch()
    }
}

pub(super) struct PerEpoch<K, T>(Mutex<Vec<(Weak<K>, u64, Arc<T>)>>);

impl<K: Epoch, T> PerEpoch<K, T> {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    pub(super) fn get_or_init(&self, owner: &Arc<K>, init: impl FnOnce(u64) -> Arc<T>) -> Arc<T> {
        let epoch = owner.current_epoch();
        let mut entries = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let same = |weak: &Weak<K>| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(owner));
        entries.retain(|(weak, entry_epoch, _)| {
            weak.strong_count() > 0 && (!same(weak) || *entry_epoch >= epoch)
        });
        if let Some((_, _, value)) = entries
            .iter()
            .find(|(weak, entry_epoch, _)| same(weak) && *entry_epoch == epoch)
        {
            return value.clone();
        }
        let value = init(epoch);
        entries.push((Arc::downgrade(owner), epoch, value.clone()));
        value
    }

    pub(super) fn get(&self, owner: &Arc<K>, epoch: u64) -> Option<Arc<T>> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|(weak, entry_epoch, _)| {
                *entry_epoch == epoch && std::ptr::eq(weak.as_ptr(), Arc::as_ptr(owner))
            })
            .map(|(_, _, value)| value.clone())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

pub(super) fn live_owner(
    weak: &Weak<RuntimeOwnership>,
    epoch: u64,
) -> Option<Arc<RuntimeOwnership>> {
    weak.upgrade()
        .filter(|owner| owner.is_connection_epoch(epoch))
}

#[derive(Clone, Copy)]
pub(super) struct PageScript(&'static str);

impl PageScript {
    pub(super) const fn new(source: &'static str) -> Self {
        Self(source)
    }

    pub(super) fn expression(self, method: &str, args: &[Value]) -> Result<String, String> {
        let args = serde_json::to_string(args)
            .map_err(|error| format!("Failed to serialize page script arguments: {error}"))?;
        Ok(format!(
            "(() => {{ const api = ({source}); return api.{method}(...{args}); }})()",
            source = self.0
        ))
    }

    pub(super) fn call(
        self,
        world: &WorldManager,
        tab: &Tab,
        frame_id: &str,
        method: &str,
        args: &[Value],
    ) -> Result<Value, String> {
        world.eval_in_utility_frame(tab, frame_id, &self.expression(method, args)?)
    }
}

pub(super) fn page_frames(tab: &Tab) -> Result<Vec<String>, String> {
    let tree = tab
        .call_method(Page::GetFrameTree(None))
        .map_err(|error| format!("Failed to read the frame tree: {error}"))?
        .frame_tree;
    let mut ids = Vec::new();
    collect_frames(&tree, &mut ids);
    Ok(ids)
}

pub(super) fn main_frame(tab: &Tab) -> Result<(String, String), String> {
    let tree = tab
        .call_method(Page::GetFrameTree(None))
        .map_err(|error| format!("Failed to read the frame tree: {error}"))?
        .frame_tree;
    Ok((tree.frame.id, tree.frame.url))
}

fn collect_frames(tree: &Page::FrameTree, ids: &mut Vec<String>) {
    ids.push(tree.frame.id.clone());
    for child in tree.child_frames.iter().flatten() {
        collect_frames(child, ids);
    }
}

pub(super) fn next_id(prefix: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("{prefix}{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

pub(super) fn parse_report<T: DeserializeOwned>(call: &BindingCall) -> Option<T> {
    serde_json::from_value(call.payload.clone()).ok()
}

pub(super) fn frame_vanished(error: &str) -> bool {
    crate::is_stale_frame_error(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_keep_their_prefix() {
        let first = next_id("fx");
        let second = next_id("fx");
        assert!(first.starts_with("fx") && second.starts_with("fx"));
        assert_ne!(first, second);
    }

    #[test]
    fn frame_vanished_matches_the_runtime_stale_frame_classifier() {
        assert!(frame_vanished("No frame for given id found"));
        assert!(!frame_vanished("script threw: boom"));
    }

    #[test]
    fn a_value_is_shared_per_owner_and_pruned_with_it() {
        let registry: PerOwner<(), u32> = PerOwner::new();
        let first = Arc::new(());
        let second = Arc::new(());
        let one = registry.get_or_init(&first, || Arc::new(1));
        let again = registry.get_or_init(&first, || Arc::new(99));
        let other = registry.get_or_init(&second, || Arc::new(2));
        assert!(Arc::ptr_eq(&one, &again));
        assert_eq!((*one, *other), (1, 2));
        assert_eq!(registry.len(), 2);
        drop(first);
        let _ = registry.get_or_init(&second, || Arc::new(3));
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn script_expressions_call_the_named_method_with_json_arguments() {
        let script = PageScript::new("({ ping(a, b) { return [a, b]; } })");
        let expression = script
            .expression("ping", &[serde_json::json!("x\"y"), serde_json::json!(3)])
            .unwrap();
        assert!(expression.contains("api.ping(...[\"x\\\"y\",3])"));
        assert!(expression.starts_with("(() => { const api = (({ ping"));
    }

    #[test]
    fn state_is_scoped_to_the_connection_epoch_and_older_epochs_are_pruned() {
        struct Owner(AtomicU64);
        impl Epoch for Owner {
            fn current_epoch(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
        }
        let registry: PerEpoch<Owner, u64> = PerEpoch::new();
        let owner = Arc::new(Owner(AtomicU64::new(1)));
        let other = Arc::new(Owner(AtomicU64::new(1)));
        let first = registry.get_or_init(&owner, |epoch| Arc::new(epoch * 10));
        assert_eq!(*first, 10);
        assert!(Arc::ptr_eq(
            &first,
            &registry.get_or_init(&owner, |_| Arc::new(99))
        ));
        let foreign = registry.get_or_init(&other, |epoch| Arc::new(epoch * 100));
        assert_eq!(*foreign, 100);
        owner.0.store(2, Ordering::SeqCst);
        let second = registry.get_or_init(&owner, |epoch| Arc::new(epoch * 10));
        assert_eq!(*second, 20, "a reconnect starts from fresh state");
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(
            registry.len(),
            2,
            "the retired epoch is pruned, the other owner keeps its entry"
        );
        drop(other);
        let _ = registry.get_or_init(&owner, |_| Arc::new(0));
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn reports_parse_only_matching_shapes() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct Shape {
            id: String,
        }
        let call = |payload| BindingCall {
            tab_target_id: "tab".into(),
            execution_context_id: 1,
            payload,
        };
        assert_eq!(
            parse_report::<Shape>(&call(serde_json::json!({"name": "x", "id": "a"}))),
            Some(Shape {
                id: "a".into()
            })
        );
        assert_eq!(
            parse_report::<Shape>(&call(serde_json::json!({"id": 4}))),
            None
        );
    }
}

#[cfg(test)]
pub(super) mod live {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use headless_chrome::protocol::cdp::{Emulation, Input};
    use serde_json::Value;

    use super::*;
    use crate::{BrowserLaunchOptions, BrowserRuntime, KeyEventPayload, KeyEventType, RuntimeOwnership};

    const FIXTURES: [(&str, &str); 7] = [
        (
            "/shell-find.html",
            include_str!("../../../../tests/browser_fixtures/shell-find.html"),
        ),
        (
            "/shell-find-frame.html",
            include_str!("../../../../tests/browser_fixtures/shell-find-frame.html"),
        ),
        (
            "/shell-find-slots.html",
            include_str!("../../../../tests/browser_fixtures/shell-find-slots.html"),
        ),
        (
            "/shell-contextmenu.html",
            include_str!("../../../../tests/browser_fixtures/shell-contextmenu.html"),
        ),
        (
            "/shell-contextmenu-frame.html",
            include_str!("../../../../tests/browser_fixtures/shell-contextmenu-frame.html"),
        ),
        (
            "/shell-clipboard.html",
            include_str!("../../../../tests/browser_fixtures/shell-clipboard.html"),
        ),
        (
            "/shell-clipboard-frame.html",
            include_str!("../../../../tests/browser_fixtures/shell-clipboard-frame.html"),
        ),
    ];

    pub(in crate::shell) struct Site {
        pub(in crate::shell) base: String,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Site {
        fn start(extra: Vec<(String, String)>) -> Self {
            let mut pages: HashMap<String, String> = FIXTURES
                .iter()
                .map(|(path, body)| ((*path).to_owned(), (*body).to_owned()))
                .collect();
            pages.extend(extra);
            let pages = Arc::new(pages);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let thread = std::thread::spawn(move || {
                let mut connections = Vec::new();
                while !stopped.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    let pages = pages.clone();
                    connections.push(std::thread::spawn(move || {
                        stream.set_nonblocking(false).unwrap();
                        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 2048];
                        while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                            match stream.read(&mut buffer) {
                                Ok(0) | Err(_) => return,
                                Ok(read) => request.extend_from_slice(&buffer[..read]),
                            }
                        }
                        let text = String::from_utf8_lossy(&request);
                        let path = text
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .split('?')
                            .next()
                            .unwrap_or_default();
                        let (status, body) = match pages.get(path) {
                            Some(body) => ("200 OK", body.as_str()),
                            None => ("404 Not Found", "not found"),
                        };
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }));
                }
                for connection in connections {
                    let _ = connection.join();
                }
            });
            Self {
                base,
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for Site {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub(in crate::shell) fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(value) = check() {
                return value;
            }
            assert!(
                Instant::now() < deadline,
                "the page did not reach the expected state"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(in crate::shell) fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    pub(in crate::shell) fn headless_shell() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        let root = PathBuf::from(home).join(".cache/ms-playwright");
        std::fs::read_dir(root)
            .ok()?
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("chromium_headless_shell-")
            })
            .map(|entry| {
                entry
                    .path()
                    .join("chrome-headless-shell-linux64/chrome-headless-shell")
            })
            .find(|path| path.is_file())
    }

    pub(in crate::shell) struct Live {
        pub(in crate::shell) runtime: BrowserRuntime,
        pub(in crate::shell) tab: Arc<Tab>,
        pub(in crate::shell) site: Site,
        _profile: tempfile::TempDir,
    }

    impl Live {
        pub(in crate::shell) fn start() -> Self {
            Self::start_with(None, Vec::new())
        }

        pub(in crate::shell) fn start_with(
            chrome: Option<PathBuf>,
            extra: Vec<(String, String)>,
        ) -> Self {
            Self::start_with_args(chrome, extra, Vec::new())
        }

        pub(in crate::shell) fn start_with_args(
            chrome: Option<PathBuf>,
            extra: Vec<(String, String)>,
            extra_args: Vec<String>,
        ) -> Self {
            assert_eq!(std::env::var("REFACT_BROWSER_E2E").as_deref(), Ok("1"));
            let profile = tempfile::tempdir().unwrap();
            let mut runtime = BrowserRuntime::launch(
                profile.path().into(),
                BrowserLaunchOptions {
                    headless: true,
                    chrome_path: chrome,
                    extra_args,
                    ..Default::default()
                },
            )
            .unwrap();
            runtime
                .start_project_shell(
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(tokio::sync::Notify::new()),
                )
                .unwrap();
            crate::setup_recording_for_runtime(&mut runtime).unwrap();
            let tab = runtime.open_tabs().into_iter().next().unwrap();
            tab.call_method(Emulation::SetDeviceMetricsOverride {
                width: 900,
                height: 700,
                device_scale_factor: 1.0,
                mobile: false,
                scale: None,
                screen_width: None,
                screen_height: None,
                position_x: None,
                position_y: None,
                dont_set_visible_size: None,
                screen_orientation: None,
                viewport: None,
                display_feature: None,
                device_posture: None,
            })
            .unwrap();
            Self {
                runtime,
                tab,
                site: Site::start(extra),
                _profile: profile,
            }
        }

        pub(in crate::shell) fn ownership(&self) -> &Arc<RuntimeOwnership> {
            &self.runtime.ownership
        }

        pub(in crate::shell) fn world(&self) -> &WorldManager {
            &self.runtime.world_manager
        }

        pub(in crate::shell) fn tab_id(&self) -> String {
            self.tab.get_target_id().to_string()
        }

        pub(in crate::shell) fn open(&self, path: &str) {
            self.tab
                .navigate_to(&format!("{}{path}", self.site.base))
                .unwrap()
                .wait_until_navigated()
                .unwrap();
        }

        pub(in crate::shell) fn eval(&self, expression: &str) -> Value {
            self.tab
                .evaluate(expression, true)
                .unwrap()
                .value
                .unwrap_or(Value::Null)
        }

        pub(in crate::shell) fn reconnect(&mut self) {
            let tab_id = self.tab_id();
            self.runtime.checkpoint_document_identity().unwrap();
            self.runtime.browser.disconnect_transport();
            self.runtime
                .reconnect_same_process()
                .unwrap_or_else(|error| panic!("a live runtime must reconnect: {error}"));
            self.tab = self
                .runtime
                .find_tab(&tab_id)
                .expect("the tab survives the reconnect");
        }

        pub(in crate::shell) fn json(&self, expression: &str) -> Value {
            let text = self.eval(&format!("JSON.stringify({expression})"));
            serde_json::from_str(text.as_str().unwrap()).unwrap()
        }

        pub(in crate::shell) fn frames(&self) -> Vec<String> {
            page_frames(&self.tab).unwrap()
        }

        pub(in crate::shell) fn utility(&self, frame: &str, expression: &str) -> Value {
            self.world()
                .eval_in_utility_frame(&self.tab, frame, expression)
                .unwrap()
        }

        pub(in crate::shell) fn center(&self, selector: &str) -> (f64, f64) {
            let value = self.eval(&format!(
                "JSON.stringify((() => {{ const r = document.querySelector({selector:?}).getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2]; }})())"
            ));
            let point: (f64, f64) = serde_json::from_str(value.as_str().unwrap()).unwrap();
            point
        }

        pub(in crate::shell) fn center_in_frame(&self, frame: &str, selector: &str) -> (f64, f64) {
            let value = self.eval(&format!(
                "JSON.stringify((() => {{ const f = document.querySelector({frame:?}); const o = f.getBoundingClientRect(); const r = f.contentDocument.querySelector({selector:?}).getBoundingClientRect(); return [o.x + f.clientLeft + r.x + r.width / 2, o.y + f.clientTop + r.y + r.height / 2]; }})())"
            ));
            let point: (f64, f64) = serde_json::from_str(value.as_str().unwrap()).unwrap();
            point
        }

        pub(in crate::shell) fn mouse(
            &self,
            event: Input::DispatchMouseEventTypeOption,
            (x, y): (f64, f64),
            right: bool,
            modifiers: u32,
        ) {
            let pressed = !matches!(event, Input::DispatchMouseEventTypeOption::MouseMoved);
            let down = matches!(event, Input::DispatchMouseEventTypeOption::MousePressed);
            self.tab
                .call_method(Input::DispatchMouseEvent {
                    Type: event,
                    x,
                    y,
                    modifiers: Some(modifiers),
                    timestamp: None,
                    button: pressed.then_some(if right {
                        Input::MouseButton::Right
                    } else {
                        Input::MouseButton::Left
                    }),
                    buttons: Some(if down {
                        if right {
                            2
                        } else {
                            1
                        }
                    } else {
                        0
                    }),
                    click_count: pressed.then_some(1),
                    force: None,
                    tangential_pressure: None,
                    tilt_x: None,
                    tilt_y: None,
                    twist: None,
                    delta_x: None,
                    delta_y: None,
                    pointer_Type: None,
                })
                .unwrap();
        }

        pub(in crate::shell) fn click(&self, point: (f64, f64), right: bool, modifiers: u32) {
            use Input::DispatchMouseEventTypeOption as Kind;
            self.mouse(Kind::MouseMoved, point, right, modifiers);
            self.mouse(Kind::MousePressed, point, right, modifiers);
            self.mouse(Kind::MouseReleased, point, right, modifiers);
        }

        pub(in crate::shell) fn keys(&self, events: &[KeyEventPayload]) {
            for event in events {
                self.tab
                    .call_method(Input::DispatchKeyEvent {
                        Type: match event.event_type {
                            KeyEventType::KeyDown => Input::DispatchKeyEventTypeOption::KeyDown,
                            KeyEventType::RawKeyDown => {
                                Input::DispatchKeyEventTypeOption::RawKeyDown
                            }
                            KeyEventType::KeyUp => Input::DispatchKeyEventTypeOption::KeyUp,
                        },
                        modifiers: Some(event.modifiers),
                        timestamp: None,
                        text: event.text.clone(),
                        unmodified_text: event.unmodified_text.clone(),
                        key_identifier: None,
                        code: Some(event.code.clone()),
                        key: Some(event.key.clone()),
                        windows_virtual_key_code: Some(event.windows_virtual_key_code),
                        native_virtual_key_code: None,
                        auto_repeat: event.auto_repeat,
                        is_keypad: event.is_keypad,
                        is_system_key: None,
                        location: Some(event.location),
                        commands: event.commands.clone(),
                    })
                    .unwrap();
            }
        }
    }
}
