use url::Url;

pub struct CallbackResponse {
    pub code: String,
    pub issuer: Option<String>,
}

pub fn parse_callback_url(
    input: &str,
    expected_redirect: &str,
    expected_state: &str,
) -> Result<CallbackResponse, String> {
    let invalid_url = || "Paste the full callback URL from the browser address bar".to_string();
    let input = input.trim();
    if input.len() > 16_384 || input.chars().any(char::is_whitespace) {
        return Err(invalid_url());
    }
    let (target, _) = input.split_once('?').ok_or_else(invalid_url)?;
    let url = Url::parse(input).map_err(|_| invalid_url())?;
    if target != expected_redirect || url.fragment().is_some() {
        return Err("OAuth callback URL does not match this sign-in".into());
    }

    let (mut code, mut state, mut issuer) = (None, None, None);
    for (name, value) in url.query_pairs() {
        let slot = match name.as_ref() {
            "code" => &mut code,
            "state" => &mut state,
            "iss" => &mut issuer,
            "error" => return Err("Authorization did not complete. Start sign-in again.".into()),
            _ => continue,
        };
        if slot.is_some() || value.trim().is_empty() {
            return Err("Invalid or repeated OAuth callback parameter".into());
        }
        *slot = Some(value.into_owned());
    }
    if state.as_deref() != Some(expected_state) {
        return Err("OAuth state does not match this sign-in".into());
    }
    Ok(CallbackResponse {
        code: code.ok_or_else(|| "OAuth callback has no authorization code".to_string())?,
        issuer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REDIRECT: &str = "http://localhost:1455/auth/callback";

    #[test]
    fn parses_code_and_issuer_from_the_matching_callback() {
        let input = format!("{REDIRECT}?code=a%2Bb&state=expected&iss=https%3A%2F%2Fissuer.test");
        let parsed = parse_callback_url(&input, REDIRECT, "expected").unwrap();
        assert_eq!(parsed.code, "a+b");
        assert_eq!(parsed.issuer.as_deref(), Some("https://issuer.test"));
    }

    #[test]
    fn rejects_wrong_redirect_state_and_ambiguous_response_without_echoing_input() {
        for input in [
            "http://localhost:1457/auth/callback?state=expected&code=secret",
            "http://localhost:1455/auth/other?state=expected&code=secret",
            "http://127.0.0.1:1455/auth/callback?state=expected&code=secret",
            "http://localhost:1455/auth/callback?state=other&code=secret",
            "http://localhost:1455/auth/callback?code=secret",
            "http://localhost:1455/auth/callback?state=expected&code=secret&%63ode=other",
            "http://localhost:1455/auth/callback?state=expected&state=expected&code=secret",
            "http://localhost:1455/auth/callback?state=expected&code=secret&iss=a&iss=b",
            "http://localhost:1455/auth/callback?state=expected&code=secret#error",
            "http://localhost:1455/auth/callback?state=expected&error=denied&code=secret",
        ] {
            let Err(error) = parse_callback_url(input, REDIRECT, "expected") else {
                panic!("accepted invalid callback: {input}");
            };
            assert!(!error.contains("secret"));
        }
    }
}
