use refact_skills::tool_manifest::{
    ManifestError, SkillToolId, SkillToolManifest, MAX_INPUT_BYTES, MAX_MANIFEST_BYTES,
    MAX_OUTPUT_BYTES, MAX_TIMEOUT_MS, MAX_TOOLS_PER_MANIFEST, TOOL_MANIFEST_VERSION,
};
use serde_json::{json, Value};

fn object_schema() -> Value {
    json!({"type": "object", "additionalProperties": false})
}

fn tool(id: &str) -> Value {
    json!({
        "id": id,
        "description": "Summarize a fictional library card.",
        "entrypoint": "examples/library-card.fixture",
        "input_schema": object_schema(),
        "output_schema": object_schema(),
        "limits": {
            "timeout_ms": 100,
            "max_input_bytes": 256,
            "max_output_bytes": 512,
        },
    })
}

fn parse_tools(tools: Vec<Value>) -> Result<SkillToolManifest, ManifestError> {
    let raw = json!({"schema_version": TOOL_MANIFEST_VERSION, "tools": tools});
    SkillToolManifest::parse(&serde_json::to_vec(&raw).unwrap())
}

fn assert_invalid_field(tool: Value, expected: &str) {
    let error = parse_tools(vec![tool]).unwrap_err();
    assert!(
        matches!(&error, ManifestError::InvalidDeclaration { field, .. } if field == expected),
        "expected {expected:?}, got {error}",
    );
}

#[test]
fn parses_a_pure_inventory_and_canonicalizes_its_order() {
    // Metadata only: no fixture file is created and no entrypoint is read.
    let mut list = tool("library/list@v1");
    list["input_schema"] = json!({
        "type": "object", "additionalProperties": false,
        "properties": {"section": {"type": "string"}, "limit": {"type": "integer"}},
        "required": ["section", "limit"],
    });
    list["output_schema"] = json!({
        "type": "object", "additionalProperties": false,
        "properties": {"titles": {"type": "array", "items": {"type": "string"}}},
        "required": ["titles"],
    });
    let summarize = tool("library/summarize@v1");
    let summarize_v2 = tool("library/summarize@v2");
    let first = parse_tools(vec![summarize_v2.clone(), summarize.clone(), list.clone()]).unwrap();
    list["input_schema"]["required"] = json!(["limit", "section"]);
    list["input_schema"]["properties"] =
        json!({"limit": {"type": "integer"}, "section": {"type": "string"}});
    let second = parse_tools(vec![list, summarize, summarize_v2]).unwrap();
    let expected = [
        "library/list@v1",
        "library/summarize@v1",
        "library/summarize@v2",
    ];
    assert_eq!(first.schema_version(), 1);
    assert_eq!(
        first
            .inventory()
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        expected
    );
    let id: SkillToolId = "library/list@v1".parse().unwrap();
    let selected = first.get(&id).unwrap();
    assert_eq!(selected.entrypoint, "examples/library-card.fixture");
    assert!(first.get(&"library/list@v2".parse().unwrap()).is_none());
    let compact = serde_json::to_vec(&first).unwrap();
    assert_eq!(compact, serde_json::to_vec(&second).unwrap());
    assert_eq!(SkillToolManifest::parse(&compact).unwrap(), first);
}

#[test]
fn rejects_bad_or_duplicate_versioned_ids() {
    for id in [
        "list",
        "library/list",
        "/list@v1",
        "library/@v1",
        "library/nested/list@v1",
        "Library/list@v1",
        "library/-list@v1",
        "library/list-@v1",
        "library/my_list@v1",
        "library/list@v",
        "library/list@v0",
        "library/list@v01",
        "library/list@v-1",
        "library/list@v+1",
        "library/list@v4294967296",
        "library/list@v1.2",
        "library/list@v1 ",
    ] {
        assert!(id.parse::<SkillToolId>().is_err(), "accepted {id}");
        assert!(parse_tools(vec![tool(id)]).is_err(), "accepted {id}");
    }
    let max = "a".repeat(63);
    assert!(format!("{max}/{max}@v4294967295")
        .parse::<SkillToolId>()
        .is_ok());
    assert!(format!("{max}a/list@v1").parse::<SkillToolId>().is_err());
    let duplicate = tool("library/list@v1");
    let error = parse_tools(vec![duplicate.clone(), duplicate]).unwrap_err();
    assert!(
        matches!(error, ManifestError::InvalidDeclaration { field, .. } if field == "tools[1].id")
    );
}

#[test]
fn rejects_noncanonical_or_nonlocal_entrypoints() {
    let base = tool("library/list@v1");
    for path in [
        "",
        "/notes.fixture",
        "//host/notes.fixture",
        "./notes.fixture",
        "helpers/./notes.fixture",
        "../notes.fixture",
        "helpers/../notes.fixture",
        "helpers//notes.fixture",
        "helpers/",
        "helpers\\notes.fixture",
        "C:/notes.fixture",
        "C:notes.fixture",
        "helpers/file:stream",
        "https://example.test/notes.fixture",
        "notes.fixture --option",
        "notes.fixture.",
        "notes.fixture\0",
        "helpers/%2e%2e/notes.fixture",
        "helpers/NuL.fixture",
        "lpt1/notes.fixture",
        "café.fixture",
    ] {
        let mut declaration = base.clone();
        declaration["entrypoint"] = json!(path);
        assert_invalid_field(declaration, "tools[0].entrypoint");
    }
    for path in ["x".repeat(65), vec!["x".repeat(63); 4].join("/")] {
        let mut declaration = base.clone();
        declaration["entrypoint"] = json!(path);
        assert_invalid_field(declaration, "tools[0].entrypoint");
    }
}

#[test]
fn checks_both_schemas_are_closed_and_structured() {
    for name in ["input_schema", "output_schema"] {
        let invalid_field = format!("tools[0].{name}");
        for (suffix, schema) in [
            ("", json!({"type": "string"})),
            (
                ".additionalProperties",
                json!({"type": "object", "additionalProperties": true}),
            ),
            (
                ".required",
                json!({"type": "object", "additionalProperties": false, "required": ["absent"]}),
            ),
            (
                ".properties",
                json!({"type": "object", "additionalProperties": false, "properties": {"": {"type": "null"}}}),
            ),
        ] {
            let mut declaration = tool("library/list@v1");
            declaration[name] = schema;
            assert_invalid_field(declaration, &format!("{invalid_field}{suffix}"));
        }
        for schema in [
            json!("opaque schema"),
            json!(true),
            json!(["object", {}, [], false]),
            json!({"type": "object"}),
            json!({"type": "object", "additionalProperties": false, "$ref": "library.schema.json"}),
            json!({"type": "object", "additionalProperties": false, "properties": {"note": {"type": "string", "pattern": ".*"}}}),
            json!({"type": "object", "additionalProperties": false, "properties": {"titles": {"type": "array"}}}),
            json!({"type": "object", "additionalProperties": false, "properties": {"titles": {"type": "array", "items": ["string"]}}}),
            json!({"type": "object", "additionalProperties": false, "properties": {"title": ["string"]}}),
            json!({"type": "object", "additionalProperties": false, "properties": {"note": {"type": ["string", "null"]}}}),
            json!({"type": "object", "additionalProperties": false, "properties": {"note": {"type": "string"}}, "required": ["note", "note"]}),
        ] {
            let mut declaration = tool("library/list@v1");
            declaration[name] = schema.clone();
            assert!(
                parse_tools(vec![declaration]).is_err(),
                "accepted {name}: {schema}"
            );
        }
    }
}

#[test]
fn enforces_schema_complexity_limits() {
    let mut nested = json!({"type": "string"});
    for _ in 0..10 {
        nested = json!({"type": "array", "items": nested});
    }
    let mut declaration = tool("library/list@v1");
    declaration["input_schema"]["properties"] = json!({"nested": nested});
    assert!(parse_tools(vec![declaration.clone()]).is_ok());
    declaration["input_schema"]["properties"]["nested"] = json!({
        "type": "array", "items": declaration["input_schema"]["properties"]["nested"],
    });
    assert!(parse_tools(vec![declaration])
        .unwrap_err()
        .to_string()
        .contains("levels"));

    let properties: serde_json::Map<String, Value> = (0..255)
        .map(|i| (format!("item{i}"), json!({"type": "string"})))
        .collect();
    let mut declaration = tool("library/list@v1");
    declaration["output_schema"]["properties"] = Value::Object(properties);
    assert!(parse_tools(vec![declaration.clone()]).is_ok());
    declaration["output_schema"]["properties"]["extra"] = json!({"type": "string"});
    assert!(parse_tools(vec![declaration])
        .unwrap_err()
        .to_string()
        .contains("nodes"));
}

#[test]
fn enforces_manifest_and_declared_budget_limits() {
    let empty = br#"{"schema_version":1,"tools":[]}"#;
    let mut max_size = empty.to_vec();
    max_size.resize(MAX_MANIFEST_BYTES, b' ');
    assert!(SkillToolManifest::parse(&max_size)
        .unwrap()
        .inventory()
        .is_empty());
    max_size.push(0xff);
    assert!(matches!(
        SkillToolManifest::parse(&max_size),
        Err(ManifestError::TooLarge { .. })
    ));
    for (version, accepted) in [(0, false), (1, true), (2, false)] {
        assert_eq!(
            SkillToolManifest::parse(
                format!(r#"{{"schema_version":{version},"tools":[]}}"#).as_bytes()
            )
            .is_ok(),
            accepted
        );
    }
    let mut tools: Vec<_> = (0..MAX_TOOLS_PER_MANIFEST)
        .map(|i| tool(&format!("library/tool-{i}@v1")))
        .collect();
    assert_eq!(
        parse_tools(tools.clone()).unwrap().inventory().len(),
        MAX_TOOLS_PER_MANIFEST
    );
    tools.push(tool("library/extra@v1"));
    assert!(
        matches!(parse_tools(tools), Err(ManifestError::InvalidDeclaration { field, .. }) if field == "tools")
    );
    let mut declaration = tool("library/list@v1");
    for (key, max) in [
        ("timeout_ms", MAX_TIMEOUT_MS),
        ("max_input_bytes", MAX_INPUT_BYTES),
        ("max_output_bytes", MAX_OUTPUT_BYTES),
    ] {
        for value in [0, max + 1] {
            let mut invalid = declaration.clone();
            invalid["limits"][key] = json!(value);
            assert_invalid_field(invalid, &format!("tools[0].limits.{key}"));
        }
        declaration["limits"][key] = json!(max);
    }
    assert!(parse_tools(vec![declaration]).is_ok());
}

#[test]
fn description_is_bounded_nonblank_text() {
    let mut declaration = tool("library/list@v1");
    for description in [
        String::new(),
        "  ".to_owned(),
        "Label\0".to_owned(),
        "é".repeat(513),
    ] {
        declaration["description"] = json!(description);
        assert_invalid_field(declaration.clone(), "tools[0].description");
    }
    declaration["description"] = json!("é".repeat(512));
    assert!(parse_tools(vec![declaration]).is_ok());
}

#[test]
fn optional_output_and_strict_payload_values() {
    let mut declaration = tool("library/list@v1");
    declaration.as_object_mut().unwrap().remove("output_schema");
    declaration["input_schema"] = json!({"type":"object", "additionalProperties":false,
        "required":["values"], "properties":{"values":{"type":"array", "items":{"type":"integer"}}}});
    let manifest = parse_tools(vec![declaration.clone()]).unwrap();
    let tool = &manifest.inventory()[0];
    assert!(tool.output_schema.is_none());
    assert!(serde_json::to_value(&manifest).unwrap()["tools"][0]
        .get("output_schema")
        .is_none());
    assert!(tool.input_schema.accepts(&json!({"values":[1,2]})));
    for invalid in [
        json!({}),
        json!({"values":[1.0]}),
        json!({"values":["1"]}),
        json!({"values":[],"extra":true}),
        json!({"values":null}),
    ] {
        assert!(!tool.input_schema.accepts(&invalid));
    }
    declaration["output_schema"] = Value::Null;
    assert!(parse_tools(vec![declaration]).is_err());
}

#[test]
fn rejects_unknown_duplicate_and_incomplete_declarations() {
    let declaration = tool("library/list@v1");
    for key in ["id", "entrypoint", "description", "input_schema", "limits"] {
        let mut incomplete = declaration.clone();
        incomplete.as_object_mut().unwrap().remove(key);
        assert!(
            parse_tools(vec![incomplete]).is_err(),
            "accepted missing {key}"
        );
    }
    for key in ["runtime", "command", "permissions", "args", "scope"] {
        let mut unknown = declaration.clone();
        unknown[key] = json!([]);
        assert!(parse_tools(vec![unknown]).is_err(), "accepted {key}");
    }
    let valid = serde_json::to_string(&declaration).unwrap();
    for corrupt in [
        valid.replace(r#""entrypoint":"examples/library-card.fixture""#, r#""entrypoint":"examples/library-card.fixture","entrypoint":"other.fixture""#),
        valid.replace(r#""input_schema":{"type":"object","additionalProperties":false}"#, r#""input_schema":{"type":"object","additionalProperties":false,"properties":{"label":{"type":"string"},"label":{"type":"number"}}}"#),
        valid.replace(r#""limits":{"timeout_ms":100,"max_input_bytes":256,"max_output_bytes":512}"#, r#""limits":[100,256,512]"#),
    ] {
        assert_ne!(corrupt, valid);
        let raw = format!(r#"{{"schema_version":1,"tools":[{corrupt}]}}"#);
        assert!(SkillToolManifest::parse(raw.as_bytes()).is_err(), "accepted {raw}");
    }
    for raw in [
        r#"[1,[]]"#,
        r#"{"schema_version":1,"tools":[["library/list@v1","List titles.","notes.fixture",{"type":"object","additionalProperties":false},{"type":"object","additionalProperties":false},{"timeout_ms":100,"max_input_bytes":256,"max_output_bytes":512}]]}"#,
        r#"{"schema_version":1,"schema_version":1,"tools":[]}"#,
        r#"{"schema_version":1,"tools":[],"extra":false}"#,
        r#"{"schema_version":1,"tools":[]} {"schema_version":1,"tools":[]}"#,
    ] {
        assert!(
            SkillToolManifest::parse(raw.as_bytes()).is_err(),
            "accepted {raw}"
        );
    }
}
