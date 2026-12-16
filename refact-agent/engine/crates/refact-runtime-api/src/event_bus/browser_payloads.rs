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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_viewport_override: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_access: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiator: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_or_null"
    )]
    pub opener_tab_id: Option<Option<String>>,
}

fn present_or_null<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod opener_tests {
    use super::BrowserTabStatus;

    fn row(opener_tab_id: Option<Option<String>>) -> BrowserTabStatus {
        BrowserTabStatus {
            tab_id: "t".into(),
            url: "about:blank".into(),
            title: String::new(),
            active: true,
            name: None,
            opened_by_chat: None,
            last_chat: None,
            last_used_ms: None,
            input: None,
            tool_viewport_override: None,
            zoom: None,
            agent_access: None,
            initiator: None,
            opener_tab_id,
        }
    }

    #[test]
    fn a_known_missing_opener_is_sent_as_null_and_an_unset_one_is_omitted() {
        for (opener, json) in [
            (None, None),
            (Some(None), Some(serde_json::Value::Null)),
            (Some(Some("o".to_string())), Some(serde_json::json!("o"))),
        ] {
            let value = serde_json::to_value(row(opener.clone())).unwrap();
            assert_eq!(value.get("opener_tab_id").cloned(), json);
            let back: BrowserTabStatus = serde_json::from_value(value).unwrap();
            assert_eq!(back.opener_tab_id, opener);
        }
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mapping_id: Option<String>,
    pub data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_viewer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_epoch: Option<u64>,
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
