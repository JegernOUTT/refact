use std::io::{self, Write};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{ensure_daemon, print_json, write_error, CliCommand, CliError, CliOptions};
use crate::daemon::client;

pub(super) const HELP: &str = "refact https <COMMAND> [--daemon | --port <N>] [--json]

    status                  Show URLs, CA fingerprint, devices and pending codes
    enable [--local-only]   Enable HTTPS on the LAN with mDNS by default;
                            --local-only keeps HTTPS on this host without mDNS
    disable                 Turn off HTTPS and LAN access; keep loopback HTTP
    pair                    Print a temporary, secret invitation URL
    approve <id> <code>     Approve a pending request with its six-digit device code
    reject <id>             Reject a pending request
    revoke <id>             Remove a paired device's access

Run on the host. By default, use the standalone server running in the current
folder, otherwise the daemon. --daemon selects the daemon; --port selects an
existing server by its local HTTP control port, not its public HTTPS port.
Only enable can start a missing daemon. Changes do not require a restart.

For pairing, transfer the public CA from this host to the trusted device and
verify its SHA-256 fingerprint over a trusted channel before installing it.
Open the invitation there, then run status here. Approve only if the device's
code matches. Approval grants full owner access, including tools. Keep pair
output private, including when using --json.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpsCommand {
    target: Target,
    change: Option<Change>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Auto,
    Daemon,
    Port(u16),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum Change {
    Configure {
        enabled: bool,
        remote: bool,
        mdns: bool,
    },
    Pair,
    Approve {
        id: String,
        code: String,
    },
    Reject {
        id: String,
    },
    Revoke {
        id: String,
    },
}

pub(super) fn parse(args: &[String]) -> Result<CliOptions, String> {
    let mut target = Target::Auto;
    let mut json = false;
    let mut local_only = false;
    let mut words = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--json" if !json => json = true,
            "--local-only" if !local_only => local_only = true,
            "--daemon" if target == Target::Auto => target = Target::Daemon,
            "--port" if target == Target::Auto => {
                let port = args
                    .next()
                    .and_then(|s| s.parse::<u16>().ok())
                    .filter(|port| *port != 0)
                    .ok_or("--port requires an HTTP control port between 1 and 65535")?;
                target = Target::Port(port);
            }
            _ if !arg.is_empty()
                && !arg.starts_with('-')
                && arg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) =>
            {
                words.push(arg);
            }
            _ => return Err(HELP.into()),
        }
    }
    let change = match words.as_slice() {
        ["enable"] => Some(Change::Configure {
            enabled: true,
            remote: !local_only,
            mdns: !local_only,
        }),
        _ if local_only => return Err("--local-only requires `refact https enable`".into()),
        ["status"] => None,
        ["disable"] => Some(Change::Configure {
            enabled: false,
            remote: false,
            mdns: false,
        }),
        ["pair"] => Some(Change::Pair),
        ["approve", id, code] if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) => {
            Some(Change::Approve {
                id: id.to_string(),
                code: code.to_string(),
            })
        }
        ["reject", id] => Some(Change::Reject {
            id: id.to_string(),
        }),
        ["revoke", id] => Some(Change::Revoke {
            id: id.to_string(),
        }),
        _ => return Err(HELP.into()),
    };
    Ok(CliOptions {
        command: CliCommand::Https {
            command: HttpsCommand {
                target,
                change,
            },
            json,
        },
    })
}

impl HttpsCommand {
    async fn resolve(&self) -> Result<(u16, Option<&'static str>), CliError> {
        match self.target {
            Target::Port(port) => return Ok((port, None)),
            Target::Auto => {
                let root = std::env::current_dir()
                    .map_err(|e| CliError::runtime(format!("cannot find current folder: {e}")))?;
                if let Some(port) = refact_server::http::https::standalone_control_port(&root)
                    .map_err(CliError::runtime)?
                {
                    return Ok((port, Some("standalone")));
                }
            }
            Target::Daemon => {}
        }
        // Normal daemon readiness probes send credentials. Probe the network endpoint instead.
        let daemon = match client::read_daemon_json()
            .await
            .map_err(|_| CliError::runtime("cannot read daemon.json"))?
        {
            Some(info) => info,
            None if matches!(
                self.change,
                Some(Change::Configure {
                    enabled: true,
                    remote: false,
                    ..
                })
            ) =>
            {
                client::start_local_daemon()
                    .await
                    .map_err(CliError::runtime)?
            }
            None if matches!(
                self.change,
                Some(Change::Configure {
                    enabled: true,
                    ..
                })
            ) =>
            {
                ensure_daemon().await?
            }
            None => {
                return Err(CliError::runtime(
                    "daemon not running: daemon.json not found",
                ))
            }
        };
        if daemon.bind != "127.0.0.1" {
            return Err(CliError::runtime(
                "daemon control must be bound to 127.0.0.1",
            ));
        }
        Ok((daemon.port, Some("daemon")))
    }
}

#[derive(Deserialize, Serialize)]
struct Status {
    kind: String,
    enabled: bool,
    remote: bool,
    mdns: bool,
    url: Option<String>,
    local_url: String,
    ca_url: Option<String>,
    fingerprint: Option<String>,
    expires_at_ms: Option<i64>,
    devices: Vec<Device>,
    pending: Vec<Pending>,
}

#[derive(Deserialize, Serialize)]
struct Device {
    id: String,
    name: String,
    paired_at_ms: i64,
    last_seen_ms: Option<i64>,
}

#[derive(Deserialize, Serialize)]
struct Pending {
    id: String,
    name: String,
    code: String,
    expires_at_ms: i64,
}

#[derive(Deserialize, Serialize)]
struct Invitation {
    url: String,
    expires_at_ms: i64,
}

async fn request<T: serde::de::DeserializeOwned>(
    req: reqwest::RequestBuilder,
) -> Result<T, CliError> {
    let failed = |_| {
        CliError::runtime(
            "local control request failed; check `refact https status` before retrying",
        )
    };
    let mut response = req.send().await.map_err(failed)?;
    let status = response.status();
    if !status.is_success() {
        let hint = match status.as_u16() {
            403 => "network settings require direct access by the local owner",
            404 => "network controls not found; check the port and update the running server",
            300..=399 => "refusing to follow a redirect",
            _ => "check the settings, device ID or code with `refact https status`",
        };
        return Err(CliError::runtime(format!(
            "network control HTTP {status}: {hint}"
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(CliError::runtime("network control response exceeds 1 MiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| {
        CliError::runtime("invalid network control response; check the port and server version")
    })
}

pub(super) async fn run(
    command: HttpsCommand,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CliError> {
    let (port, kind) = command.resolve().await?;
    if port == 0 {
        return Err(CliError::runtime("invalid local control port"));
    }
    let origin = format!("http://127.0.0.1:{port}");
    let url = format!("{origin}/_refact/network");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| CliError::runtime("cannot build local network control client"))?;
    let mut status: Status = request(client.get(&url)).await?;
    status.verify(&origin, kind)?;
    if let Some(change) = command.change {
        let post = client
            .post(&url)
            .header("X-Refact-Network", "1")
            .json(&change);
        if matches!(change, Change::Pair) {
            let prefix = status.pair_prefix(port)?;
            let invitation: Invitation = request(post).await?;
            if !invitation
                .url
                .strip_prefix(&prefix)
                .is_some_and(|token| !token.is_empty())
                || invitation
                    .url
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(CliError::runtime("invalid HTTPS pairing invitation"));
            }
            if json {
                print_json(out, &invitation)?;
            } else {
                status
                    .write_invitation(out, &invitation, port)
                    .map_err(write_error)?;
            }
            return Ok(0);
        }
        let updated: Status = request(post).await?;
        updated.verify(&origin, Some(&status.kind))?;
        if !json
            && matches!(
                change,
                Change::Configure {
                    mdns: true,
                    ..
                }
            )
            && updated.remote
            && !updated.mdns
        {
            writeln!(
                out,
                "Warning: LAN HTTPS is active, but mDNS discovery did not start."
            )
            .map_err(write_error)?;
        }
        status = updated;
    }
    if json {
        print_json(out, &status)?;
    } else {
        status.write_status(out, port).map_err(write_error)?;
    }
    Ok(0)
}

fn timestamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(
        || format!("{ms} ms since epoch"),
        |time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
    )
}

impl Status {
    fn verify(&self, origin: &str, kind: Option<&str>) -> Result<(), CliError> {
        if !matches!(self.kind.as_str(), "daemon" | "standalone")
            || kind.is_some_and(|expected| expected != self.kind)
            || self.local_url.trim_end_matches('/') != origin
        {
            return Err(CliError::runtime(
                "unexpected Refact runtime or local control URL",
            ));
        }
        Ok(())
    }

    fn pair_prefix(&self, port: u16) -> Result<String, CliError> {
        if !self.enabled || !self.remote {
            return Err(CliError::runtime(format!(
                "pairing requires LAN HTTPS; enable it with `refact https enable --port {port}`"
            )));
        }
        let (Some(url), Some(ca), Some(fingerprint)) = (&self.url, &self.ca_url, &self.fingerprint)
        else {
            return Err(CliError::runtime(
                "missing HTTPS URL, public CA or fingerprint",
            ));
        };
        let origin = url::Url::parse(url).map_err(|_| CliError::runtime("invalid HTTPS origin"))?;
        if origin.scheme() != "https"
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
            || !ca.starts_with(&format!("http://127.0.0.1:{port}/"))
            || fingerprint.len() != 64
            || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(CliError::runtime(
                "invalid HTTPS URL, public CA or fingerprint",
            ));
        }
        Ok(format!(
            "{}/_refact/pair#",
            origin.origin().ascii_serialization()
        ))
    }

    fn write_ca(&self, out: &mut dyn Write) -> io::Result<()> {
        if let Some(url) = &self.ca_url {
            writeln!(
                out,
                "Public CA (download on this host): {}",
                url.escape_debug()
            )?;
        }
        if let Some(fingerprint) = &self.fingerprint {
            writeln!(
                out,
                "CA SHA-256 fingerprint: {}",
                fingerprint.escape_debug()
            )?;
        }
        Ok(())
    }

    fn write_status(&self, out: &mut dyn Write, port: u16) -> io::Result<()> {
        let mode = match (self.enabled, self.remote) {
            (false, _) => "disabled",
            (true, false) => "local only",
            (true, true) => "LAN enabled",
        };
        let mdns = if self.mdns { "on" } else { "off" };
        writeln!(out, "{}: HTTPS {mode}; mDNS {mdns}", self.kind)?;
        writeln!(out, "Local HTTP: {}", self.local_url)?;
        if let Some(url) = &self.url {
            writeln!(out, "Browser: {}", url.escape_debug())?;
        }
        if let Some(ms) = self.expires_at_ms {
            writeln!(out, "Certificate expires: {}", timestamp(ms))?;
        }
        self.write_ca(out)?;
        if self.enabled && self.remote {
            writeln!(
                out,
                "Invite a trusted device: refact https pair --port {port}"
            )?;
        }
        writeln!(out, "Paired devices: {}", self.devices.len())?;
        for device in &self.devices {
            writeln!(
                out,
                "  {}  {:?}  paired {}  last seen {}",
                device.id.escape_debug(),
                device.name,
                timestamp(device.paired_at_ms),
                device
                    .last_seen_ms
                    .map_or_else(|| "never".into(), timestamp)
            )?;
        }
        writeln!(out, "Pending requests: {}", self.pending.len())?;
        for request in &self.pending {
            writeln!(
                out,
                "  {}  {:?}  code {}  expires {}",
                request.id.escape_debug(),
                request.name,
                request.code.escape_debug(),
                timestamp(request.expires_at_ms)
            )?;
        }
        if !self.pending.is_empty() {
            write_approval(out, port)?;
        }
        Ok(())
    }

    fn write_invitation(
        &self,
        out: &mut dyn Write,
        invitation: &Invitation,
        port: u16,
    ) -> io::Result<()> {
        self.write_ca(out)?;
        writeln!(
            out,
            "Transfer the public CA to the trusted device. Verify its fingerprint over a
trusted channel before installing it. Then open this secret, temporary URL
on that device (expires {}):\n{}",
            timestamp(invitation.expires_at_ms),
            invitation.url
        )?;
        writeln!(
            out,
            "Check the request here: refact https status --port {port}"
        )?;
        write_approval(out, port)
    }
}

fn write_approval(out: &mut dyn Write, port: u16) -> io::Result<()> {
    writeln!(
        out,
        "Approve only if the code matches the one on the device. Approval grants full
owner access, including tools: refact https approve <id> <code> --port {port}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Redirect};
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    fn options(args: &str) -> Result<CliOptions, String> {
        parse(
            &args
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn parse_configuration_defaults_and_local_only() {
        for (args, body) in [
            (
                "enable",
                json!({"action":"configure", "enabled":true, "remote":true, "mdns":true}),
            ),
            (
                "enable --local-only",
                json!({"action":"configure", "enabled":true, "remote":false, "mdns":false}),
            ),
            (
                "disable",
                json!({"action":"configure", "enabled":false, "remote":false, "mdns":false}),
            ),
        ] {
            let CliCommand::Https {
                command,
                json,
            } = options(args).unwrap().command
            else {
                panic!("expected HTTPS command")
            };
            assert_eq!(command.target, Target::Auto);
            assert!(!json);
            assert_eq!(serde_json::to_value(command.change).unwrap(), body);
        }
    }

    #[test]
    fn reject_ambiguous_targets_and_incomplete_or_invalid_commands() {
        for args in [
            "",
            "--json",
            "--port 0 status",
            "enable --port 65536",
            "status --port",
            "--daemon status --port 80",
            "--port 1 enable --port 2",
            "enable --local-only --local-only",
            "status --local-only",
            "disable --local-only",
            "approve",
            "approve id",
            "approve id 00123",
            "approve id 1234xx",
            "approve id 001234 extra",
            "reject",
            "revoke",
            "revoke https://host/_refact/pair#secret",
        ] {
            let error = options(args).unwrap_err();
            assert!(!error.contains("#secret"));
        }
    }

    async fn invoke(port: u16, args: &str, exit_code: i32) -> String {
        let opts = options(&format!("{args} --port {port}")).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = crate::daemon::cli::run_with_io(opts, &mut out, &mut err).await;
        assert_eq!(code, exit_code, "{}", String::from_utf8_lossy(&err));
        assert!(err.is_empty());
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn explicit_port_pairs_approves_and_refuses_redirects_without_leaking_secrets() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let status = json!({
            "kind":"standalone", "enabled":true, "remote":true, "mdns":true,
            "local_url":format!("http://127.0.0.1:{port}"), "url":"https://host.local:443",
            "ca_url":format!("http://127.0.0.1:{port}/ca"), "fingerprint":"ab".repeat(32),
            "expires_at_ms":2000000000000_i64, "devices":[],
            "pending":[{"id":"id", "code":"001234", "name":"Phone\n\u{1b}", "expires_at_ms":3000}]
        });
        let mut updated = status.clone();
        updated["pending"] = json!([]);
        updated["devices"] = json!([{
            "id":"paired-id", "name":"Phone", "paired_at_ms":1000, "last_seen_ms":null
        }]);
        let invitation = json!({
            "url":"https://host.local/_refact/pair#secret", "expires_at_ms":2000
        });
        let received = Arc::new(Mutex::new(Vec::new()));
        let posts = received.clone();
        let approved = updated.clone();
        let invite = invitation.clone();
        let app = axum::Router::new().route(
            "/_refact/network",
            axum::routing::get(move || {
                let status = status.clone();
                async move { axum::Json(status) }
            })
            .post(
                move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                    posts.lock().unwrap().push((headers, body.clone()));
                    let response = match body["action"].as_str().unwrap() {
                        "pair" => axum::Json(invite.clone()).into_response(),
                        "configure" => {
                            let mut partial = approved.clone();
                            partial["mdns"] = json!(false);
                            axum::Json(partial).into_response()
                        }
                        "approve" => axum::Json(approved.clone()).into_response(),
                        "reject" => Redirect::temporary("/untrusted").into_response(),
                        _ => (
                            StatusCode::FORBIDDEN,
                            axum::Json(json!({"error":"#secret"})),
                        )
                            .into_response(),
                    };
                    async move { response }
                },
            ),
        );
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            axum::Server::from_tcp(listener.into_std().unwrap())
                .unwrap()
                .serve(app.into_make_service()),
        ));
        let text = invoke(port, "status", 0).await;
        assert!(text.contains("code 001234"));
        assert!(text.contains("Phone\\n"));
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains("#secret"));
        let text = invoke(port, "pair", 0).await;
        assert_eq!(text.matches("#secret").count(), 1);
        assert!(text.contains(&"ab".repeat(32)));
        assert!(text.contains(&format!("refact https approve <id> <code> --port {port}")));
        assert!(text.contains("owner access, including tools"));
        let pair = invoke(port, "pair --json", 0).await;
        assert_eq!(serde_json::from_str::<Value>(&pair).unwrap(), invitation);
        let result = invoke(port, "approve id 001234 --json", 0).await;
        assert_eq!(serde_json::from_str::<Value>(&result).unwrap(), updated);
        let denied = invoke(port, "reject id --json", 1).await;
        assert!(denied.contains("307"));
        let denied = invoke(port, "revoke paired-id --json", 1).await;
        assert!(denied.contains("403"));
        assert!(!denied.contains("#secret"));
        let partial = invoke(port, "enable", 0).await;
        assert!(partial.contains("LAN HTTPS is active, but mDNS discovery did not start"));
        let received = received.lock().unwrap();
        let expected = [
            json!({"action":"pair"}),
            json!({"action":"pair"}),
            json!({"action":"approve", "id":"id", "code":"001234"}),
            json!({"action":"reject", "id":"id"}),
            json!({"action":"revoke", "id":"paired-id"}),
            json!({"action":"configure","enabled":true,"remote":true,"mdns":true}),
        ];
        assert_eq!(received.len(), expected.len());
        for ((headers, body), expected) in received.iter().zip(expected) {
            assert_eq!(headers["x-refact-network"], "1");
            assert_eq!(headers["content-type"], "application/json");
            assert!(!headers.contains_key("authorization"));
            assert!(!headers.contains_key("cookie"));
            assert_eq!(body, &expected);
        }
    }
}
