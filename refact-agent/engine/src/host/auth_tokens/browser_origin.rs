use axum::http::header::{self, HeaderName};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, HeaderValue};
use url::Url;

use super::origin_is_trusted_ide_webview;

#[derive(Clone, Copy)]
pub struct ListenerAddr(pub std::net::SocketAddr);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustedTransport {
    Http,
    Https,
}

impl TrustedTransport {
    pub fn of<B>(request: &axum::http::Request<B>) -> Self {
        request
            .extensions()
            .get::<Self>()
            .copied()
            .unwrap_or(Self::Http)
    }

    pub fn scheme(self) -> &'static str {
        match self {
            TrustedTransport::Http => "http",
            TrustedTransport::Https => "https",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserOriginError {
    MissingOrigin,
    AmbiguousOrigin,
    InvalidOrigin,
    MissingHost,
    AmbiguousHost,
    InvalidHost,
    CrossOrigin,
}

pub fn verify_browser_same_origin(
    headers: &HeaderMap,
    transport: TrustedTransport,
) -> Result<(), BrowserOriginError> {
    let origin = single_header(
        headers,
        header::ORIGIN,
        BrowserOriginError::MissingOrigin,
        BrowserOriginError::AmbiguousOrigin,
    )?;
    let origin = parse_origin(origin).ok_or(BrowserOriginError::InvalidOrigin)?;
    let host = single_header(
        headers,
        header::HOST,
        BrowserOriginError::MissingHost,
        BrowserOriginError::AmbiguousHost,
    )?;
    let host = parse_host(host, transport).ok_or(BrowserOriginError::InvalidHost)?;
    if origin.origin() == host.origin() {
        Ok(())
    } else {
        Err(BrowserOriginError::CrossOrigin)
    }
}

fn single_header(
    headers: &HeaderMap,
    name: HeaderName,
    missing: BrowserOriginError,
    ambiguous: BrowserOriginError,
) -> Result<&HeaderValue, BrowserOriginError> {
    let mut values = headers.get_all(name).iter();
    let value = values.next().ok_or(missing)?;
    match values.next() {
        Some(_) => Err(ambiguous),
        None => Ok(value),
    }
}

fn parse_origin(value: &HeaderValue) -> Option<Url> {
    let origin = value.to_str().ok()?;
    if origin_is_trusted_ide_webview(origin) {
        return None;
    }
    let (scheme, authority) = origin.split_once("://")?;
    if !matches!(scheme, "http" | "https") || !authority_is_well_formed(authority) {
        return None;
    }
    Url::parse(origin).ok()
}

fn parse_host(value: &HeaderValue, transport: TrustedTransport) -> Option<Url> {
    let host = value.to_str().ok()?;
    if !authority_is_well_formed(host) {
        return None;
    }
    Url::parse(&format!("{}://{host}", transport.scheme())).ok()
}

fn authority_is_well_formed(authority: &str) -> bool {
    !authority.ends_with(':')
        && !authority.contains(['/', '?', '#', '@', ',', '\\'])
        && authority.parse::<Authority>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use BrowserOriginError::*;
    use TrustedTransport::{Http, Https};

    fn headers(pairs: &[(&str, &[u8])]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_bytes(value).unwrap(),
            );
        }
        map
    }

    fn check(
        name: &str,
        transport: TrustedTransport,
        pairs: &[(&str, &[u8])],
        expected: Result<(), BrowserOriginError>,
    ) {
        assert_eq!(
            verify_browser_same_origin(&headers(pairs), transport),
            expected,
            "{name}"
        );
    }

    #[test]
    fn matching_origin_and_host_establish_same_origin() {
        let cases: &[(&str, TrustedTransport, &[(&str, &[u8])])] = &[
            (
                "http loopback ipv4",
                Http,
                &[
                    ("host", b"127.0.0.1:8001"),
                    ("origin", b"http://127.0.0.1:8001"),
                ],
            ),
            (
                "http localhost",
                Http,
                &[
                    ("host", b"localhost:8001"),
                    ("origin", b"http://localhost:8001"),
                ],
            ),
            (
                "https with explicit trusted transport",
                Https,
                &[
                    ("host", b"refact.example:8443"),
                    ("origin", b"https://refact.example:8443"),
                ],
            ),
            (
                "dns case in host",
                Http,
                &[
                    ("host", b"LocalHost:8001"),
                    ("origin", b"http://localhost:8001"),
                ],
            ),
            (
                "dns case in origin",
                Http,
                &[
                    ("host", b"localhost:8001"),
                    ("origin", b"http://LOCALHOST:8001"),
                ],
            ),
            (
                "http default port only in origin",
                Http,
                &[("host", b"localhost"), ("origin", b"http://localhost:80")],
            ),
            (
                "http default port only in host",
                Http,
                &[("host", b"localhost:80"), ("origin", b"http://localhost")],
            ),
            (
                "https default port only in origin",
                Https,
                &[
                    ("host", b"refact.example"),
                    ("origin", b"https://refact.example:443"),
                ],
            ),
            (
                "https default port only in host",
                Https,
                &[
                    ("host", b"refact.example:443"),
                    ("origin", b"https://refact.example"),
                ],
            ),
            (
                "bracketed ipv6 loopback",
                Http,
                &[("host", b"[::1]:8001"), ("origin", b"http://[::1]:8001")],
            ),
            (
                "bracketed ipv6 canonical form",
                Http,
                &[
                    ("host", b"[0:0:0:0:0:0:0:1]:8001"),
                    ("origin", b"http://[::1]:8001"),
                ],
            ),
            (
                "bracketed ipv6 https default port",
                Https,
                &[("host", b"[::1]"), ("origin", b"https://[::1]:443")],
            ),
            (
                "forwarded headers are ignored for a genuine match",
                Http,
                &[
                    ("host", b"localhost:8001"),
                    ("origin", b"http://localhost:8001"),
                    ("x-forwarded-host", b"evil.example"),
                    ("x-forwarded-proto", b"https"),
                    ("forwarded", b"proto=https;host=evil.example"),
                ],
            ),
        ];
        for (name, transport, pairs) in cases {
            check(name, *transport, pairs, Ok(()));
        }
    }

    #[test]
    fn mismatched_scheme_host_or_port_is_cross_origin() {
        let cases: &[(&str, TrustedTransport, &[(&str, &[u8])])] = &[
            (
                "https origin over http transport",
                Http,
                &[
                    ("host", b"localhost:8001"),
                    ("origin", b"https://localhost:8001"),
                ],
            ),
            (
                "http origin over https transport",
                Https,
                &[
                    ("host", b"refact.example:8443"),
                    ("origin", b"http://refact.example:8443"),
                ],
            ),
            (
                "port differs",
                Http,
                &[
                    ("host", b"localhost:8001"),
                    ("origin", b"http://localhost:8002"),
                ],
            ),
            (
                "explicit port against http default",
                Http,
                &[("host", b"localhost"), ("origin", b"http://localhost:8080")],
            ),
            (
                "https default port is not http default port",
                Http,
                &[("host", b"localhost:443"), ("origin", b"http://localhost")],
            ),
            (
                "http default port is not https default port",
                Https,
                &[
                    ("host", b"refact.example"),
                    ("origin", b"https://refact.example:80"),
                ],
            ),
            (
                "host differs",
                Http,
                &[
                    ("host", b"localhost:8001"),
                    ("origin", b"http://evil.example:8001"),
                ],
            ),
            (
                "localhost is not 127.0.0.1",
                Http,
                &[
                    ("host", b"127.0.0.1:8001"),
                    ("origin", b"http://localhost:8001"),
                ],
            ),
            (
                "ipv6 loopback is not ipv4 loopback",
                Http,
                &[
                    ("host", b"[::1]:8001"),
                    ("origin", b"http://127.0.0.1:8001"),
                ],
            ),
            (
                "subdomain differs",
                Https,
                &[
                    ("host", b"refact.example"),
                    ("origin", b"https://app.refact.example"),
                ],
            ),
            (
                "forwarded headers do not override host or transport",
                Http,
                &[
                    ("host", b"127.0.0.1:8001"),
                    ("origin", b"https://refact.example"),
                    ("x-forwarded-host", b"refact.example"),
                    ("x-forwarded-proto", b"https"),
                    ("x-forwarded-port", b"443"),
                    ("x-real-ip", b"127.0.0.1"),
                    ("forwarded", b"proto=https;host=refact.example"),
                ],
            ),
        ];
        for (name, transport, pairs) in cases {
            check(name, *transport, pairs, Err(CrossOrigin));
        }
    }

    #[test]
    fn origin_must_be_a_single_well_formed_http_origin() {
        let host: (&str, &[u8]) = ("host", b"localhost:8001");
        check("missing origin", Http, &[host], Err(MissingOrigin));
        check(
            "missing origin with referer",
            Http,
            &[host, ("referer", b"http://localhost:8001/form")],
            Err(MissingOrigin),
        );
        check(
            "duplicate identical origin",
            Http,
            &[
                host,
                ("origin", b"http://localhost:8001"),
                ("origin", b"http://localhost:8001"),
            ],
            Err(AmbiguousOrigin),
        );
        check(
            "duplicate differing origin",
            Http,
            &[
                host,
                ("origin", b"http://localhost:8001"),
                ("origin", b"http://evil.example"),
            ],
            Err(AmbiguousOrigin),
        );
        let invalid: &[(&str, &[u8])] = &[
            ("null", b"null"),
            ("uppercase null", b"NULL"),
            ("empty", b""),
            ("scheme only", b"http://"),
            ("no scheme", b"localhost:8001"),
            ("uppercase scheme", b"HTTP://localhost:8001"),
            ("file scheme", b"file://localhost:8001"),
            ("websocket scheme", b"ws://localhost:8001"),
            ("credentials", b"http://user:pass@localhost:8001"),
            ("username only", b"http://user@localhost:8001"),
            ("trailing slash", b"http://localhost:8001/"),
            ("path", b"http://localhost:8001/form"),
            ("query", b"http://localhost:8001?next=1"),
            ("fragment", b"http://localhost:8001#frag"),
            ("backslash", b"http://localhost:8001\\x"),
            ("empty port", b"http://localhost:"),
            ("out of range port", b"http://localhost:99999"),
            ("non numeric port", b"http://localhost:80a"),
            ("percent encoded host", b"http://local%68ost:8001"),
            ("comma list", b"http://localhost:8001,http://localhost:8001"),
            ("space list", b"http://localhost:8001 http://localhost:8001"),
            ("leading space", b" http://localhost:8001"),
            ("inner space", b"http://local host:8001"),
            ("tab", b"http://localhost:8001\t"),
            ("obs text byte", b"http://localhost:8001\xff"),
            ("utf8 host", "http://lócalhost:8001".as_bytes()),
            ("unbracketed ipv6", b"http://::1:8001"),
            ("vscode webview", b"vscode-webview://abc123"),
        ];
        for (name, origin) in invalid {
            check(name, Http, &[host, ("origin", origin)], Err(InvalidOrigin));
        }
    }

    #[test]
    fn ide_origins_do_not_establish_browser_same_origin() {
        check(
            "http refactai",
            Http,
            &[("host", b"refactai"), ("origin", b"http://refactai")],
            Err(InvalidOrigin),
        );
        check(
            "https refactai",
            Https,
            &[("host", b"refactai"), ("origin", b"https://refactai")],
            Err(InvalidOrigin),
        );
        check(
            "mixed case refactai",
            Http,
            &[("host", b"refactai"), ("origin", b"http://RefactAI")],
            Err(InvalidOrigin),
        );
        check(
            "vscode webview",
            Http,
            &[
                ("host", b"localhost:8001"),
                ("origin", b"vscode-webview://abc123"),
            ],
            Err(InvalidOrigin),
        );
    }

    #[test]
    fn trusted_ide_origins_still_follow_prior_helper() {
        for origin in [
            "http://refactai",
            "https://refactai",
            "vscode-webview://abc-123",
        ] {
            assert!(origin_is_trusted_ide_webview(origin), "{origin}");
        }
        for origin in ["http://localhost:8001", "null", "vscode-webview://"] {
            assert!(!origin_is_trusted_ide_webview(origin), "{origin}");
        }
    }

    #[test]
    fn host_must_be_a_single_well_formed_authority() {
        let origin: (&str, &[u8]) = ("origin", b"http://localhost:8001");
        check("missing host", Http, &[origin], Err(MissingHost));
        check(
            "forwarded only",
            Http,
            &[
                origin,
                ("x-forwarded-host", b"localhost:8001"),
                ("x-forwarded-proto", b"http"),
                ("forwarded", b"host=localhost:8001;proto=http"),
            ],
            Err(MissingHost),
        );
        check(
            "duplicate identical host",
            Http,
            &[
                origin,
                ("host", b"localhost:8001"),
                ("host", b"localhost:8001"),
            ],
            Err(AmbiguousHost),
        );
        check(
            "duplicate differing host",
            Http,
            &[
                origin,
                ("host", b"localhost:8001"),
                ("host", b"evil.example"),
            ],
            Err(AmbiguousHost),
        );
        let invalid: &[(&str, &[u8])] = &[
            ("empty", b""),
            ("port only", b":8001"),
            ("empty port", b"localhost:"),
            ("out of range port", b"localhost:99999"),
            ("credentials", b"user:pass@localhost:8001"),
            ("absolute url", b"http://localhost:8001"),
            ("path", b"localhost:8001/form"),
            ("query", b"localhost:8001?x=1"),
            ("fragment", b"localhost:8001#x"),
            ("backslash", b"localhost:8001\\"),
            ("percent encoded host", b"local%68ost:8001"),
            ("comma list", b"localhost:8001,evil.example"),
            ("inner space", b"local host:8001"),
            ("trailing space", b"localhost:8001 "),
            ("obs text byte", b"localhost:8001\xff"),
            ("unbracketed ipv6", b"::1:8001"),
        ];
        for (name, host) in invalid {
            check(name, Http, &[origin, ("host", host)], Err(InvalidHost));
        }
    }
}
