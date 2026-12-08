use axum::http::{header, HeaderMap, StatusCode};

use crate::custom_error::ScratchError;

pub(crate) fn require_secure_exchange(headers: &HeaderMap) -> Result<(), ScratchError> {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let origin = origins.next().and_then(|value| value.to_str().ok());
    if origins.next().is_none() && origin.is_some_and(is_secure_browser_origin) {
        return Ok(());
    }
    Err(ScratchError::new(
        StatusCode::FORBIDDEN,
        "Complete sign-in from an HTTPS Refact page or through a local SSH tunnel.".into(),
    ))
}

fn is_secure_browser_origin(value: &str) -> bool {
    if crate::host::auth_tokens::origin_is_trusted_ide_webview(value) {
        return true;
    }
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    if url.origin().ascii_serialization() != value {
        return false;
    }
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(url::Host::Domain("localhost")) => true,
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_callbacks_require_https_or_loopback_browser_origin() {
        let mut headers = HeaderMap::new();
        assert!(require_secure_exchange(&headers).is_err());
        for origin in [
            "https://refact.local",
            "http://127.0.0.1:8488",
            "http://localhost",
            "http://[::1]:8488",
            "http://refactai",
            "vscode-webview://refact-fixture",
        ] {
            headers.insert(header::ORIGIN, origin.parse().unwrap());
            assert!(require_secure_exchange(&headers).is_ok(), "{origin}");
        }
        for origin in [
            "http://refact.local:8488",
            "http://192.168.1.2",
            "http://localhost.attacker.test",
            "null",
        ] {
            headers.insert(header::ORIGIN, origin.parse().unwrap());
            assert!(require_secure_exchange(&headers).is_err(), "{origin}");
        }
    }
}
