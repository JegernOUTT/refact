use std::error::Error;
use std::fmt;

use axum::http::{header, HeaderMap};
use hyper::body::{Bytes, HttpBody};

pub const SIGN_IN_FORM_MAX_BYTES: usize = 3 * 4096 + 512;

const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";

pub struct SignInForm {
    username: String,
    password: String,
}

pub struct ResetForm {
    password: String,
}

impl ResetForm {
    pub fn password(&self) -> &str {
        &self.password
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInFormError {
    UnsupportedContentType,
    TooLarge,
    Unreadable,
    Malformed,
    InvalidUtf8,
    UnknownField,
    DuplicateField,
    MissingField,
}

impl SignInForm {
    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn password(&self) -> &str {
        &self.password
    }
}

impl fmt::Debug for SignInForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SignInForm(..)")
    }
}

impl fmt::Display for SignInFormError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedContentType => {
                "sign-in form must be sent as application/x-www-form-urlencoded"
            }
            Self::TooLarge => "sign-in form body is too large",
            Self::Unreadable => "sign-in form body could not be read",
            Self::Malformed => "sign-in form body is not valid URL encoding",
            Self::InvalidUtf8 => "sign-in form field is not valid UTF-8",
            Self::UnknownField => "sign-in form has an unexpected field",
            Self::DuplicateField => "sign-in form repeats a field",
            Self::MissingField => "sign-in form needs a username and a password",
        })
    }
}

impl Error for SignInFormError {}

pub fn parse_sign_in_form(headers: &HeaderMap, body: &[u8]) -> Result<SignInForm, SignInFormError> {
    check_content_type(headers)?;
    if body.len() > SIGN_IN_FORM_MAX_BYTES {
        return Err(SignInFormError::TooLarge);
    }
    decode_sign_in(body)
}

pub async fn read_sign_in_form<B>(
    headers: &HeaderMap,
    body: B,
) -> Result<SignInForm, SignInFormError>
where
    B: HttpBody<Data = Bytes> + Unpin,
{
    decode_sign_in(&read_body(headers, body).await?)
}

pub async fn read_reset_form<B>(headers: &HeaderMap, body: B) -> Result<ResetForm, SignInFormError>
where
    B: HttpBody<Data = Bytes> + Unpin,
{
    let (username, password) = decode_fields(&read_body(headers, body).await?)?;
    if username.is_some() {
        return Err(SignInFormError::UnknownField);
    }
    Ok(ResetForm {
        password,
    })
}

pub async fn read_resume_form<B>(headers: &HeaderMap, body: B) -> Result<bool, SignInFormError>
where
    B: HttpBody<Data = Bytes> + Unpin,
{
    Ok(read_body(headers, body).await?.as_slice() == b"action=resume")
}

async fn read_body<B>(headers: &HeaderMap, mut body: B) -> Result<Vec<u8>, SignInFormError>
where
    B: HttpBody<Data = Bytes> + Unpin,
{
    check_content_type(headers)?;
    if body.size_hint().lower() > SIGN_IN_FORM_MAX_BYTES as u64 {
        return Err(SignInFormError::TooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|_| SignInFormError::Unreadable)?;
        if chunk.len() > SIGN_IN_FORM_MAX_BYTES - bytes.len() {
            return Err(SignInFormError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn check_content_type(headers: &HeaderMap) -> Result<(), SignInFormError> {
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Err(SignInFormError::UnsupportedContentType);
    };
    let value = value
        .to_str()
        .map_err(|_| SignInFormError::UnsupportedContentType)?;
    let essence = match value.split_once(';') {
        None => value,
        Some((essence, parameter)) => {
            let (name, charset) = parameter
                .split_once('=')
                .ok_or(SignInFormError::UnsupportedContentType)?;
            let charset = charset.trim();
            let utf8 =
                charset.eq_ignore_ascii_case("utf-8") || charset.eq_ignore_ascii_case("\"utf-8\"");
            if !name.trim().eq_ignore_ascii_case("charset") || !utf8 {
                return Err(SignInFormError::UnsupportedContentType);
            }
            essence
        }
    };
    if essence.trim().eq_ignore_ascii_case(FORM_CONTENT_TYPE) {
        Ok(())
    } else {
        Err(SignInFormError::UnsupportedContentType)
    }
}

fn decode_sign_in(body: &[u8]) -> Result<SignInForm, SignInFormError> {
    let (username, password) = decode_fields(body)?;
    Ok(SignInForm {
        username: username.ok_or(SignInFormError::MissingField)?,
        password,
    })
}

fn decode_fields(body: &[u8]) -> Result<(Option<String>, String), SignInFormError> {
    let mut username = None;
    let mut password = None;
    if !body.is_empty() {
        for field in body.split(|byte| *byte == b'&') {
            let split = field
                .iter()
                .position(|byte| *byte == b'=')
                .ok_or(SignInFormError::Malformed)?;
            let name = decode_component(&field[..split])?;
            let value = decode_component(&field[split + 1..])?;
            let slot = match name.as_str() {
                "username" => &mut username,
                "password" => &mut password,
                _ => return Err(SignInFormError::UnknownField),
            };
            if slot.replace(value).is_some() {
                return Err(SignInFormError::DuplicateField);
            }
        }
    }
    Ok((username, password.ok_or(SignInFormError::MissingField)?))
}

fn decode_component(encoded: &[u8]) -> Result<String, SignInFormError> {
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut bytes = encoded.iter().copied();
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'+' => b' ',
            b'%' => {
                let high = bytes
                    .next()
                    .and_then(hex_digit)
                    .ok_or(SignInFormError::Malformed)?;
                let low = bytes
                    .next()
                    .and_then(hex_digit)
                    .ok_or(SignInFormError::Malformed)?;
                (high << 4) | low
            }
            byte => byte,
        });
    }
    String::from_utf8(decoded).map_err(|_| SignInFormError::InvalidUtf8)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use axum::http::HeaderValue;
    use futures::stream::{self, StreamExt};
    use hyper::body::SizeHint;
    use hyper::Body;
    use url::form_urlencoded;

    use super::*;

    const SECRET: &str = "Tr0ub4dor&3 é🔑";
    const PREFIX: &[u8] = b"username=ada&password=";

    struct UnreadBody(SizeHint);

    impl HttpBody for UnreadBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_data(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Bytes, Infallible>>> {
            panic!("the body was read")
        }

        fn poll_trailers(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Result<Option<HeaderMap>, Infallible>> {
            panic!("the body was read")
        }

        fn size_hint(&self) -> SizeHint {
            self.0.clone()
        }
    }

    fn headers_with(content_types: &[&[u8]]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, HeaderValue::from_static("text/html"));
        for value in content_types {
            headers.append(
                header::CONTENT_TYPE,
                HeaderValue::from_bytes(value).unwrap(),
            );
        }
        headers
    }

    fn form_headers() -> HeaderMap {
        headers_with(&[b"application/x-www-form-urlencoded"])
    }

    fn browser_encoded(fields: &[(&str, &str)]) -> Vec<u8> {
        form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish()
            .into_bytes()
    }

    fn padded_form(len: usize) -> Vec<u8> {
        let mut body = PREFIX.to_vec();
        body.resize(len, b'x');
        body
    }

    fn chunked(body: &[u8], chunk_len: usize) -> Body {
        let chunks: Vec<Result<Bytes, Infallible>> = body
            .chunks(chunk_len)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        Body::wrap_stream(stream::iter(chunks))
    }

    fn parsed(body: &[u8]) -> Result<SignInForm, SignInFormError> {
        parse_sign_in_form(&form_headers(), body)
    }

    fn credentials(body: &[u8]) -> (String, String) {
        let form = parsed(body).unwrap();
        (form.username().to_owned(), form.password().to_owned())
    }

    fn assert_refused(bodies: &[&[u8]], expected: SignInFormError) {
        for (index, body) in bodies.iter().enumerate() {
            assert_eq!(parsed(body).err(), Some(expected), "case {index}");
        }
    }

    #[test]
    fn browser_encoded_credentials_decode_to_the_exact_typed_values() {
        let passwords = [
            "correct horse battery staple",
            "  leading and trailing  ",
            "plus+percent%amp&eq=semi;",
            "%41 stays literal",
            "tab\tnew\nline\r\n",
            "é composed and e\u{301} decomposed",
            "日本語のパスワード🔑",
            "\u{0}nul",
            SECRET,
            "",
        ];
        for password in passwords {
            for body in [
                browser_encoded(&[("username", "ada.lovelace"), ("password", password)]),
                browser_encoded(&[("password", password), ("username", "ada.lovelace")]),
            ] {
                assert_eq!(
                    credentials(&body),
                    ("ada.lovelace".to_owned(), password.to_owned())
                );
            }
        }

        let hand_encoded: [(&[u8], &str, &str); 6] = [
            (
                b"username=Ada+L&password=p%40ss+w%2Brd%25%20%c3%a9%C3%A9%F0%9F%94%91",
                "Ada L",
                "p@ss w+rd% éé🔑",
            ),
            (b"username=ada&password=a=b==", "ada", "a=b=="),
            (
                b"username=%E5%B1%B1&password=raw caf\xC3\xA9",
                "山",
                "raw café",
            ),
            (b"user%6Eame=ada&pass%77ord=x", "ada", "x"),
            (b"username=++&password=+%2B+", "  ", " + "),
            (b"username=&password=", "", ""),
        ];
        for (body, username, password) in hand_encoded {
            assert_eq!(
                credentials(body),
                (username.to_owned(), password.to_owned())
            );
        }
    }

    #[test]
    fn url_encoded_content_types_are_accepted_with_an_optional_utf8_charset() {
        let body = browser_encoded(&[("username", "ada"), ("password", SECRET)]);
        let accepted: [&[u8]; 6] = [
            b"application/x-www-form-urlencoded",
            b"Application/X-WWW-Form-URLEncoded",
            b" application/x-www-form-urlencoded ",
            b"application/x-www-form-urlencoded; charset=UTF-8",
            b"application/x-www-form-urlencoded;charset=utf-8",
            b"application/x-www-form-urlencoded; Charset=\"UTF-8\"",
        ];
        for content_type in accepted {
            let form = parse_sign_in_form(&headers_with(&[content_type]), &body)
                .unwrap_or_else(|err| panic!("{content_type:?} gave {err:?}"));
            assert_eq!((form.username(), form.password()), ("ada", SECRET));
        }
    }

    #[test]
    fn missing_repeated_and_other_content_types_are_unsupported() {
        let body = browser_encoded(&[("username", "ada"), ("password", SECRET)]);
        let refused: [&[&[u8]]; 18] = [
            &[],
            &[b""],
            &[
                b"application/x-www-form-urlencoded",
                b"application/x-www-form-urlencoded",
            ],
            &[b"application/x-www-form-urlencoded", b"text/plain"],
            &[b"multipart/form-data; boundary=----refact"],
            &[b"application/json"],
            &[b"text/plain"],
            &[b"text/plain;charset=UTF-8"],
            &[b"application/x-www-form-urlencoded-extra"],
            &[b"application/x-www-form-urlencoded, text/plain"],
            &[b"application/*"],
            &[b"application/x-www-form-urlencoded; charset=iso-8859-1"],
            &[b"application/x-www-form-urlencoded; charset=utf-16"],
            &[b"application/x-www-form-urlencoded; charset=UTF-8; charset=utf-8"],
            &[b"application/x-www-form-urlencoded; charset=\"utf-8"],
            &[b"application/x-www-form-urlencoded; boundary=x"],
            &[b"application/x-www-form-urlencoded; charset"],
            &[b"application/x-www-form-urlencoded\xFF"],
        ];
        for content_types in refused {
            assert_eq!(
                parse_sign_in_form(&headers_with(content_types), &body).err(),
                Some(SignInFormError::UnsupportedContentType),
                "{content_types:?}"
            );
        }
    }

    #[test]
    fn invalid_and_truncated_encodings_are_malformed() {
        assert_refused(
            &[
                b"username=ada&password=%",
                b"username=ada&password=%4",
                b"username=ada&password=abc%2",
                b"username=ada&password=%zz",
                b"username=ada&password=%g1",
                b"username=ada&password=%1g",
                b"username=ada&password=%%41",
                b"username=ada&password=% 41",
                b"username=ada&password=%+41",
                b"user%6=ada&password=x",
                b"username=ada&password",
                b"username&password=x",
                b"username=ada&&password=x",
                b"username=ada&password=x&",
                b"&username=ada&password=x",
                b"&",
            ],
            SignInFormError::Malformed,
        );
    }

    #[test]
    fn decoded_fields_must_be_valid_utf8() {
        assert_refused(
            &[
                b"username=ada&password=%FF",
                b"username=ada&password=%C3",
                b"username=ada&password=caf%C3",
                b"username=ada&password=%C3%28",
                b"username=ada&password=%E2%82",
                b"username=ada&password=%F0%9F%94",
                b"username=ada&password=%ED%A0%80",
                b"username=ada&password=%C0%AF",
                b"username=ada&password=raw\xFF",
                b"username=%FF&password=x",
                b"user%FFname=ada&password=x",
            ],
            SignInFormError::InvalidUtf8,
        );
    }

    #[test]
    fn only_one_username_and_one_password_are_accepted() {
        assert_refused(
            &[
                b"username=ada&username=ada&password=x",
                b"username=ada&password=x&password=x",
                b"username=ada&password=x&password=y",
                b"password=&username=ada&password=x",
                b"username=ada&password=x&user%6Eame=eve",
                b"username=ada&password=x&pass%77ord=y",
            ],
            SignInFormError::DuplicateField,
        );
        assert_refused(
            &[
                b"username=ada&password=x&remember=1",
                b"Username=ada&password=x",
                b"username=ada&PASSWORD=x",
                b"user+name=ada&password=x",
                b"username%20=ada&password=x",
                b"username=ada&password=x&=",
                b"username=ada&password=x&submit=Sign+in",
                b"csrf=1&username=ada&password=x",
            ],
            SignInFormError::UnknownField,
        );
        assert_refused(
            &[
                b"",
                b"username=ada",
                b"password=x",
                &browser_encoded(&[("username", "ada")]),
                &browser_encoded(&[("password", SECRET)]),
            ],
            SignInFormError::MissingField,
        );
    }

    #[test]
    fn byte_input_up_to_the_bound_is_read_and_larger_input_is_refused() {
        let (username, password) = credentials(&padded_form(SIGN_IN_FORM_MAX_BYTES));
        assert_eq!(username, "ada");
        assert_eq!(password, "x".repeat(SIGN_IN_FORM_MAX_BYTES - PREFIX.len()));

        assert_refused(
            &[
                &padded_form(SIGN_IN_FORM_MAX_BYTES + 1),
                &padded_form(16 * SIGN_IN_FORM_MAX_BYTES),
                &vec![b'%'; SIGN_IN_FORM_MAX_BYTES + 1],
            ],
            SignInFormError::TooLarge,
        );
        assert_eq!(
            parse_sign_in_form(&HeaderMap::new(), &padded_form(SIGN_IN_FORM_MAX_BYTES + 1)).err(),
            Some(SignInFormError::UnsupportedContentType)
        );
    }

    #[tokio::test]
    async fn the_reader_checks_the_type_and_declared_size_before_reading() {
        assert_eq!(
            read_sign_in_form(&headers_with(&[]), UnreadBody(SizeHint::with_exact(10)))
                .await
                .err(),
            Some(SignInFormError::UnsupportedContentType)
        );
        assert_eq!(
            read_sign_in_form(
                &headers_with(&[b"application/json"]),
                UnreadBody(SizeHint::new())
            )
            .await
            .err(),
            Some(SignInFormError::UnsupportedContentType)
        );
        let mut open_ended = SizeHint::new();
        open_ended.set_lower(SIGN_IN_FORM_MAX_BYTES as u64 + 1);
        for declared in [
            SizeHint::with_exact(SIGN_IN_FORM_MAX_BYTES as u64 + 1),
            open_ended,
        ] {
            assert_eq!(
                read_sign_in_form(&form_headers(), UnreadBody(declared))
                    .await
                    .err(),
                Some(SignInFormError::TooLarge)
            );
        }
        assert_eq!(
            read_sign_in_form(
                &form_headers(),
                Body::from(padded_form(SIGN_IN_FORM_MAX_BYTES + 1))
            )
            .await
            .err(),
            Some(SignInFormError::TooLarge)
        );
    }

    #[tokio::test]
    async fn the_reader_joins_chunks_before_decoding_up_to_the_bound() {
        let split_escapes = [
            &b"pass"[..],
            b"word=caf%C",
            b"3%A9+%F0%9F",
            b"%94%91&user",
            b"name=ada",
        ];
        let chunks: Vec<Result<Bytes, Infallible>> = split_escapes
            .into_iter()
            .map(|chunk| Ok(Bytes::from_static(chunk)))
            .collect();
        let form = read_sign_in_form(&form_headers(), Body::wrap_stream(stream::iter(chunks)))
            .await
            .unwrap();
        assert_eq!((form.username(), form.password()), ("ada", "café 🔑"));

        let form = read_sign_in_form(
            &form_headers(),
            Body::from(padded_form(SIGN_IN_FORM_MAX_BYTES)),
        )
        .await
        .unwrap();
        assert_eq!(form.password().len(), SIGN_IN_FORM_MAX_BYTES - PREFIX.len());

        for chunk_len in [1000, 1024, SIGN_IN_FORM_MAX_BYTES] {
            let form = read_sign_in_form(
                &form_headers(),
                chunked(&padded_form(SIGN_IN_FORM_MAX_BYTES), chunk_len),
            )
            .await
            .unwrap_or_else(|err| panic!("{chunk_len} gave {err:?}"));
            assert_eq!(form.password().len(), SIGN_IN_FORM_MAX_BYTES - PREFIX.len());
            assert_eq!(
                read_sign_in_form(
                    &form_headers(),
                    chunked(&padded_form(SIGN_IN_FORM_MAX_BYTES + 1), chunk_len),
                )
                .await
                .err(),
                Some(SignInFormError::TooLarge),
                "{chunk_len}"
            );
        }

        assert_eq!(
            read_sign_in_form(&form_headers(), chunked(b"username=ada&password=%F", 4))
                .await
                .err(),
            Some(SignInFormError::Malformed)
        );
    }

    #[tokio::test]
    async fn an_unannounced_huge_body_is_abandoned_once_it_passes_the_bound() {
        const CHUNK: usize = 1024;
        const CHUNKS: usize = 64 * SIGN_IN_FORM_MAX_BYTES / CHUNK;
        let pulled = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&pulled);
        let huge = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(PREFIX)) }).chain(
            stream::repeat_with(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(Bytes::from_static(&[b'x'; CHUNK]))
            })
            .take(CHUNKS),
        );
        let body = Body::wrap_stream(huge);
        assert_eq!(body.size_hint().lower(), 0);
        let result = read_sign_in_form(&form_headers(), body).await;
        assert_eq!(result.err(), Some(SignInFormError::TooLarge));
        let pulled = pulled.load(Ordering::SeqCst);
        assert!(
            pulled <= SIGN_IN_FORM_MAX_BYTES / CHUNK + 1,
            "pulled {pulled} of {CHUNKS} chunks"
        );
    }

    #[tokio::test]
    async fn a_failing_body_is_unreadable_without_revealing_its_error() {
        let failing = stream::iter([
            Ok(Bytes::from_static(b"username=ada&pass")),
            Err(io::Error::new(io::ErrorKind::ConnectionReset, SECRET)),
        ]);
        let err = read_sign_in_form(&form_headers(), Body::wrap_stream(failing))
            .await
            .unwrap_err();
        assert_eq!(err, SignInFormError::Unreadable);
        assert!(!format!("{err} {err:?}").contains("Tr0ub4dor"));
    }

    #[test]
    fn diagnostics_never_reveal_submitted_credentials() {
        let form = parsed(&browser_encoded(&[
            ("username", "secret-username"),
            ("password", SECRET),
        ]))
        .unwrap();
        assert_eq!(format!("{form:?}"), "SignInForm(..)");
        assert_eq!(format!("{form:#?}"), "SignInForm(..)");

        let encoded: String = form_urlencoded::byte_serialize(SECRET.as_bytes()).collect();
        let mut oversized = format!("username=ada&password={encoded}").into_bytes();
        oversized.resize(SIGN_IN_FORM_MAX_BYTES + 1, b'x');
        let refusals = [
            (
                headers_with(&[b"text/plain"]),
                format!("username=ada&password={encoded}").into_bytes(),
                SignInFormError::UnsupportedContentType,
            ),
            (form_headers(), oversized, SignInFormError::TooLarge),
            (
                form_headers(),
                format!("username=ada&password={encoded}%").into_bytes(),
                SignInFormError::Malformed,
            ),
            (
                form_headers(),
                format!("username=ada&password={encoded}%FF").into_bytes(),
                SignInFormError::InvalidUtf8,
            ),
            (
                form_headers(),
                format!("username=ada&{encoded}=1&password=x").into_bytes(),
                SignInFormError::UnknownField,
            ),
            (
                form_headers(),
                format!("username=ada&password={encoded}&password={encoded}").into_bytes(),
                SignInFormError::DuplicateField,
            ),
            (
                form_headers(),
                format!("password={encoded}").into_bytes(),
                SignInFormError::MissingField,
            ),
        ];
        for (headers, body, expected) in refusals {
            let err = parse_sign_in_form(&headers, &body).unwrap_err();
            assert_eq!(err, expected);
            let diagnostics = format!("{err} {err:?} {err:#?}");
            for secret in ["Tr0ub4dor", "%F0%9F%94%91", "🔑", encoded.as_str()] {
                assert!(!diagnostics.contains(secret), "{diagnostics}");
            }
        }
    }
}
