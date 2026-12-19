//! Portable app bundles: the resource files of an app as one JSON document. A bundle never
//! carries the app's `.local` data (state, revisions, provenance, the active pointer or an
//! edit journal), user grants, or anything that looks like a credential, and importing one
//! never publishes it or reuses the exporter's app identity.

use super::*;
use serde::de::Error as _;

pub const APP_BUNDLE_FORMAT: &str = "refact.app-bundle";
pub const APP_BUNDLE_VERSION: u32 = 1;
const MAX_BUNDLE_FILES: usize = 2048;
const MAX_BUNDLE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppExport {
    pub format: String,
    pub version: u32,
    /// The revision the bundle was exported from. Informational; imports ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
    #[serde(deserialize_with = "distinct_paths")]
    pub files: BTreeMap<String, ResourceContent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppExportSource {
    Draft,
    Published,
}

/// A JSON object of path to content that refuses repeated paths instead of keeping the last.
fn distinct_paths<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, ResourceContent>, D::Error> {
    struct Files;
    impl<'de> serde::de::Visitor<'de> for Files {
        type Value = BTreeMap<String, ResourceContent>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an object of resource paths to contents")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut files = BTreeMap::new();
            while let Some(path) = map.next_key::<String>()? {
                if files.len() >= MAX_BUNDLE_FILES {
                    return Err(A::Error::custom(format!(
                        "bundle exceeds {MAX_BUNDLE_FILES} files"
                    )));
                }
                if files.contains_key(&path) {
                    return Err(A::Error::custom(format!(
                        "duplicate resource path in bundle: {path:?}"
                    )));
                }
                let content = map.next_value::<ResourceContent>()?;
                files.insert(path, content);
            }
            Ok(files)
        }
    }
    deserializer.deserialize_map(Files)
}

impl AppStore {
    /// The draft or the active published revision as a portable bundle.
    pub async fn export_app(&self, slug: &str, source: AppExportSource) -> AppResult<AppExport> {
        let slug = slug.to_owned();
        self.transaction(move |root| {
            let b = match source {
                AppExportSource::Draft => unique_with_bundle(root, &slug)?.1,
                AppExportSource::Published => published_bundle(root, &slug)?,
            };
            check_portable(&b.files)?;
            Ok(AppExport {
                format: APP_BUNDLE_FORMAT.into(),
                version: APP_BUNDLE_VERSION,
                source_revision: Some(b.revision),
                files: b
                    .files
                    .into_iter()
                    .map(|(path, bytes)| (path, ResourceContent::from_bytes(bytes)))
                    .collect(),
            })
        })
        .await
    }
    /// Install a bundle as a new unpublished app with a fresh app_id.
    pub async fn import_app(&self, slug: &str, bundle: AppExport) -> AppResult<AppRecord> {
        let slug = slug.to_owned();
        self.transaction(move |root| {
            slug_ok(&slug)?;
            let mut files = bundle_files(bundle)?;
            rebind(&mut files, Uuid::new_v4())?;
            install(root, &slug, &files)?;
            record(root, &slug)
        })
        .await
    }
    /// Replace the whole draft of an existing app with a bundle, such as a template, as one
    /// atomic edit batch. The bundle manifest is rebound to the app's own app_id; resources
    /// the bundle lacks are removed. Nothing is published.
    pub async fn import_into(
        &self,
        slug: &str,
        bundle: AppExport,
        expected_revision: &str,
    ) -> AppResult<AppRecord> {
        let (slug, expected_revision) = (slug.to_owned(), expected_revision.to_owned());
        self.transaction(move |root| {
            let mut files = bundle_files(bundle)?;
            edit_draft_in(root, &slug, &expected_revision, move |draft| {
                rebind(&mut files, draft.id)?;
                let mut changes = draft
                    .files
                    .keys()
                    .filter(|path| !files.contains_key(*path))
                    .map(|path| (path.clone(), None))
                    .collect::<Changes>();
                changes.extend(files.into_iter().map(|(path, bytes)| (path, Some(bytes))));
                Ok(changes)
            })
        })
        .await
    }
}

/// Decode and check every resource of a bundle.
fn bundle_files(bundle: AppExport) -> AppResult<BTreeMap<String, Vec<u8>>> {
    if bundle.format != APP_BUNDLE_FORMAT || bundle.version != APP_BUNDLE_VERSION {
        return Err("unsupported app bundle format or version".into());
    }
    if let Some(revision) = &bundle.source_revision {
        revision_ok(revision)?;
    }
    if bundle.files.len() > MAX_BUNDLE_FILES {
        return Err(format!("bundle exceeds {MAX_BUNDLE_FILES} files"));
    }
    let mut files = BTreeMap::new();
    let mut total = 0usize;
    for (path, content) in bundle.files {
        validate_resource_path(&path).map_err(|e| format!("{e}: {path:?}"))?;
        let bytes = content.into_bytes().map_err(|e| format!("{e}: {path:?}"))?;
        total = total.saturating_add(bytes.len());
        if total > MAX_BUNDLE_BYTES {
            return Err("bundle exceeds byte limit".into());
        }
        files.insert(path, bytes);
    }
    check_path_conflicts(&files)?;
    check_portable(&files)?;
    Ok(files)
}

/// Point the bundle manifest at `app_id` and check the result as a complete draft.
fn rebind(files: &mut BTreeMap<String, Vec<u8>>, app_id: Uuid) -> AppResult<()> {
    let mut manifest: AppManifest =
        serde_json::from_slice(files.get(MANIFEST).ok_or("missing app.json")?)
            .map_err(|e| format!("invalid app.json: {e}"))?;
    manifest.app_id = app_id;
    files.insert(
        MANIFEST.into(),
        serde_json::to_vec_pretty(&manifest).map_err(err)?,
    );
    manifest_of(files).map(drop)
}

/// Bundle size limits, and no resource that looks like a credential. Findings name the
/// resource and the kind of credential, never the matched text.
fn check_portable(files: &BTreeMap<String, Vec<u8>>) -> AppResult<()> {
    if files.len() > MAX_BUNDLE_FILES {
        return Err(format!("bundle exceeds {MAX_BUNDLE_FILES} files"));
    }
    if files.values().map(Vec::len).sum::<usize>() > MAX_BUNDLE_BYTES {
        return Err("bundle exceeds byte limit".into());
    }
    let findings = files
        .iter()
        .filter_map(|(path, bytes)| {
            credential_kind(path, bytes).map(|kind| format!("{path:?} ({kind})"))
        })
        .collect::<Vec<_>>();
    if findings.is_empty() {
        return Ok(());
    }
    let more = findings.len().saturating_sub(8);
    let mut message = format!(
        "credential-like content refused: {}",
        findings[..findings.len().min(8)].join(", ")
    );
    if more > 0 {
        message.push_str(&format!(" and {more} more"));
    }
    Err(message)
}

const CREDENTIAL_FILES: &[&str] = &[
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "credentials.json",
    "credentials.yaml",
    "credentials.yml",
    "secrets.json",
    "secrets.yaml",
    "secrets.yml",
    "secrets.toml",
    "service-account.json",
];
const CREDENTIAL_EXTENSIONS: &[&str] =
    &["pem", "key", "p12", "pfx", "jks", "keystore", "kdbx", "ppk"];

fn credential_kind(path: &str, bytes: &[u8]) -> Option<&'static str> {
    let leaf = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    if CREDENTIAL_FILES.contains(&leaf.as_str())
        || leaf
            .rsplit_once('.')
            .is_some_and(|(_, extension)| CREDENTIAL_EXTENSIONS.contains(&extension))
    {
        return Some("credential file");
    }
    credential_content(bytes)
}

fn word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}
fn url_safe(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}
fn upper_or_digit(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit()
}
fn alphanumeric(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
}
fn slack(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-'
}
/// Whether the `len` bytes at `from` exist and all pass `allowed`.
fn span(bytes: &[u8], from: usize, len: usize, allowed: fn(u8) -> bool) -> bool {
    bytes
        .get(from..from + len)
        .is_some_and(|span| span.iter().all(|b| allowed(*b)))
}

/// Well-known secret shapes: private key blocks and provider tokens. Linear in the input:
/// every check looks at a bounded window, and the end of the current token run is shared.
fn credential_content(bytes: &[u8]) -> Option<&'static str> {
    // First index at or after the current position that is not url-safe.
    let mut run_end = 0;
    for at in 0..bytes.len() {
        if run_end <= at {
            run_end = at + bytes[at..].iter().take_while(|b| url_safe(**b)).count();
        }
        let rest = &bytes[at..];
        let boundary = at == 0 || !word(bytes[at - 1]);
        let found = match rest[0] {
            b'-' if rest.starts_with(b"-----BEGIN ") => {
                let label = &rest[11..rest.len().min(11 + 64)];
                let label = &label[..label
                    .iter()
                    .position(|b| *b == b'\n')
                    .unwrap_or(label.len())];
                label
                    .windows(11)
                    .any(|w| w == b"PRIVATE KEY")
                    .then_some("private key")
            }
            _ if !boundary => None,
            b'A' if rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA") => {
                (span(rest, 4, 16, upper_or_digit)
                    && !rest.get(20).copied().is_some_and(alphanumeric))
                .then_some("AWS access key")
            }
            b'A' if rest.starts_with(b"AIza") => {
                span(rest, 4, 35, url_safe).then_some("Google API key")
            }
            b'g' if rest.starts_with(b"github_pat_") => {
                span(rest, 11, 22, word).then_some("GitHub token")
            }
            b'g' if rest.len() > 4
                && rest[1] == b'h'
                && b"pousr".contains(&rest[2])
                && rest[3] == b'_' =>
            {
                span(rest, 4, 36, alphanumeric).then_some("GitHub token")
            }
            b'x' if rest.starts_with(b"xox")
                && rest.len() > 5
                && b"abprs".contains(&rest[3])
                && rest[4] == b'-' =>
            {
                span(rest, 5, 10, slack).then_some("Slack token")
            }
            b's' | b'r' if rest.starts_with(b"sk_live_") || rest.starts_with(b"rk_live_") => {
                span(rest, 8, 16, alphanumeric).then_some("Stripe secret key")
            }
            b's' if rest.starts_with(b"sk-") => {
                let token = &bytes[at + 3..run_end.max(at + 3)];
                let (mut digit, mut upper, mut lower) = (false, false, false);
                for byte in &token[..token.len().min(48)] {
                    digit |= byte.is_ascii_digit();
                    upper |= byte.is_ascii_uppercase();
                    lower |= byte.is_ascii_lowercase();
                }
                (token.len() >= 32 && digit && upper && lower).then_some("API secret key")
            }
            b'e' if rest.starts_with(b"eyJ") => {
                let header = run_end - at;
                (header >= 10
                    && bytes.get(run_end) == Some(&b'.')
                    && bytes[run_end + 1..].starts_with(b"eyJ")
                    && span(bytes, run_end + 4, 7, url_safe))
                .then_some("JSON web token")
            }
            _ => None,
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StateScope;
    use serde_json::json;
    use ResourceContent::{Base64, Text};

    fn write(path: &str, text: &str) -> DraftEdit {
        DraftEdit::Write {
            path: path.into(),
            content: Text(text.into()),
        }
    }
    async fn store() -> (tempfile::TempDir, AppStore) {
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        (project, store)
    }

    #[tokio::test]
    async fn exported_bundle_imports_as_a_new_unpublished_app_without_local_data() {
        let (project, store) = store().await;
        let created = store.create("origin", "Origin").await.unwrap();
        let icon = vec![0x89, b'P', b'N', b'G', 0, 0xff];
        let draft = store
            .edit_draft(
                "origin",
                vec![
                    DraftEdit::Write {
                        path: "assets/icon.png".into(),
                        content: ResourceContent::from_bytes(icon.clone()),
                    },
                    write("README.md", "# Origin"),
                ],
                &created.revision,
            )
            .await
            .unwrap();
        store.publish("origin", &draft.revision).await.unwrap();
        store
            .write_state(
                "origin",
                StateScope::Standalone,
                0,
                json!({"marker": "private-state-marker"}),
            )
            .await
            .unwrap();
        store
            .write_provenance("origin", 0, json!({"marker": "private-provenance-marker"}))
            .await
            .unwrap();

        let export = store
            .export_app("origin", AppExportSource::Draft)
            .await
            .unwrap();
        assert_eq!(
            export.source_revision.as_deref(),
            Some(draft.revision.as_str())
        );
        assert_eq!(
            export.files.keys().collect::<Vec<_>>(),
            draft.files.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            export.files["assets/icon.png"],
            Base64(base64::engine::general_purpose::STANDARD.encode(&icon))
        );
        let wire = serde_json::to_string(&export).unwrap();
        for private in [
            "private-state-marker",
            "private-provenance-marker",
            ".local",
            "active.json",
        ] {
            assert!(!wire.contains(private), "export carries {private}");
        }

        let imported = store
            .import_app("copy", serde_json::from_str(&wire).unwrap())
            .await
            .unwrap();
        assert_ne!(imported.manifest.app_id, created.manifest.app_id);
        assert_eq!(imported.active_revision, None);
        assert_eq!(imported.files, draft.files);
        assert!(!project.path().join(".refact/apps/copy/.local").exists());
        assert_eq!(
            store.read_file("copy", "assets/icon.png").await.unwrap(),
            icon
        );
        let manifest: AppManifest =
            serde_json::from_slice(&store.read_file("copy", "app.json").await.unwrap()).unwrap();
        assert_eq!(manifest.app_id, imported.manifest.app_id);
        assert_eq!(
            store
                .read_state("copy", StateScope::Standalone)
                .await
                .unwrap()
                .revision,
            0
        );
        assert_eq!(store.list().await.unwrap().apps.len(), 2);
        assert_eq!(
            store.import_app("copy", export.clone()).await.unwrap_err(),
            "destination exists"
        );

        store
            .edit_draft(
                "origin",
                vec![write("README.md", "# Later")],
                &draft.revision,
            )
            .await
            .unwrap();
        let published = store
            .export_app("origin", AppExportSource::Published)
            .await
            .unwrap();
        assert_eq!(
            published.source_revision.as_deref(),
            Some(draft.revision.as_str())
        );
        assert_eq!(published.files["README.md"], Text("# Origin".into()));
        assert_eq!(
            store
                .export_app("copy", AppExportSource::Published)
                .await
                .unwrap_err(),
            "app not published"
        );
    }

    #[tokio::test]
    async fn template_import_replaces_an_existing_draft_and_keeps_its_identity() {
        let (_project, store) = store().await;
        let template = store.create("template", "Template").await.unwrap();
        let template = store
            .edit_draft(
                "template",
                vec![
                    write("ui/app.js", "template();"),
                    write("sources/feed.md", "# feed"),
                    DraftEdit::Delete {
                        path: "ui/style.css".into(),
                    },
                ],
                &template.revision,
            )
            .await
            .unwrap();
        let bundle = store
            .export_app("template", AppExportSource::Draft)
            .await
            .unwrap();
        let created = store.create("target", "Target").await.unwrap();
        let target = store
            .edit_draft(
                "target",
                vec![write("assets/own.txt", "mine")],
                &created.revision,
            )
            .await
            .unwrap();
        let published = store.publish("target", &target.revision).await.unwrap();

        let stale = store
            .import_into("target", bundle.clone(), &created.revision)
            .await
            .unwrap_err();
        assert_eq!(stale, "revision conflict");
        assert_eq!(store.get("target").await.unwrap().revision, target.revision);

        let imported = store
            .import_into("target", bundle.clone(), &target.revision)
            .await
            .unwrap();
        assert_eq!(imported.manifest.app_id, created.manifest.app_id);
        assert_eq!(imported.manifest.name, "Template");
        assert_eq!(imported.files, template.files);
        assert_eq!(
            imported.active_revision.as_deref(),
            Some(published.revision.as_str())
        );
        assert_eq!(
            store.read_file("target", "ui/app.js").await.unwrap(),
            b"template();"
        );
        let again = store
            .import_into("target", bundle, &imported.revision)
            .await
            .unwrap();
        assert_eq!(again.revision, imported.revision);
        assert_eq!(
            store.get("template").await.unwrap().revision,
            template.revision
        );
    }

    #[tokio::test]
    async fn credentials_are_refused_in_both_directions() {
        let (_project, store) = store().await;
        let leaky = store.create("leaky", "Leaky").await.unwrap();
        let key = format!("AKIA{}", "Q7".repeat(8));
        store
            .edit_draft(
                "leaky",
                vec![write(
                    "sources/config.json",
                    &format!("{{\"aws\": \"{key}\"}}"),
                )],
                &leaky.revision,
            )
            .await
            .unwrap();
        let error = store
            .export_app("leaky", AppExportSource::Draft)
            .await
            .unwrap_err();
        assert!(
            error.contains("\"sources/config.json\" (AWS access key)"),
            "{error}"
        );
        assert!(!error.contains(&key), "refusal echoes the secret");

        let clean = store.create("clean", "Clean").await.unwrap();
        let bundle = store
            .export_app("clean", AppExportSource::Draft)
            .await
            .unwrap();
        let with = |path: &str, text: String| {
            let mut bundle = bundle.clone();
            bundle.files.insert(path.into(), Text(text));
            bundle
        };
        let cases = [
            (with("assets/server.pem", "plain".into()), "credential file"),
            (
                with(
                    "README.md",
                    "-----BEGIN RSA PRIVATE KEY-----\nMIIB\n-----END RSA PRIVATE KEY-----\n".into(),
                ),
                "private key",
            ),
            (
                with(
                    "ui/config.js",
                    format!("const t = 'ghp_{}';", "a1".repeat(18)),
                ),
                "GitHub token",
            ),
        ];
        for (bundle, kind) in cases {
            let error = store
                .import_app("imported", bundle.clone())
                .await
                .unwrap_err();
            assert!(error.contains(kind), "{error:?} lacks {kind:?}");
            let error = store
                .import_into("clean", bundle, &clean.revision)
                .await
                .unwrap_err();
            assert!(error.contains(kind), "{error:?} lacks {kind:?}");
        }
        assert_eq!(store.get("imported").await.unwrap_err(), "app not found");
        assert_eq!(store.get("clean").await.unwrap().revision, clean.revision);
    }

    #[test]
    fn credential_detector_matches_secret_shapes_only() {
        let secrets = [
            (
                "-----BEGIN OPENSSH PRIVATE KEY-----\nabc".to_owned(),
                "private key",
            ),
            (format!("x = AKIA{}", "A1".repeat(8)), "AWS access key"),
            (format!("key=AIza{}", "a".repeat(35)), "Google API key"),
            (format!("github_pat_{}", "A".repeat(22)), "GitHub token"),
            (format!("gho_{}", "b".repeat(36)), "GitHub token"),
            (format!("xoxb-{}", "1".repeat(12)), "Slack token"),
            (format!("sk_live_{}", "c".repeat(16)), "Stripe secret key"),
            (
                format!("\"sk-proj-{}Ab3\"", "x".repeat(40)),
                "API secret key",
            ),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2ln".to_owned(),
                "JSON web token",
            ),
        ];
        for (text, kind) in secrets {
            assert_eq!(credential_content(text.as_bytes()), Some(kind), "{text}");
        }
        let benign = [
            "-----BEGIN PUBLIC KEY-----\nabc".to_owned(),
            "class=\"task-loading-spinner-container-element-wrapper\"".to_owned(),
            "sk-loading-spinner-container-element-wrapper-x".to_owned(),
            format!("AKIA{}", "Q".repeat(17)),
            "ghp_short".to_owned(),
            "eyJ.not-a-token".to_owned(),
            "eyJ-".repeat(1 << 18),
            String::new(),
        ];
        for text in benign {
            assert_eq!(
                credential_content(text.as_bytes()),
                None,
                "{}",
                &text[..text.len().min(80)]
            );
        }
        assert_eq!(
            credential_kind("assets/ID_RSA", b""),
            Some("credential file")
        );
        assert_eq!(credential_kind("ui/keyboard.js", b"let monkey = 1;"), None);
    }

    #[tokio::test]
    async fn malformed_bundles_are_refused_without_side_effects() {
        let (project, store) = store().await;
        let created = store.create("base", "Base").await.unwrap();
        let bundle = store
            .export_app("base", AppExportSource::Draft)
            .await
            .unwrap();
        let wire = serde_json::to_value(&bundle).unwrap();
        for field in ["state", "grants", "credentials"] {
            let mut value = wire.clone();
            value[field] = json!({});
            assert!(
                serde_json::from_value::<AppExport>(value).is_err(),
                "{field}"
            );
        }
        let duplicate = r#"{"format":"refact.app-bundle","version":1,"files":{"README.md":{"text":"a"},"README.md":{"text":"b"}}}"#;
        let error = serde_json::from_str::<AppExport>(duplicate)
            .unwrap_err()
            .to_string();
        assert!(error.contains("duplicate resource path"), "{error}");

        let with = |path: &str, content: ResourceContent| {
            let mut bundle = bundle.clone();
            bundle.files.insert(path.into(), content);
            bundle
        };
        let without = |path: &str| {
            let mut bundle = bundle.clone();
            bundle.files.remove(path);
            bundle
        };
        let changed = |change: fn(&mut AppExport)| {
            let mut bundle = bundle.clone();
            change(&mut bundle);
            bundle
        };
        let mut many = bundle.clone();
        for i in 0..MAX_BUNDLE_FILES {
            many.files
                .insert(format!("assets/{i}.txt"), Text("x".into()));
        }
        let cases = [
            (
                changed(|b| b.format = "zip".into()),
                "unsupported app bundle",
            ),
            (changed(|b| b.version = 2), "unsupported app bundle"),
            (
                changed(|b| b.source_revision = Some("../x".into())),
                "invalid revision",
            ),
            (
                with("../escape.js", Text("x".into())),
                "unsafe resource path",
            ),
            (with("ui/.env", Text("x".into())), "unsafe resource path"),
            (
                with(".local/state/shared.json", Text("{}".into())),
                "unsafe resource path",
            ),
            (with("assets/a.bin", Base64("!!".into())), "invalid base64"),
            (
                with("ui/index.html/x.js", Text("x".into())),
                "both a file and a directory",
            ),
            (with("app.json", Text("{}".into())), "invalid app.json"),
            (without("app.json"), "missing app.json"),
            (without("ui/index.html"), "missing entrypoint or icon"),
            (many, "bundle exceeds"),
        ];
        for (bundle, expected) in cases {
            let error = store
                .import_app("imported", bundle.clone())
                .await
                .unwrap_err();
            assert!(error.contains(expected), "{error:?} lacks {expected:?}");
            let error = store
                .import_into("base", bundle, &created.revision)
                .await
                .unwrap_err();
            assert!(error.contains(expected), "{error:?} lacks {expected:?}");
        }
        let catalog = project.path().join(".refact/apps");
        assert!(!catalog.join("imported").exists());
        assert!(std::fs::read_dir(&catalog).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".staging-")));
        assert_eq!(store.get("base").await.unwrap().revision, created.revision);
    }
}
