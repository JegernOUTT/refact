use std::fs;
use hyper::Server;
use axum::middleware;
use std::net::Ipv4Addr;

use refact_chat_api::versioned_settings::{SettingsIncarnation, SettingsRevision};
use serde_json::json;
use tokio_util::task::AbortOnDropHandle;
use tower::ServiceExt;

use super::*;
use crate::http::{routers::make_refact_http_server, StandaloneConfig};

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

#[tokio::test]
async fn https_is_automatic_unless_disabled_and_managed_workers_ignore_server_yaml() {
    let mut gcx = crate::global_context::tests::make_test_gcx().await;
    let path = gcx.config_dir.join("server.yaml");
    Arc::get_mut(&mut gcx)
        .unwrap()
        .cmdline
        .workspace_folder
        .clear();
    assert_ne!(
        crate::http::standalone_scope(&gcx),
        crate::http::standalone_scope(&gcx)
    );
    let initial = StandaloneConfig::load(&gcx).await.unwrap();
    assert!(initial.https.enabled);
    assert_eq!(initial.https.port, 0);
    fs::write(&path, "https: {enabled: false}").unwrap();
    let mut default = StandaloneConfig::load(&gcx).await.unwrap();
    assert!(default
        .https
        .bind(LOCAL, &gcx.config_dir, None)
        .await
        .unwrap()
        .is_none());
    assert!(!gcx.config_dir.join("tls").exists());
    fs::write(
        &path,
        "mdns: {enabled: true}\nhttps: {enabled: true, port: 8443, certificate: auto}\n",
    )
    .unwrap();
    let mut config = StandaloneConfig::load(&gcx).await.unwrap();
    assert_eq!(config.mdns.enabled, Some(true));
    assert_eq!(config.https.public_port(8001), 8443);
    let lan = IpAddr::from([0, 0, 0, 0]);
    assert_eq!(
        NetworkSettings::new(default.https, lan, Some(true)).ip,
        LOCAL
    );
    assert_eq!(
        config.https.candidates(lan, 8001).origins,
        [format!("https://{}:8443", local_mdns_browser_host())]
    );
    for host in ["127.0.0.2", "::ffff:127.0.0.1", "::ffff:127.0.0.2"] {
        let ip = host.parse().unwrap();
        assert!(default.https.validate_bind(ip).is_ok());
        let error = config
            .https
            .bind(ip, &gcx.config_dir, None)
            .await
            .err()
            .unwrap();
        assert!(error.contains("automatic HTTPS"), "{host}: {error}");
    }
    assert!(!gcx.config_dir.join("tls").exists());
    fs::write(&path, "https: {enabled: true, certificate: wrong}\n").unwrap();
    assert!(StandaloneConfig::load(&gcx).await.is_err());
    Arc::get_mut(&mut gcx).unwrap().cmdline.daemon_endpoint = "http://127.0.0.1:8488".into();
    assert!(!StandaloneConfig::load(&gcx).await.unwrap().https.enabled);
}

#[test]
fn mdns_labels_retain_qualified_hostnames_for_http_and_tls() {
    use crate::http::sanitize_mdns_label;
    assert_eq!(sanitize_mdns_label("Dev.Example."), "dev-example");
    assert_eq!(sanitize_mdns_label("--Dev_01--"), "dev-01");
    assert_eq!(sanitize_mdns_label(&"a".repeat(64)), "a".repeat(63));
}

#[test]
fn standalone_mdns_keeps_concurrent_engines_distinct() {
    let record = |port| {
        let https = HttpsConfig {
            port,
            ..Default::default()
        };
        crate::http::mdns_service_info(https, 19001, "fixture".into()).unwrap()
    };
    let first = record(8001);
    let second = record(8004);
    assert_eq!(first.get_hostname(), second.get_hostname());
    assert_ne!(first.get_fullname(), second.get_fullname());
    assert_eq!((first.get_port(), second.get_port()), (8001, 8004));
}

#[test]
fn standalone_mdns_reports_the_browser_transport_and_port() {
    for (enabled, expected_port, scheme, auth) in [
        (false, 8001, "http", None),
        (true, 8443, "https", Some("required")),
    ] {
        let config = HttpsConfig {
            enabled,
            port: 8443,
            ..Default::default()
        };
        let record = crate::http::mdns_service_info(config, 8001, "fixture".into()).unwrap();
        assert_eq!(record.get_port(), expected_port);
        assert_eq!(record.get_hostname(), crate::http::local_mdns_host_name());
        assert_eq!(record.get_property_val_str("scheme"), Some(scheme));
        assert_eq!(record.get_property_val_str("auth"), auth);
        assert_eq!(record.get_property_val_str("id"), Some("fixture"));
    }
}

#[test]
fn ca_survives_renames_and_damaged_storage_never_rotates_trust_silently() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("tls");
    let certificate::Material {
        ca: first,
        password,
        ..
    } = certificate::load(&dir, "first.local", true).unwrap();
    let certificate::Material {
        ca: second,
        password: again,
        ..
    } = certificate::load(&dir, "renamed.local", true).unwrap();
    assert_eq!(first, second);
    assert!(password.is_some() && password == again);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        for name in ["ca.key", "owner-password"] {
            assert_eq!(dir.join(name).metadata().unwrap().mode() & 0o777, 0o600);
        }
    }
    let key = dir.join("ca.key");
    fs::write(&key, rcgen::KeyPair::generate().unwrap().serialized_der()).unwrap();
    assert!(certificate::load(&dir, "first.local", true).is_err());
    fs::remove_file(&key).unwrap();
    assert!(certificate::load(&dir, "first.local", true).is_err());
    assert!(!key.exists());
    assert_eq!(fs::read(dir.join("ca.der")).unwrap(), first);
}

#[tokio::test]
async fn renewal_keeps_ca_and_listener_and_fails_closed_on_changed_trust() {
    let temp = tempfile::tempdir().unwrap();
    let mut listener = Listener::internal(0, temp.path()).await.unwrap();
    let addr = listener.local_addr();
    let now = crate::host::clock::now_ms();
    let ca = listener.credentials.ca.clone();
    let old = listener.credentials.acceptor.clone();
    listener.credentials.renew(now).await.unwrap();
    assert!(Arc::ptr_eq(
        old.config(),
        listener.credentials.acceptor.config()
    ));
    listener.credentials.expires_at_ms = now + 1000;
    listener.credentials.renew(now).await.unwrap();
    assert!(!Arc::ptr_eq(
        old.config(),
        listener.credentials.acceptor.config()
    ));
    assert!(listener.credentials.expires_at_ms > now + 90 * 86400 * 1000);
    assert_eq!(listener.credentials.ca, ca);
    assert_eq!(listener.local_addr(), addr);
    let replacement = Listener::internal(0, &temp.path().join("other"))
        .await
        .unwrap();
    listener.credentials.dir = replacement.credentials.dir;
    listener.credentials.expires_at_ms = now;
    assert!(listener.credentials.renew(now).await.is_err());
    assert_eq!(listener.credentials.ca, ca);
}

#[test]
fn standalone_local_port_is_explicit_and_never_an_extra_worker_listener() {
    use crate::global_context::CommandLine;
    let args = [
        "refact-lsp",
        "--http-host",
        "0.0.0.0",
        "--http-port",
        "8001",
        "--lsp-port",
        "8002",
    ];
    let debug = CommandLine::from_iter_safe(args).unwrap();
    assert_eq!(crate::workspace_lease_info_for(&debug).http_port, 8001);
    let split = CommandLine::from_iter_safe(args.into_iter().chain(["--local-http-port", "18001"]))
        .unwrap();
    assert_eq!(split.http_port, 8001);
    assert_eq!(crate::workspace_lease_info_for(&split).http_port, 18001);
    assert_eq!(crate::workspace_lease_info_for(&split).lsp_port, 8002);
    for extra in [
        ["--project-id", "fixture"],
        ["--daemon-endpoint", "https://127.0.0.1:8488"],
    ] {
        assert!(CommandLine::from_iter_safe(
            args.into_iter()
                .chain(["--local-http-port", "18001"])
                .chain(extra)
        )
        .is_err());
    }
}

#[tokio::test]
async fn full_lan_admission_still_accepts_ide_connections_on_both_sockets() {
    for ip in [LOCAL, IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)] {
        let sockets = Sockets::bind(SocketAddr::new(ip, 0), true).unwrap();
        let main = sockets.main.local_addr();
        let control = SocketAddr::new(LOCAL, main.port());
        let mut server = TlsServer::new(Some(sockets), None, Router::new());
        let full = server
            .handshakes
            .clone()
            .try_acquire_many_owned(64)
            .unwrap();
        let routes = Router::new().route("/ide", axum::routing::get(
            |Extension(crate::host::auth_tokens::browser_origin::ListenerAddr(addr))| async move { addr.to_string() },
        ));
        server.plain = Some(standalone::Plain::new(Some(routes), false));
        let client = reqwest::Client::builder()
            .no_proxy()
            .http2_prior_knowledge()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        for dest in [control, main] {
            let request = client.get(format!("http://{dest}/ide")).send();
            tokio::pin!(request);
            let response = loop {
                tokio::select! {
                    response = &mut request => break response.unwrap(),
                    result = server.step() => result.unwrap(),
                }
            };
            assert_eq!(response.status(), 200);
            assert_eq!(response.text().await.unwrap(), dest.to_string());
        }
        drop((full, client));
        tokio::time::timeout(Duration::from_secs(5), server.drain())
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn standalone_main_port_serves_tls_and_keeps_plugin_http_across_toggles() {
    for separate in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        let reserve = || std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let public = reserve();
        let control = separate.then(reserve);
        let main = public.local_addr().unwrap();
        let local = control
            .as_ref()
            .map_or(main, |tcp| tcp.local_addr().unwrap());
        let cmd = &mut Arc::get_mut(&mut gcx).unwrap().cmdline;
        cmd.http_port = main.port();
        cmd.local_http_port = separate.then_some(local.port());
        fs::write(gcx.config_dir.join("server.yaml"), "https: {port: 1}\n").unwrap();
        let mut ready = gcx.http_listening.subscribe();
        let (stop, stopped) = std::sync::mpsc::channel();
        drop((public, control));
        let server = AbortOnDropHandle::new(crate::http::start_server(gcx.clone(), stopped, false));
        tokio::time::timeout(Duration::from_secs(10), ready.wait_for(|ready| *ready))
            .await
            .unwrap()
            .unwrap();
        let ca = fs::read(gcx.config_dir.join("tls/ca.der")).unwrap();
        let client = || {
            reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .tls_certs_only([reqwest::Certificate::from_der(&ca).unwrap()])
        };
        let http = client().build().unwrap();
        let h2 = client().http2_prior_knowledge().build().unwrap();
        let settings = format!("http://{local}/_refact/network");
        let tls = format!("https://{main}");
        let status = http
            .get(&settings)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        assert_eq!(status["url"], tls);
        assert_eq!(status["local_url"], format!("http://{local}"));
        assert_eq!(status["ca_url"], format!("http://{local}/refact-ca.crt"));
        let verify = || async {
            let response = h2
                .get(format!("http://{local}/v1/auth/whoami"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.version(), reqwest::Version::HTTP_2);
            assert_eq!(response.status(), 200);
            assert_eq!(
                response.json::<serde_json::Value>().await.unwrap()["caller"]["kind"],
                "owner"
            );
        };
        verify().await;
        let proxy = http
            .get(format!("http://{local}/v1/auth/whoami"))
            .header("host", "localhost:5173")
            .header("origin", "http://localhost:5173")
            .send()
            .await
            .unwrap();
        assert_eq!(proxy.status(), if separate { 200 } else { 403 });
        for origin in ["vscode-webview://extension-123", "http://refactai"] {
            let who = http
                .get(format!("http://{local}/v1/auth/whoami"))
                .header("origin", origin)
                .send()
                .await
                .unwrap();
            assert_eq!(who.status(), 200);
            assert_eq!(
                who.json::<serde_json::Value>().await.unwrap()["caller"]["kind"],
                "owner"
            );
        }
        let https = || {
            client()
                .build()
                .unwrap()
                .get(format!("{tls}/refact-ca.crt"))
                .send()
        };
        assert_eq!(https().await.unwrap().bytes().await.unwrap(), ca);
        if separate {
            assert_eq!(
                http.get(format!("http://{main}/v1/auth/whoami"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403
            );
        } else {
            assert_eq!(
                http.get(&settings)
                    .header(
                        "host",
                        format!("{}:{}", local_mdns_browser_host(), main.port())
                    )
                    .send()
                    .await
                    .unwrap()
                    .status(),
                403
            );
        }
        for enabled in [false, true] {
            let response = http
                .post(&settings)
                .header("x-refact-network", "1")
                .json(&json!({"action":"configure","enabled":enabled,"remote":false,"mdns":false}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let status = response.json::<serde_json::Value>().await.unwrap();
            assert_eq!(status["enabled"], enabled);
            assert_eq!(status["local_url"], format!("http://{local}"));
            verify().await;
            if enabled {
                assert_eq!(status["url"], tls);
                assert_eq!(https().await.unwrap().bytes().await.unwrap(), ca);
            } else {
                assert!(https().await.is_err());
            }
        }
        drop((h2, http));
        stop.send("test".into()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn network_requires_a_direct_local_owner_and_keeps_control_during_tls_changes() {
    use serde_json::Value;
    let temp = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        temp.path().join("cache"),
        temp.path().join("config"),
    )
    .await;
    let app = AppState::from_gcx(gcx.clone()).await;
    let http = Server::try_bind(&SocketAddr::new(LOCAL, 0)).unwrap();
    let local = format!("http://{}", http.local_addr());
    let port = http.local_addr().port();
    let host = || crate::http::StandaloneHost {
        path: gcx.config_dir.join("network-test.yaml"),
        app_id: "test".into(),
        port,
        startup: StandaloneConfig::default(),
    };
    let router = make_refact_http_server(app.clone());
    let live = NetworkServer::bind(
        host(),
        host().settings().await.unwrap(),
        port,
        &gcx.config_dir,
        Some(app),
        "local-test",
        router,
    )
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = AbortOnDropHandle::new(tokio::spawn(
        live.serve(http, async move { stopped.await.unwrap() }),
    ));
    let url = format!("{local}/_refact/network");
    let ca = fs::read(gcx.config_dir.join("tls/ca.der")).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_only([reqwest::Certificate::from_der(&ca).unwrap()])
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let get = || client.get(&url);
    let response = get().send().await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(!response
        .headers()
        .contains_key("access-control-allow-origin"));
    let initial = response.json::<Value>().await.unwrap();
    assert_eq!(initial["kind"], "standalone");
    assert_eq!(initial["local_url"], local);
    assert_eq!(initial["enabled"], true);
    assert_eq!(initial["remote"], false);
    assert_eq!(initial["mdns"], false);
    assert_eq!(
        initial["fingerprint"],
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&ca))
    );
    let tls = initial["url"].as_str().unwrap();
    let secure = format!("{tls}/_refact/network");
    assert_eq!(client.get(&secure).send().await.unwrap().status(), 200);
    let post = || client.post(&url).header("x-refact-network", "1");
    let configure =
        |enabled| json!({"action":"configure","enabled":enabled,"remote":false,"mdns":false});
    for bad in [
        get().header("host", "evil.invalid"),
        get().header("host", "127.0.0.1:0"),
        get().header("origin", tls),
        get().header("via", "proxy"),
        get().header("x-forwarded-for", "127.0.0.1"),
        get().header("x-refact-worker-forward", "forged"),
        get().header("sec-fetch-site", "cross-site"),
        client.post(&url).json(&configure(false)),
        post()
            .header("origin", "http://example.org")
            .json(&configure(false)),
        post()
            .header("sec-fetch-site", "same-origin")
            .json(&configure(false)),
    ] {
        assert_eq!(bad.send().await.unwrap().status(), 403);
    }
    for body in [
        json!({"action":"pair"}),
        json!({"action":"discovery","mdns":false}),
        json!({"action":"discovery","mdns":true}),
        json!({"action":"configure","enabled":false,"remote":true,"mdns":true}),
        json!({"action":"pair","name":"forged"}),
        json!({"action":"approve","id":"x","code":"0".repeat(1024)}),
    ] {
        assert_eq!(post().json(&body).send().await.unwrap().status(), 400);
    }
    assert_eq!(
        get().send().await.unwrap().json::<Value>().await.unwrap(),
        initial
    );
    let changed = post()
        .header("origin", &local)
        .header("sec-fetch-site", "same-origin")
        .json(&configure(false))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(changed["enabled"], false);
    assert!(changed["url"].is_null() && changed["fingerprint"].is_null());
    assert!(!host().settings().await.unwrap().https.enabled);
    assert!(
        tokio::net::TcpStream::connect(tls.strip_prefix("https://").unwrap())
            .await
            .is_err()
    );
    assert_eq!(
        client
            .get(initial["ca_url"].as_str().unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let updated = post()
        .json(&configure(true))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(updated["enabled"], true);
    assert_eq!(updated["fingerprint"], initial["fingerprint"]);
    let base = updated["url"].as_str().unwrap();
    assert_eq!(client.get(base).send().await.unwrap().status(), 200);
    assert!(host().settings().await.unwrap().https.enabled);
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn standalone_tls_verifies_mdns_name_and_requires_owner_for_voice() {
    let temp = tempfile::tempdir().unwrap();
    let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
        temp.path().join("cache"),
        temp.path().join("config"),
    )
    .await;
    let app = AppState::from_gcx(gcx.clone()).await;
    let http = Server::try_bind(&SocketAddr::new(LOCAL, 0)).unwrap();
    let local = format!("http://{}", http.local_addr());
    let port = http.local_addr().port();
    let host = crate::http::StandaloneHost {
        path: gcx.config_dir.join("network-test.yaml"),
        app_id: "test".into(),
        port,
        startup: StandaloneConfig::default(),
    };
    let settings = host.settings().await.unwrap();
    let router = make_refact_http_server(app.clone());
    let live = NetworkServer::bind(
        host,
        settings,
        port,
        &gcx.config_dir,
        Some(app),
        "test",
        router,
    )
    .await
    .unwrap();
    let config = live.network().settings().https;
    assert_eq!(config.port, 0);
    let addr = SocketAddr::new(LOCAL, config.public_port(port));
    assert_ne!(addr.port(), 0);
    let base = config.mdns_origin(port);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = AbortOnDropHandle::new(tokio::spawn(
        live.serve(http, async move { stopped.await.unwrap() }),
    ));
    let _stalled = tokio::net::TcpStream::connect(addr).await.unwrap();
    let client = || {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&local_mdns_browser_host(), addr)
            .resolve("wrong.invalid", addr)
    };
    let bootstrap = client().build().unwrap();
    let ca = bootstrap
        .get(format!("{local}/refact-ca.crt"))
        .send()
        .await
        .unwrap();
    assert_eq!(ca.headers()["content-type"], "application/x-x509-ca-cert");
    let ca = ca.bytes().await.unwrap();
    assert_eq!(ca, fs::read(gcx.config_dir.join("tls/ca.der")).unwrap());
    let (rest, parsed) = x509_parser::parse_x509_certificate(&ca).unwrap();
    assert!(rest.is_empty() && parsed.is_ca());
    assert!(bootstrap.get(&base).send().await.unwrap_err().is_connect());
    let client = client()
        .tls_certs_only([reqwest::Certificate::from_der(&ca).unwrap()])
        .build()
        .unwrap();
    assert!(client
        .get(format!("https://wrong.invalid:{}", addr.port()))
        .send()
        .await
        .unwrap_err()
        .is_connect());
    let public = client
        .get(format!("{base}/refact-ca.crt"))
        .send()
        .await
        .unwrap();
    assert_eq!(public.bytes().await.unwrap(), ca);
    let index = client.get(&base).send().await.unwrap();
    assert_eq!(index.status(), 401);
    assert!(index.headers().contains_key("www-authenticate"));
    let password = fs::read_to_string(gcx.config_dir.join("tls/owner-password")).unwrap();
    let owner = |req: reqwest::RequestBuilder| req.basic_auth("refact", Some(&password));
    let index = owner(client.get(&base)).send().await.unwrap();
    assert_eq!(index.status(), 200);
    assert!(index
        .text()
        .await
        .unwrap()
        .contains(&format!("https://{addr}")));
    assert_eq!(
        owner(client.get(format!("{base}/ca.key")))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        owner(client.get(format!("{base}/v1/automation/status")))
            .header("origin", &base)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let revision = SettingsRevision::initial(SettingsIncarnation::fresh());
    for (action, body) in [
        (
            "subscribe",
            json!({"chat_id":uuid::Uuid::new_v4(),"settings_revision":revision,"sdp":"v=0\r\nm=audio 9 test\r\n"}),
        ),
        (
            "reply",
            json!({"session":uuid::Uuid::new_v4(),"id":"stale","text":"private"}),
        ),
    ] {
        let send = |url: &str| {
            client
                .post(format!("{url}/v1/voice/call/{action}"))
                .json(&body)
        };
        let same = || send(&base).header("origin", &base);
        assert_eq!(same().send().await.unwrap().status(), 401);
        assert_eq!(
            same()
                .basic_auth("refact", Some("wrong"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(owner(send(&base)).send().await.unwrap().status(), 403);
        assert_eq!(
            owner(send(&base))
                .header("origin", "https://foreign.invalid")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            owner(same())
                .header("forwarded", "proto=https")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            owner(send(&local))
                .header("origin", &base)
                .header("x-forwarded-proto", "https")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        // A missing chat/session reaches the real handler without opening a provider connection.
        assert_eq!(owner(same()).send().await.unwrap().status(), 409);
        assert_eq!(
            send(&local)
                .header("origin", &local)
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
    }
    let accounts =
        refact_auth_core::AccountStore::new(gcx.config_dir.join("multiuser.json")).unwrap();
    accounts
        .bootstrap_first_admin("admin", "test-password")
        .unwrap();
    let login = client
        .post(format!("{base}/v1/auth/login"))
        .header("origin", &base)
        .form(&[("username", "admin"), ("password", "test-password")])
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 303);
    let cookie = login.headers()["set-cookie"].to_str().unwrap();
    assert!(cookie.starts_with("refact_session=") && cookie.ends_with("; Secure"));
    let denied = client
        .post(format!("{base}/v1/voice/call/reply"))
        .header("cookie", cookie.split(';').next().unwrap())
        .header("origin", &base)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn verified_https_owner_is_required_even_with_remote_connect_info() {
    let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
    let router = make_refact_http_server(app.clone())
        .layer(middleware::from_fn_with_state(
            (app, Arc::<str>::from("password")),
            refact_lsp::http::multiuser::standalone_https,
        ))
        .layer(middleware::from_fn(tls_boundary));
    let request = || {
        Request::post("/v1/voice/call/reply")
            .header(header::HOST, "workspace.local:8443")
            .header(header::ORIGIN, "https://workspace.local:8443")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(ConnectInfo("192.0.2.1:1234".parse::<SocketAddr>().unwrap()))
    };
    let auth = || request().header(header::AUTHORIZATION, "Basic cmVmYWN0OnBhc3N3b3Jk");
    for (req, status) in [
        (request(), 401),
        (auth(), 409),
        (
            auth().header(header::ORIGIN, "https://workspace.local:8443"),
            403,
        ),
        (auth().header(header::AUTHORIZATION, "Basic invalid"), 401),
    ] {
        let req = req
            .body(Body::from(
                json!({"session":uuid::Uuid::new_v4(),"id":"stale","text":"private"}).to_string(),
            ))
            .unwrap();
        assert_eq!(router.clone().oneshot(req).await.unwrap().status(), status);
    }
}
