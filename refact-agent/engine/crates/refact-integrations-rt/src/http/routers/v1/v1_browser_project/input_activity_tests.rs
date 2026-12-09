use serde_json::json;

use super::*;

fn events(value: serde_json::Value) -> Vec<PointerEvent> {
    serde_json::from_value(value).unwrap()
}

fn pointer(phase: &str, buttons: u32) -> serde_json::Value {
    let button = if buttons == 0 { "none" } else { "left" };
    json!({"phase": phase, "x": 1.0, "y": 2.0, "button": button, "buttons": buttons, "click_count": 1, "t": 0.0})
}

#[test]
fn hover_only_pointer_input_is_not_recorded_as_human_activity() {
    let hover = events(json!([pointer("move", 0), pointer("move", 0)]));
    assert_eq!(input_activity("pointer", Some(&hover)), None);
    let drag = events(json!([pointer("move", 0), pointer("move", 1)]));
    assert_eq!(
        input_activity("pointer", Some(&drag)),
        Some(HumanActivityKind::Pointer)
    );
    let press = events(json!([pointer("down", 1), pointer("up", 0)]));
    assert_eq!(
        input_activity("pointer", Some(&press)),
        Some(HumanActivityKind::Pointer)
    );
}

#[test]
fn clicks_wheel_keys_and_text_are_recorded_by_their_kind() {
    for (kind, expected) in [
        ("click", HumanActivityKind::Pointer),
        ("wheel", HumanActivityKind::Wheel),
        ("key", HumanActivityKind::Key),
        ("text", HumanActivityKind::Text),
    ] {
        assert_eq!(input_activity(kind, None), Some(expected), "{kind}");
    }
}
