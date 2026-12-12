pub mod browser_form;

use axum::http::{header, HeaderMap};

pub mod browser_origin;

pub fn origin_is_trusted_ide_webview(origin: &str) -> bool {
    let origin = origin.trim();
    if origin.eq_ignore_ascii_case("http://refactai")
        || origin.eq_ignore_ascii_case("https://refactai")
    {
        return true;
    }
    origin
        .split_once("://")
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("vscode-webview"))
        .map(|(_, host)| {
            !host.is_empty()
                && host
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        })
        .unwrap_or(false)
}

pub fn token_matches(provided: &str, expected: &str) -> bool {
    let provided = provided.as_bytes();
    let expected = expected.as_bytes();
    let mut diff = provided.len() ^ expected.len();
    for (index, right) in expected.iter().copied().enumerate() {
        let left = provided.get(index).copied().unwrap_or(0);
        diff |= usize::from(left ^ right);
    }
    diff == 0
}

pub fn bearer_token_from_headers(headers: &HeaderMap) -> Option<&str> {
    if has_multiple_authorization_headers(headers) {
        return None;
    }
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())?
        .trim();
    let mut parts = value.splitn(2, |ch: char| ch.is_ascii_whitespace());
    let scheme = parts.next()?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    let token = parts.next()?.trim();
    (!token.is_empty()).then_some(token)
}

pub fn has_multiple_authorization_headers(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    values.next().is_some() && values.next().is_some()
}
