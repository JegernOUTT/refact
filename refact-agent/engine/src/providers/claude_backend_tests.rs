use super::*;

fn operator_peer() -> Option<ConnectInfo<SocketAddr>> {
    Some(ConnectInfo("127.0.0.1:12345".parse().unwrap()))
}

async fn json_body(response: Response<Body>) -> Value {
    serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap()).unwrap()
}

async fn save_fixture(gcx: &Arc<GlobalContext>, name: &str, settings: Value) {
    tokio::fs::create_dir_all(gcx.config_dir.join("providers.d"))
        .await
        .unwrap();
    tokio::fs::write(
        provider_file_path(&gcx.config_dir, name),
        serde_yaml::to_string(&settings).unwrap(),
    )
    .await
    .unwrap();
    reload_provider_from_disk(gcx.clone(), name, &gcx.config_dir)
        .await
        .unwrap();
}

#[tokio::test]
async fn native_backends_reject_oauth_codes_and_do_not_fetch_subscription_usage() {
    for backend in ["anthropic", "bedrock", "vertex", "foundry", "custom"] {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        save_fixture(&gcx, "work-claude", json!({
            "base_provider": "claude_code", "backend": backend,
            "auth_type": "none", "base_url": "https://example.invalid",
            "api_key": "fixture-native-key",
            "oauth_tokens": {"access_token": "fixture-stale-oauth", "refresh_token": "fixture-refresh"}
        })).await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let path = || {
            Path(ProviderPathParams {
                name: "work-claude".into(),
            })
        };
        if matches!(backend, "anthropic" | "custom") {
            assert!(handle_v1_provider_oauth_start(
                State(app.clone()),
                path(),
                operator_peer(),
                HeaderMap::new(),
                hyper::body::Bytes::new()
            )
            .await
            .is_err());
        }
        assert!(handle_v1_provider_oauth_exchange(
            State(app.clone()),
            path(),
            operator_peer(),
            HeaderMap::new(),
            hyper::body::Bytes::from(r#"{"session_id":"unused","code":"unused"}"#)
        )
        .await
        .is_err());
        let logout = handle_v1_provider_oauth_logout(
            State(app.clone()),
            path(),
            operator_peer(),
            HeaderMap::new(),
            hyper::body::Bytes::new(),
        )
        .await;
        assert_eq!(
            logout.is_ok(),
            matches!(backend, "bedrock" | "vertex" | "foundry")
        );
        let status = json_body(
            handle_v1_provider_get(State(app.clone()), path())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status["settings"]["oauth_connected"], false);
        let usage = json_body(
            handle_v1_provider_usage(
                State(app.clone()),
                path(),
                Query(super::super::litellm_http::UsageQuery::default()),
            )
            .await
            .unwrap(),
        )
        .await;
        assert!(usage["error"].as_str().unwrap().contains("unsupported"));
        let resets = json_body(
            handle_v1_provider_usage_resets(State(app.clone()), path())
                .await
                .unwrap(),
        )
        .await;
        assert!(resets["error"].as_str().unwrap().contains("unsupported"));
        assert!(handle_v1_provider_usage_redeem(
            State(app.clone()),
            path(),
            hyper::body::Bytes::new()
        )
        .await
        .is_err());
        let mut cached_subscription =
            ProviderQuotaSnapshot::unavailable("work-claude", "claude_code");
        cached_subscription.available = true;
        cached_subscription.source = ProviderQuotaSource::ClaudeCode;
        seed_provider_quota(&gcx, cached_subscription).await;
        let quota = provider_quota_cached(gcx.clone(), "work-claude", "claude_code", false).await;
        assert!(!quota.available);
        assert_eq!(quota.source, ProviderQuotaSource::Unavailable);
        let before = tokio::fs::read(provider_file_path(&gcx.config_dir, "work-claude"))
            .await
            .unwrap();
        let error = save_provider_oauth_tokens(
            &gcx,
            &gcx.config_dir,
            "work-claude",
            "claude_code",
            &serde_yaml::to_value(json!({"access_token":"late-callback"})).unwrap(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status_code, StatusCode::CONFLICT);
        assert_eq!(
            before,
            tokio::fs::read(provider_file_path(&gcx.config_dir, "work-claude"))
                .await
                .unwrap()
        );
    }
}

#[tokio::test]
async fn partial_native_save_preserves_secrets_identity_and_rejects_invalid_transaction() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let secrets = [
        "api_key",
        "auth_token",
        "aws_access_key_id",
        "aws_secret_access_key",
        "aws_session_token",
        "foundry_api_key",
        "foundry_auth_token",
    ];
    let mut fixture = json!({"base_provider":"claude_code", "display_name":"My private chain", "backend":"bedrock", "aws_region":"us-east-1", "enabled_models":["custom-model"], "unknown_hidden_field":"keep"});
    for key in secrets {
        fixture[key] = json!(format!("fixture-{key}"));
    }
    save_fixture(&gcx, "work-claude", fixture).await;
    let app = AppState::from_gcx(gcx.clone()).await;
    let path = || {
        Path(ProviderPathParams {
            name: "work-claude".into(),
        })
    };
    let incoming = json!({"backend":"custom", "auth_type":"none", "base_url":"https://example.invalid", "api_key":"***", "auth_token":"", "aws_secret_access_key":"***"});
    handle_v1_provider_update(
        State(app.clone()),
        path(),
        hyper::body::Bytes::from(serde_json::to_vec(&incoming).unwrap()),
    )
    .await
    .unwrap();
    let file = provider_file_path(&gcx.config_dir, "work-claude");
    let before = tokio::fs::read(&file).await.unwrap();
    let saved: serde_yaml::Value = serde_yaml::from_slice(&before).unwrap();
    assert_eq!(saved["backend"].as_str(), Some("custom"));
    assert_eq!(saved["auth_token"].as_str(), Some(""));
    for key in [
        "api_key",
        "aws_access_key_id",
        "aws_secret_access_key",
        "aws_session_token",
        "foundry_api_key",
        "foundry_auth_token",
    ] {
        assert_eq!(saved[key].as_str(), Some(format!("fixture-{key}").as_str()));
    }
    assert_eq!(saved["unknown_hidden_field"].as_str(), Some("keep"));
    assert_eq!(saved["display_name"].as_str(), Some("My private chain"));
    let public = json_body(
        handle_v1_provider_get(State(app.clone()), path())
            .await
            .unwrap(),
    )
    .await
    .to_string();
    for key in secrets {
        assert!(!public.contains(&format!("fixture-{key}")));
    }
    for invalid in [
        json!({"backend":"fixture-secret-invalid"}),
        json!({"auth_type":"fixture-secret-invalid"}),
        json!({"extra_headers":{"X-Refact-Internal-Claude-Transport":"injection"}}),
    ] {
        let error = handle_v1_provider_update(
            State(app.clone()),
            path(),
            hyper::body::Bytes::from(serde_json::to_vec(&invalid).unwrap()),
        )
        .await
        .unwrap_err();
        assert!(!error.message.contains("fixture-secret-invalid"));
        assert_eq!(before, tokio::fs::read(&file).await.unwrap());
    }
}

#[tokio::test]
async fn legacy_anthropic_alias_keeps_identity_and_models_without_oauth() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    save_fixture(&gcx, "anthropic-work", json!({"base_provider":"anthropic", "display_name":"Legacy work", "api_key":"fixture-key", "enabled_models":["claude-sonnet-4-6"]})).await;
    let app = AppState::from_gcx(gcx.clone()).await;
    let path = || {
        Path(ProviderPathParams {
            name: "anthropic-work".into(),
        })
    };
    let detail = json_body(
        handle_v1_provider_get(State(app.clone()), path())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(detail["name"], "anthropic-work");
    assert_eq!(detail["base_provider"], "anthropic");
    assert_eq!(detail["display_name"], "Legacy work");
    assert!(handle_v1_provider_oauth_logout(
        State(app.clone()),
        path(),
        operator_peer(),
        HeaderMap::new(),
        hyper::body::Bytes::new()
    )
    .await
    .is_err());
    assert!(handle_v1_provider_models(State(app), path()).await.is_ok());
}

#[tokio::test]
async fn console_persistence_is_mode_bound_and_logout_preserves_subscription() {
    use crate::providers::claude_code_oauth::{OAuthMode, OAuthTokens};
    let gcx = crate::global_context::tests::make_test_gcx().await;
    save_fixture(&gcx, "console-work", json!({"base_provider":"claude_code", "backend":"anthropic", "auth_type":"oauth", "display_name":"Console work", "unknown_setting":"keep", "oauth_tokens":{"access_token":"subscription-secret"}})).await;
    let tokens = OAuthTokens {
        access_token: "console-secret".into(),
        refresh_token: "console-refresh".into(),
        expires_at: i64::MAX,
        oauth_mode: Some(OAuthMode::Console),
        ..Default::default()
    };
    save_provider_oauth_tokens(
        &gcx,
        &gcx.config_dir,
        "console-work",
        "claude_code",
        &serde_yaml::to_value(&tokens).unwrap(),
    )
    .await
    .unwrap();
    let file = provider_file_path(&gcx.config_dir, "console-work");
    let saved: serde_yaml::Value =
        serde_yaml::from_slice(&tokio::fs::read(&file).await.unwrap()).unwrap();
    assert_eq!(
        saved["console_oauth_tokens"]["access_token"].as_str(),
        Some("console-secret")
    );
    assert_eq!(
        saved["oauth_tokens"]["access_token"].as_str(),
        Some("subscription-secret")
    );
    assert_eq!(saved["unknown_setting"].as_str(), Some("keep"));
    let max = OAuthTokens {
        oauth_mode: Some(OAuthMode::Max),
        ..tokens.clone()
    };
    assert_eq!(
        save_provider_oauth_tokens(
            &gcx,
            &gcx.config_dir,
            "console-work",
            "claude_code",
            &serde_yaml::to_value(max).unwrap()
        )
        .await
        .unwrap_err()
        .status_code,
        StatusCode::CONFLICT
    );
    let app = AppState::from_gcx(gcx.clone()).await;
    let path = || {
        Path(ProviderPathParams {
            name: "console-work".into(),
        })
    };
    let usage = json_body(
        handle_v1_provider_usage(
            State(app.clone()),
            path(),
            Query(super::super::litellm_http::UsageQuery::default()),
        )
        .await
        .unwrap(),
    )
    .await;
    assert!(usage["error"].as_str().unwrap().contains("unsupported"));
    handle_v1_provider_oauth_logout(
        State(app),
        path(),
        operator_peer(),
        HeaderMap::new(),
        hyper::body::Bytes::new(),
    )
    .await
    .unwrap();
    let saved: serde_yaml::Value =
        serde_yaml::from_slice(&tokio::fs::read(&file).await.unwrap()).unwrap();
    assert_eq!(
        saved["oauth_tokens"]["access_token"].as_str(),
        Some("subscription-secret")
    );
    assert_eq!(
        saved["console_oauth_tokens"]["access_token"].as_str(),
        Some("")
    );
    save_fixture(
        &gcx,
        "console-work",
        json!({"base_provider":"claude_code","backend":"custom","auth_type":"none"}),
    )
    .await;
    assert!(save_provider_oauth_tokens(
        &gcx,
        &gcx.config_dir,
        "console-work",
        "claude_code",
        &serde_yaml::to_value(tokens).unwrap()
    )
    .await
    .is_err());
}

#[tokio::test]
async fn native_cleanup_after_backend_change_never_clears_oauth_tokens() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    save_fixture(&gcx, "work-native", json!({"base_provider":"claude_code", "backend":"custom", "auth_type":"none", "oauth_tokens":{"access_token":"keep"}})).await;
    let app = AppState::from_gcx(gcx.clone()).await;
    handle_v1_provider_oauth_logout(
        State(app.clone()),
        Path(ProviderPathParams {
            name: "work-native".into(),
        }),
        operator_peer(),
        HeaderMap::new(),
        hyper::body::Bytes::from(r#"{"session_id":"already-cancelled"}"#),
    )
    .await
    .unwrap();
    let saved: serde_yaml::Value = serde_yaml::from_slice(
        &tokio::fs::read(provider_file_path(&gcx.config_dir, "work-native"))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(saved["oauth_tokens"]["access_token"].as_str(), Some("keep"));
    let error = handle_v1_provider_oauth_exchange(
        State(app),
        Path(ProviderPathParams {
            name: "work-native".into(),
        }),
        operator_peer(),
        HeaderMap::new(),
        hyper::body::Bytes::from(r#"{"session_id":"unknown","code":""}"#),
    )
    .await
    .unwrap_err();
    assert_eq!(error.status_code, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn http_backend_switch_normalizes_authentication_defaults() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    save_fixture(&gcx, "switch-work", json!({"base_provider":"claude_code", "backend":"custom", "auth_type":"none", "base_url":"https://custom.invalid"})).await;
    let app = AppState::from_gcx(gcx.clone()).await;
    handle_v1_provider_update(
        State(app.clone()),
        Path(ProviderPathParams {
            name: "switch-work".into(),
        }),
        hyper::body::Bytes::from(r#"{"backend":"anthropic"}"#),
    )
    .await
    .unwrap();
    {
        let registry = gcx.providers.read().await;
        let claude = registry
            .get("switch-work")
            .unwrap()
            .as_any()
            .downcast_ref::<ClaudeCodeProvider>()
            .unwrap();
        assert_eq!(
            claude.resolved_transport().auth_type,
            refact_core::claude_backend::ClaudeAuthType::ApiKey
        );
    }
    let file = provider_file_path(&gcx.config_dir, "switch-work");
    for patch in [r#"{"auth_type":"oauth"}"#, r#"{"backend":"custom"}"#] {
        handle_v1_provider_update(
            State(app.clone()),
            Path(ProviderPathParams {
                name: "switch-work".into(),
            }),
            hyper::body::Bytes::from(patch),
        )
        .await
        .unwrap();
        let saved: serde_yaml::Value =
            serde_yaml::from_slice(&tokio::fs::read(&file).await.unwrap()).unwrap();
        if patch.contains("auth_type") {
            assert!(saved.get("base_url").is_none_or(serde_yaml::Value::is_null));
            assert_eq!(saved["auth_type"].as_str(), Some("oauth"));
            let registry = gcx.providers.read().await;
            assert!(registry
                .get("switch-work")
                .unwrap()
                .as_any()
                .downcast_ref::<ClaudeCodeProvider>()
                .unwrap()
                .is_console_oauth());
        } else {
            assert_eq!(saved["backend"].as_str(), Some("custom"));
            assert_eq!(saved["auth_type"].as_str(), Some("api_key"));
        }
    }
    let before = tokio::fs::read(&file).await.unwrap();
    assert!(handle_v1_provider_update(
        State(app),
        Path(ProviderPathParams {
            name: "switch-work".into(),
        }),
        hyper::body::Bytes::from(r#"{"backend":"custom","auth_type":"oauth"}"#),
    )
    .await
    .is_err());
    assert_eq!(tokio::fs::read(&file).await.unwrap(), before);
}
