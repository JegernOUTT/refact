use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserTabStatus {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub active: bool,
    pub name: Option<String>,
    pub opened_by_chat: Option<String>,
    pub last_chat: Option<String>,
    pub last_used_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<BrowserInputHealth>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserInputState {
    Ready,
    Stalled,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserInputReason {
    AckTimeout,
    Backlog,
    ConnectionLost,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserInputError {
    pub code: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserInputHealth {
    pub state: BrowserInputState,
    pub reason: Option<BrowserInputReason>,
    pub pending_events: u32,
    pub oldest_pending_ms: Option<u64>,
    pub revision: u64,
    pub connection_epoch: u64,
    pub last_error: Option<BrowserInputError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserViewportSize {
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserPaneSize {
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_scale_factor: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserStatusPayload {
    pub project_id: String,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headless: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tab: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub tabs: Vec<BrowserTabStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<BrowserViewportSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<BrowserPaneSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_viewport_override: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserFrameViewport {
    pub width: f64,
    pub height: f64,
    pub device_scale_factor: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserFramePayload {
    pub runtime_id: String,
    pub tab_id: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub url: String,
    pub title: String,
    pub viewport: BrowserFrameViewport,
    pub spatial_input: bool,
    pub spatial_revision: String,
    pub data: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserPickedElement {
    pub selector: String,
    #[serde(rename = "innerText")]
    pub inner_text: String,
    pub bbox: BrowserBox,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BrowserPickerState {
    pub active: bool,
    pub token: u64,
    pub picked: Option<BrowserPickedElement>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserAnnotationKind {
    Element,
    Rect,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserAnnotation {
    pub index: u32,
    #[serde(rename = "type")]
    pub kind: BrowserAnnotationKind,
    pub selector: String,
    #[serde(rename = "innerText")]
    pub inner_text: String,
    pub caption: String,
    pub bbox: BrowserBox,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BrowserAnnotationsState {
    pub active: bool,
    pub items: Vec<BrowserAnnotation>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BrowserSelectionPayload {
    pub runtime_id: Option<String>,
    pub tab_id: Option<String>,
    pub picker: BrowserPickerState,
    pub annotations: BrowserAnnotationsState,
}
