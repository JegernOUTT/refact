use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::{stream, Stream, StreamExt};
use hyper::body::HttpBody;
use serde::Deserialize;
use serde_json::json;

use super::{apps, sidebar};
use crate::app_state::AppState;
use crate::chat::{handle_v1_chats_subscribe_many, trajectories::validate_trajectory_id};

pub(super) const MAX_BODY_BYTES: usize = 32 * 1024;
const MAX_SLOTS: usize = 64;
const MAX_CHAT_IDS: usize = 128;
const MAX_FRAME_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Subscription {
    slots: Vec<Slot>,
}

#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
enum Slot {
    Sidebar {
        slot: u8,
        generation: u32,
    },
    Apps {
        slot: u8,
        generation: u32,
        chat_id: Option<String>,
        cursor: Option<String>,
    },
    Chats {
        slot: u8,
        generation: u32,
        chat_ids: Vec<String>,
    },
}

#[derive(Clone, Copy)]
struct SlotId {
    slot: u8,
    generation: u32,
}

impl Slot {
    fn id(&self) -> SlotId {
        let (&slot, &generation) = match self {
            Self::Sidebar {
                slot,
                generation,
            }
            | Self::Apps {
                slot,
                generation,
                ..
            }
            | Self::Chats {
                slot,
                generation,
                ..
            } => (slot, generation),
        };
        SlotId {
            slot,
            generation,
        }
    }
}

impl Subscription {
    fn validate(&self) -> Result<(), &'static str> {
        if self.slots.is_empty() || self.slots.len() > MAX_SLOTS {
            return Err("expected 1 to 64 subscription slots");
        }
        let mut slots = HashSet::with_capacity(self.slots.len());
        let mut sidebar = false;
        let mut chat_count = 0;
        for slot in &self.slots {
            if !slots.insert(slot.id().slot) {
                return Err("duplicate subscription slot");
            }
            match slot {
                Slot::Sidebar {
                    ..
                } => {
                    if sidebar {
                        return Err("only one sidebar subscription is allowed");
                    }
                    sidebar = true;
                }
                Slot::Apps {
                    chat_id,
                    cursor,
                    ..
                } => {
                    if chat_id.as_ref().is_some_and(|id| id.len() > 128)
                        || cursor.as_ref().is_some_and(|cursor| cursor.len() > 256)
                    {
                        return Err("app chat ID or cursor exceeds its size limit");
                    }
                }
                Slot::Chats {
                    chat_ids, ..
                } => {
                    chat_count += chat_ids.len();
                    if chat_ids.is_empty() || chat_count > MAX_CHAT_IDS {
                        return Err("expected 1 to 128 chat IDs across chat subscription slots");
                    }
                    if chat_ids
                        .iter()
                        .any(|id| validate_trajectory_id(id).is_err())
                    {
                        return Err("invalid chat ID");
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) async fn subscribe(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(subscription): Json<Subscription>,
) -> Result<Response, (StatusCode, &'static str)> {
    subscription
        .validate()
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    let headers = Arc::new(headers);
    let streams = subscription
        .slots
        .into_iter()
        .map(|slot| slot_stream(slot.id(), open_slot(app.clone(), headers.clone(), slot)));
    let mut response = Response::new(axum::body::boxed(multiplex(
        streams,
        app.runtime.shutdown_flag.clone(),
    )));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}

async fn open_slot(app: AppState, headers: Arc<HeaderMap>, slot: Slot) -> Response {
    match slot {
        Slot::Sidebar {
            ..
        } => sidebar::handle_sidebar_subscribe(State(app))
            .await
            .into_response(),
        Slot::Apps {
            chat_id,
            cursor,
            ..
        } => {
            let query = serde_json::from_value(json!({ "chat_id": chat_id, "cursor": cursor }));
            match query {
                Ok(query) => apps::subscribe(State(app), (*headers).clone(), Query(query))
                    .await
                    .into_response(),
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        }
        Slot::Chats {
            chat_ids, ..
        } => {
            let params = HashMap::from([
                ("chat_ids".into(), json!(chat_ids).to_string()),
                ("snapshot_chunks".into(), "1".into()),
                ("per_chat_close".into(), "1".into()),
            ]);
            handle_v1_chats_subscribe_many(State(app), Query(params))
                .await
                .into_response()
        }
    }
}

#[repr(u8)]
enum FrameKind {
    Open = 0,
    Data = 1,
    Closed = 2,
}

fn frame(id: SlotId, kind: FrameKind, payload: &[u8]) -> Bytes {
    let mut bytes = Vec::with_capacity(10 + payload.len());
    bytes.extend_from_slice(&[id.slot, kind as u8]);
    bytes.extend_from_slice(&id.generation.to_be_bytes());
    bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    bytes.extend_from_slice(payload);
    Bytes::from(bytes)
}

type SlotStream = Pin<Box<dyn Stream<Item = Result<Bytes, Infallible>> + Send>>;

fn slot_stream(id: SlotId, open: impl Future<Output = Response> + Send + 'static) -> SlotStream {
    Box::pin(async_stream::stream! {
        let status = {
            let response = open.await;
            if response.status() == StatusCode::OK {
                yield Ok(frame(id, FrameKind::Open, &200u16.to_be_bytes()));
                let mut body = response.into_body();
                let mut status = 0u16;
                while let Some(chunk) = body.data().await {
                    match chunk {
                        Ok(chunk) => {
                            for bytes in chunk.chunks(MAX_FRAME_BYTES) {
                                yield Ok(frame(id, FrameKind::Data, bytes));
                            }
                        }
                        Err(_) => {
                            status = 1;
                            break;
                        }
                    }
                }
                status
            } else {
                response.status().as_u16()
            }
        };
        yield Ok(frame(id, FrameKind::Closed, &status.to_be_bytes()));
    })
}

fn multiplex(slots: impl IntoIterator<Item = SlotStream>, shutdown: Arc<AtomicBool>) -> Body {
    let mut slots = stream::select_all(slots);
    let shutdown = async move {
        while !shutdown.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    Body::wrap_stream(async_stream::stream! {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => break,
                frame = slots.next() => match frame {
                    Some(frame) => yield frame,
                    None => break,
                },
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use std::{io, task::Poll};
    use tower::ServiceExt;

    type Row = (u8, u8, u32, Bytes);

    async fn next<B>(body: &mut B) -> Option<Row>
    where
        B: HttpBody<Data = Bytes> + Unpin,
        B::Error: std::fmt::Debug,
    {
        let bytes = tokio::time::timeout(Duration::from_secs(5), body.data())
            .await
            .expect("body made no progress")?
            .unwrap();
        assert!(bytes.len() >= 10);
        let generation = u32::from_be_bytes(bytes[2..6].try_into().unwrap());
        let length = u32::from_be_bytes(bytes[6..10].try_into().unwrap()) as usize;
        assert_eq!(bytes.len(), 10 + length);
        Some((bytes[0], bytes[1], generation, bytes.slice(10..)))
    }

    fn id(slot: u8) -> SlotId {
        SlotId {
            slot,
            generation: 0x0102_0304,
        }
    }

    fn control(slot: u8, kind: u8, status: u16) -> Row {
        (
            slot,
            kind,
            0x0102_0304,
            Bytes::copy_from_slice(&status.to_be_bytes()),
        )
    }

    #[tokio::test]
    async fn preserves_opaque_sse_bytes_across_large_and_fragmented_chunks() {
        let mut big = b"data: ".to_vec();
        big.resize(64 * 1024 - 1, b'A');
        big.extend_from_slice("æ".as_bytes());
        big.resize(1024 * 1024 + 1, b'B');
        let input = vec![
            Bytes::from_static(b": comment\r\n\r\n"),
            Bytes::new(),
            Bytes::from(big),
            Bytes::from_static(b"\r"),
            Bytes::from_static(b"\n\r\nid: abc\r\n"),
            Bytes::from_static(b"event: snapshot\r\ndata: {\"seq\":42}\r\n\r\n"),
        ];
        let original = input.concat();
        let source = Body::wrap_stream(stream::iter(input.into_iter().map(Ok::<_, Infallible>)));
        let mut body = multiplex(
            [slot_stream(id(17), async {
                Response::new(axum::body::boxed(source))
            })],
            Arc::default(),
        );
        assert_eq!(next(&mut body).await, Some(control(17, 0, 200)));
        let mut rebuilt = Vec::new();
        loop {
            let row = next(&mut body).await.unwrap();
            if row.1 == 2 {
                assert_eq!(row, control(17, 2, 0));
                break;
            }
            assert_eq!((row.0, row.1, row.2), (17, 1, 0x0102_0304));
            assert!((1..=64 * 1024).contains(&row.3.len()));
            rebuilt.extend_from_slice(&row.3);
        }
        assert_eq!(rebuilt, original);
        assert!(next(&mut body).await.is_none());
    }

    #[tokio::test]
    async fn closes_only_the_failed_or_ended_slot_while_other_slots_are_live() {
        let (stall_tx, stall) = tokio::sync::oneshot::channel::<()>();
        let (mut live_tx, live) = Body::channel();
        let mut body = multiplex(
            [
                slot_stream(id(1), async move {
                    let _ = stall.await;
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }),
                slot_stream(id(2), async {
                    (StatusCode::FORBIDDEN, "must not send error body").into_response()
                }),
                slot_stream(id(3), async {
                    let body = Body::wrap_stream(stream::iter([Err::<Bytes, _>(
                        io::Error::other("fixture"),
                    )]));
                    Response::new(axum::body::boxed(body))
                }),
                slot_stream(id(4), async {
                    Response::new(axum::body::boxed(Body::empty()))
                }),
                slot_stream(id(5), async { Response::new(axum::body::boxed(live)) }),
            ],
            Arc::default(),
        );
        let mut controls = Vec::new();
        for _ in 0..6 {
            controls.push(next(&mut body).await.unwrap());
        }
        controls.sort_unstable();
        assert_eq!(
            controls,
            [
                control(2, 2, 403),
                control(3, 0, 200),
                control(3, 2, 1),
                control(4, 0, 200),
                control(4, 2, 0),
                control(5, 0, 200),
            ]
        );
        let live_data = Bytes::from_static(b"data: after sibling close\n\n");
        live_tx.try_send_data(live_data.clone()).unwrap();
        assert_eq!(next(&mut body).await, Some((5, 1, 0x0102_0304, live_data)));
        drop(stall_tx);
        drop(live_tx);
        let mut closes = [
            next(&mut body).await.unwrap(),
            next(&mut body).await.unwrap(),
        ];
        closes.sort_unstable();
        assert_eq!(closes, [control(1, 2, 503), control(5, 2, 0)]);
        assert!(next(&mut body).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn releases_open_and_preparing_sources_on_disconnect_or_shutdown() {
        for disconnect in [true, false] {
            let shutdown = Arc::new(AtomicBool::new(false));
            let (mut live_tx, live) = Body::channel();
            let (pending_tx, pending_rx) = tokio::sync::oneshot::channel::<()>();
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let mut body = multiplex(
                [
                    slot_stream(id(0), async move {
                        ready_tx.send(()).unwrap();
                        let _ = pending_rx.await;
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    }),
                    slot_stream(id(1), async { Response::new(axum::body::boxed(live)) }),
                ],
                shutdown.clone(),
            );
            assert_eq!(next(&mut body).await, Some(control(1, 0, 200)));
            assert!(matches!(futures::poll!(body.data()), Poll::Pending));
            ready_rx.await.unwrap();
            assert!(!pending_tx.is_closed());
            assert!(matches!(
                futures::poll!(futures::future::poll_fn(|cx| live_tx.poll_ready(cx))),
                Poll::Ready(Ok(()))
            ));
            if disconnect {
                drop(body);
            } else {
                shutdown.store(true, Ordering::Relaxed);
                assert!(next(&mut body).await.is_none());
            }
            assert!(pending_tx.is_closed());
            assert!(live_tx.try_send_data(Bytes::from_static(b"late")).is_err());
        }
    }

    fn post(body: impl Into<Body>) -> Request<Body> {
        Request::post("/v1/gui/subscribe")
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.into())
            .unwrap()
    }

    #[tokio::test]
    async fn http_rejects_unknown_sources_and_options_and_over_budget_requests() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let router = crate::http::routers::make_refact_http_server(app);
        let cases = [
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"slots":[{"slot":0,"generation":0,"source":"work"}]}),
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"slots":[{"slot":0,"generation":0,"source":"apps","headers":{"Authorization":"Bearer spoofed"}}]}),
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"slots":[{"slot":0,"generation":0,"source":"sidebar","url":"/v1/other"}]}),
            ),
            (StatusCode::BAD_REQUEST, json!({"slots": []})),
            (
                StatusCode::BAD_REQUEST,
                json!({"slots": [
                    {"slot":0,"generation":1,"source":"sidebar"}, {"slot":0,"generation":2,"source":"apps"}
                ]}),
            ),
            (
                StatusCode::BAD_REQUEST,
                json!({"slots": (0..65).map(|slot| json!({"slot":slot,"generation":0,"source":"apps"})).collect::<Vec<_>>()}),
            ),
            (
                StatusCode::BAD_REQUEST,
                json!({"slots": [
                    {"slot":0,"generation":0,"source":"chats","chat_ids":vec!["one";128]},
                    {"slot":1,"generation":0,"source":"chats","chat_ids":["another"]}
                ]}),
            ),
            (
                StatusCode::BAD_REQUEST,
                json!({"slots":[{"slot":0,"generation":0,"source":"apps","cursor":"x".repeat(257)}]}),
            ),
        ];
        for (status, payload) in cases {
            let response = router
                .clone()
                .oneshot(post(payload.to_string()))
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{payload}");
        }
        let body = Body::wrap_stream(stream::iter([
            Ok::<_, Infallible>(Bytes::from(vec![b' '; MAX_BODY_BYTES])),
            Ok(Bytes::from_static(
                br#"{"slots":[{"slot":0,"generation":0,"source":"apps"}]}"#,
            )),
        ]));
        let response = router.oneshot(post(body)).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn apps_still_uses_request_origin_and_response_is_private_and_unbuffered() {
        let app = AppState::from_gcx(crate::global_context::tests::make_test_gcx().await).await;
        let router = crate::http::routers::make_refact_http_server(app);
        let mut request = post(r#"{"slots":[{"slot":9,"generation":16909060,"source":"apps"}]}"#);
        request
            .headers_mut()
            .insert(header::ORIGIN, HeaderValue::from_static("null"));
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, no-transform"
        );
        assert_eq!(response.headers()["x-accel-buffering"], "no");
        let mut body = response.into_body();
        assert_eq!(next(&mut body).await, Some(control(9, 2, 403)));
        assert!(next(&mut body).await.is_none());
    }
}
