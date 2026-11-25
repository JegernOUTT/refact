use std::collections::VecDeque;
use std::sync::Arc;

use base64::Engine;
use headless_chrome::protocol::cdp::{Network, IO};
use headless_chrome::Tab;
use serde::Deserialize;
use url::Url;

use super::{tab_state, TabInstall};
use crate::{RuntimeOwnership, WorldManager};

const LIMIT: usize = 256 * 1024;
const CHUNK: usize = 32 * 1024;
const MAX_CACHED: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub content_type: &'static str,
    pub bytes: Arc<[u8]>,
}

#[derive(PartialEq, Eq)]
pub(crate) struct Key {
    origin: String,
    href: String,
    etag: String,
}

#[derive(Default)]
pub(crate) struct Cache(VecDeque<(Key, Image)>);

impl Cache {
    pub(crate) fn intern(&mut self, key: Key, image: Image) -> Image {
        if let Some(i) = self.0.iter().position(|(k, _)| *k == key) {
            let entry = self.0.remove(i).unwrap();
            if entry.1 == image {
                let cached = entry.1.clone();
                self.0.push_front(entry);
                return cached;
            }
        }
        self.0.push_front((key, image.clone()));
        self.0.truncate(MAX_CACHED);
        image
    }
}

pub fn install(_context: &TabInstall<'_>) -> Result<(), String> {
    Ok(())
}

pub fn get(ownership: &RuntimeOwnership, id: &str) -> Option<Image> {
    tab_state::icon(ownership, id)
}

fn image_type(header: &str) -> Option<&'static str> {
    Some(match media_type(header).as_str() {
        "image/png" => "image/png",
        "image/jpeg" => "image/jpeg",
        "image/gif" => "image/gif",
        "image/webp" => "image/webp",
        "image/x-icon" => "image/x-icon",
        "image/vnd.microsoft.icon" => "image/vnd.microsoft.icon",
        "image/svg+xml" => "image/svg+xml",
        _ => return None,
    })
}
fn media_type(header: &str) -> String {
    header
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}
fn header<'a>(headers: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    headers
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))?
        .1
        .as_str()
}
fn http_url(mut url: Url) -> Option<Url> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.as_str().len() > 8192
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

#[derive(Deserialize)]
struct Links {
    icons: Vec<String>,
    manifest: Option<String>,
}
#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    icons: Vec<ManifestIcon>,
}
#[derive(Deserialize)]
struct ManifestIcon {
    src: String,
}

struct Resource {
    headers: serde_json::Value,
    bytes: Vec<u8>,
}

fn load_resource(
    tab: &Tab,
    frame: &str,
    url: &Url,
    accepts: impl FnOnce(&str) -> bool,
) -> Result<Option<Resource>, ()> {
    let result = tab
        .call_method(Network::LoadNetworkResource {
            frame_id: Some(frame.to_owned()),
            url: url.as_str().to_owned(),
            options: Network::LoadNetworkResourceOptions {
                disable_cache: false,
                include_credentials: true,
            },
        })
        .map_err(|_| ())?
        .resource;
    let Some(handle) = result.stream else {
        return Ok(None);
    };
    let headers = result.headers.and_then(|h| h.0).unwrap_or_default();
    let read = || {
        if !result.success
            || !result
                .http_status_code
                .is_some_and(|code| (200.0..300.0).contains(&code))
            || !header(&headers, "Content-Type").is_some_and(accepts)
            || header(&headers, "Content-Length")
                .and_then(|n| n.parse::<usize>().ok())
                .is_some_and(|n| n > LIMIT)
        {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        loop {
            let chunk = tab
                .call_method(IO::Read {
                    handle: handle.clone(),
                    offset: None,
                    size: Some(CHUNK.min(LIMIT + 1 - bytes.len()) as u32),
                })
                .map_err(|_| ())?;
            let data = if chunk.base_64_encoded == Some(true) {
                base64::engine::general_purpose::STANDARD
                    .decode(chunk.data)
                    .map_err(|_| ())?
            } else {
                chunk.data.into_bytes()
            };
            if data.len() + bytes.len() > LIMIT {
                return Ok(None);
            }
            if data.is_empty() && !chunk.eof {
                return Err(());
            }
            bytes.extend(data);
            if chunk.eof {
                return Ok((!bytes.is_empty()).then_some(bytes));
            }
        }
    };
    let bytes = read();
    let _ = tab.call_method(IO::Close {
        handle,
    });
    Ok(bytes?.map(|bytes| Resource {
        headers,
        bytes,
    }))
}

pub(crate) fn discover(
    tab: &Tab,
    world: &WorldManager,
    frame: &str,
    url: &str,
) -> Result<Option<(Key, Image)>, ()> {
    let Some(document) = Url::parse(url).ok().and_then(http_url) else {
        return Ok(None);
    };
    let links: Links = serde_json::from_value(
        world
            .eval_in_utility(tab, include_str!("scripts/favicon.js"))
            .map_err(|_| ())?,
    )
    .map_err(|_| ())?;
    let mut seen = std::collections::HashSet::new();
    let mut try_icon = |url: Url| {
        let url = http_url(url)?;
        if !seen.insert(url.clone()) {
            return None;
        }
        let response = load_resource(tab, frame, &url, |mime| image_type(mime).is_some())
            .ok()
            .flatten()?;
        let content_type = header(&response.headers, "Content-Type").and_then(image_type)?;
        let key = Key {
            origin: document.origin().ascii_serialization(),
            href: url.into(),
            etag: header(&response.headers, "ETag")
                .unwrap_or_default()
                .chars()
                .take(1024)
                .collect(),
        };
        Some((
            key,
            Image {
                content_type,
                bytes: response.bytes.into(),
            },
        ))
    };
    for href in links.icons {
        if let Some(icon) = Url::parse(&href).ok().and_then(&mut try_icon) {
            return Ok(Some(icon));
        }
    }
    if let Some(manifest_url) = links
        .manifest
        .and_then(|href| Url::parse(&href).ok())
        .and_then(http_url)
    {
        let accepts = |mime: &str| {
            matches!(
                media_type(mime).as_str(),
                "application/manifest+json" | "application/json"
            )
        };
        if let Some(response) = load_resource(tab, frame, &manifest_url, accepts)? {
            if let Ok(manifest) = serde_json::from_slice::<Manifest>(&response.bytes) {
                for icon in manifest.icons.into_iter().take(8) {
                    if let Some(icon) = manifest_url.join(&icon.src).ok().and_then(&mut try_icon) {
                        return Ok(Some(icon));
                    }
                }
            }
        }
    }
    Ok(document.join("/favicon.ico").ok().and_then(try_icon))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_the_wire_image_types() {
        assert_eq!(
            image_type("Image/SVG+XML; charset=utf-8"),
            Some("image/svg+xml")
        );
        assert_eq!(
            image_type("image/vnd.microsoft.icon"),
            Some("image/vnd.microsoft.icon")
        );
        for mime in [
            "text/html",
            "image/bmp",
            "image/pngx",
            "image/*",
            "image/svg+xml,text/html",
        ] {
            assert_eq!(image_type(mime), None);
        }
    }
}
