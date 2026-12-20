//! Frame vision for scripts: `frame.ask`, `frame.locate` and `frame.ocr` put one captured image
//! and a question to a chat model that accepts images while the script runs. Calls go through
//! the `llm()` path (its budget, model slots, deadline and Stop), run no tools and never act on
//! the UI. The image is sized for the model so that no provider resizes it again, and positions
//! come back in pixels of the supplied image.

use std::sync::atomic::{AtomicU64, Ordering};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use refact_core::image_policy::{self, ImagePolicy};
use serde_json::{json, Value};

use super::llm::{self, Failure, Question};
use crate::call_validation::MultimodalElement;

/// Image types providers accept inline.
const IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;
/// Most pixels sent. Providers downscale larger images themselves (Anthropic above about 1.15
/// megapixels or a 1568 px side), and positions would then refer to an image never described.
const MAX_SENT_PIXELS: u64 = 1_150_000;
const SYSTEM: &str = "You are looking at the attached image for a program that is waiting for \
    your reply. Use only what the image shows. Do not call tools and do not ask anything back: \
    reply with the answer only.";

/// Numbers this process's calls, for their stream ids and logs.
static CALLS: AtomicU64 = AtomicU64::new(0);

/// Runs a frame vision operation of `_refact_desktop`: `vision_ask` {image, question, schema,
/// model}, `vision_locate` {image, description, model} or `vision_ocr` {image, model}; `image`
/// is {m_type, m_content} with base64 content and `model` an `llm()` slot or None. `ask` returns
/// the validated value (the answer text without a schema), `locate` {x, y} or null and `ocr`
/// {text, lines: [{text, x, y, w, h}]}, positions in integer pixels of the supplied image.
/// Shares the `llm()` budget; sets `record`'s model, token counts and summary while the caller
/// owns its status and timing. Argument errors start with "TypeError: "; Stop returns
/// "python run cancelled".
pub(crate) async fn execute_recorded(
    d: &super::NestedDispatcher,
    op: &str,
    args: &Value,
    record: &mut refact_chat_api::PythonCallRecord,
) -> Result<Value, String> {
    let call = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let mut log = json!({"op": op});
    let inflight = llm::UsageSink::default();
    let outcome = run(d, op, args, call, record, &mut log, &inflight).await;
    if d.charge_partial(&inflight, record) {
        log["usage"] =
            json!({"input_tokens": record.tokens_in, "output_tokens": record.tokens_out});
    }
    match &outcome {
        Ok(value) => log["result"] = value.clone(),
        Err(error) => {
            if record.summary.is_empty() {
                record.summary = super::envelope::preview(error);
            }
            log["error"] = json!(error);
        }
    }
    llm::persist_call_log(&d.config.run_dir, &format!("vision_{call}.json"), &log).await;
    outcome
}

async fn run(
    d: &super::NestedDispatcher,
    op: &str,
    args: &Value,
    call: u64,
    record: &mut refact_chat_api::PythonCallRecord,
    log: &mut Value,
    inflight: &llm::UsageSink,
) -> Result<Value, String> {
    let c = &d.config;
    let Request {
        op,
        image,
        text,
        schema,
        model: slot,
    } = parse(op, args).map_err(|e| format!("TypeError: {e}"))?;
    let helper = op.helper();
    log["requested_model"] = json!(slot);
    log["image"] = json!({
        "mime": image.mime,
        "width": image.width,
        "height": image.height,
        "bytes": image.bytes.len(),
    });
    let budget = c.llm.clone().ok_or_else(|| {
        format!("{helper}: llm() is switched off for this project (python_max_llm_calls is 0)")
    })?;
    llm::check_budget(&budget).map_err(|e| failure(helper, e))?;
    let model = tokio::select! {
        biased;
        _ = c.cancel.cancelled() => return Err(failure(helper, Failure::cancelled())),
        model = d.vision_model(slot.as_deref()) => model.map_err(|e| failure(helper, e))?,
    };
    let policy = ImagePolicy::for_model(&model.base);
    let max_side = policy.preferred_side.min(policy.max_side);
    let original = (image.width, image.height);
    // Decoding and resizing a large capture takes a while; keep Stop able to end the run.
    let task = tokio::task::spawn_blocking(move || {
        prepare(&image, max_side, image_policy::OUTBOUND_IMAGE_BASE64_BUDGET)
    });
    let sent = tokio::select! {
        biased;
        _ = c.cancel.cancelled() => return Err(failure(helper, Failure::cancelled())),
        prepared = task => prepared
            .map_err(|e| format!("{helper}: cannot prepare the image: {e}"))?
            .map_err(|e| format!("{helper}: image {e}"))?,
    };
    log["sent"] = json!({
        "mime": sent.mime,
        "width": sent.width,
        "height": sent.height,
        "base64_bytes": sent.base64.len(),
    });
    let size = (sent.width, sent.height);
    let (prompt, schema) = question_for(op, &text, schema, size);
    let has_schema = schema.is_some();
    log["prompt"] = json!(prompt);
    log["schema"] = json!(schema);
    let question = Question {
        prompt,
        images: vec![MultimodalElement {
            m_type: sent.mime,
            m_content: sent.base64,
        }],
        system: Some(SYSTEM.to_string()),
        schema,
        model: slot,
        max_tokens: None,
        stream_id: format!("{}-pyllm-{}-vision{call}", c.chat_id, c.run_id),
        python: false,
    };
    let reply = d
        .ask(&budget, &model, &question, record, log, inflight)
        .await
        .map_err(|e| failure(helper, e))?;
    if reply["ok"] != true {
        let error = reply["error"].as_str().unwrap_or("the model call failed");
        return Err(format!("{helper}: {error}"));
    }
    project(op, has_schema, &reply, original, size)
}

/// What the script reads for a failed model call: the helper's name first, except on Stop.
fn failure(helper: &str, error: Failure) -> String {
    match error {
        Failure::Raise(_, message, true) => message,
        Failure::Raise(_, message, false) | Failure::Soft(message) => {
            format!("{helper}: {message}")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Ask,
    Locate,
    Ocr,
}

impl Op {
    fn parse(op: &str) -> Result<Self, String> {
        match op {
            "vision_ask" => Ok(Self::Ask),
            "vision_locate" => Ok(Self::Locate),
            "vision_ocr" => Ok(Self::Ocr),
            _ => Err(format!("unknown frame vision operation '{op}'")),
        }
    }

    /// The script function, as errors name it.
    fn helper(self) -> &'static str {
        match self {
            Self::Ask => "frame.ask()",
            Self::Locate => "frame.locate()",
            Self::Ocr => "frame.ocr()",
        }
    }

    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Ask => &["image", "question", "schema", "model"],
            Self::Locate => &["image", "description", "model"],
            Self::Ocr => &["image", "model"],
        }
    }
}

/// A checked call.
#[derive(Debug)]
struct Request {
    op: Op,
    image: Image,
    /// The question (`ask`) or what to find (`locate`); empty for `ocr`.
    text: String,
    schema: Option<Value>,
    model: Option<String>,
}

/// A supplied image: its base64 text, the decoded bytes and its size in pixels.
#[derive(Debug, Clone)]
struct Image {
    mime: String,
    base64: String,
    bytes: Vec<u8>,
    width: u32,
    height: u32,
}

fn parse(op: &str, args: &Value) -> Result<Request, String> {
    let op = Op::parse(op)?;
    let helper = op.helper();
    let args = args
        .as_object()
        .ok_or_else(|| format!("{helper} arguments must be a dict"))?;
    if let Some(unknown) = args
        .keys()
        .find(|key| !op.arguments().contains(&key.as_str()))
    {
        return Err(format!("{helper} got an unexpected argument '{unknown}'"));
    }
    let image = parse_image(args.get("image")).map_err(|e| format!("{helper} image {e}"))?;
    let text = match op {
        Op::Ask => required_text(args, "question", helper)?,
        Op::Locate => required_text(args, "description", helper)?,
        Op::Ocr => String::new(),
    };
    let schema = match op {
        Op::Ask => llm::parse_schema(args.get("schema"), helper)?,
        Op::Locate | Op::Ocr => None,
    };
    let model = match args.get("model") {
        None | Some(Value::Null) => None,
        Some(Value::String(model)) => {
            llm::check_model_slot(model, helper)?;
            Some(model.clone())
        }
        Some(_) => return Err(format!("{helper} argument 'model' must be a str")),
    };
    Ok(Request {
        op,
        image,
        text,
        schema,
        model,
    })
}

fn required_text(
    args: &serde_json::Map<String, Value>,
    name: &str,
    helper: &str,
) -> Result<String, String> {
    let text = match args.get(name) {
        None | Some(Value::Null) => {
            return Err(format!("{helper} missing required argument: '{name}'"))
        }
        Some(Value::String(text)) => text,
        Some(_) => return Err(format!("{helper} argument '{name}' must be a str")),
    };
    if text.trim().is_empty() {
        return Err(format!("{helper} {name} must not be empty"));
    }
    let chars = text.chars().count();
    if chars > llm::MAX_PROMPT_CHARS {
        return Err(format!(
            "{helper} {name} exceeds {} characters ({chars})",
            llm::MAX_PROMPT_CHARS
        ));
    }
    Ok(text.clone())
}

fn str_field<'a>(value: Option<&'a Value>, name: &str) -> Option<&'a str> {
    value?.get(name)?.as_str()
}

/// Decodes `{m_type, m_content}`; errors read after "<helper> image ".
fn parse_image(value: Option<&Value>) -> Result<Image, String> {
    let (Some(mime), Some(content)) = (str_field(value, "m_type"), str_field(value, "m_content"))
    else {
        return Err("must be a dict with str m_type and m_content".into());
    };
    if !IMAGE_TYPES.contains(&mime) {
        return Err(format!(
            "type must be one of {}, got '{mime}'",
            IMAGE_TYPES.join(", ")
        ));
    }
    let too_large = || format!("is over {} MiB", MAX_IMAGE_BYTES >> 20);
    if content.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
        return Err(too_large());
    }
    let bytes = STANDARD
        .decode(content)
        .map_err(|_| "m_content is not valid base64".to_string())?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(too_large());
    }
    let actual = sniff(&bytes).ok_or("data is not a PNG, JPEG, WebP or GIF image")?;
    if actual != mime {
        return Err(format!("m_type is {mime} but the data is {actual}"));
    }
    let (width, height) = refact_core::chat_types::probe_image_dimensions(&bytes)?;
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(format!(
            "is {width}x{height} pixels; at most {MAX_IMAGE_PIXELS} are allowed"
        ));
    }
    Ok(Image {
        mime: mime.to_string(),
        base64: content.to_string(),
        bytes,
        width,
        height,
    })
}

/// The image type the data starts like.
fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

/// The image as the model sees it.
#[derive(Debug, Clone, PartialEq)]
struct Sent {
    mime: String,
    base64: String,
    width: u32,
    height: u32,
}

/// The longest side to send a `width`×`height` image at: at most `max_side` and within
/// MAX_SENT_PIXELS.
fn sent_side(width: u32, height: u32, max_side: u32) -> u32 {
    let long = width.max(height);
    let mut side = if max_side > 0 {
        long.min(max_side)
    } else {
        long
    };
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_SENT_PIXELS {
        let fit = f64::from(long) * (MAX_SENT_PIXELS as f64 / pixels as f64).sqrt();
        side = side.min((fit.floor() as u32).max(1));
    }
    side
}

/// Downscales `image` to `max_side` and MAX_SENT_PIXELS, then fits it into `budget` base64 bytes
/// as an outbound request would, so the model sees exactly the size it is told.
fn prepare(image: &Image, max_side: u32, budget: usize) -> Result<Sent, String> {
    let side = sent_side(image.width, image.height, max_side);
    let mut sent = if side < image.width.max(image.height) {
        let policy = ImagePolicy::from_metadata(Some(side), Some(side));
        let (bytes, mime) = image_policy::resize_to_policy(&image.bytes, &image.mime, &policy)?;
        let (width, height) = refact_core::chat_types::probe_image_dimensions(&bytes)?;
        Sent {
            mime,
            base64: STANDARD.encode(&bytes),
            width,
            height,
        }
    } else {
        Sent {
            mime: image.mime.clone(),
            base64: image.base64.clone(),
            width: image.width,
            height: image.height,
        }
    };
    if let Some((mime, base64)) =
        image_policy::fit_image_base64_to_budget(&sent.mime, &sent.base64, budget)?
    {
        let bytes = STANDARD.decode(&base64).map_err(|e| e.to_string())?;
        (sent.width, sent.height) = refact_core::chat_types::probe_image_dimensions(&bytes)?;
        (sent.mime, sent.base64) = (mime, base64);
    }
    Ok(sent)
}

/// The prompt and answer schema of an operation on an image sent at `(w, h)` pixels.
fn question_for(
    op: Op,
    text: &str,
    schema: Option<Value>,
    (w, h): (u32, u32),
) -> (String, Option<Value>) {
    let geometry = format!(
        "The image is {w} pixels wide and {h} pixels tall. Positions are its pixels: x runs from 0 at the left edge to {w} at the right edge, y from 0 at the top edge to {h} at the bottom edge."
    );
    let coordinate = |max: u32| json!({"type": "number", "minimum": 0, "maximum": max});
    match op {
        Op::Ask => (text.to_string(), schema),
        Op::Locate => (
            format!(
                "{geometry}\nFind: {text}\nReply {{\"point\": {{\"x\": X, \"y\": Y}}}} with the pixel at the center of it, or {{\"point\": null}} when it is not visible in the image."
            ),
            Some(json!({
                "type": "object",
                "required": ["point"],
                "properties": {"point": {
                    "type": ["object", "null"],
                    "required": ["x", "y"],
                    "properties": {"x": coordinate(w), "y": coordinate(h)},
                }},
            })),
        ),
        Op::Ocr => (
            format!(
                "{geometry}\nTranscribe every line of text visible in the image, in reading order. Reply {{\"lines\": [{{\"text\": T, \"x\": X, \"y\": Y, \"w\": W, \"h\": H}}, ...]}} with each line's exact text and its box: x and y of its top-left corner, w its width and h its height. Reply {{\"lines\": []}} when the image shows no text."
            ),
            Some(json!({
                "type": "object",
                "required": ["lines"],
                "properties": {"lines": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["text", "x", "y", "w", "h"],
                        "properties": {
                            "text": {"type": "string"},
                            "x": coordinate(w),
                            "y": coordinate(h),
                            "w": coordinate(w),
                            "h": coordinate(h),
                        },
                    },
                }},
            })),
        ),
    }
}

/// The script's value from a successful reply, positions as pixels of the `original` image.
fn project(
    op: Op,
    has_schema: bool,
    reply: &Value,
    original: (u32, u32),
    sent: (u32, u32),
) -> Result<Value, String> {
    let data = &reply["data"];
    Ok(match op {
        Op::Ask if has_schema => data.clone(),
        Op::Ask => reply["text"].clone(),
        Op::Locate => {
            let point = &data["point"];
            if point.is_null() {
                Value::Null
            } else {
                let (Some(x), Some(y)) = (point["x"].as_f64(), point["y"].as_f64()) else {
                    return Err(format!("{}: the answer has no point: {data}", op.helper()));
                };
                json!({
                    "x": to_pixel(x, sent.0, original.0),
                    "y": to_pixel(y, sent.1, original.1),
                })
            }
        }
        Op::Ocr => {
            let mut lines = Vec::new();
            for line in data["lines"].as_array().into_iter().flatten() {
                let text = line["text"].as_str().unwrap_or_default().trim();
                if text.is_empty() {
                    continue;
                }
                let number = |key: &str| line[key].as_f64().unwrap_or(0.0);
                let [x, y, w, h] = to_box(
                    [number("x"), number("y"), number("w"), number("h")],
                    original,
                    sent,
                );
                lines.push(json!({"text": text, "x": x, "y": y, "w": w, "h": h}));
            }
            let text = lines
                .iter()
                .filter_map(|line| line["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            json!({"text": text, "lines": lines})
        }
    })
}

/// A position along an axis of the sent image as a pixel of the original image.
fn to_pixel(value: f64, sent: u32, original: u32) -> u32 {
    let scaled = value * f64::from(original) / f64::from(sent);
    scaled
        .round()
        .clamp(0.0, f64::from(original.saturating_sub(1))) as u32
}

/// A box `[x, y, w, h]` of the sent image as the smallest box of the original image covering it.
fn to_box([x, y, w, h]: [f64; 4], original: (u32, u32), sent: (u32, u32)) -> [u32; 4] {
    let (width, height) = (f64::from(original.0), f64::from(original.1));
    let (sx, sy) = (width / f64::from(sent.0), height / f64::from(sent.1));
    let left = (x * sx).floor().clamp(0.0, width - 1.0);
    let top = (y * sy).floor().clamp(0.0, height - 1.0);
    let right = ((x + w) * sx).ceil().clamp(left, width);
    let bottom = ((y + h) * sy).ceil().clamp(top, height);
    [
        left as u32,
        top as u32,
        (right - left) as u32,
        (bottom - top) as u32,
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::chat::stream_core::ChoiceFinal;
    use crate::python_tool::llm::LlmBudget;

    /// An 8-bit RGB PNG of `pixel`, with stored (uncompressed) deflate blocks.
    fn png(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for &byte in bytes {
                crc ^= u32::from(byte);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let crc = crc32(&out[start..]);
            out.extend_from_slice(&crc.to_be_bytes());
        }
        let mut raw = Vec::new();
        for y in 0..height {
            raw.push(0);
            for x in 0..width {
                raw.extend_from_slice(&pixel(x, y));
            }
        }
        let mut zlib = vec![0x78, 0x01];
        let blocks: Vec<&[u8]> = raw.chunks(65_535).collect();
        for (index, block) in blocks.iter().enumerate() {
            zlib.push(u8::from(index + 1 == blocks.len()));
            let len = block.len() as u16;
            zlib.extend_from_slice(&len.to_le_bytes());
            zlib.extend_from_slice(&(!len).to_le_bytes());
            zlib.extend_from_slice(block);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in &raw {
            a = (a + u32::from(byte)) % 65_521;
            b = (b + a) % 65_521;
        }
        zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
        let mut header = Vec::new();
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, 2, 0, 0, 0]);
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut out, b"IHDR", &header);
        chunk(&mut out, b"IDAT", &zlib);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    /// Pixels that compress badly.
    fn noise(x: u32, y: u32) -> [u8; 3] {
        let mut h = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77);
        h ^= h >> 15;
        h = h.wrapping_mul(0x2C1B_3C6D);
        h ^= h >> 12;
        h = h.wrapping_mul(0x297A_2D39);
        h ^= h >> 15;
        let [r, g, b, _] = h.to_le_bytes();
        [r, g, b]
    }

    fn image_arg(bytes: &[u8]) -> Value {
        json!({"m_type": "image/png", "m_content": STANDARD.encode(bytes)})
    }

    fn sent_reply(data: Value) -> Value {
        json!({"ok": true, "text": data.to_string(), "data": data})
    }

    #[test]
    fn arguments_are_checked_per_operation() {
        let image = image_arg(&png(4, 3, |_, _| [0, 0, 0]));
        let ask = parse(
            "vision_ask",
            &json!({"image": image.clone(), "question": "What?", "schema": {"type": "string"}, "model": "chat"}),
        )
        .unwrap();
        assert_eq!(ask.op, Op::Ask);
        assert_eq!(ask.text, "What?");
        assert_eq!(ask.model.as_deref(), Some("chat"));
        assert_eq!(ask.schema, Some(json!({"type": "string"})));
        assert_eq!(
            (ask.image.mime.as_str(), ask.image.width, ask.image.height),
            ("image/png", 4, 3)
        );
        let ocr = parse(
            "vision_ocr",
            &json!({"image": image.clone(), "model": null}),
        )
        .unwrap();
        assert_eq!(
            (ocr.op, ocr.text.as_str(), ocr.schema, ocr.model),
            (Op::Ocr, "", None, None)
        );
        let gif = STANDARD.encode(b"GIF89a\x02\x00\x02\x00");
        for (op, args, error) in [
            ("vision_zoom", json!({"image": image.clone()}), "unknown frame vision operation 'vision_zoom'"),
            ("vision_ocr", json!({"image": image.clone(), "op": "vision_ocr"}), "frame.ocr() got an unexpected argument 'op'"),
            ("vision_locate", json!({"image": image.clone(), "schema": {}}), "frame.locate() got an unexpected argument 'schema'"),
            ("vision_locate", json!({"image": image.clone()}), "frame.locate() missing required argument: 'description'"),
            ("vision_locate", json!({"image": image.clone(), "description": " \n"}), "frame.locate() description must not be empty"),
            ("vision_ask", json!({"image": image.clone(), "question": 1}), "frame.ask() argument 'question' must be a str"),
            ("vision_ask", json!({"image": image.clone(), "question": "q", "schema": [1]}), "frame.ask() schema must be a dict"),
            ("vision_ask", json!({"image": image.clone(), "question": "q", "model": "gpt"}), "frame.ask() model must be one of light, default, thinking, chat or None, got 'gpt'"),
            ("vision_ocr", json!({"image": image.clone(), "model": 3}), "frame.ocr() argument 'model' must be a str"),
            ("vision_ocr", json!([]), "frame.ocr() arguments must be a dict"),
            ("vision_ocr", json!({}), "frame.ocr() image must be a dict with str m_type and m_content"),
            ("vision_ocr", json!({"image": {"m_type": "image/bmp", "m_content": "AAAA"}}), "frame.ocr() image type must be one of image/png, image/jpeg, image/webp, image/gif, got 'image/bmp'"),
            ("vision_ocr", json!({"image": {"m_type": "image/png", "m_content": "not base64!"}}), "frame.ocr() image m_content is not valid base64"),
            ("vision_ocr", json!({"image": {"m_type": "image/jpeg", "m_content": image["m_content"].clone()}}), "frame.ocr() image m_type is image/jpeg but the data is image/png"),
            ("vision_ocr", json!({"image": {"m_type": "image/png", "m_content": gif}}), "frame.ocr() image m_type is image/png but the data is image/gif"),
            ("vision_ocr", json!({"image": {"m_type": "image/png", "m_content": STANDARD.encode(b"plain text")}}), "frame.ocr() image data is not a PNG, JPEG, WebP or GIF image"),
        ] {
            assert_eq!(parse(op, &args).unwrap_err(), error, "{op} {args}");
        }
    }

    #[test]
    fn images_are_sized_within_the_model_side_and_the_provider_pixel_limit() {
        assert_eq!(sent_side(800, 600, 1568), 800);
        assert_eq!(sent_side(3000, 300, 1568), 1568);
        assert_eq!(sent_side(300, 3000, 0), 3000);
        assert_eq!(sent_side(2560, 1440, 1568), 1429);
        assert_eq!(sent_side(2560, 1440, 1000), 1000);
        let side = sent_side(3840, 2160, 1568);
        let short = (f64::from(2160) * f64::from(side) / 3840.0).round() as u64;
        assert!(u64::from(side) * short <= MAX_SENT_PIXELS + u64::from(side));
    }

    #[test]
    fn prepared_images_report_the_size_the_model_sees() {
        let source = png(200, 100, |x, y| [x as u8, y as u8, 7]);
        let image = parse_image(Some(&image_arg(&source))).unwrap();
        let budget = image_policy::OUTBOUND_IMAGE_BASE64_BUDGET;
        assert_eq!(
            prepare(&image, 1568, budget).unwrap(),
            Sent {
                mime: "image/png".into(),
                base64: STANDARD.encode(&source),
                width: 200,
                height: 100,
            }
        );
        let small = prepare(&image, 64, budget).unwrap();
        assert_eq!(
            (small.mime.as_str(), small.width, small.height),
            ("image/png", 64, 32)
        );
        let bytes = STANDARD.decode(&small.base64).unwrap();
        assert_eq!(
            refact_core::chat_types::probe_image_dimensions(&bytes).unwrap(),
            (64, 32)
        );

        let noisy = parse_image(Some(&image_arg(&png(200, 100, noise)))).unwrap();
        let fitted = prepare(&noisy, 1568, 2_000).unwrap();
        assert!(fitted.base64.len() <= 2_000, "{}", fitted.base64.len());
        assert!(fitted.width < 200 && fitted.height < 100, "{fitted:?}");
        let bytes = STANDARD.decode(&fitted.base64).unwrap();
        assert_eq!(
            refact_core::chat_types::probe_image_dimensions(&bytes).unwrap(),
            (fitted.width, fitted.height)
        );
        assert_eq!(sniff(&bytes), Some(fitted.mime.as_str()));
    }

    #[test]
    fn answers_map_back_to_pixels_of_the_supplied_image() {
        let (original, sent) = ((200, 100), (64, 32));
        let locate = |data: Value| project(Op::Locate, true, &sent_reply(data), original, sent);
        assert_eq!(
            locate(json!({"point": {"x": 32, "y": 16}})),
            Ok(json!({"x": 100, "y": 50}))
        );
        assert_eq!(
            locate(json!({"point": {"x": 64, "y": 0.2}})),
            Ok(json!({"x": 199, "y": 1}))
        );
        assert_eq!(locate(json!({"point": null})), Ok(Value::Null));
        let ocr = project(
            Op::Ocr,
            true,
            &sent_reply(json!({"lines": [
                {"text": " Total ", "x": 10, "y": 4, "w": 20.5, "h": 6},
                {"text": " ", "x": 1, "y": 1, "w": 1, "h": 1},
                {"text": "Pay", "x": 60, "y": 30, "w": 10, "h": 5},
            ]})),
            original,
            sent,
        );
        assert_eq!(
            ocr,
            Ok(json!({"text": "Total\nPay", "lines": [
                {"text": "Total", "x": 31, "y": 12, "w": 65, "h": 20},
                {"text": "Pay", "x": 187, "y": 93, "w": 13, "h": 7},
            ]}))
        );
        let text = json!({"ok": true, "text": "a red car", "data": null});
        assert_eq!(
            project(Op::Ask, false, &text, original, sent),
            Ok(json!("a red car"))
        );
        assert_eq!(
            project(Op::Ask, true, &text, original, sent),
            Ok(Value::Null)
        );
    }

    #[test]
    fn prompts_bound_positions_to_the_sent_image() {
        let (prompt, schema) = question_for(Op::Locate, "the OK button", None, (64, 32));
        assert!(
            prompt.starts_with("The image is 64 pixels wide and 32 pixels tall."),
            "{prompt}"
        );
        assert!(prompt.contains("Find: the OK button\n"), "{prompt}");
        let schema = schema.unwrap();
        let point = &schema["properties"]["point"]["properties"];
        assert_eq!(
            (point["x"]["maximum"].clone(), point["y"]["maximum"].clone()),
            (json!(64), json!(32))
        );
        assert!(llm::check_answer(&schema, "{\"point\": {\"x\": 65, \"y\": 1}}").is_err());
        assert!(llm::check_answer(&schema, "{\"point\": null}").is_ok());
        let (_, schema) = question_for(Op::Ocr, "", None, (64, 32));
        let schema = schema.unwrap();
        assert!(llm::check_answer(
            &schema,
            "{\"lines\": [{\"text\": \"a\", \"x\": 1, \"y\": 1, \"w\": 2, \"h\": 33}]}"
        )
        .is_err());
        assert!(llm::check_answer(&schema, "{\"lines\": []}").is_ok());
        let own = json!({"type": "object"});
        assert_eq!(
            question_for(Op::Ask, "Which?", Some(own.clone()), (64, 32)),
            ("Which?".to_string(), Some(own))
        );
    }

    fn answer(text: &str, input: usize, output: usize) -> ChoiceFinal {
        ChoiceFinal {
            content: text.into(),
            finish_reason: Some("stop".into()),
            usage: Some(crate::call_validation::ChatUsage {
                prompt_tokens: input,
                completion_tokens: output,
                total_tokens: input + output,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn chat_model(
        id: &str,
        vision: bool,
        tools: bool,
        side: Option<u32>,
    ) -> Arc<crate::caps::ChatModelRecord> {
        Arc::new(crate::caps::ChatModelRecord {
            base: crate::caps::BaseModelRecord {
                id: id.into(),
                tokenizer: "fake".into(),
                n_ctx: 32_000,
                endpoint: "https://example.invalid/v1".into(),
                image_max_side_px: side,
                image_preferred_side_px: side,
                ..Default::default()
            },
            supports_vision: vision,
            supports_multimodality: vision,
            supports_tools: tools,
            ..Default::default()
        })
    }

    fn record() -> refact_chat_api::PythonCallRecord {
        refact_chat_api::PythonCallRecord {
            seq: 1,
            call_id: "py_run_1".into(),
            tool: "desktop_vision".into(),
            args_preview: String::new(),
            status: refact_chat_api::PythonCallStatus::Running,
            summary: String::new(),
            started_at_ms: 0,
            duration_ms: None,
            approval: refact_chat_api::PythonCallApproval::NotNeeded,
            diffs: Vec::new(),
            native: None,
            changed_files: Vec::new(),
            line: None,
            col: None,
            model: None,
            tokens_in: None,
            tokens_out: None,
        }
    }

    struct Sink;
    impl crate::python_tool::CallSink for Sink {
        fn call_started(&self, _: &refact_chat_api::PythonCallRecord) {}
        fn call_finished(&self, _: &refact_chat_api::PythonCallRecord) {}
    }

    /// The fake provider of one test chat, removed when the test ends.
    struct Provider(String);
    impl Provider {
        fn new(chat: &str) -> Self {
            let key = format!("{chat}-pyllm");
            crate::subchat::remove_model_fixture(&key);
            Self(key)
        }
        fn reply(&self, replies: Vec<ChoiceFinal>) {
            crate::subchat::install_model_fixture(&self.0, replies, None);
        }
        fn requests(&self) -> Vec<crate::llm::LlmRequest> {
            crate::subchat::model_fixture_requests(&self.0)
        }
    }
    impl Drop for Provider {
        fn drop(&mut self) {
            crate::subchat::remove_model_fixture(&self.0);
        }
    }

    /// A run of chat `chat` whose chat and default model is the text-only `fixture/text-chat`
    /// and whose light slot is `light`.
    async fn dispatcher(
        chat: &str,
        light: Arc<crate::caps::ChatModelRecord>,
        budget: Option<LlmBudget>,
    ) -> (crate::python_tool::NestedDispatcher, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        crate::yaml_configs::customization_registry::tests::commit_project_registry(&gcx, &root)
            .await;
        let app = crate::app_state::AppState::from_gcx(gcx).await;
        let text = chat_model("fixture/text-chat", false, false, None);
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.defaults.chat_light_model = light.base.id.clone();
        caps.defaults.chat_default_model = text.base.id.clone();
        caps.chat_models.insert(light.base.id.clone(), light);
        caps.chat_models.insert(text.base.id.clone(), text);
        let fresh = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), fresh).await;
        let thread = refact_chat_api::ThreadParams {
            id: chat.into(),
            model: "fixture/text-chat".into(),
            admission_scope: Some(refact_chat_api::AdmissionScope::Project {
                root: root.clone(),
            }),
            ..Default::default()
        };
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                16384,
                1,
                false,
                vec![],
                thread.id.clone(),
                thread.root_chat_id.clone(),
                thread.model.clone(),
                None,
                None,
            )
            .await,
        ));
        let dispatcher =
            crate::python_tool::NestedDispatcher::new(crate::python_tool::NestedDispatchConfig {
                app,
                ccx,
                chat_id: chat.into(),
                outer_tool_call_id: "outer".into(),
                run_id: "run".into(),
                catalog: Arc::new(refact_python_catalog::PythonCatalog {
                    functions: vec![],
                    helpers: vec![],
                    description: String::new(),
                    engine: vec![],
                }),
                thread,
                mode_id: "agent".into(),
                model_id: Some("fixture/text-chat".into()),
                tool_model_id: None,
                allowed_tools: vec![],
                tool_catalog: None,
                turn_tool_pool: None,
                max_nested_calls: 1,
                max_parallel_calls: 1,
                max_nested_result_bytes: 4096,
                run_dir: root.join("run"),
                cancel: tokio_util::sync::CancellationToken::new(),
                sink: Arc::new(Sink),
                llm: budget.map(Arc::new),
                engine: None,
                skill_tools: Default::default(),
                project_root: root.clone(),
                workspace_folders: vec![root],
                deny_read: Default::default(),
                filename_filter: None,
                settings_notice_owner: None,
            });
        (dispatcher, dir)
    }

    fn sent_image(request: &crate::llm::LlmRequest) -> (String, (u32, u32)) {
        let user = request
            .messages
            .iter()
            .rfind(|message| message.role == "user")
            .expect("no user message");
        let crate::call_validation::ChatContent::Multimodal(parts) = &user.content else {
            panic!("no image was sent: {:?}", user.content);
        };
        let image = parts
            .iter()
            .find(|part| part.is_image())
            .expect("no image part");
        let bytes = STANDARD.decode(&image.m_content).unwrap();
        (
            image.m_type.clone(),
            refact_core::chat_types::probe_image_dimensions(&bytes).unwrap(),
        )
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(15), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    #[tokio::test]
    #[serial_test::serial(python_llm_backend)]
    async fn ask_sends_the_image_alone_to_a_vision_model_and_validates_the_answer() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let chat = "pyvision-ask";
            let provider = Provider::new(chat);
            let light = chat_model("fixture/eye-light", true, false, None);
            let (d, _dir) = dispatcher(chat, light, Some(LlmBudget::new(5, 100_000))).await;
            provider.reply(vec![answer("```json\n{\"label\": \"cat\"}\n```", 40, 5)]);
            let source = png(8, 6, |_, _| [200, 10, 10]);
            let mut record = record();
            let value = execute_recorded(
                &d,
                "vision_ask",
                &json!({
                    "image": image_arg(&source),
                    "question": "What animal is shown?",
                    "schema": {"type": "object", "required": ["label"], "properties": {"label": {"type": "string"}}},
                }),
                &mut record,
            )
            .await;
            assert_eq!(value, Ok(json!({"label": "cat"})));
            let sent = provider.requests();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].model_id, "fixture/eye-light");
            assert!(sent[0].tools.as_ref().is_none_or(|tools| tools.is_empty()));
            let user = sent[0].messages.last().unwrap();
            let crate::call_validation::ChatContent::Multimodal(parts) = &user.content else {
                panic!("no image was sent: {:?}", user.content);
            };
            let encoded = STANDARD.encode(&source);
            let parts: Vec<_> = parts
                .iter()
                .map(|part| (part.m_type.as_str(), part.m_content.as_str()))
                .collect();
            assert_eq!(parts, [("image/png", encoded.as_str()), ("text", "What animal is shown?")]);
            assert!(sent[0].messages.iter().any(|message| {
                let text = message.content.content_text_only();
                message.role == "cd_instruction"
                    && text.contains("Do not call tools")
                    && text.contains("JSON Schema")
            }));
            assert_eq!(record.model.as_deref(), Some("fixture/eye-light"));
            assert_eq!((record.tokens_in, record.tokens_out), (Some(40), Some(5)));
            assert_eq!(record.summary, "fixture/eye-light · 40 in / 5 out tokens");
            assert_eq!(
                d.config.llm.as_ref().unwrap().totals(),
                Some(json!({"calls": 1, "input_tokens": 40, "output_tokens": 5, "models": ["fixture/eye-light"]}))
            );
            let logs: Vec<_> = std::fs::read_dir(d.config.run_dir.join("calls"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(logs.len(), 1);
            assert!(logs[0].file_name().unwrap().to_string_lossy().starts_with("vision_"));
            let text = std::fs::read_to_string(&logs[0]).unwrap();
            assert!(!text.contains(&encoded), "the call log keeps no image data");
            let log: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                log["sent"],
                json!({"mime": "image/png", "width": 8, "height": 6, "base64_bytes": encoded.len()})
            );
            assert_eq!(log["result"], json!({"label": "cat"}));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial(python_llm_backend)]
    async fn locate_and_ocr_answer_in_pixels_of_the_supplied_image() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let chat = "pyvision-pixels";
            let provider = Provider::new(chat);
            let light = chat_model("fixture/eye-small", true, false, Some(64));
            let (d, _dir) = dispatcher(chat, light, Some(LlmBudget::new(5, 100_000))).await;
            provider.reply(vec![
                answer("{\"point\": {\"x\": 80, \"y\": 16}}", 30, 4),
                answer("{\"point\": {\"x\": 48, \"y\": 8}}", 31, 4),
                answer("{\"point\": null}", 30, 3),
                answer("{\"lines\": [{\"text\": \"Total\", \"x\": 10, \"y\": 4, \"w\": 20, \"h\": 6}]}", 30, 9),
            ]);
            let image = image_arg(&png(200, 100, |x, _| [x as u8, 0, 0]));
            let mut first = record();
            let found = execute_recorded(
                &d,
                "vision_locate",
                &json!({"image": image.clone(), "description": "the red dot"}),
                &mut first,
            )
            .await;
            assert_eq!(found, Ok(json!({"x": 150, "y": 25})));
            assert_eq!((first.tokens_in, first.tokens_out), (Some(61), Some(8)));
            let missing = execute_recorded(
                &d,
                "vision_locate",
                &json!({"image": image.clone(), "description": "a missing icon"}),
                &mut record(),
            )
            .await;
            assert_eq!(missing, Ok(Value::Null));
            let text = execute_recorded(&d, "vision_ocr", &json!({"image": image}), &mut record()).await;
            assert_eq!(
                text,
                Ok(json!({"text": "Total", "lines": [{"text": "Total", "x": 31, "y": 12, "w": 63, "h": 20}]}))
            );
            let sent = provider.requests();
            assert_eq!(sent.len(), 4);
            for request in &sent {
                assert_eq!(sent_image(request), ("image/png".to_string(), (64, 32)));
            }
            let prompt = |index: usize| sent[index].messages.last().unwrap().content.content_text_only();
            assert!(prompt(0).starts_with("The image is 64 pixels wide and 32 pixels tall."));
            assert!(prompt(1).contains("did not match the JSON Schema"), "{}", prompt(1));
            assert!(prompt(3).contains("Transcribe every line of text"));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial(python_llm_backend)]
    async fn a_reply_that_calls_a_tool_fails_without_running_it() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let chat = "pyvision-tools";
            let provider = Provider::new(chat);
            let light = chat_model("fixture/eye-tools", true, true, None);
            let (d, _dir) = dispatcher(chat, light, Some(LlmBudget::new(5, 100_000))).await;
            provider.reply(vec![
                ChoiceFinal {
                    tool_calls_raw: vec![json!({
                        "id": "calc",
                        "type": "function",
                        "function": {"name": "python", "arguments": "{\"code\": \"print(1)\"}"},
                    })],
                    finish_reason: Some("tool_calls".into()),
                    ..answer("", 12, 3)
                },
                answer("must not be requested", 1, 1),
            ]);
            let mut record = record();
            let result = execute_recorded(
                &d,
                "vision_ask",
                &json!({"image": image_arg(&png(4, 4, |_, _| [0, 0, 0])), "question": "What is this?"}),
                &mut record,
            )
            .await;
            assert_eq!(
                result,
                Err("frame.ask(): model returned tool calls instead of a final answer".to_string())
            );
            assert_eq!(provider.requests().len(), 1);
            assert_eq!((record.tokens_in, record.tokens_out), (Some(12), Some(3)));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial(python_llm_backend)]
    async fn calls_without_a_vision_model_or_budget_send_nothing() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let image = image_arg(&png(4, 4, |_, _| [0, 0, 0]));
            let chat = "pyvision-refused";
            let provider = Provider::new(chat);
            let light = chat_model("fixture/text-light", false, false, None);
            let (d, _dir) = dispatcher(chat, light, Some(LlmBudget::new(5, 100_000))).await;
            provider.reply(vec![answer("{\"point\": null}", 1, 1)]);
            let locate = |model: Value| json!({"image": image.clone(), "description": "x", "model": model});
            assert_eq!(
                execute_recorded(&d, "vision_locate", &locate(Value::Null), &mut record()).await,
                Err("frame.locate(): no configured model accepts images (light `fixture/text-light`, chat `fixture/text-chat` take text only)".to_string())
            );
            let mut refused = record();
            assert_eq!(
                execute_recorded(&d, "vision_locate", &locate(json!("chat")), &mut refused).await,
                Err("frame.locate(): model='chat' is `fixture/text-chat`, which does not accept images".to_string())
            );
            assert_eq!(refused.summary, "frame.locate(): model='chat' is `fixture/text-chat`, which does not accept images");
            assert_eq!(
                execute_recorded(&d, "vision_locate", &json!({"image": image.clone()}), &mut record()).await,
                Err("TypeError: frame.locate() missing required argument: 'description'".to_string())
            );
            assert!(provider.requests().is_empty());
            assert_eq!(d.config.llm.as_ref().unwrap().started.load(Ordering::Acquire), 0);

            let vision = chat_model("fixture/eye-unused", true, false, None);
            let (off, _off_dir) = dispatcher("pyvision-off", vision.clone(), None).await;
            assert_eq!(
                execute_recorded(&off, "vision_ocr", &json!({"image": image.clone()}), &mut record()).await,
                Err("frame.ocr(): llm() is switched off for this project (python_max_llm_calls is 0)".to_string())
            );
            let (spent, _spent_dir) = dispatcher("pyvision-spent", vision, Some(LlmBudget::new(0, 100_000))).await;
            assert_eq!(
                execute_recorded(&spent, "vision_ocr", &json!({"image": image}), &mut record()).await,
                Err("frame.ocr(): llm call budget exhausted (0 calls per run)".to_string())
            );
            assert!(provider.requests().is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial(python_llm_backend)]
    async fn stop_ends_an_in_flight_call_and_keeps_the_reported_usage() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let chat = "pyvision-stop";
            let provider = Provider::new(chat);
            let light = chat_model("fixture/eye-stop", true, false, None);
            let (d, _dir) = dispatcher(chat, light, Some(LlmBudget::new(5, 100_000))).await;
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            crate::subchat::install_model_fixture_replies(
                &provider.0,
                vec![Ok(answer("late", 7, 50))],
                None,
                Some(gate.clone()),
            );
            let cancel = d.config.cancel.clone();
            let image = image_arg(&png(4, 4, |_, _| [0, 0, 0]));
            let worker = tokio::spawn(async move {
                let mut record = record();
                let result = execute_recorded(
                    &d,
                    "vision_ask",
                    &json!({"image": image, "question": "q"}),
                    &mut record,
                )
                .await;
                (result, record, d)
            });
            until("the provider to hold the request", || {
                crate::subchat::model_fixture_concurrency(&provider.0).0 == 1
            })
            .await;
            cancel.cancel();
            let (result, record, d) = worker.await.unwrap();
            assert_eq!(result, Err("python run cancelled".to_string()));
            until("the provider to see the abort", || {
                crate::subchat::model_fixture_outcomes(&provider.0).0.len() == 1
            })
            .await;
            assert_eq!(crate::subchat::model_fixture_outcomes(&provider.0).1, 0);
            assert_eq!(record.tokens_in, Some(7));
            assert_eq!(
                d.config
                    .llm
                    .as_ref()
                    .unwrap()
                    .input_tokens
                    .load(Ordering::Acquire),
                7
            );
        })
        .await
        .unwrap();
    }
}
