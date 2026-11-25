use refact_runtime_api::event_bus::{AckRequest, ControlRequest, Seq, Topic, WireRecord};
use serde_json::{from_value, to_value, Value};

#[test]
fn golden_records_and_requests_round_trip() {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/event-bus-v1.json")).unwrap();
    let names = fixture["topics"].as_array().unwrap();
    assert_eq!(names.len(), Topic::ALL.len());
    for (topic, row) in Topic::ALL.iter().zip(names) {
        assert_eq!(to_value(topic).unwrap(), row["topic"]);
    }
    for record in fixture["records"].as_array().unwrap() {
        let parsed: WireRecord =
            from_value(record.clone()).unwrap_or_else(|e| panic!("{e}: {record}"));
        assert_eq!(to_value(parsed).unwrap(), *record);
    }
    for control in fixture["controls"].as_array().unwrap() {
        let parsed: ControlRequest = from_value(control.clone()).unwrap();
        assert_eq!(to_value(parsed).unwrap(), *control);
    }
}

#[test]
fn sequence_requires_canonical_decimal_u64_string() {
    for bad in [
        r#"1"#,
        r#""00""#,
        r#""+1""#,
        r#""18446744073709551616""#,
        r#""""#,
    ] {
        assert!(serde_json::from_str::<Seq>(bad).is_err(), "{bad}");
    }
    assert_eq!(
        serde_json::from_str::<Seq>(r#""18446744073709551615""#).unwrap(),
        Seq(u64::MAX)
    );
}

#[test]
fn frame_credits_and_acks_have_a_strict_wire_shape() {
    let scope = serde_json::json!({"kind": "project", "project_id": "p", "resource_id": "tab"});
    let control: ControlRequest = from_value(serde_json::json!({
        "connection_id": "c",
        "request_id": 1,
        "replace": [{"topic": "browser.frame", "scope": scope, "credits": 1}],
    }))
    .unwrap();
    let interest = &control.replace.as_ref().unwrap()[0];
    assert_eq!(interest.credits, Some(1));
    assert!(interest.credits_valid());
    assert_eq!(to_value(&control).unwrap()["replace"][0]["credits"], 1);
    for (topic, credits, valid) in [
        ("browser.frame", 4, true),
        ("browser.frame", 0, false),
        ("browser.frame", 5, false),
        ("browser.status", 1, false),
    ] {
        let mut interest = interest.clone();
        interest.topic = from_value(Value::from(topic)).unwrap();
        interest.credits = Some(credits);
        assert_eq!(interest.credits_valid(), valid, "{topic} {credits}");
    }
    let ack: AckRequest = from_value(serde_json::json!({
        "connection_id": "c", "topic": "browser.frame", "scope": scope, "seq": "7",
    }))
    .unwrap();
    assert_eq!((ack.topic, ack.seq), (Topic::BrowserFrame, Seq(7)));
    for bad in [
        serde_json::json!({"connection_id": "c", "topic": "browser.frame", "scope": scope, "seq": 7}),
        serde_json::json!({"connection_id": "c", "topic": "browser.frame", "scope": scope, "seq": "7", "extra": 1}),
    ] {
        assert!(from_value::<AckRequest>(bad).is_err());
    }
}
