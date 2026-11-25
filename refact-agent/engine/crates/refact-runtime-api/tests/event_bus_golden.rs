use refact_runtime_api::event_bus::{ControlRequest, Seq, Topic, WireRecord};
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
