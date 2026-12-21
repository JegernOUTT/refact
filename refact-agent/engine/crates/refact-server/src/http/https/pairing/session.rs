use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{boxed, Body, BoxBody, Bytes, HttpBody};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use futures::future::BoxFuture;
use refact_lsp::http::multiuser::PairedDevice;

use super::{digest, now_ms, web, Pairing, COOKIE_PREFIX};

// Cookies are not port-scoped. Strip *all* device credentials before proxying to workers.
fn take_cookie(headers: &mut HeaderMap, name: &str) -> Option<String> {
    let mut matches = Vec::new();
    let mut kept = Vec::new();
    for line in headers.get_all(header::COOKIE).iter() {
        for entry in line.as_bytes().split(|b| *b == b';') {
            let entry = entry.trim_ascii();
            let key = entry
                .split(|b| *b == b'=')
                .next()
                .unwrap_or_default()
                .trim_ascii();
            if key == name.as_bytes() {
                matches.push(entry);
            } else if !key.starts_with(COOKIE_PREFIX.as_bytes()) && !entry.is_empty() {
                kept.push(entry);
            }
        }
    }
    let hash = match matches.as_slice() {
        [entry] => std::str::from_utf8(entry)
            .ok()
            .and_then(|entry| entry.strip_prefix(name))
            .and_then(|tail| tail.strip_prefix('='))
            .filter(|token| token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(digest),
        _ => None,
    };
    if kept.is_empty() {
        headers.remove(header::COOKIE);
    } else {
        let mut cookie = HeaderValue::from_bytes(&kept.join(&b"; "[..]))
            .expect("joining cookie header values preserves valid bytes");
        cookie.set_sensitive(true);
        headers.insert(header::COOKIE, cookie);
    }
    hash
}

pub(super) async fn identify(
    State(pairing): State<Pairing>,
    mut request: Request<Body>,
    next: Next<Body>,
) -> Response {
    request.extensions_mut().remove::<PairedDevice>();
    let Some(hash) = take_cookie(request.headers_mut(), &pairing.cookie) else {
        return next.run(request).await;
    };
    if !web::direct(&request)
        || request
            .headers()
            .get_all("sec-fetch-site")
            .iter()
            .any(|site| site != "same-origin" && site != "none")
    {
        return next.run(request).await;
    }
    let session = match pairing.store.authenticate(hash.clone()).await {
        Ok(Some(session)) => session,
        Ok(None) => return next.run(request).await,
        Err(_) => {
            return web::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Device storage unavailable",
            )
        }
    };
    request.extensions_mut().insert(PairedDevice(session.id));
    let mut closed: BoxFuture<'static, ()> = Box::pin(async move {
        let remaining = session.expires_at_ms.saturating_sub(now_ms());
        let revalidate = async {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if !matches!(pairing.store.authenticate(hash.clone()).await, Ok(Some(_))) {
                    break;
                }
            }
        };
        tokio::select! {
            _ = session.revoked.cancelled() => (),
            _ = tokio::time::sleep(Duration::from_millis(remaining)) => (),
            _ = revalidate => (),
        }
    });
    tokio::select! {
        biased;
        _ = &mut closed => web::error(StatusCode::FORBIDDEN, "Device session ended"),
        response = next.run(request) => response.map(|body| boxed(DeviceBody { body: Some(body), closed })),
    }
}

// Register the cancellation waker even when the upstream body (e.g. idle SSE) is pending.
struct DeviceBody {
    body: Option<BoxBody>,
    closed: BoxFuture<'static, ()>,
}

impl DeviceBody {
    fn active(&mut self, cx: &mut Context<'_>) -> Option<Pin<&mut BoxBody>> {
        if self.body.is_some() && std::future::Future::poll(self.closed.as_mut(), cx).is_ready() {
            self.body = None;
        }
        self.body.as_mut().map(Pin::new)
    }
}

impl HttpBody for DeviceBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_data(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, axum::Error>>> {
        match self.active(cx) {
            Some(body) => body.poll_data(cx),
            None => Poll::Ready(None),
        }
    }

    fn poll_trailers(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<HeaderMap>, axum::Error>> {
        match self.active(cx) {
            Some(body) => body.poll_trailers(cx),
            None => Poll::Ready(Ok(None)),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.as_ref().is_none_or(HttpBody::is_end_stream)
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body
            .as_ref()
            .map_or_else(hyper::body::SizeHint::new, HttpBody::size_hint)
    }
}
