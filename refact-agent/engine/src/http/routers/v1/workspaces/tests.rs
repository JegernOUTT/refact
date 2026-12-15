use super::*;
use serde_json::{json, Value};

fn leaf(id: &str, tabs: &[&str]) -> Value {
    json!({"kind":"leaf", "id":id, "tabIds":tabs, "activeTabId":tabs.first()})
}

fn sample() -> Value {
    json!({
        "tabs":["chat:a", "git:main"], "activeTabId":"chat:a",
        "groups":{"chat:a":{
            "root":{"kind":"split", "id":"n0", "dir":"row", "sizes":[1,2],
                "children":[leaf("n1", &["chat:a", "task:shared", "app:binding"]), leaf("n2", &[])]},
            "focusedLeafId":"n1"
        }}
    })
}

fn validated(json: Value) -> Option<References> {
    serde_json::from_value::<Object<Layout>>(json)
        .ok()?
        .0
        .references()
}

#[test]
fn wire_layout_accepts_empty_and_large_ordered_tab_lists_and_finds_nested_references() {
    assert!(validated(json!({"tabs":[], "activeTabId":null, "groups":{}})).is_some());
    let tabs: Vec<_> = (0..264).map(|i| format!("chat:ch_{i}")).collect();
    let encoded = json!({"tabs":tabs, "activeTabId":tabs[4], "groups":{}});
    let layout = serde_json::from_value::<Object<Layout>>(encoded.clone()).unwrap();
    assert_eq!(layout.0.references().unwrap().chats.len(), 264);
    assert_eq!(serde_json::to_value(layout).unwrap(), encoded);
    let refs = validated(sample()).unwrap();
    assert_eq!(refs.chats.into_iter().collect::<Vec<_>>(), ["a"]);
    assert_eq!(refs.tasks.into_iter().collect::<Vec<_>>(), ["shared"]);
    assert!(refs.apps && !refs.browser);
}

#[test]
fn wire_layout_refuses_untyped_missing_duplicate_and_invalid_fields() {
    for input in [
        r#"[[],null,{}]"#,
        r#"{"tabs":[],"groups":{}}"#,
        r#"{"tabs":[],"activeTabId":null,"groups":[]}"#,
        r#"{"tabs":[],"activeTabId":null,"groups":{},"dock":{}}"#,
        r#"{"tabs":[],"activeTabId":null,"groups":{},"tabs":[]}"#,
        r#"{"tabs":["chat:a"],"activeTabId":"chat:a","groups":{"chat:a":{
            "root":{"kind":"leaf","id":"n0","tabIds":["chat:a"],"activeTabId":"chat:a"},
            "focusedLeafId":"n0"},"chat:a":{
            "root":{"kind":"leaf","id":"n0","tabIds":["chat:a"],"activeTabId":"chat:a"},
            "focusedLeafId":"n0"}}}"#,
    ] {
        assert!(
            serde_json::from_str::<Object<Layout>>(input).is_err(),
            "{input}"
        );
    }
    let fields = [
        ("/activeTabId", json!(null)),
        ("/tabs/1", json!("chat:a")),
        ("/groups/chat:a/focusedLeafId", json!("n0")),
        ("/groups/chat:a/root/id", json!("contains-file-name")),
        ("/groups/chat:a/root/dir", json!("column")),
        ("/groups/chat:a/root/sizes", json!([1.0, 0.0])),
        ("/groups/chat:a/root/sizes", json!([1.0])),
        ("/groups/chat:a/root/children/1/id", json!("n1")),
        ("/groups/chat:a/root/children/1", leaf("n2", &["git:main"])),
        ("/groups/chat:a/root/children/0", leaf("n1", &["chat:b"])),
        (
            "/groups/chat:a/root/children/0/activeTabId",
            json!("chat:elsewhere"),
        ),
        (
            "/groups/chat:a/root/children/0/url",
            json!("https://private.test/"),
        ),
        (
            "/groups/chat:a/root/children/0/tabIds/1",
            json!("chat:draft:local"),
        ),
        (
            "/groups/chat:a/root/children/0/tabIds/1",
            json!("task:constructor"),
        ),
        (
            "/groups/chat:a/root/children/0/tabIds/1",
            json!("file:relative.txt"),
        ),
        (
            "/groups/chat:a/root/children/0/tabIds/1",
            json!("browser:https://private.test/"),
        ),
        (
            "/groups/chat:a/root/children/0/tabIds/1",
            json!("browser:main"),
        ),
        (
            "/groups/chat:a/root/children/0/tabIds/1",
            json!("gitdiff:branch"),
        ),
    ];
    for (pointer, value) in fields {
        let mut changed = sample();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        let container = changed.pointer_mut(parent).unwrap();
        if let Some(object) = container.as_object_mut() {
            object.insert(key.into(), value);
        } else {
            container[key.parse::<usize>().unwrap()] = value;
        }
        assert!(validated(changed).is_none(), "{pointer}");
    }
}

#[test]
fn pane_group_limits_count_leaves_not_top_level_tab_rows() {
    let mut input = sample();
    let root = input.pointer_mut("/groups/chat:a/root").unwrap();
    let mut branches = vec![leaf("n1", &["chat:a"])];
    for i in 2..=6 {
        branches.push(leaf(&format!("n{i}"), &[]));
    }
    root["children"] = json!(branches);
    root["sizes"] = json!([1, 1, 1, 1, 1, 1]);
    assert!(validated(input.clone()).is_some());
    let last = input.pointer_mut("/groups/chat:a/root/children/5").unwrap();
    *last = json!({"kind":"split","id":"n6","dir":"col","sizes":[1,1],"children":[leaf("n7", &[]), leaf("n8", &[])]});
    assert!(validated(input).is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn project_storage_rejects_linked_metadata_directory_catalog_and_lock() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = crate::test_paths::tempdir();
    let root = dir.path().join("project");
    let outside = dir.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    assert!(store::snapshot(&root).unwrap().records.is_empty());
    let meta = root.join(".refact");
    symlink(&outside, &meta).unwrap();
    assert!(store::snapshot(&root).is_err());
    assert!(LockedCatalog::acquire(root.clone()).await.is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    fs::remove_file(&meta).unwrap();
    let target = outside.join("sentinel");
    fs::write(&target, b"unrelated").unwrap();
    for name in ["workspaces.json", "workspaces.json.lock"] {
        for hard in [false, true] {
            let root = dir.path().join(format!("project-{name}-{hard}"));
            let meta = root.join(".refact");
            fs::create_dir_all(&meta).unwrap();
            let entry = meta.join(name);
            if hard {
                fs::hard_link(&target, &entry).unwrap();
            } else {
                symlink(&target, &entry).unwrap();
            }
            if name == "workspaces.json" {
                assert!(store::snapshot(&root).is_err());
            }
            assert!(LockedCatalog::acquire(root).await.is_err());
            assert_eq!(fs::read(&target).unwrap(), b"unrelated");
            fs::remove_file(&entry).unwrap();
        }
    }
}

#[test]
fn catalog_allows_multiple_defaults_only_for_distinct_owners_in_v2() {
    let dir = crate::test_paths::tempdir();
    let meta = dir.path().join(".refact");
    std::fs::create_dir(&meta).unwrap();
    let row = |id: &str, name: &str, creator: &str| {
        json!({
            "workspace":{"id":id, "name":name, "revision":1, "layout":sample()}, "creator":creator
        })
    };
    let alice = row("default", "Default", "alice");
    let bob = row("default", "Default", "bob");
    let team = row("team", "Team", "alice");
    for (version, records, valid) in [
        (1, json!([alice, bob]), false),
        (2, json!([alice, bob]), true),
        (2, json!([alice, alice]), false),
        (2, json!([team, row("team", "Other", "bob")]), false),
        (2, json!([team, row("other", "TEAM", "bob")]), false),
        (3, json!([alice]), false),
    ] {
        let catalog = json!({"version":version, "records":records, "retired":[]});
        std::fs::write(meta.join("workspaces.json"), catalog.to_string()).unwrap();
        assert_eq!(store::snapshot(dir.path()).is_ok(), valid, "{catalog}");
    }
}

#[tokio::test]
async fn corrupt_catalog_is_neither_returned_nor_reinitialized_under_lock() {
    let dir = crate::test_paths::tempdir();
    let meta = dir.path().join(".refact");
    std::fs::create_dir(&meta).unwrap();
    let file = meta.join("workspaces.json");
    let corrupt = b"{\"version\":1,\"records\":[{";
    std::fs::write(&file, corrupt).unwrap();
    assert!(store::snapshot(dir.path()).is_err());
    assert!(LockedCatalog::acquire(dir.path().into()).await.is_err());
    assert_eq!(std::fs::read(&file).unwrap(), corrupt);
}
