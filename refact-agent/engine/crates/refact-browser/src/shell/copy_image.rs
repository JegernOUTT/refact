use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use headless_chrome::browser::transport::CommandDeadlineGuard;
use headless_chrome::protocol::cdp::{Network, IO};
use headless_chrome::Tab;

use super::downloads::random_id;
use super::oopif;
use super::page_scripts::PerEpoch;
use crate::{RuntimeOwnership, WorldManager};

const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const TOKEN_TTL: Duration = Duration::from_secs(60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
const CHUNK_BYTES: usize = 64 * 1024;
const SIGNATURE_BYTES: usize = 16;
const MAX_URL_BYTES: usize = 8192;
static GRANTS: PerEpoch<RuntimeOwnership, Mutex<Grants>> = PerEpoch::new();

#[derive(Debug, PartialEq, Eq)]
pub enum CopyImageError {
    StaleFrame,
    TooLarge,
    Unsupported,
    FetchFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageHit {
    frame: String,
    marker: String,
    url: String,
}

struct Grant {
    token: String,
    revision: String,
    issued: Instant,
    hit: ImageHit,
}

type Grants = HashMap<String, Grant>;

impl ImageHit {
    pub(super) fn new(frame: String, marker: String, url: String) -> Self {
        Self {
            frame,
            marker,
            url,
        }
    }
}

fn fresh(grant: &Grant, now: Instant) -> bool {
    now.saturating_duration_since(grant.issued) < TOKEN_TTL
}

fn claim(
    grants: &mut Grants,
    tab: &str,
    token: &str,
    revision: &str,
    now: Instant,
) -> Result<ImageHit, CopyImageError> {
    grants.retain(|_, grant| fresh(grant, now));
    if !grants
        .get(tab)
        .is_some_and(|grant| grant.token == token && grant.revision == revision)
    {
        return Err(CopyImageError::StaleFrame);
    }
    grants
        .remove(tab)
        .map(|grant| grant.hit)
        .ok_or(CopyImageError::StaleFrame)
}

fn with_grants<T>(owner: &Arc<RuntimeOwnership>, apply: impl FnOnce(&mut Grants) -> T) -> T {
    let state = GRANTS.get_or_init(owner, |_| Arc::new(Mutex::new(HashMap::new())));
    let mut grants = state.lock().unwrap_or_else(|error| error.into_inner());
    apply(&mut grants)
}

pub fn invalidate(owner: &Arc<RuntimeOwnership>, tab_id: &str) {
    with_grants(owner, |grants| {
        grants.remove(tab_id);
    });
}

pub fn issue(
    owner: &Arc<RuntimeOwnership>,
    epoch: u64,
    tab_id: &str,
    revision: &str,
    hit: ImageHit,
) -> Option<String> {
    with_grants(owner, |grants| {
        if !owner.is_connection_epoch(epoch) {
            return None;
        }
        let now = Instant::now();
        grants.retain(|_, grant| fresh(grant, now));
        let token = random_id();
        grants.insert(
            tab_id.to_owned(),
            Grant {
                token: token.clone(),
                revision: revision.to_owned(),
                issued: now,
                hit,
            },
        );
        Some(token)
    })
}

pub fn take(
    owner: &Arc<RuntimeOwnership>,
    epoch: u64,
    tab_id: &str,
    revision: &str,
    token: &str,
) -> Result<ImageHit, CopyImageError> {
    with_grants(owner, |grants| {
        if !owner.is_connection_epoch(epoch) {
            return Err(CopyImageError::StaleFrame);
        }
        claim(grants, tab_id, token, revision, Instant::now())
    })
}

#[derive(Clone, Copy)]
enum Raster {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl Raster {
    fn from_content_type(raw: &str) -> Option<Self> {
        let mime = raw.split(';').next()?.trim();
        match mime.to_ascii_lowercase().as_str() {
            "image/png" => Some(Self::Png),
            "image/jpeg" => Some(Self::Jpeg),
            "image/gif" => Some(Self::Gif),
            "image/webp" => Some(Self::Webp),
            _ => None,
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    fn matches_signature(self, data: &[u8]) -> bool {
        match self {
            Self::Png => data.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR"),
            Self::Jpeg => data.starts_with(b"\xff\xd8\xff"),
            Self::Gif => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
            Self::Webp => {
                data.starts_with(b"RIFF")
                    && data.get(8..12) == Some(b"WEBP")
                    && data
                        .get(12..16)
                        .is_some_and(|kind| matches!(kind, b"VP8 " | b"VP8L" | b"VP8X"))
            }
        }
    }
}

fn read_image(
    mime: Option<&str>,
    size: Option<usize>,
    mut read: impl FnMut(u32) -> Result<(Vec<u8>, bool), CopyImageError>,
) -> Result<(&'static str, Vec<u8>), CopyImageError> {
    let raster = mime
        .and_then(Raster::from_content_type)
        .ok_or(CopyImageError::Unsupported)?;
    if size.is_some_and(|size| size > MAX_IMAGE_BYTES) {
        return Err(CopyImageError::TooLarge);
    }
    let mut bytes = Vec::new();
    loop {
        let (chunk, eof) = read(CHUNK_BYTES.min(MAX_IMAGE_BYTES + 1 - bytes.len()) as u32)?;
        if chunk.len() > MAX_IMAGE_BYTES - bytes.len() {
            return Err(CopyImageError::TooLarge);
        }
        if chunk.is_empty() && !eof {
            return Err(CopyImageError::FetchFailed);
        }
        let inspect =
            bytes.len() < SIGNATURE_BYTES && (eof || bytes.len() + chunk.len() >= SIGNATURE_BYTES);
        bytes.extend_from_slice(&chunk);
        if inspect && !raster.matches_signature(&bytes) {
            return Err(CopyImageError::Unsupported);
        }
        if eof {
            return Ok((raster.mime(), bytes));
        }
    }
}

fn safe_image_url(raw: &str) -> Option<url::Url> {
    if raw.len() > MAX_URL_BYTES
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

pub fn fetch(
    tab: &Tab,
    world: &WorldManager,
    hit: ImageHit,
    current: impl Fn() -> bool,
    shutting_down: impl Fn() -> bool,
) -> Result<(&'static str, Vec<u8>), CopyImageError> {
    let marker = serde_json::json!(hit.marker);
    let expression =
        format!("globalThis.__refact_shell_context_menu?.matchesImage({marker}) === true");
    let deadline = CommandDeadlineGuard::new(Instant::now() + FETCH_TIMEOUT);
    let route = oopif::route(tab, &hit.frame);
    let check_frame = || {
        if shutting_down() {
            return Err(CopyImageError::FetchFailed);
        }
        if !current() {
            return Err(CopyImageError::StaleFrame);
        }
        match oopif::eval(world, tab, &hit.frame, &expression) {
            Ok(value)
                if value.as_bool() == Some(true)
                    && route.same_renderer(&oopif::route(tab, &hit.frame))
                    && current() =>
            {
                Ok(())
            }
            Err(error) if !crate::is_stale_frame_error(&error) && current() => {
                Err(CopyImageError::FetchFailed)
            }
            _ => Err(CopyImageError::StaleFrame),
        }
    };
    check_frame()?;
    let url = safe_image_url(&hit.url).ok_or(CopyImageError::Unsupported)?;
    let resource = route
        .call(
            tab,
            Network::LoadNetworkResource {
                frame_id: Some(hit.frame.clone()),
                url: url.into(),
                options: Network::LoadNetworkResourceOptions {
                    disable_cache: false,
                    include_credentials: true,
                },
            },
        )
        .map_err(|error| {
            if crate::is_stale_frame_error(&error) || !current() {
                CopyImageError::StaleFrame
            } else {
                CopyImageError::FetchFailed
            }
        })?
        .resource;
    let outcome = (|| {
        if !resource.success
            || !resource
                .http_status_code
                .is_some_and(|status| (200.0..300.0).contains(&status))
        {
            return Err(CopyImageError::FetchFailed);
        }
        let handle = resource
            .stream
            .as_ref()
            .ok_or(CopyImageError::FetchFailed)?;
        let headers = resource
            .headers
            .as_ref()
            .and_then(|header| header.0.as_ref())
            .and_then(serde_json::Value::as_object);
        let header = |name: &str| {
            headers?
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))?
                .1
                .as_str()
        };
        read_image(
            header("content-type"),
            header("content-length").and_then(|n| n.trim().parse().ok()),
            |size| {
                if shutting_down() {
                    return Err(CopyImageError::FetchFailed);
                }
                if !current() {
                    return Err(CopyImageError::StaleFrame);
                }
                let chunk = route
                    .call(
                        tab,
                        IO::Read {
                            handle: handle.clone(),
                            offset: None,
                            size: Some(size),
                        },
                    )
                    .map_err(|_| CopyImageError::FetchFailed)?;
                let data = if chunk.base_64_encoded == Some(true) {
                    base64::engine::general_purpose::STANDARD
                        .decode(chunk.data)
                        .map_err(|_| CopyImageError::FetchFailed)?
                } else {
                    chunk.data.into_bytes()
                };
                Ok((data, chunk.eof))
            },
        )
    })();
    let checked = check_frame();
    drop(deadline);
    if let Some(handle) = resource.stream {
        let _close = CommandDeadlineGuard::new(Instant::now() + CLOSE_TIMEOUT);
        let _ = route.call(
            tab,
            IO::Close {
                handle,
            },
        );
    }
    checked?;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR";
    const JPEG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF\0";
    const GIF: &[u8] = b"GIF89a\x01\0\x01\0";
    const WEBP: &[u8] = b"RIFF\x20\0\0\0WEBPVP8L";

    fn one_read(data: &'static [u8]) -> impl FnMut(u32) -> Result<(Vec<u8>, bool), CopyImageError> {
        move |_| Ok((data.to_vec(), true))
    }

    #[test]
    fn image_copy_requires_matching_raster_mime_and_magic() {
        for (header, mime, data) in [
            ("IMAGE/PNG; arbitrary=1", "image/png", PNG),
            ("image/jpeg", "image/jpeg", JPEG),
            ("image/gif", "image/gif", GIF),
            ("image/webp", "image/webp", WEBP),
        ] {
            assert_eq!(
                read_image(Some(header), None, one_read(data)),
                Ok((mime, data.to_vec()))
            );
        }
        for (header, data) in [
            (Some("text/html"), PNG),
            (None, PNG),
            (
                Some("image/svg+xml"),
                b"<svg onload=\"alert(1)\"/>".as_slice(),
            ),
            (Some("image/png"), b"<!doctype html>".as_slice()),
            (Some("image/png"), JPEG),
            (Some("image/jpeg"), PNG),
        ] {
            assert_eq!(
                read_image(header, None, one_read(data)),
                Err(CopyImageError::Unsupported)
            );
        }
    }

    #[test]
    fn image_copy_checks_declared_length_and_bounds_a_chunked_body_at_the_actual_limit() {
        assert_eq!(
            read_image(Some("image/png"), Some(MAX_IMAGE_BYTES + 1), |_| panic!(
                "Do not read an oversized response"
            )),
            Err(CopyImageError::TooLarge)
        );
        let run = |total: usize| {
            let mut remaining = total;
            let mut first = true;
            let result = read_image(Some("image/png"), Some(PNG.len()), |requested| {
                let n = remaining.min(requested as usize);
                remaining -= n;
                let mut bytes = vec![0; n];
                if first {
                    bytes[..PNG.len()].copy_from_slice(PNG);
                    first = false;
                }
                Ok((bytes, remaining == 0))
            });
            assert_eq!(
                remaining, 0,
                "boundary checked by reading at most one extra byte"
            );
            result
        };
        let (mime, bytes) = run(MAX_IMAGE_BYTES).unwrap();
        assert_eq!(
            (mime, bytes.len(), &bytes[..PNG.len()]),
            ("image/png", MAX_IMAGE_BYTES, PNG)
        );
        assert_eq!(run(MAX_IMAGE_BYTES + 1), Err(CopyImageError::TooLarge));
    }

    #[test]
    fn image_copy_grants_are_exact_one_shot_and_document_fenced() {
        let now = Instant::now();
        let grant = || Grant {
            token: "issued-token".into(),
            revision: "old-frame".into(),
            issued: now,
            hit: ImageHit {
                frame: "child".into(),
                marker: "menu-1".into(),
                url: "http://fixture.test/private.png".into(),
            },
        };
        let mut grants = HashMap::from([("tab".into(), grant())]);
        for (tab, token, revision) in [
            ("other-tab", "issued-token", "old-frame"),
            ("tab", "guessed-token", "old-frame"),
            ("tab", "issued-token", "new-frame"),
        ] {
            assert_eq!(
                claim(&mut grants, tab, token, revision, now),
                Err(CopyImageError::StaleFrame)
            );
        }
        assert_eq!(
            claim(&mut grants, "tab", "issued-token", "old-frame", now),
            Ok(grant().hit)
        );
        assert_eq!(
            claim(&mut grants, "tab", "issued-token", "old-frame", now),
            Err(CopyImageError::StaleFrame)
        );
        grants.insert("tab".into(), grant());
        assert_eq!(
            claim(
                &mut grants,
                "tab",
                "issued-token",
                "old-frame",
                now + TOKEN_TTL
            ),
            Err(CopyImageError::StaleFrame)
        );
    }
}
