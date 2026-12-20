use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, State};
use axum::http::{
    header, request::Parts, uri::Authority, HeaderMap, HeaderValue, Method, Request, StatusCode,
};
use axum::middleware::Next;
use axum::response::Response;

use crate::app_state::AppState;
use crate::host::{
    auth_tokens::{
        browser_origin::{ListenerAddr, TrustedTransport},
        origin_is_trusted_ide_webview, token_matches,
    },
    worker_forward::{worker_forward_token_from_env, WORKER_FORWARD_HEADER},
};

const FETCH_SITE: &str = "sec-fetch-site";

#[derive(Clone, Copy)]
struct Caller<'a> {
    peer: Option<SocketAddr>,
    bind_loopback: bool,
    transport: TrustedTransport,
    forward_token: Option<&'a str>,
}

pub(crate) fn check_request(app: &AppState, parts: &Parts) -> Result<(), Response> {
    check(app, &parts.headers, &parts.extensions, &parts.method)
}

fn check(
    app: &AppState,
    headers: &HeaderMap,
    extensions: &axum::http::Extensions,
    method: &Method,
) -> Result<(), Response> {
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0);
    let args = &app.gcx.cmdline;
    let bind_loopback = extensions
        .get::<ListenerAddr>()
        .map(|addr| addr.0.ip().is_loopback())
        .unwrap_or_else(|| {
            crate::http::resolve_http_bind_addr(
                args.http_host.as_deref(),
                args.inside_container,
                args.http_port,
            )
            .map_or(true, |addr| addr.ip().is_loopback())
        });
    require_trusted_caller(
        headers,
        Caller {
            peer,
            bind_loopback,
            transport: extensions
                .get::<TrustedTransport>()
                .copied()
                .unwrap_or(TrustedTransport::Http),
            forward_token: worker_forward_token_from_env(),
        },
        !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS),
    )
    .map_err(denied_response)
}

pub(in crate::http::routers::v1) fn denied_response(detail: &'static str) -> Response {
    super::error(StatusCode::FORBIDDEN, "untrusted_caller", detail)
}

pub(in crate::http::routers::v1) async fn layer<B>(
    State(app): State<AppState>,
    request: Request<B>,
    next: Next<B>,
) -> Response {
    match check(
        &app,
        request.headers(),
        request.extensions(),
        request.method(),
    ) {
        Ok(()) => next.run(request).await,
        Err(response) => response,
    }
}

fn require_trusted_caller(
    headers: &HeaderMap,
    caller: Caller<'_>,
    _mutation: bool,
) -> Result<(), &'static str> {
    let origin = one_header(headers, header::ORIGIN)?;
    let fetch_site = one_header(headers, FETCH_SITE)?;
    let host = one_header(headers, header::HOST)?;
    if origin == Some("null") {
        return Err("Opaque browser request Origin refused");
    }
    let same_origin_site = matches!(fetch_site, None | Some("same-origin" | "none"));
    let authority = host.map(parse_host).transpose()?;
    let host_loopback = authority
        .as_ref()
        .is_some_and(|host| loopback_host(host.host()));
    let forwarded = caller.peer.is_some_and(|peer| loopback_ip(peer.ip()))
        && caller.forward_token.is_some_and(|expected| {
            one_header(headers, WORKER_FORWARD_HEADER)
                .is_ok_and(|header| header.is_some_and(|value| token_matches(value, expected)))
        });
    let allowed_host = host_loopback || !caller.bind_loopback || forwarded;
    if authority.is_some() && !allowed_host {
        return Err("Untrusted browser request Host");
    }
    if origin.is_none() && fetch_site.is_none() {
        return Ok(());
    }
    let authority = authority.ok_or("Untrusted browser request Host")?;
    let Some(origin) = origin else {
        return same_origin_site
            .then_some(())
            .ok_or("Cross-origin browser request refused");
    };
    if origin_is_trusted_ide_webview(origin) {
        return (host_loopback || forwarded)
            .then_some(())
            .ok_or("Untrusted browser request Host");
    }
    let canonical = url::Url::parse(origin).ok().is_some_and(|url| {
        (url.scheme() == caller.transport.scheme() || forwarded && url.scheme() == "https")
            && url.origin().ascii_serialization() == origin
    });
    if !same_origin_site
        || !canonical
        || origin.split_once("://").map(|(_, authority)| authority) != Some(authority.as_str())
    {
        return Err("Untrusted browser request Origin");
    }
    Ok(())
}

pub fn daemon_host_trusted(
    headers: &HeaderMap,
    listener: IpAddr,
    authenticated: impl FnOnce() -> bool,
) -> bool {
    match one_header(headers, header::HOST) {
        Ok(None) => true,
        Ok(Some(host)) => parse_host(host).is_ok_and(|host| {
            loopback_host(host.host()) || (!loopback_ip(listener) && authenticated())
        }),
        Err(_) => false,
    }
}

fn parse_host(raw: &str) -> Result<Authority, &'static str> {
    raw.parse::<Authority>()
        .ok()
        .filter(|host| !host.as_str().contains('@'))
        .ok_or("Untrusted browser request Host")
}

fn loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(loopback_ip)
}

fn loopback_ip(ip: IpAddr) -> bool {
    ip.is_loopback()
        || matches!(ip, IpAddr::V6(ip) if ip.to_ipv4_mapped().is_some_and(|ip| ip.is_loopback()))
}

fn one_header(
    headers: &HeaderMap,
    name: impl axum::http::header::AsHeaderName,
) -> Result<Option<&str>, &'static str> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let first = values
        .next()
        .map(HeaderValue::to_str)
        .transpose()
        .map_err(|_| "Invalid browser request header")?;
    if values.next().is_some() {
        return Err("Duplicate browser request header");
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use hyper::{body::to_bytes, Body};
    use tower::ServiceExt;

    fn headers(
        host: &'static str,
        origin: Option<&'static str>,
        site: Option<&'static str>,
    ) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static(host));
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, HeaderValue::from_static(origin));
        }
        if let Some(site) = site {
            headers.insert(FETCH_SITE, HeaderValue::from_static(site));
        }
        headers
    }

    #[test]
    fn originless_browser_requests_still_require_a_trusted_host() {
        let caller = Caller {
            peer: Some("127.0.0.1:41213".parse().unwrap()),
            bind_loopback: true,
            transport: TrustedTransport::Http,
            forward_token: Some("private-marker"),
        };
        let mut r01 = headers("evil.example:8001", None, None);
        r01.insert(
            header::REFERER,
            HeaderValue::from_static("http://evil.example:8001/page"),
        );
        let post = headers("evil.example:8001", Some("http://evil.example:8001"), None);
        assert!(require_trusted_caller(&post, caller, true).is_err());
        assert!(require_trusted_caller(&r01, caller, false).is_err());
        assert!(require_trusted_caller(&HeaderMap::new(), caller, false).is_ok());
        let mut forwarded = r01.clone();
        forwarded.insert(
            WORKER_FORWARD_HEADER,
            HeaderValue::from_static("private-marker"),
        );
        assert!(require_trusted_caller(&forwarded, caller, false).is_ok());
        assert!(require_trusted_caller(
            &r01,
            Caller {
                bind_loopback: false,
                ..caller
            },
            false
        )
        .is_ok());
        let local = headers("localhost:8001", None, Some("same-origin"));
        assert!(require_trusted_caller(&local, caller, false).is_ok());
        let absent = HeaderMap::from_iter([(
            header::HeaderName::from_static(FETCH_SITE),
            HeaderValue::from_static("same-origin"),
        )]);
        assert!(require_trusted_caller(&absent, caller, false).is_err());
    }

    #[test]
    fn daemon_host_trust_follows_the_listener_and_the_credentials() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let mapped_loopback: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let wildcard: IpAddr = "0.0.0.0".parse().unwrap();
        let lan: IpAddr = "192.168.1.5".parse().unwrap();
        for (listener, host, authenticated, trusted) in [
            (loopback, "127.0.0.1:8488", false, true),
            (loopback, "localhost:8488", false, true),
            (loopback, "[::1]:8488", false, true),
            (loopback, "evil.example:8488", false, false),
            (loopback, "evil.example:8488", true, false),
            (loopback, "192.168.1.5:8488", true, false),
            (mapped_loopback, "evil.example:8488", true, false),
            (wildcard, "127.0.0.1:8488", false, true),
            (wildcard, "evil.example:8488", false, false),
            (wildcard, "192.168.1.5:8488", false, false),
            (wildcard, "evil.example:8488", true, true),
            (wildcard, "devbox.lan:8488", true, true),
            (wildcard, "user@devbox.lan", true, false),
            (lan, "devbox.lan:8488", true, true),
            (lan, "devbox.lan:8488", false, false),
        ] {
            assert_eq!(
                daemon_host_trusted(&headers(host, None, None), listener, || authenticated),
                trusted,
                "{listener} {host} authenticated={authenticated}"
            );
        }
        assert!(daemon_host_trusted(&HeaderMap::new(), loopback, || false));
        let mut duplicate = headers("127.0.0.1:8488", None, None);
        duplicate.append(header::HOST, HeaderValue::from_static("devbox.lan:8488"));
        assert!(!daemon_host_trusted(&duplicate, wildcard, || true));
    }

    #[test]
    fn implements_all_direct_ide_and_forwarded_origin_cases() {
        let loopback = Some("127.0.0.1:41213".parse().unwrap());
        let direct = Caller {
            peer: loopback,
            bind_loopback: true,
            transport: TrustedTransport::Http,
            forward_token: Some("private-marker"),
        };
        let lan_bind = Caller {
            bind_loopback: false,
            ..direct
        };
        let remote = Caller {
            peer: Some("192.0.2.1:41213".parse().unwrap()),
            ..direct
        };
        let tls = Caller {
            transport: TrustedTransport::Https,
            ..lan_bind
        };
        let lan = "devbox.lan:8001";
        let gui = "127.0.0.1:8001";
        for (mut headers, caller, supplied, allowed) in [
            (HeaderMap::new(), direct, None, true),
            (HeaderMap::new(), remote, None, true),
            (
                headers(lan, Some("https://devbox.lan:8001"), Some("same-origin")),
                tls,
                None,
                true,
            ),
            (
                headers(lan, Some("http://devbox.lan:8001"), Some("same-origin")),
                tls,
                None,
                false,
            ),
            (
                headers(lan, Some("https://devbox.lan:8001"), Some("same-origin")),
                lan_bind,
                None,
                false,
            ),
            (
                headers(gui, Some("http://127.0.0.1:8001"), Some("same-origin")),
                direct,
                None,
                true,
            ),
            (
                headers("localhost:8001", Some("http://localhost:8001"), None),
                direct,
                None,
                true,
            ),
            (
                headers("[::1]:8001", Some("http://[::1]:8001"), Some("none")),
                direct,
                None,
                true,
            ),
            (
                headers(
                    "127.0.0.1:8488",
                    Some("vscode-webview://abc-123"),
                    Some("cross-site"),
                ),
                direct,
                None,
                true,
            ),
            (
                headers(gui, Some("http://refactai"), Some("cross-site")),
                direct,
                None,
                true,
            ),
            (
                headers(lan, Some("http://devbox.lan:8001"), None),
                lan_bind,
                None,
                true,
            ),
            (
                headers(lan, Some("http://devbox.lan:8001"), Some("same-origin")),
                direct,
                Some("private-marker"),
                true,
            ),
            (
                headers(lan, Some("https://devbox.lan:8001"), Some("same-origin")),
                direct,
                Some("private-marker"),
                true,
            ),
            (
                headers(lan, Some("http://refactai"), Some("cross-site")),
                direct,
                Some("private-marker"),
                true,
            ),
            (
                headers(gui, Some("https://evil.example"), Some("cross-site")),
                direct,
                None,
                false,
            ),
            (headers(gui, Some("null"), None), direct, None, false),
            (
                headers(gui, Some("http://localhost:3000"), None),
                direct,
                None,
                false,
            ),
            (
                headers("evil.example:8001", Some("http://evil.example:8001"), None),
                direct,
                None,
                false,
            ),
            (headers(gui, None, Some("cross-site")), direct, None, false),
            (headers(gui, None, Some("same-site")), direct, None, false),
            (
                headers(gui, Some("http://refactai.evil.com"), Some("cross-site")),
                direct,
                None,
                false,
            ),
            (
                headers(lan, Some("http://refactai"), Some("cross-site")),
                lan_bind,
                None,
                false,
            ),
            (
                headers(lan, Some("http://devbox.lan:8001"), None),
                direct,
                Some("wrong-marker"),
                false,
            ),
            (
                headers(lan, Some("http://devbox.lan:8001"), None),
                remote,
                Some("private-marker"),
                false,
            ),
            (
                headers(gui, Some("http://127.0.0.1:8001/"), None),
                direct,
                None,
                false,
            ),
            (
                headers(gui, Some("http://127.0.0.1:8001"), Some("same-site")),
                direct,
                None,
                false,
            ),
        ] {
            if let Some(token) = supplied {
                headers.insert(WORKER_FORWARD_HEADER, HeaderValue::from_static(token));
            }
            assert_eq!(
                require_trusted_caller(&headers, caller, true).is_ok(),
                allowed
            );
        }
        for name in [
            header::HOST,
            header::ORIGIN,
            header::HeaderName::from_static(FETCH_SITE),
        ] {
            let mut headers = headers(gui, Some("http://127.0.0.1:8001"), Some("same-origin"));
            headers.append(name.clone(), headers[&name].clone());
            assert!(
                require_trusted_caller(&headers, direct, true).is_err(),
                "duplicate {name}"
            );
            headers.insert(name, HeaderValue::from_bytes(&[0xff]).unwrap());
            assert!(require_trusted_caller(&headers, direct, true).is_err());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn input_rejects_cross_site_before_the_body_is_read() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let router = crate::http::routers::make_refact_http_server(app);
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/browser/project/input")
            .header(header::HOST, "127.0.0.1:8123")
            .header(header::ORIGIN, "https://evil.example")
            .header(FETCH_SITE, "cross-site")
            .extension(ConnectInfo(
                "127.0.0.1:42356".parse::<SocketAddr>().unwrap(),
            ))
            .body(Body::wrap_stream(futures::stream::poll_fn(
                |_cx| -> std::task::Poll<Option<Result<&'static str, std::io::Error>>> {
                    panic!("guard must reject before polling body")
                },
            )))
            .unwrap();
        let response = router.oneshot(request).await.unwrap().into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let value: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap();
        assert_eq!(value["code"], "untrusted_caller");
    }
}
