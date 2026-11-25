use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::types::{Event, Method};
use headless_chrome::protocol::cdp::{Page, Runtime, Target, DOM};
use headless_chrome::Tab;
use serde_json::Value;

use crate::world::{utility_init_script, BINDING_NAME, UTILITY_WORLD_NAME};
use crate::{BindingCall, RuntimeOwnership, WorldManager};

static TABS: Mutex<Vec<(Weak<Tab>, Weak<TabSessions>)>> = Mutex::new(Vec::new());
const SETUP_BUDGET: Duration = Duration::from_secs(2);

struct Child {
    id: String,
    root: String,
    parent_session: Option<String>,
    owner: Weak<RuntimeOwnership>,
    epoch: u64,
    active: AtomicBool,
    contexts: Mutex<HashMap<Runtime::ExecutionContextId, String>>,
}

struct TabSessions {
    tab: Weak<Tab>,
    owner: Weak<RuntimeOwnership>,
    epoch: u64,
    world: WorldManager,
    chooser: Arc<crate::FileChooserManager>,
    children: Mutex<Vec<Arc<Child>>>,
}

#[derive(Clone, Default)]
pub struct FrameRoute {
    tab_identity: Option<Weak<Tab>>,
    child: Option<Arc<Child>>,
}

impl std::fmt::Debug for FrameRoute {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrameRoute")
            .field("is_child", &self.child.is_some())
            .finish()
    }
}

impl PartialEq for FrameRoute {
    fn eq(&self, other: &Self) -> bool {
        self.same_renderer(other)
            && match (&self.tab_identity, &other.tab_identity) {
                (Some(left), Some(right)) => left.ptr_eq(right),
                (None, None) => true,
                _ => false,
            }
    }
}

impl FrameRoute {
    pub fn call<C>(&self, tab: &Tab, method: C) -> Result<C::ReturnObject, String>
    where
        C: Method + serde::Serialize,
    {
        if self
            .tab_identity
            .as_ref()
            .is_some_and(|identity| !std::ptr::eq(identity.as_ptr(), tab))
        {
            return Err("No frame for given id found (tab connection changed)".into());
        }
        match &self.child {
            Some(child) => {
                if !child.active.load(Ordering::Acquire)
                    || super::page_scripts::live_owner(&child.owner, child.epoch).is_none()
                {
                    return Err("No frame for given id found (iframe session is gone)".into());
                }
                tab.call_method_on_child(&child.id, method)
                    .map_err(|error| error.to_string())
            }
            None => tab.call_method(method).map_err(|error| error.to_string()),
        }
    }

    pub(super) fn local(tab: &Tab) -> Self {
        Self {
            tab_identity: sessions(tab).map(|s| s.tab.clone()),
            child: None,
        }
    }

    pub(super) fn same_renderer(&self, other: &Self) -> bool {
        match (&self.child, &other.child) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            (None, None) => true,
            _ => false,
        }
    }
}

fn sessions(tab: &Tab) -> Option<Arc<TabSessions>> {
    let mut tabs = TABS.lock().unwrap();
    tabs.retain(|(tab, sessions)| tab.strong_count() > 0 && sessions.strong_count() > 0);
    tabs.iter()
        .find(|(identity, _)| std::ptr::eq(identity.as_ptr(), tab))
        .and_then(|(_, sessions)| sessions.upgrade())
}

pub(crate) fn install(
    ownership: &Arc<RuntimeOwnership>,
    tab: &Arc<Tab>,
    world: &WorldManager,
    chooser: Arc<crate::FileChooserManager>,
) -> Result<(), String> {
    if ownership.shell_events().is_none() || sessions(tab).is_some() {
        return Ok(());
    }
    let state = Arc::new(TabSessions {
        tab: Arc::downgrade(tab),
        owner: Arc::downgrade(ownership),
        epoch: ownership.connection_epoch(),
        world: world.clone(),
        chooser,
        children: Mutex::new(Vec::new()),
    });
    let root_listener = state.clone();
    tab.add_event_listener(Arc::new(move |event: &Event| {
        root_listener.event(None, event)
    }))
    .map_err(|error| error.to_string())?;
    let child_listener = state.clone();
    tab.set_child_event_listener(Arc::new(move |id, event| {
        child_listener.event(Some(id), event)
    }));
    TABS.lock()
        .unwrap()
        .push((Arc::downgrade(tab), Arc::downgrade(&state)));
    Ok(())
}

impl TabSessions {
    fn snapshot(&self) -> Vec<Arc<Child>> {
        self.children.lock().unwrap().clone()
    }

    fn routed(&self, child: Arc<Child>) -> FrameRoute {
        FrameRoute {
            tab_identity: Some(self.tab.clone()),
            child: Some(child),
        }
    }

    fn event(&self, session: Option<&str>, event: &Event) {
        let Some(owner) = super::page_scripts::live_owner(&self.owner, self.epoch) else {
            return;
        };
        let Some(tab) = self.tab.upgrade() else {
            return;
        };
        let source =
            session.and_then(|id| self.snapshot().into_iter().find(|child| child.id == id));
        if session.is_some() && source.is_none() {
            return;
        }
        match event {
            Event::AttachedToTarget(event) if event.params.target_info.Type == "iframe" => {
                let id = &event.params.session_id;
                let root = &event.params.target_info.target_id;
                let mut children = self.children.lock().unwrap();
                if children.iter().any(|child| child.id == *id) {
                    return;
                }
                let child = Arc::new(Child {
                    id: id.clone(),
                    root: root.clone(),
                    parent_session: session.map(str::to_owned),
                    owner: self.owner.clone(),
                    epoch: self.epoch,
                    active: AtomicBool::new(true),
                    contexts: Mutex::default(),
                });
                children.push(child.clone());
                drop(children);
                if let Err(error) = setup(&self.routed(child), &tab) {
                    tracing::debug!(%error, "Could not initialize browser shell iframe session");
                }
            }
            Event::DetachedFromTarget(event) => {
                let mut children = self.children.lock().unwrap();
                let mut removed = HashSet::from([event.params.session_id.as_str()]);
                let mut frames = HashSet::new();
                loop {
                    let prior = removed.len();
                    for child in children.iter() {
                        if child
                            .parent_session
                            .as_deref()
                            .is_some_and(|id| removed.contains(id))
                        {
                            removed.insert(&child.id);
                        }
                    }
                    if removed.len() == prior {
                        break;
                    }
                }
                for child in children
                    .iter()
                    .filter(|child| removed.contains(child.id.as_str()))
                {
                    child.active.store(false, Ordering::Release);
                    frames.insert(child.root.clone());
                    frames.extend(child.contexts.lock().unwrap().values().cloned());
                }
                let removed: HashSet<_> = removed.into_iter().map(str::to_owned).collect();
                children.retain(|child| !removed.contains(&child.id));
                drop(children);
                for frame in frames {
                    self.frame_gone(&owner, &tab, &frame);
                }
            }
            _ => {
                let Some(source) = source else {
                    return;
                };
                self.child_event(&owner, &tab, source, event);
            }
        }
    }

    fn child_event(
        &self,
        owner: &Arc<RuntimeOwnership>,
        tab: &Tab,
        source: Arc<Child>,
        event: &Event,
    ) {
        match event {
            Event::RuntimeExecutionContextCreated(event) => {
                let ctx = &event.params.context;
                if ctx.name != UTILITY_WORLD_NAME {
                    return;
                }
                if let Some(frame) = ctx
                    .aux_data
                    .as_ref()
                    .and_then(|aux| aux.get("frameId"))
                    .and_then(Value::as_str)
                {
                    source
                        .contexts
                        .lock()
                        .unwrap()
                        .insert(ctx.id, frame.to_owned());
                }
            }
            Event::RuntimeExecutionContextDestroyed(event) => {
                source
                    .contexts
                    .lock()
                    .unwrap()
                    .remove(&event.params.execution_context_id);
            }
            Event::RuntimeExecutionContextsCleared(_) => source.contexts.lock().unwrap().clear(),
            Event::RuntimeBindingCalled(event) if event.params.name == BINDING_NAME => {
                let context = event.params.execution_context_id;
                let frame = source.contexts.lock().unwrap().get(&context).cloned();
                if let (Some(frame), Ok(payload)) =
                    (frame, serde_json::from_str::<Value>(&event.params.payload))
                {
                    let call = BindingCall {
                        tab_target_id: tab.get_target_id().clone(),
                        execution_context_id: context,
                        payload,
                    };
                    match call.payload.get("name").and_then(Value::as_str) {
                        Some("shell-find") => {
                            super::find::child_report(owner, self.epoch, &frame, &call)
                        }
                        Some("shell-context-menu") => {
                            super::context_menu::child_report(owner, self.epoch, &frame, &call)
                        }
                        _ => {}
                    }
                }
            }
            Event::PageFrameNavigated(event) => {
                self.frame_gone(owner, tab, &event.params.frame.id);
            }
            Event::PageFrameDetached(event) => {
                self.frame_gone(owner, tab, &event.params.frame_id);
            }
            Event::PageFileChooserOpened(event) => {
                let route = self.routed(source);
                let multiple =
                    event.params.mode == Page::FileChooserOpenedEventModeOption::SelectMultiple;
                if !self.chooser.opened_in(
                    tab.get_target_id(),
                    event.params.backend_node_id,
                    multiple,
                    route.clone(),
                ) {
                    super::chooser::opened_in(owner, tab, self.epoch, event, route);
                }
            }
            _ => {}
        }
    }

    fn frame_gone(&self, owner: &Arc<RuntimeOwnership>, tab: &Tab, frame: &str) {
        super::find::child_frame_gone(owner, self.epoch, tab.get_target_id(), frame);
        super::chooser::child_frame_gone(owner, self.epoch, tab.get_target_id(), frame);
    }
}

fn setup(route: &FrameRoute, tab: &Tab) -> Result<(), String> {
    let _deadline = CommandDeadlineGuard::local(Instant::now() + SETUP_BUDGET);
    route.call(
        tab,
        Page::SetInterceptFileChooserDialog {
            enabled: true,
            cancel: None,
        },
    )?;
    route.call(
        tab,
        Page::Enable {
            enable_file_chooser_opened_event: Some(true),
        },
    )?;
    route.call(
        tab,
        Runtime::AddBinding {
            name: BINDING_NAME.to_owned(),
            execution_context_id: None,
            execution_context_name: Some(UTILITY_WORLD_NAME.to_owned()),
        },
    )?;
    route.call(tab, Runtime::Enable(None))?;
    route.call(tab, utility_init_script())?;
    route.call(
        tab,
        Target::SetAutoAttach {
            auto_attach: true,
            wait_for_debugger_on_start: false,
            flatten: Some(true),
            filter: Some(vec![Target::FilterEntry {
                exclude: None,
                Type: Some("iframe".into()),
            }]),
        },
    )?;
    Ok(())
}

#[derive(Clone)]
struct Entry {
    frame: String,
    parent: Option<String>,
    route: FrameRoute,
}

fn collect(tree: &Page::FrameTree, route: &FrameRoute, entries: &mut Vec<Entry>) {
    entries.push(Entry {
        frame: tree.frame.id.clone(),
        parent: tree.frame.parent_id.clone(),
        route: route.clone(),
    });
    for child in tree.child_frames.iter().flatten() {
        collect(child, route, entries);
    }
}

fn entries(tab: &Tab) -> Result<Vec<Entry>, String> {
    let local = FrameRoute::local(tab);
    let mut entries = Vec::new();
    collect(
        &local.call(tab, Page::GetFrameTree(None))?.frame_tree,
        &local,
        &mut entries,
    );
    if let Some(state) = sessions(tab) {
        for child in state.snapshot() {
            let route = state.routed(child);
            if let Ok(tree) = route.call(tab, Page::GetFrameTree(None)) {
                collect(&tree.frame_tree, &route, &mut entries);
            }
        }
    }
    let mut seen = HashSet::new();
    entries.reverse();
    entries.retain(|entry| seen.insert(entry.frame.clone()));
    entries.reverse();
    Ok(entries)
}

pub(super) fn frames(tab: &Tab) -> Result<Vec<String>, String> {
    Ok(entries(tab)?.into_iter().map(|entry| entry.frame).collect())
}

pub(super) fn with_world(tab: &Tab, apply: impl FnOnce(&WorldManager)) {
    if let Some(state) = sessions(tab) {
        apply(&state.world);
    }
}

pub fn route(tab: &Tab, frame: &str) -> FrameRoute {
    let Some(state) = sessions(tab) else {
        return FrameRoute::local(tab);
    };
    let child = state.snapshot().into_iter().rev().find(|child| {
        child.root == frame
            || child
                .contexts
                .lock()
                .unwrap()
                .values()
                .any(|id| id == frame)
    });
    if let Some(child) = child {
        return state.routed(child);
    }
    entries(tab)
        .ok()
        .and_then(|entries| entries.into_iter().find(|entry| entry.frame == frame))
        .map(|entry| entry.route)
        .unwrap_or_else(|| FrameRoute::local(tab))
}

pub fn eval(
    world: &WorldManager,
    tab: &Tab,
    frame: &str,
    expression: &str,
) -> Result<Value, String> {
    let route = route(tab, frame);
    if route.child.is_none() {
        return world.eval_in_utility_frame(tab, frame, expression);
    }
    let context_id = route
        .call(
            tab,
            Page::CreateIsolatedWorld {
                frame_id: frame.to_owned(),
                world_name: Some(UTILITY_WORLD_NAME.to_owned()),
                grant_univeral_access: None,
            },
        )?
        .execution_context_id;
    let result = route.call(
        tab,
        Runtime::Evaluate {
            expression: expression.to_owned(),
            object_group: None,
            include_command_line_api: None,
            silent: None,
            context_id: Some(context_id),
            return_by_value: Some(true),
            generate_preview: None,
            user_gesture: None,
            await_promise: Some(true),
            throw_on_side_effect: None,
            timeout: None,
            disable_breaks: None,
            repl_mode: None,
            allow_unsafe_eval_blocked_by_csp: None,
            unique_context_id: None,
            serialization_options: None,
        },
    )?;
    if let Some(error) = result.exception_details {
        return Err(format!(
            "Browser iframe utility script failed: {}",
            error.text
        ));
    }
    Ok(result.result.value.unwrap_or(Value::Null))
}

pub(super) fn call_script(
    script: super::page_scripts::PageScript,
    world: &WorldManager,
    tab: &Tab,
    frame: &str,
    method: &str,
    args: &[Value],
) -> Result<Value, String> {
    eval(world, tab, frame, &script.expression(method, args)?)
}

fn owner_chain(tab: &Tab, frame: &str) -> Result<Vec<(Entry, FrameRoute)>, String> {
    let route = route(tab, frame);
    if route.child.is_none() {
        return Ok(Vec::new());
    }
    let entries = entries(tab)?;
    let mut child = route;
    let mut chain = Vec::new();
    while let Some(session) = child.child.as_ref() {
        let root = entries
            .iter()
            .find(|entry| entry.frame == session.root)
            .ok_or("iframe root is gone")?;
        let parent = entries
            .iter()
            .find(|entry| Some(&entry.frame) == root.parent.as_ref())
            .ok_or("iframe owner is gone")?;
        if chain.len() >= 32 || child.same_renderer(&parent.route) {
            return Err("invalid iframe session ancestry".into());
        }
        chain.push((root.clone(), parent.route.clone()));
        child = parent.route.clone();
    }
    Ok(chain)
}

fn frame_owner(tab: &Tab, parent: &FrameRoute, frame: &str) -> Result<u32, String> {
    Ok(parent
        .call(
            tab,
            DOM::GetFrameOwner {
                frame_id: frame.to_owned(),
            },
        )?
        .backend_node_id)
}

pub(super) fn reveal(tab: &Tab, frame: &str) {
    if let Ok(chain) = owner_chain(tab, frame) {
        for (root, parent) in chain {
            if let Ok(node) = frame_owner(tab, &parent, &root.frame) {
                let _ = parent.call(
                    tab,
                    DOM::ScrollIntoViewIfNeeded {
                        node_id: None,
                        backend_node_id: Some(node),
                        object_id: None,
                        rect: None,
                    },
                );
            }
        }
    }
}

struct ViewportMap {
    content: [f64; 8],
    width: f64,
    height: f64,
}

impl ViewportMap {
    fn rect(&self, rect: &mut super::find::FindRect) -> bool {
        let x0 = (rect.x / self.width).clamp(0.0, 1.0);
        let x1 = ((rect.x + rect.width) / self.width).clamp(0.0, 1.0);
        let y0 = (rect.y / self.height).clamp(0.0, 1.0);
        let y1 = ((rect.y + rect.height) / self.height).clamp(0.0, 1.0);
        if x0 >= x1 || y0 >= y1 {
            return false;
        }
        let mut left = f64::INFINITY;
        let mut top = f64::INFINITY;
        let mut right = f64::NEG_INFINITY;
        let mut bottom = f64::NEG_INFINITY;
        for (x, y) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
            let at = |i| {
                (1.0 - y) * ((1.0 - x) * self.content[i] + x * self.content[i + 2])
                    + y * ((1.0 - x) * self.content[i + 6] + x * self.content[i + 4])
            };
            let (px, py) = (at(0), at(1));
            left = left.min(px);
            right = right.max(px);
            top = top.min(py);
            bottom = bottom.max(py);
        }
        (rect.x, rect.y, rect.width, rect.height) = (left, top, right - left, bottom - top);
        rect.width > 0.0 && rect.height > 0.0
    }
}

pub(super) fn map_rects(
    world: &WorldManager,
    tab: &Tab,
    frame: &str,
    rects: &mut Vec<super::find::FindRect>,
) -> Result<(), String> {
    if rects.is_empty() {
        return Ok(());
    }
    for (root, parent) in owner_chain(tab, frame)? {
        let node = frame_owner(tab, &parent, &root.frame)?;
        let model = parent
            .call(
                tab,
                DOM::GetBoxModel {
                    node_id: None,
                    backend_node_id: Some(node),
                    object_id: None,
                },
            )?
            .model;
        let content: [f64; 8] = model
            .content
            .try_into()
            .map_err(|_| "invalid iframe viewport quad")?;
        let size = eval(world, tab, &root.frame, "[innerWidth, innerHeight]")?;
        let width = size[0]
            .as_f64()
            .filter(|value| *value > 0.0)
            .ok_or("invalid iframe viewport width")?;
        let height = size[1]
            .as_f64()
            .filter(|value| *value > 0.0)
            .ok_or("invalid iframe viewport height")?;
        let projection = ViewportMap {
            content,
            width,
            height,
        };
        rects.retain_mut(|rect| projection.rect(rect));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::Duration;

    use headless_chrome::protocol::cdp::Target;
    use serde_json::json;

    use super::{eval, map_rects, route};

    use crate::shell::{context_menu, events, find};
    use crate::shell::page_scripts::live::{block_on, until, Live};

    const ROOT: &str = r#"<!doctype html><style>iframe{position:absolute;left:100px;top:130px;width:500px;height:330px;border:10px solid;transform:scale(1.2);transform-origin:0 0}</style><div id="matches">kumquat</div><iframe id="child" onload="this.dataset.ready='yes'"></iframe><script>child.src='http://localhost:'+location.port+'/n6-child'</script>"#;
    const CHILD: &str = r#"<!doctype html><style>body{margin:0}a,img,input{display:block;width:180px;height:25px;margin:5px 0 0 20px}</style><a id="link" href="/destination">child link</a><img src="/n6-image" alt="child image"><input id="text" value="selected text"><input type="file" accept=".txt,text/plain" multiple><div id="matches">kumquat kumquat</div><iframe id="nested" style="position:absolute;left:200px;top:150px" src="about:blank"></iframe><script>nested.src='http://127.0.0.1:'+location.port+'/n6-nested'</script>"#;

    fn fixture() -> (Live, String) {
        let live = Live::start_with_args(
            None,
            vec![
                ("/n6-root".into(), ROOT.into()),
                ("/n6-child".into(), CHILD.into()),
                ("/n6-nested".into(), "<!doctype html><p>kumquat</p>".into()),
                (
                    "/n6-after".into(),
                    "<!doctype html><p>different document</p>".into(),
                ),
            ],
            vec!["--site-per-process".into()],
        );
        live.open("/n6-root");
        let origin = live.site.base.replace("127.0.0.1", "localhost");
        until(|| {
            let targets = live
                .runtime
                .browser
                .call_method(Target::GetTargets {
                    filter: None,
                })
                .unwrap();
            (targets
                .target_infos
                .iter()
                .any(|info| info.Type == "iframe" && info.url == format!("{origin}/n6-child"))
                && targets.target_infos.iter().any(|info| {
                    info.Type == "iframe" && info.url == format!("{}/n6-nested", live.site.base)
                })
                && live
                    .eval("document.querySelector('#child').dataset.ready")
                    .as_str()
                    == Some("yes"))
            .then_some(())
        });
        (live, origin)
    }

    fn target(live: &Live, url: &str) -> String {
        until(|| {
            live.runtime
                .browser
                .call_method(Target::GetTargets {
                    filter: None,
                })
                .unwrap()
                .target_infos
                .into_iter()
                .find(|info| info.Type == "iframe" && info.url == url)
                .map(|info| info.target_id)
        })
    }

    fn run_find(live: &Live, action: find::FindAction, find_seq: u64) -> find::FindReply {
        find::run(
            live.ownership(),
            live.world(),
            &live.tab,
            &find::FindRequest {
                query: "kumquat".into(),
                match_case: false,
                whole_word: true,
                action,
                find_seq,
            },
        )
        .unwrap()
    }

    fn chooser_event(live: &Live, cursor: &mut events::Cursor) -> events::Chooser {
        let hub = live.ownership().shell_events().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            while let events::Read::Event(event) = hub.next(cursor) {
                if let events::ShellEvent::FileChooserOpened {
                    tab_id,
                    chooser,
                } = &*event.event
                {
                    assert_eq!(*tab_id, live.tab_id());
                    return chooser.clone();
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "trusted click did not open the OOPIF chooser in the shell"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires real Chrome; run with REFACT_BROWSER_E2E=1"]
    fn cross_site_find_counts_nested_renderers_and_survives_reconnect_and_detach() {
        use find::FindAction::*;
        let (mut live, origin) = fixture();
        let child = target(&live, &format!("{origin}/n6-child"));
        let result = run_find(&live, Find, 1);
        assert_eq!(
            (result.matches, result.active, result.capped),
            (4, 1, false)
        );
        let result = run_find(&live, Next, 2);
        assert_eq!((result.matches, result.active), (4, 2));
        assert_eq!(eval(live.world(), &live.tab, &child,
            "[CSS.highlights.get('refact-find')?.size, CSS.highlights.get('refact-find-active')?.size]").unwrap(), json!([2, 1]));
        let mut known = vec![find::FindRect {
            x: 20.,
            y: 5.,
            width: 10.,
            height: 10.,
            active: false,
        }];
        map_rects(live.world(), &live.tab, &child, &mut known).unwrap();
        let rect = &known[0];
        assert!((rect.x - 136.).abs() < 1.0 && (rect.y - 148.).abs() < 1.0);
        assert!((rect.width - 12.).abs() < 0.1 && (rect.height - 12.).abs() < 0.1);
        let old = route(&live.tab, &child);
        live.reconnect();
        assert_eq!(run_find(&live, Find, 3).matches, 4);
        assert!(old
            .call(
                &live.tab,
                headless_chrome::protocol::cdp::Page::GetFrameTree(None)
            )
            .is_err());
        live.eval("document.querySelector('#child').src='/n6-after'");
        until(|| {
            (live.eval("document.querySelector('#child').contentDocument?.body?.textContent")
                == json!("different document"))
            .then_some(())
        });
        assert_eq!(run_find(&live, Find, 4).matches, 1);
        live.eval("document.querySelector('#child').remove()");
        assert_eq!(run_find(&live, Find, 5).matches, 1);
    }

    fn highlight_count(live: &Live, frame: &str) -> u64 {
        eval(
            live.world(),
            &live.tab,
            frame,
            "CSS.highlights.get('refact-find')?.size || 0",
        )
        .unwrap()
        .as_u64()
        .unwrap()
    }

    #[test]
    #[ignore = "requires real Chrome; run with REFACT_BROWSER_E2E=1"]
    fn cross_site_find_rebalances_the_global_highlight_cap() {
        let (live, origin) = fixture();
        let child = target(&live, &format!("{origin}/n6-child"));
        let nested = target(&live, &format!("{}/n6-nested", live.site.base));
        let root = live.tab_id();
        live.eval("document.querySelector('#matches').textContent = 'kumquat '.repeat(999); true");
        let initial = run_find(&live, find::FindAction::Find, 1);
        assert_eq!((initial.matches, initial.capped), (1000, true));
        assert_eq!(
            (
                highlight_count(&live, &root),
                highlight_count(&live, &child),
                highlight_count(&live, &nested)
            ),
            (999, 1, 0)
        );
        live.eval(
            "document.querySelector('#matches').firstChild.data = 'kumquat '.repeat(997); true",
        );
        until(|| {
            (highlight_count(&live, &root) == 997
                && highlight_count(&live, &child) == 2
                && highlight_count(&live, &nested) == 1)
                .then_some(())
        });
        live.eval(
            "document.querySelector('#matches').firstChild.data = 'kumquat '.repeat(1000); true",
        );
        until(|| {
            (highlight_count(&live, &root) == 1000
                && highlight_count(&live, &child) == 0
                && highlight_count(&live, &nested) == 0)
                .then_some(())
        });
    }

    fn menu_at(live: &Live, y: f64) -> context_menu::Hit {
        let mut probe = context_menu::Probe::begin(live.ownership(), live.world(), &live.tab_id());
        probe.arm(live.world(), &live.tab, false).unwrap();
        live.click((160., y), true, 0);
        let report = block_on(probe.report(Duration::from_millis(300)))
            .expect("trusted right click did not return an OOPIF context-menu report");
        probe.disarm(live.world(), &live.tab);
        assert!(!report.prevented);
        report.hit
    }

    #[test]
    #[ignore = "requires real Chrome; run with REFACT_BROWSER_E2E=1"]
    fn cross_site_context_menu_describes_link_image_and_editable() {
        let (live, origin) = fixture();
        let link = menu_at(&live, 157.);
        assert_eq!(link.frame_url, format!("{origin}/n6-child"));
        assert_eq!(
            link.link.unwrap(),
            context_menu::Link {
                url: format!("{origin}/destination"),
                text: "child link".into()
            }
        );
        assert_eq!(
            menu_at(&live, 194.).image.unwrap(),
            context_menu::Image {
                src: format!("{origin}/n6-image"),
                alt: "child image".into()
            }
        );
        let child = target(&live, &format!("{origin}/n6-child"));
        eval(
            live.world(),
            &live.tab,
            &child,
            "const i = document.querySelector('#text'); i.focus(); i.setSelectionRange(0, 8); true",
        )
        .unwrap();
        let editable = menu_at(&live, 230.);
        assert_eq!(
            editable.editable.unwrap(),
            context_menu::Editable {
                kind: context_menu::EditableKind::Input,
                is_password: false
            }
        );
        assert_eq!(editable.selection.unwrap().text, "selected");
    }

    #[test]
    #[ignore = "requires real Chrome; run with REFACT_BROWSER_E2E=1"]
    fn cross_site_file_chooser_is_held_and_reports_the_emitting_origin() {
        let (live, origin) = fixture();
        let hub = live.ownership().shell_events().unwrap();
        let (mut cursor, _) = hub.begin(None);
        live.click((160., 266.), false, 0);
        let chooser = chooser_event(&live, &mut cursor);
        assert_eq!(chooser.frame_origin, origin);
        assert_eq!(chooser.mode, events::ChooserMode::Multiple);
        assert_eq!(chooser.accept, [".txt", "text/plain"]);
        let files = crate::shell::downloads::files(live.ownership()).unwrap();
        let pending = files
            .choosers
            .pending(
                &live.tab_id(),
                &chooser.chooser_id,
                live.ownership().connection_epoch(),
            )
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("n6-upload.txt");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(b"child upload contents")
            .unwrap();
        let paths = [path.to_string_lossy().to_string()];
        let object = pending.object_id.as_deref().unwrap();
        assert!(
            crate::shell::chooser::set_input_files(&live.tab, &pending.route, object, &paths)
                .unwrap()
        );
        assert_eq!(eval(live.world(), &live.tab, &pending.frame_id,
            "(async() => { const [file] = document.querySelector('input[type=file]').files; return [file.name, await file.text()]; })()").unwrap(), json!(["n6-upload.txt", "child upload contents"]));
        live.eval("document.querySelector('#child').remove()");
        until(|| {
            while let events::Read::Event(event) = hub.next(&mut cursor) {
                if let events::ShellEvent::FileChooserClosed {
                    chooser_id,
                    by,
                    ..
                } = &*event.event
                {
                    assert_eq!(chooser_id, &chooser.chooser_id);
                    assert_eq!(*by, events::ChooserClosedBy::Navigation);
                    return Some(());
                }
            }
            None
        });
        assert!(
            crate::shell::chooser::set_input_files(&live.tab, &pending.route, object, &paths)
                .is_err()
        );
    }
}
