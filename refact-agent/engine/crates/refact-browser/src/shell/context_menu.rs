use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use headless_chrome::protocol::cdp::Page;
use headless_chrome::Tab;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::oneshot;

use super::oopif::{self, frames as page_frames};
use super::page_scripts::{frame_vanished, live_owner, next_id, parse_report, PageScript, PerEpoch};
use super::copy_image::ImageHit;
use super::TabInstall;
use crate::{BindingCall, RuntimeOwnership, WorldManager};

pub const REPORT_TIMEOUT: Duration = Duration::from_millis(300);
const REPORT_NAME: &str = "shell-context-menu";
const SCRIPT: PageScript = PageScript::new(include_str!("scripts/context_menu.js"));
const MAX_URL_CHARS: usize = 8192;
const MAX_TEXT_CHARS: usize = 1024;
const MAX_SELECTION_CHARS: usize = 10_000;

static STATES: PerEpoch<RuntimeOwnership, ContextMenuState> = PerEpoch::new();

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub url: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub src: String,
    pub alt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Video,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Media {
    pub kind: MediaKind,
    pub src: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditableKind {
    Input,
    Textarea,
    Contenteditable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Editable {
    pub kind: EditableKind,
    pub is_password: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<Image>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<Media>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<Selection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editable: Option<Editable>,
    #[serde(default)]
    pub frame_url: String,
}

fn cap(text: &mut String, chars: usize) {
    if let Some((end, _)) = text.char_indices().nth(chars) {
        text.truncate(end);
    }
}

impl Hit {
    fn capped(mut self) -> Self {
        if let Some(link) = &mut self.link {
            cap(&mut link.url, MAX_URL_CHARS);
            cap(&mut link.text, MAX_TEXT_CHARS);
        }
        if let Some(image) = &mut self.image {
            cap(&mut image.src, MAX_URL_CHARS);
            cap(&mut image.alt, MAX_TEXT_CHARS);
        }
        if let Some(media) = &mut self.media {
            cap(&mut media.src, MAX_URL_CHARS);
        }
        if let Some(selection) = &mut self.selection {
            cap(&mut selection.text, MAX_SELECTION_CHARS);
        }
        cap(&mut self.frame_url, MAX_URL_CHARS);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Report {
    pub prevented: bool,
    pub hit: Hit,
    #[serde(skip)]
    pub image_hit: Option<ImageHit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PageHit {
    #[serde(flatten)]
    pub hit: Hit,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub prevented: bool,
    pub timed_out: bool,
    pub hit: Option<PageHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub menu_token: Option<String>,
}

impl Outcome {
    pub fn timed_out() -> Self {
        Self {
            prevented: true,
            timed_out: true,
            hit: None,
            menu_token: None,
        }
    }

    pub fn reported(report: Report, can_go_back: bool, can_go_forward: bool) -> Self {
        Self {
            prevented: report.prevented,
            timed_out: false,
            hit: Some(PageHit {
                hit: report.hit,
                can_go_back,
                can_go_forward,
            }),
            menu_token: None,
        }
    }
}

#[derive(Deserialize)]
struct Wire {
    id: String,
    prevented: bool,
    hit: Hit,
    image_frame: Option<String>,
    copy_image: Option<String>,
}

struct Pending {
    tab_id: String,
    sender: oneshot::Sender<Report>,
}

#[derive(Default)]
struct ContextMenuState {
    pending: Mutex<HashMap<String, Pending>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn state(ownership: &Arc<RuntimeOwnership>, world: &WorldManager) -> Arc<ContextMenuState> {
    STATES.get_or_init(ownership, |epoch| {
        let state = Arc::new(ContextMenuState::default());
        let weak = Arc::downgrade(ownership);
        let shared = state.clone();
        world.register_binding_callback(
            REPORT_NAME,
            Arc::new(move |call: BindingCall| {
                if live_owner(&weak, epoch).is_some() {
                    shared.on_report(&call);
                }
            }),
        );
        state
    })
}

impl ContextMenuState {
    fn on_report(&self, call: &BindingCall) {
        let Some(wire) = parse_report::<Wire>(call) else {
            return;
        };
        let pending = {
            let mut pending = lock(&self.pending);
            if pending
                .get(&wire.id)
                .is_none_or(|entry| entry.tab_id != call.tab_target_id)
            {
                return;
            }
            pending.remove(&wire.id)
        };
        if let Some(pending) = pending {
            let image_hit = wire
                .image_frame
                .zip(wire.copy_image)
                .filter(|(frame, url)| {
                    !frame.is_empty()
                        && frame.len() <= 64
                        && !url.is_empty()
                        && url.len() <= MAX_URL_CHARS
                        && wire
                            .hit
                            .image
                            .as_ref()
                            .is_some_and(|image| image.src == *url)
                })
                .map(|(frame, url)| ImageHit::new(frame, wire.id, url));
            let _ = pending.sender.send(Report {
                prevented: wire.prevented,
                hit: wire.hit.capped(),
                image_hit,
            });
        }
    }
}

pub(super) fn child_report(
    ownership: &Arc<RuntimeOwnership>,
    epoch: u64,
    frame: &str,
    call: &BindingCall,
) {
    if call
        .payload
        .get("image_frame")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|reported| reported != frame)
    {
        return;
    }
    if let Some(state) = STATES.get(ownership, epoch) {
        state.on_report(call);
    }
}

pub fn install(context: &TabInstall<'_>) -> Result<(), String> {
    state(context.ownership, context.world);
    Ok(())
}

pub struct Probe {
    id: String,
    state: Arc<ContextMenuState>,
    receiver: oneshot::Receiver<Report>,
}

impl Probe {
    pub fn begin(ownership: &Arc<RuntimeOwnership>, world: &WorldManager, tab_id: &str) -> Self {
        let state = state(ownership, world);
        let id = next_id("menu-");
        let (sender, receiver) = oneshot::channel();
        lock(&state.pending).insert(
            id.clone(),
            Pending {
                tab_id: tab_id.to_owned(),
                sender,
            },
        );
        Self {
            id,
            state,
            receiver,
        }
    }

    pub fn arm(&self, world: &WorldManager, tab: &Tab, keyboard: bool) -> Result<(), String> {
        for (index, frame) in page_frames(tab)?.iter().enumerate() {
            let args = [json!(self.id), json!(keyboard), json!(frame)];
            match oopif::call_script(SCRIPT, world, tab, frame, "arm", &args) {
                Ok(_) => {}
                Err(error) if index > 0 => {
                    if !frame_vanished(&error) {
                        tracing::debug!(%frame, %error, "Context menu probe skipped a frame");
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn disarm(&self, world: &WorldManager, tab: &Tab) {
        let Ok(frames) = page_frames(tab) else {
            return;
        };
        for frame in frames {
            let _ = oopif::call_script(SCRIPT, world, tab, &frame, "disarm", &[json!(self.id)]);
        }
    }

    pub async fn report(&mut self, timeout: Duration) -> Option<Report> {
        tokio::time::timeout(timeout, &mut self.receiver)
            .await
            .ok()
            .and_then(Result::ok)
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        lock(&self.state.pending).remove(&self.id);
    }
}

pub fn history_flags(tab: &Tab) -> Result<(bool, bool), String> {
    let history = tab
        .call_method(Page::GetNavigationHistory(None))
        .map_err(|error| format!("Failed to read the navigation history: {error}"))?;
    let current = history.current_index as usize;
    Ok((current > 0, current + 1 < history.entries.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(payload: serde_json::Value, tab: &str) -> BindingCall {
        BindingCall {
            tab_target_id: tab.into(),
            execution_context_id: 1,
            payload,
        }
    }

    fn payload(id: &str) -> serde_json::Value {
        json!({
            "name": "shell-context-menu", "id": id, "prevented": false,
            "hit": {
                "frame_url": "http://example.test/page",
                "link": {"url": "https://example.com/a", "text": "A link"},
                "editable": {"kind": "contenteditable", "is_password": false},
                "media": {"kind": "audio", "src": "https://example.com/a.mp3"},
            },
        })
    }

    #[test]
    fn script_reports_parse_into_the_contract_hit() {
        let wire = parse_report::<Wire>(&call(payload("menu-1"), "tab")).unwrap();
        assert!(!wire.prevented);
        assert_eq!(
            wire.hit.link,
            Some(Link {
                url: "https://example.com/a".into(),
                text: "A link".into()
            })
        );
        assert_eq!(
            wire.hit.editable,
            Some(Editable {
                kind: EditableKind::Contenteditable,
                is_password: false
            })
        );
        assert_eq!(wire.hit.media.unwrap().kind, MediaKind::Audio);
        assert_eq!(wire.hit.frame_url, "http://example.test/page");
        assert_eq!(wire.hit.image, None);
    }

    #[test]
    fn malformed_reports_are_ignored() {
        for bad in [
            json!({"id": "menu-1", "prevented": "no", "hit": {}}),
            json!({"id": "menu-1", "prevented": false, "hit": {"link": {"url": 1, "text": "x"}}}),
            json!({"id": "menu-1", "prevented": false, "hit": {"editable": {"kind": "canvas", "is_password": false}}}),
            json!({"prevented": false, "hit": {}}),
        ] {
            assert!(parse_report::<Wire>(&call(bad, "tab")).is_none());
        }
    }

    #[test]
    fn untrusted_page_strings_are_capped_on_character_boundaries() {
        let long = "é".repeat(MAX_URL_CHARS + 10);
        let hit = Hit {
            link: Some(Link {
                url: long.clone(),
                text: "t".repeat(MAX_TEXT_CHARS + 1),
            }),
            image: Some(Image {
                src: long.clone(),
                alt: "a".repeat(MAX_TEXT_CHARS + 1),
            }),
            media: Some(Media {
                kind: MediaKind::Video,
                src: long.clone(),
            }),
            selection: Some(Selection {
                text: "s".repeat(MAX_SELECTION_CHARS + 1),
            }),
            editable: None,
            frame_url: long,
        }
        .capped();
        let link = hit.link.unwrap();
        assert_eq!(link.url.chars().count(), MAX_URL_CHARS);
        assert_eq!(link.text.chars().count(), MAX_TEXT_CHARS);
        assert_eq!(
            hit.image.as_ref().unwrap().src.chars().count(),
            MAX_URL_CHARS
        );
        assert_eq!(hit.image.unwrap().alt.chars().count(), MAX_TEXT_CHARS);
        assert_eq!(hit.media.unwrap().src.chars().count(), MAX_URL_CHARS);
        assert_eq!(
            hit.selection.unwrap().text.chars().count(),
            MAX_SELECTION_CHARS
        );
        assert_eq!(hit.frame_url.chars().count(), MAX_URL_CHARS);
    }

    #[test]
    fn outcomes_serialize_to_the_contract_shape() {
        assert_eq!(
            serde_json::to_value(Outcome::timed_out()).unwrap(),
            json!({"prevented": true, "timed_out": true, "hit": null})
        );
        let report = parse_report::<Wire>(&call(payload("menu-1"), "tab")).unwrap();
        let outcome = Outcome::reported(
            Report {
                prevented: report.prevented,
                hit: report.hit,
                image_hit: None,
            },
            true,
            false,
        );
        let value = serde_json::to_value(outcome).unwrap();
        assert_eq!(value["prevented"], false);
        assert_eq!(value["timed_out"], false);
        assert_eq!(value["hit"]["can_go_back"], true);
        assert_eq!(value["hit"]["can_go_forward"], false);
        assert_eq!(value["hit"]["frame_url"], "http://example.test/page");
        assert_eq!(value["hit"]["link"]["url"], "https://example.com/a");
        assert_eq!(value["hit"]["editable"]["kind"], "contenteditable");
        assert!(value["hit"].get("image").is_none());
        assert!(value["hit"].get("selection").is_none());
    }

    #[tokio::test]
    async fn a_report_reaches_only_the_probe_of_its_id_and_tab() {
        let state = Arc::new(ContextMenuState::default());
        let (sender, receiver) = oneshot::channel();
        lock(&state.pending).insert(
            "menu-1".into(),
            Pending {
                tab_id: "tab".into(),
                sender,
            },
        );
        let mut probe = Probe {
            id: "menu-1".into(),
            state: state.clone(),
            receiver,
        };
        state.on_report(&call(payload("menu-2"), "tab"));
        state.on_report(&call(payload("menu-1"), "other-tab"));
        assert!(probe.report(Duration::from_millis(30)).await.is_none());
        state.on_report(&call(payload("menu-1"), "tab"));
        let report = probe.report(Duration::from_millis(200)).await.unwrap();
        assert_eq!(report.hit.link.unwrap().text, "A link");
        assert!(lock(&state.pending).is_empty());
    }

    #[tokio::test]
    async fn dropping_a_probe_unregisters_it_and_a_late_report_is_harmless() {
        let state = Arc::new(ContextMenuState::default());
        let (sender, receiver) = oneshot::channel();
        lock(&state.pending).insert(
            "menu-1".into(),
            Pending {
                tab_id: "tab".into(),
                sender,
            },
        );
        let probe = Probe {
            id: "menu-1".into(),
            state: state.clone(),
            receiver,
        };
        drop(probe);
        assert!(lock(&state.pending).is_empty());
        state.on_report(&call(payload("menu-1"), "tab"));
    }

    #[tokio::test]
    async fn waiting_for_a_report_times_out_without_one() {
        let state = Arc::new(ContextMenuState::default());
        let (_sender, receiver) = oneshot::channel();
        let mut probe = Probe {
            id: "menu-1".into(),
            state,
            receiver,
        };
        let started = std::time::Instant::now();
        assert!(probe.report(REPORT_TIMEOUT).await.is_none());
        assert!(started.elapsed() >= REPORT_TIMEOUT);
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::shell::page_scripts::live::{block_on, Live};
    use crate::{KeyEventPayload, KeyEventType};

    const WAIT: Duration = Duration::from_secs(3);

    fn armed(live: &Live, keyboard: bool) -> Probe {
        let probe = Probe::begin(live.ownership(), live.world(), &live.tab_id());
        probe.arm(live.world(), &live.tab, keyboard).unwrap();
        probe
    }

    fn right_click(live: &Live, point: (f64, f64), modifiers: u32) -> Option<Report> {
        let mut probe = armed(live, false);
        live.click(point, true, modifiers);
        let report = block_on(probe.report(WAIT));
        probe.disarm(live.world(), &live.tab);
        report
    }

    fn hit(live: &Live, selector: &str) -> Report {
        right_click(live, live.center(selector), 0)
            .unwrap_or_else(|| panic!("no report for {selector}"))
    }

    fn page_url(live: &Live, name: &str) -> String {
        format!("{}/{name}", live.site.base)
    }

    fn key(event_type: KeyEventType, code: &str, virtual_key: u32) -> KeyEventPayload {
        KeyEventPayload {
            event_type,
            modifiers: 0,
            windows_virtual_key_code: virtual_key,
            code: code.into(),
            key: code.into(),
            text: None,
            unmodified_text: None,
            auto_repeat: None,
            location: 0,
            is_keypad: None,
            commands: None,
        }
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_describes_the_link_image_media_and_plain_targets() {
        let live = Live::start();
        live.open("/shell-contextmenu.html");
        let url = page_url(&live, "shell-contextmenu.html");

        let plain = hit(&live, "#plain");
        assert!(!plain.prevented);
        assert_eq!(
            plain.hit,
            Hit {
                frame_url: url.clone(),
                ..Hit::default()
            }
        );

        let link = hit(&live, "#link");
        assert!(!link.prevented);
        assert_eq!(
            link.hit.link,
            Some(Link {
                url: "https://example.com/docs?page=1".into(),
                text: "Docs link".into()
            })
        );
        assert_eq!(link.hit.frame_url, url);
        assert_eq!(
            (link.hit.image.clone(), link.hit.editable.clone()),
            (None, None)
        );

        let image = hit(&live, "#image").hit.image.unwrap();
        assert!(image.src.starts_with("data:image/gif;base64,"));
        assert_eq!(image.alt, "Tiny pixel");

        let media = hit(&live, "#video").hit.media.unwrap();
        assert_eq!(media.kind, MediaKind::Video);
        assert_eq!(media.src, page_url(&live, "clip.mp4"));
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_tells_editable_kinds_and_passwords_apart() {
        let live = Live::start();
        live.open("/shell-contextmenu.html");
        for (selector, kind, is_password) in [
            ("#text", EditableKind::Input, false),
            ("#area", EditableKind::Textarea, false),
            ("#ce", EditableKind::Contenteditable, false),
            ("#pw", EditableKind::Input, true),
        ] {
            let editable = hit(&live, selector)
                .hit
                .editable
                .unwrap_or_else(|| panic!("{selector}"));
            assert_eq!(
                (editable.kind, editable.is_password),
                (kind, is_password),
                "{selector}"
            );
        }
        assert_eq!(hit(&live, "#readonly").hit.editable, None);
        let open = hit(&live, "#open")
            .hit
            .editable
            .expect("the editable part of the island");
        assert_eq!(
            (open.kind, open.is_password),
            (EditableKind::Contenteditable, false)
        );
        assert_eq!(
            hit(&live, "#locked").hit.editable,
            None,
            "a contenteditable=false island is not editable"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_reports_whether_the_page_prevented_the_menu() {
        let live = Live::start();
        live.open("/shell-contextmenu.html");
        assert!(hit(&live, "#prevented").prevented);
        assert!(!hit(&live, "#plain").prevented);
        assert!(!hit(&live, "#link").prevented);
        let seen = live.json("window.contexts.map((c) => [c.trusted, c.target, c.prevented])");
        assert_eq!(
            seen,
            serde_json::json!([
                [true, "prevented", true],
                [true, "plain", false],
                [true, "link", false]
            ])
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_reports_a_selection_only_under_the_pointer() {
        let live = Live::start();
        live.open("/shell-contextmenu.html");
        live.eval("window.selectPhrase(); 0");
        let (x, y) = live.center("#sel");
        let inside = right_click(&live, (x - 40.0, y), 0).unwrap();
        assert_eq!(
            inside.hit.selection,
            Some(Selection {
                text: "Select this phrase please".into()
            })
        );
        let outside = right_click(&live, (x + 120.0, y), 0).unwrap();
        assert_eq!(outside.hit.selection, None);
        live.eval("window.clearSelection(); 0");
        assert_eq!(
            right_click(&live, (x - 40.0, y), 0).unwrap().hit.selection,
            None
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_reaches_open_shadow_roots_and_same_process_frames() {
        let live = Live::start();
        live.open("/shell-contextmenu.html");
        let shadow = hit(&live, "#shadow-host");
        assert_eq!(shadow.hit.link.unwrap().url, "https://example.net/shadow");
        let framed = right_click(&live, live.center_in_frame("#frame", "#inner-link"), 0).unwrap();
        assert_eq!(framed.hit.link.unwrap().url, "https://example.org/inner");
        assert_eq!(
            framed.hit.frame_url,
            page_url(&live, "shell-contextmenu-frame.html")
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_keyboard_source_describes_the_focused_element() {
        let live = Live::start();
        live.open("/shell-contextmenu.html");
        live.eval("document.getElementById('pw').focus(); 0");
        let mut probe = armed(&live, true);
        live.keys(&[
            key(KeyEventType::RawKeyDown, "ContextMenu", 93),
            key(KeyEventType::KeyUp, "ContextMenu", 93),
        ]);
        let report = block_on(probe.report(WAIT)).expect("the keyboard menu key must report");
        probe.disarm(live.world(), &live.tab);
        assert!(!report.prevented);
        assert_eq!(
            report.hit.editable,
            Some(Editable {
                kind: EditableKind::Input,
                is_password: true
            })
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_ignores_menus_when_not_armed_and_pages_cannot_forge_reports() {
        let live = Live::start();
        live.open("/shell-contextmenu.html");
        let mut probe = armed(&live, false);
        probe.disarm(live.world(), &live.tab);
        live.click(live.center("#link"), true, 0);
        assert!(block_on(probe.report(Duration::from_millis(500))).is_none());
        assert_eq!(
            live.json("window.contexts.length").as_i64(),
            Some(1),
            "the click did reach the page"
        );
        assert_eq!(live.eval("typeof __refact_binding"), "undefined");
        assert_eq!(
            live.eval("typeof globalThis.__refact_shell_context_menu"),
            "undefined"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_reports_again_after_a_cdp_reconnect() {
        let mut live = Live::start();
        live.open("/shell-contextmenu.html");
        assert_eq!(hit(&live, "#link").hit.link.unwrap().text, "Docs link");
        live.reconnect();
        let link = hit(&live, "#link");
        assert_eq!(
            link.hit.link.unwrap().url,
            "https://example.com/docs?page=1"
        );
        assert!(hit(&live, "#prevented").prevented);
        assert!(!hit(&live, "#plain").prevented);
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_ignores_events_the_page_made_up() {
        let live = Live::start();
        live.open("/shell-contextmenu.html");
        let mut probe = armed(&live, false);
        live.eval("document.getElementById('link').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true })); 0");
        assert!(
            block_on(probe.report(Duration::from_millis(500))).is_none(),
            "a script-made event must not answer the probe"
        );
        live.click(live.center("#plain"), true, 0);
        let report = block_on(probe.report(WAIT)).expect("the real click still reports");
        probe.disarm(live.world(), &live.tab);
        assert_eq!(
            report.hit.link, None,
            "the report describes the real click, not the forged target"
        );
    }

    #[test]
    #[ignore = "requires REFACT_BROWSER_E2E=1 and Chrome"]
    fn real_chrome_context_menu_report_arrives_within_the_production_deadline() {
        let live = Live::start();
        live.open("/shell-contextmenu.html");
        right_click(&live, live.center("#plain"), 0).unwrap();
        let mut probe = armed(&live, false);
        live.click(live.center("#link"), true, 0);
        let report = block_on(probe.report(REPORT_TIMEOUT));
        probe.disarm(live.world(), &live.tab);
        assert!(
            report.is_some(),
            "the warm report must beat {REPORT_TIMEOUT:?}"
        );
    }
}
