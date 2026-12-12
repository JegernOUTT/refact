use std::error::Error;
use std::fmt;

use axum::http::{header, HeaderMap, HeaderValue};

pub const BROWSER_SESSION_COOKIE: &str = "refact_session";

const TOKEN_HEX_LEN: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionCookieTransport {
    Http,
    TrustedHttps,
}

pub struct BrowserSessionToken(String);

#[derive(Debug)]
pub enum BrowserSessionCookie {
    Missing,
    Invalid,
    Valid(BrowserSessionToken),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidBrowserSessionToken;

impl BrowserSessionToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BrowserSessionToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BrowserSessionToken(..)")
    }
}

impl fmt::Display for InvalidBrowserSessionToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("browser session token must be 64 lowercase hex characters")
    }
}

impl Error for InvalidBrowserSessionToken {}

pub fn browser_session_from_headers(headers: &HeaderMap) -> BrowserSessionCookie {
    let mut entries = headers
        .get_all(header::COOKIE)
        .iter()
        .flat_map(|line| line.as_bytes().split(|byte| *byte == b';'))
        .filter_map(session_cookie_value);
    match (entries.next(), entries.next()) {
        (None, _) => BrowserSessionCookie::Missing,
        (Some(value), None) => match parse_token(value) {
            Ok(token) => BrowserSessionCookie::Valid(token),
            Err(InvalidBrowserSessionToken) => BrowserSessionCookie::Invalid,
        },
        (Some(_), Some(_)) => BrowserSessionCookie::Invalid,
    }
}

pub fn issue_browser_session_cookie(
    token: &str,
    transport: SessionCookieTransport,
) -> Result<HeaderValue, InvalidBrowserSessionToken> {
    let token = parse_token(token.as_bytes())?;
    let mut value = HeaderValue::from_str(&format!(
        "{BROWSER_SESSION_COOKIE}={}; Path=/; HttpOnly; SameSite=Strict; Max-Age=315360000{}",
        token.as_str(),
        secure_attribute(transport),
    ))
    .map_err(|_| InvalidBrowserSessionToken)?;
    value.set_sensitive(true);
    Ok(value)
}

pub fn clear_browser_session_cookie(transport: SessionCookieTransport) -> HeaderValue {
    HeaderValue::from_static(match transport {
        SessionCookieTransport::Http => {
            "refact_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
        }
        SessionCookieTransport::TrustedHttps => {
            "refact_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Secure"
        }
    })
}

fn session_cookie_value(entry: &[u8]) -> Option<&[u8]> {
    let entry = entry.trim_ascii();
    match entry.iter().position(|byte| *byte == b'=') {
        Some(split) if entry[..split].trim_ascii() == BROWSER_SESSION_COOKIE.as_bytes() => {
            Some(if split == BROWSER_SESSION_COOKIE.len() {
                &entry[split + 1..]
            } else {
                &[]
            })
        }
        Some(_) => None,
        None => (entry == BROWSER_SESSION_COOKIE.as_bytes()).then_some(&[][..]),
    }
}

fn parse_token(value: &[u8]) -> Result<BrowserSessionToken, InvalidBrowserSessionToken> {
    if value.len() != TOKEN_HEX_LEN
        || !value
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(InvalidBrowserSessionToken);
    }
    Ok(BrowserSessionToken(
        value.iter().copied().map(char::from).collect(),
    ))
}

fn secure_attribute(transport: SessionCookieTransport) -> &'static str {
    match transport {
        SessionCookieTransport::Http => "",
        SessionCookieTransport::TrustedHttps => "; Secure",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const OTHER_TOKEN: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const ISSUED_HTTP: &str = "refact_session=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef; Path=/; HttpOnly; SameSite=Strict; Max-Age=315360000";

    fn cookie_headers(lines: &[&[u8]]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for line in lines {
            headers.append(header::COOKIE, HeaderValue::from_bytes(line).unwrap());
        }
        headers
    }

    fn session(headers: &HeaderMap) -> Option<String> {
        match browser_session_from_headers(headers) {
            BrowserSessionCookie::Valid(token) => Some(token.as_str().to_owned()),
            _ => None,
        }
    }

    fn assert_missing(headers: &HeaderMap) {
        let parsed = browser_session_from_headers(headers);
        assert!(
            matches!(parsed, BrowserSessionCookie::Missing),
            "{headers:?} gave {parsed:?}"
        );
    }

    fn assert_invalid(headers: &HeaderMap) {
        let parsed = browser_session_from_headers(headers);
        assert!(
            matches!(parsed, BrowserSessionCookie::Invalid),
            "{headers:?} gave {parsed:?}"
        );
    }

    #[test]
    fn the_session_is_found_among_unrelated_cookies_on_several_header_lines() {
        let headers = cookie_headers(&[
            b"theme=dark; refact_daemon_auth=4f1c8a8e-2d0b-4c1e-9a55-0c8f1b6a7d21",
            format!("a=1;refact_session={TOKEN} ; b=\"quoted\"").as_bytes(),
            b"lang=en; flag",
        ]);
        assert_eq!(session(&headers).as_deref(), Some(TOKEN));

        let single = cookie_headers(&[format!("refact_session={OTHER_TOKEN}").as_bytes()]);
        assert_eq!(session(&single).as_deref(), Some(OTHER_TOKEN));

        let non_ascii_neighbour =
            cookie_headers(&[format!("name=café; refact_session={TOKEN}").as_bytes()]);
        assert_eq!(session(&non_ascii_neighbour).as_deref(), Some(TOKEN));
    }

    #[test]
    fn requests_without_the_session_cookie_are_missing() {
        assert_missing(&HeaderMap::new());
        assert_missing(&cookie_headers(&[b""]));
        assert_missing(&cookie_headers(&[b"theme=dark; lang=en", b";;"]));
        for name in [
            "REFACT_SESSION",
            "Refact_Session",
            "refact_sessions",
            "xrefact_session",
            "refact-session",
            "refact_session_id",
        ] {
            assert_missing(&cookie_headers(&[format!("{name}={TOKEN}").as_bytes()]));
        }
    }

    #[test]
    fn daemon_credentials_and_bearer_tokens_are_not_browser_sessions() {
        assert_missing(&cookie_headers(&[
            format!("refact_daemon_auth={TOKEN}").as_bytes()
        ]));
        assert_missing(&cookie_headers(&[format!(
            "refact_daemon_auth=project:abc:{TOKEN}"
        )
        .as_bytes()]));

        let mut bearer = HeaderMap::new();
        bearer.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
        );
        assert_missing(&bearer);

        bearer.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("refact_session={OTHER_TOKEN}")).unwrap(),
        );
        assert_eq!(session(&bearer).as_deref(), Some(OTHER_TOKEN));
    }

    #[test]
    fn malformed_session_values_are_invalid() {
        let upper = TOKEN.to_ascii_uppercase();
        let one_upper = format!("{}A", &TOKEN[..63]);
        let short = &TOKEN[..63];
        let long = format!("{TOKEN}0");
        let doubled = format!("{TOKEN}{TOKEN}");
        let non_hex = format!("{}g", &TOKEN[..63]);
        let quoted = format!("\"{TOKEN}\"");
        let inner_space = format!("{} {}", &TOKEN[..32], &TOKEN[32..]);
        let raw_bytes = &TOKEN[..32];
        for value in [
            upper.as_str(),
            one_upper.as_str(),
            short,
            long.as_str(),
            doubled.as_str(),
            non_hex.as_str(),
            quoted.as_str(),
            inner_space.as_str(),
            raw_bytes,
            "",
        ] {
            assert_invalid(&cookie_headers(&[format!(
                "theme=dark; refact_session={value}; lang=en"
            )
            .as_bytes()]));
        }
        assert_invalid(&cookie_headers(&[b"theme=dark; refact_session"]));
        assert_invalid(&cookie_headers(&[format!(
            "refact_session={}é",
            &TOKEN[..62]
        )
        .as_bytes()]));
    }

    #[test]
    fn whitespace_may_separate_pairs_but_cannot_pad_the_session_assignment() {
        let valid = format!("refact_session={TOKEN}");
        let pair = format!("theme=dark; \t{valid} \t; a=1");
        assert_eq!(
            session(&cookie_headers(&[pair.as_bytes()])).as_deref(),
            Some(TOKEN)
        );
        for gap in [" ", "\t", " \t"] {
            for malformed in [
                format!("refact_session{gap}={TOKEN}"),
                format!("refact_session={gap}{TOKEN}"),
            ] {
                assert_invalid(&cookie_headers(&[malformed.as_bytes()]));
                assert_invalid(&cookie_headers(&[valid.as_bytes(), malformed.as_bytes()]));
                assert_invalid(&cookie_headers(&[
                    format!("{malformed}; {valid}").as_bytes()
                ]));
            }
        }
    }

    #[test]
    fn duplicate_session_entries_are_invalid_even_across_header_lines() {
        let entry = format!("refact_session={TOKEN}");
        let other = format!("refact_session={OTHER_TOKEN}");
        assert_invalid(&cookie_headers(&[format!("{entry}; {entry}").as_bytes()]));
        assert_invalid(&cookie_headers(&[entry.as_bytes(), entry.as_bytes()]));
        assert_invalid(&cookie_headers(&[
            format!("a=1; {entry}").as_bytes(),
            format!("b=2; {other}").as_bytes(),
        ]));
        assert_invalid(&cookie_headers(&[entry.as_bytes(), b"refact_session=bad"]));
        assert_invalid(&cookie_headers(&[b"refact_session", entry.as_bytes()]));
    }

    #[test]
    fn issued_cookies_carry_the_exact_scope_and_secure_only_for_trusted_https() {
        let http = issue_browser_session_cookie(TOKEN, SessionCookieTransport::Http).unwrap();
        assert_eq!(http.to_str().unwrap(), ISSUED_HTTP);
        assert!(http.is_sensitive());

        let https =
            issue_browser_session_cookie(TOKEN, SessionCookieTransport::TrustedHttps).unwrap();
        assert_eq!(https.to_str().unwrap(), format!("{ISSUED_HTTP}; Secure"));
        assert!(https.is_sensitive());

        let mut response = HeaderMap::new();
        response.insert(header::SET_COOKIE, http);
        let issued = response.get(header::SET_COOKIE).unwrap().to_str().unwrap();
        let request = cookie_headers(&[issued.split(';').next().unwrap().as_bytes()]);
        assert_eq!(session(&request).as_deref(), Some(TOKEN));
    }

    #[test]
    fn cleared_cookies_keep_the_name_and_scope_with_zero_max_age() {
        let http = clear_browser_session_cookie(SessionCookieTransport::Http);
        assert_eq!(
            http.to_str().unwrap(),
            "refact_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
        );
        let https = clear_browser_session_cookie(SessionCookieTransport::TrustedHttps);
        assert_eq!(
            https.to_str().unwrap(),
            "refact_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Secure"
        );
    }

    #[test]
    fn invalid_or_header_unsafe_tokens_are_refused_without_echoing_them() {
        let upper = TOKEN.to_ascii_uppercase();
        let injected = format!("{}\r\nSet-Cookie: evil=1", &TOKEN[..40]);
        let separator = format!("{};Domain=evil", &TOKEN[..50]);
        let padded = format!(" {TOKEN}");
        let non_ascii = format!("{}é", &TOKEN[..62]);
        for token in [
            upper.as_str(),
            &TOKEN[..63],
            injected.as_str(),
            separator.as_str(),
            padded.as_str(),
            non_ascii.as_str(),
            "",
        ] {
            for transport in [
                SessionCookieTransport::Http,
                SessionCookieTransport::TrustedHttps,
            ] {
                let error = issue_browser_session_cookie(token, transport).unwrap_err();
                assert_eq!(error, InvalidBrowserSessionToken);
                assert_eq!(
                    error.to_string(),
                    "browser session token must be 64 lowercase hex characters"
                );
                assert_eq!(format!("{error:?}"), "InvalidBrowserSessionToken");
            }
        }
    }

    #[test]
    fn debugging_secret_bearing_values_is_redacted() {
        let issued = issue_browser_session_cookie(TOKEN, SessionCookieTransport::Http).unwrap();
        assert_eq!(format!("{issued:?}"), "Sensitive");
        let mut response = HeaderMap::new();
        response.insert(header::SET_COOKIE, issued);
        assert!(!format!("{response:?}").contains(TOKEN));

        let parsed =
            browser_session_from_headers(&cookie_headers(&[
                format!("refact_session={TOKEN}").as_bytes()
            ]));
        let rendered = format!("{parsed:?}");
        assert_eq!(rendered, "Valid(BrowserSessionToken(..))");
        assert!(!rendered.contains(TOKEN));
    }
}
