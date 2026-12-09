use std::fs;
use std::io::Write;
use std::path::Path;

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyper::StatusCode;
use serde_json::Value;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;

// moved to crate::browser_settings
#[doc(hidden)]
pub use crate::browser_settings::{
    current, init_from_disk, load_from_disk, refresh_from_disk, settings_path,
    BrowserCaptureSettings, BrowserLaunchSettings, BrowserLifecycleSettings, BrowserSettings,
    BrowserTimingSettings, BrowserViewportGroup, BrowserViewportSettings, BROWSER_SETTINGS_FILE,
};
#[doc(hidden)]
#[allow(unused_imports)]
pub use crate::browser_settings::{load_projection, BrowserSettingsProjection};
use crate::browser_settings::{observe_protected_launch, publish, ProtectedLaunch, DISK_STATE};

fn bad_request(message: impl Into<String>) -> ScratchError {
    ScratchError::new(StatusCode::BAD_REQUEST, message.into())
}

fn server_error(message: impl Into<String>) -> ScratchError {
    ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, message.into())
}

async fn lock_browser_settings(config_dir: &Path) -> Result<fs::File, ScratchError> {
    let config_dir = config_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        fs::create_dir_all(&config_dir)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(config_dir.join(".browser.yaml.lock"))?;
        file.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => std::io::Error::from(std::io::ErrorKind::WouldBlock),
            fs::TryLockError::Error(error) => error,
        })?;
        Ok::<_, std::io::Error>(file)
    })
    .await
    .map_err(|_| server_error("Browser settings lock task failed."))?
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::WouldBlock => ScratchError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Another save is in progress. Try again.".into(),
        ),
        _ => server_error("Cannot lock saved browser settings."),
    })
}

fn authorize(app: &AppState, headers: &HeaderMap) -> Result<(), ScratchError> {
    crate::daemon_auth::authorize(app, headers).map_err(|_| {
        ScratchError::new(
            StatusCode::UNAUTHORIZED,
            "Browser settings authorization required".into(),
        )
    })
}

async fn saved_settings(config_dir: &Path) -> Result<BrowserSettings, ScratchError> {
    match tokio::fs::read_to_string(settings_path(config_dir)).await {
        Ok(raw) => serde_yaml::from_str::<BrowserSettings>(&raw)
            .ok()
            .filter(|settings| settings.validate().is_ok())
            .ok_or_else(|| {
                bad_request("Saved browser.yaml is invalid; correct it before editing.")
            }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(BrowserSettings::default())
        }
        Err(_) => Err(server_error("Cannot read saved browser settings.")),
    }
}

pub async fn handle_v1_browser_settings_reveal_launch(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ScratchError> {
    authorize(&app, &headers)?;
    let config_dir = &app.gcx.config_dir;
    let mut state = DISK_STATE.lock().await;
    let settings = saved_settings(config_dir).await?;
    let revision = observe_protected_launch(&mut state, config_dir, &settings.launch);
    let launch = ProtectedLaunch::from(&settings.launch);
    Ok((
        [(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        )],
        Json(serde_json::json!({ "revision": revision, "launch": launch })),
    )
        .into_response())
}

fn merge_patch(current: &mut Value, patch: Value) {
    match (current, patch) {
        (Value::Object(current), Value::Object(patch)) => {
            for (key, value) in patch {
                merge_patch(current.entry(key).or_insert(Value::Null), value);
            }
        }
        (current, patch) => *current = patch,
    }
}

fn patch_settings(
    settings: &BrowserSettings,
    current_revision: Uuid,
    mut patch: Value,
) -> Result<BrowserSettings, ScratchError> {
    let invalid = || {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid browser settings payload.".into(),
        )
    };
    let fields = patch.as_object_mut().ok_or_else(invalid)?;
    let revision = fields.remove("protected_launch_revision");
    if fields
        .get("history_enabled")
        .is_some_and(|enabled| !enabled.is_boolean())
        || fields
            .iter()
            .any(|(key, section)| key != "history_enabled" && !section.is_object())
        || fields
            .get("viewport")
            .and_then(Value::as_object)
            .is_some_and(|devices| devices.values().any(|device| !device.is_object()))
    {
        return Err(invalid());
    }
    if fields
        .get("launch")
        .and_then(Value::as_object)
        .is_some_and(|launch| {
            ["extra_args", "proxy_server", "proxy_bypass"]
                .into_iter()
                .any(|key| launch.contains_key(key))
        })
    {
        let expected = current_revision.to_string();
        if revision.as_ref().and_then(Value::as_str) != Some(expected.as_str()) {
            return Err(ScratchError::new(
                StatusCode::CONFLICT,
                "Private launch settings changed or were not revealed. Reveal them again before saving.".into(),
            ));
        }
    }
    let mut updated = serde_json::to_value(settings)
        .map_err(|_| server_error("Cannot serialize browser settings."))?;
    merge_patch(&mut updated, patch);
    serde_json::from_value(updated).map_err(|_| invalid())
}

pub async fn handle_v1_browser_settings_post(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: hyper::body::Bytes,
) -> Result<StatusCode, ScratchError> {
    authorize(&app, &headers)?;
    let patch = serde_json::from_slice::<Value>(&body).map_err(|_| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid browser settings payload.".into(),
        )
    })?;
    let config_dir = &app.gcx.config_dir;
    let mut state = DISK_STATE.lock().await;
    let lock = lock_browser_settings(config_dir).await?;
    let settings = saved_settings(config_dir).await?;
    let revision = observe_protected_launch(&mut state, config_dir, &settings.launch);
    let updated = patch_settings(&settings, revision, patch)?;
    write_browser_settings(config_dir, &updated, lock).await?;
    observe_protected_launch(&mut state, config_dir, &updated.launch);
    crate::event_bus_core::metadata::changed(&app.gcx);
    Ok(StatusCode::NO_CONTENT)
}

/// Validates, writes and publishes browser settings for the next browser launch.
pub async fn save_browser_settings(
    config_dir: &Path,
    settings: &BrowserSettings,
) -> Result<(), ScratchError> {
    let mut state = DISK_STATE.lock().await;
    let lock = lock_browser_settings(config_dir).await?;
    write_browser_settings(config_dir, settings, lock).await?;
    observe_protected_launch(&mut state, config_dir, &settings.launch);
    Ok(())
}

async fn write_browser_settings(
    config_dir: &Path,
    settings: &BrowserSettings,
    lock: fs::File,
) -> Result<(), ScratchError> {
    settings.validate().map_err(bad_request)?;
    let config_dir = config_dir.to_path_buf();
    let yaml = serde_yaml::to_string(settings)
        .map_err(|_| server_error("Cannot serialize browser settings."))?;
    tokio::task::spawn_blocking(move || {
        let _lock = lock;
        let mut temp = tempfile::NamedTempFile::new_in(&config_dir)?;
        temp.write_all(yaml.as_bytes())?;
        temp.flush()?;
        temp.persist(settings_path(&config_dir))?;
        Ok::<_, std::io::Error>(())
    })
    .await
    .map_err(|_| server_error("Browser settings write task failed."))?
    .map_err(|_| server_error("Cannot write browser settings."))?;
    publish(settings.clone());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::browser_settings::project_redacted;
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::post;
    use axum::Router;
    use serde_json::json;
    use tower::ServiceExt;

    #[tokio::test]
    async fn settings_file_lock_prevents_overlapping_worker_writes() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path();
        let guard = lock_browser_settings(config_dir).await.unwrap();
        assert_eq!(
            lock_browser_settings(config_dir)
                .await
                .unwrap_err()
                .status_code,
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(guard);
        assert!(lock_browser_settings(config_dir).await.is_ok());
    }

    #[tokio::test]
    async fn explicit_launch_read_and_save_scope_private_settings() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            config_dir.clone(),
        )
        .await;
        Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_auth_token = Some("browser-token".into());
        let app = AppState::from_gcx(gcx).await;
        let router = Router::new()
            .route("/settings", post(handle_v1_browser_settings_post))
            .route("/reveal", post(handle_v1_browser_settings_reveal_launch))
            .with_state(app);
        let send = |path: &str, origin: Option<&str>, token: Option<&str>, payload: Value| {
            let mut request = Request::post(path).header(header::HOST, "127.0.0.1:8001");
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            router
                .clone()
                .oneshot(request.body(Body::from(payload.to_string())).unwrap())
        };
        let origin = Some("http://127.0.0.1:8001");
        let token = Some("browser-token");
        let mut settings = BrowserSettings::default();
        settings.launch.extra_args = vec!["--lang=en".into()];
        settings.launch.proxy_server = "http://test:fixture@proxy.test:80".into();
        settings.launch.proxy_bypass = "example.test".into();
        tokio::fs::write(
            settings_path(&config_dir),
            serde_yaml::to_string(&settings).unwrap(),
        )
        .await
        .unwrap();

        for path in ["/reveal", "/settings"] {
            for (origin, token, status) in [
                (origin, None, StatusCode::UNAUTHORIZED),
                (origin, Some("wrong"), StatusCode::UNAUTHORIZED),
            ] {
                let response = send(path, origin, token, json!({})).await.unwrap();
                assert_eq!(response.status(), status);
                let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
                assert!(!String::from_utf8_lossy(&body).contains("fixture@"));
            }
        }

        let initial = load_projection(&config_dir).await;
        let redacted = serde_json::to_value(&initial).unwrap();
        assert_eq!(redacted["launch"]["extra_args"], json!([]));
        assert_eq!(redacted["launch"]["proxy_server"], "");
        assert_eq!(redacted["launch"]["proxy_bypass"], "");
        assert!(!redacted.to_string().contains("fixture@"));

        let response = send("/reveal", origin, token, json!({})).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let revealed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(revealed["revision"], redacted["protected_launch_revision"]);
        assert_eq!(
            revealed["launch"],
            json!(ProtectedLaunch::from(&settings.launch))
        );
        assert_eq!(revealed.as_object().unwrap().len(), 2);

        let response = send(
            "/settings",
            origin,
            token,
            json!({"lifecycle":{"idle_timeout_secs":900}}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(hyper::body::to_bytes(response.into_body())
            .await
            .unwrap()
            .is_empty());
        let public_edit = load_projection(&config_dir).await;
        assert_eq!(
            public_edit.protected_launch_revision,
            initial.protected_launch_revision
        );
        settings.lifecycle.idle_timeout_secs = 900;
        assert_eq!(saved_settings(&config_dir).await.unwrap(), settings);

        let response = send(
            "/settings",
            origin,
            token,
            json!({"launch":{"proxy_bypass":""}}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(saved_settings(&config_dir).await.unwrap(), settings);

        let patch = json!({"launch":{"proxy_bypass":""}, "protected_launch_revision": revealed["revision"]});
        let response = send("/settings", origin, token, patch.clone())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        settings.launch.proxy_bypass.clear();
        assert_eq!(saved_settings(&config_dir).await.unwrap(), settings);
        let private_edit = load_projection(&config_dir).await;
        assert_ne!(
            private_edit.protected_launch_revision,
            initial.protected_launch_revision
        );
        let response = send("/settings", origin, token, patch).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);

        settings.launch.extra_args.push("--lang=de".into());
        tokio::fs::write(
            settings_path(&config_dir),
            serde_yaml::to_string(&settings).unwrap(),
        )
        .await
        .unwrap();
        let disk_edit = load_projection(&config_dir).await;
        assert_ne!(
            disk_edit.protected_launch_revision,
            private_edit.protected_launch_revision
        );
        assert!(disk_edit.settings.launch.extra_args.is_empty());
    }

    #[test]
    fn history_switch_round_trips_through_a_patch_and_the_projection() {
        let settings = BrowserSettings::default();
        let revision = Uuid::new_v4();
        let off = patch_settings(&settings, revision, json!({"history_enabled": false})).unwrap();
        assert!(!off.history_enabled);
        assert_eq!(
            BrowserSettings {
                history_enabled: true,
                ..off.clone()
            },
            settings,
            "the switch changes nothing else"
        );
        let projected = serde_json::to_value(project_redacted(off.clone(), revision)).unwrap();
        assert_eq!(projected["history_enabled"], false);
        let on = patch_settings(&off, revision, json!({"history_enabled": true})).unwrap();
        assert!(on.history_enabled);
        for invalid in [
            json!({"history_enabled": "no"}),
            json!({"history_enabled": null}),
            json!({"lifecycle": 900}),
        ] {
            assert_eq!(
                patch_settings(&settings, revision, invalid)
                    .unwrap_err()
                    .status_code,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }

}
