import { createHash, randomUUID } from "node:crypto";
import { constants } from "node:fs";
import { open, readFile, writeFile, type FileHandle } from "node:fs/promises";
import { isAbsolute } from "node:path";
import {
  expect,
  test,
  type Browser,
  type Locator,
  type Page,
} from "@playwright/test";

const MODEL = "openai_codex/gpt-6-luna";
const MODE = "luna_acceptance";
const PHASE_MS = 55_000;
const BUS = "/v1/event-bus";
const BUS_CONTROL = `${BUS}/control`;
const MAX_RECORD_BYTES = 256 * 1024;
const MAX_SYNTHETIC_SNAPSHOT_BYTES = 2_000_000;
const ROW = '[data-testid="chat-virtuoso-item"]';
const PENDING = 'ul[aria-label="Pending message submissions"] li > div';
const QUEUE = '[data-testid="queued-item"][data-delivery-id]';
const EMBEDDED = {
  script: "/dist/chat/index.umd.cjs",
  stylesheet: "/dist/chat/style.css",
} as const;
const SHA256 = /^[a-f0-9]{64}$/;
const SYNTHETIC_CHAT_ID =
  /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/;
const SERIAL_SLOTS = ["serial-1", "serial-2"] as const;
const CONCURRENT_SLOTS = ["concurrent-1", "concurrent-2"] as const;
const MAX_EVIDENCE_EVENTS = 19;
const MAX_EVIDENCE_LINE_BYTES = 512;

const BROWSER_GET = new Set([
  BUS,
  "/v1/customization/registry",
  "/v1/git/status",
  "/v1/privacy/status",
]);

type Json = Record<string, unknown>;
type Surface = "pending" | "queued" | "canonical";
type Slot = (typeof SERIAL_SLOTS)[number] | (typeof CONCURRENT_SLOTS)[number];
type Plan = {
  origin: string;
  workerInstanceId: string;
  engineSha: string;
  jsSha: string;
  cssSha: string;
  evidenceSpool: string;
};
type BrowserSample = {
  surface: Surface;
  click_to_visible_ms: number;
  visible_to_useful_assistant_ms: number;
};
type EvidenceChat = { slot: Slot; chat_id: string };
type EvidenceEvent =
  | {
      kind: "browser_identity";
      engine_sha256: string;
      gui_js_sha256: string;
      gui_css_sha256: string;
      model: typeof MODEL;
      worker_identity_matched: true;
    }
  | (EvidenceChat & { kind: "assets_verified" | "reopen_verified" })
  | (EvidenceChat & { kind: "receipt" | "terminal"; driver_ms: number })
  | (EvidenceChat & BrowserSample & { kind: "sample" })
  | { kind: "overlap_verified" };

class AcceptanceError extends Error {}

function insist(condition: unknown, message: string): asserts condition {
  if (!condition) throw new AcceptanceError(message);
}

function validEvidenceMs(value: number) {
  return Number.isFinite(value) && value >= 0 && value <= 1e9;
}

class EvidenceSpool {
  private pending = Promise.resolve();
  private failed = false;
  private finished = false;
  private readonly events = new Set<string>();

  private constructor(private readonly file: FileHandle) {}

  static async collect<T>(
    path: string,
    observe: (spool: EvidenceSpool) => T | Promise<T>,
  ) {
    const spool = await EvidenceSpool.open(path);
    try {
      return await observe(spool);
    } finally {
      await spool.finish();
    }
  }

  private static async open(path: string) {
    const file = await open(
      path,
      constants.O_WRONLY |
        constants.O_APPEND |
        constants.O_NOFOLLOW |
        constants.O_NONBLOCK,
    ).catch(() => {
      throw new AcceptanceError(
        "Could not open the private Luna evidence spool",
      );
    });
    try {
      const stat = await file.stat();
      insist(
        stat.isFile() &&
          stat.size === 0 &&
          stat.nlink === 1 &&
          stat.uid === process.getuid?.() &&
          (stat.mode & 0o077) === 0,
        "Expected a fresh private Luna evidence spool",
      );
      return new EvidenceSpool(file);
    } catch {
      await file.close().catch(() => {
        throw new AcceptanceError(
          "Could not close the rejected Luna evidence spool",
        );
      });
      throw new AcceptanceError("Expected a fresh private Luna evidence spool");
    }
  }

  private emit(event: EvidenceEvent) {
    const key = "slot" in event ? `${event.kind}:${event.slot}` : event.kind;
    const line = `${JSON.stringify(event)}\n`;
    const bytes = Buffer.byteLength(line);
    insist(
      !this.finished &&
        !this.events.has(key) &&
        this.events.size < MAX_EVIDENCE_EVENTS &&
        bytes <= MAX_EVIDENCE_LINE_BYTES,
      "Luna evidence event exceeded the private spool contract",
    );
    this.events.add(key);
    this.pending = this.pending
      .then(async () => {
        if (this.failed) return;
        const { bytesWritten } = await this.file.write(line);
        insist(bytesWritten === bytes, "Incomplete Luna evidence spool write");
      })
      .catch(() => {
        this.failed = true;
      });
  }

  identity({
    engineSha,
    jsSha,
    cssSha,
  }: Pick<Plan, "engineSha" | "jsSha" | "cssSha">) {
    this.emit({
      kind: "browser_identity",
      engine_sha256: engineSha,
      gui_js_sha256: jsSha,
      gui_css_sha256: cssSha,
      model: MODEL,
      worker_identity_matched: true,
    });
  }

  forChat(slot: Slot, chatId: string) {
    insist(SYNTHETIC_CHAT_ID.test(chatId), "Expected a synthetic Luna chat ID");
    const chat = { slot, chat_id: chatId };
    const phase = (kind: "receipt" | "terminal", driver_ms: number) => {
      insist(validEvidenceMs(driver_ms), "Invalid Luna driver timestamp");
      this.emit({ kind, ...chat, driver_ms });
    };
    return {
      assetsVerified: () => this.emit({ kind: "assets_verified", ...chat }),
      receipt: (at: number) => phase("receipt", at),
      terminal: (at: number) => phase("terminal", at),
      sample: ({
        surface,
        click_to_visible_ms,
        visible_to_useful_assistant_ms,
      }: BrowserSample) => {
        insist(
          validEvidenceMs(click_to_visible_ms) &&
            validEvidenceMs(visible_to_useful_assistant_ms),
          "Invalid Luna browser observation timing",
        );
        this.emit({
          kind: "sample",
          ...chat,
          surface,
          click_to_visible_ms,
          visible_to_useful_assistant_ms,
        });
      },
      reopenVerified: () => {
        insist(
          slot === "serial-1",
          "Only the first serial Luna chat is reopened",
        );
        this.emit({ kind: "reopen_verified", ...chat });
      },
    };
  }

  overlapVerified() {
    this.emit({ kind: "overlap_verified" });
  }

  private async finish() {
    this.finished = true;
    await this.pending;
    try {
      await this.file.close();
    } catch {
      this.failed = true;
    }
    insist(!this.failed, "Could not finish the private Luna evidence spool");
  }
}

function record(value: unknown): Json {
  return value && typeof value === "object" && !Array.isArray(value)
    ? (value as Json)
    : {};
}

function text(value: unknown): string {
  return typeof value === "string" ? value.trim() : "";
}

function planFromRunner(): Plan {
  const {
    REFACT_LUNA_LIVE,
    REFACT_LUNA_ORIGIN,
    REFACT_LUNA_ENGINE_INSTANCE_ID,
    REFACT_LUNA_ENGINE_SHA256,
    REFACT_LUNA_GUI_JS_SHA256,
    REFACT_LUNA_GUI_CSS_SHA256,
    REFACT_LUNA_EVIDENCE_SPOOL,
  } = process.env;
  insist(
    REFACT_LUNA_LIVE === "1" &&
      REFACT_LUNA_ORIGIN &&
      REFACT_LUNA_ENGINE_INSTANCE_ID &&
      /^[!-~]{1,128}$/.test(REFACT_LUNA_ENGINE_INSTANCE_ID) &&
      REFACT_LUNA_ENGINE_SHA256 &&
      SHA256.test(REFACT_LUNA_ENGINE_SHA256) &&
      REFACT_LUNA_GUI_JS_SHA256 &&
      SHA256.test(REFACT_LUNA_GUI_JS_SHA256) &&
      REFACT_LUNA_GUI_CSS_SHA256 &&
      SHA256.test(REFACT_LUNA_GUI_CSS_SHA256) &&
      REFACT_LUNA_EVIDENCE_SPOOL &&
      isAbsolute(REFACT_LUNA_EVIDENCE_SPOOL),
    "Run this test only through owned_instant_chat_browser.py with --allow-real-luna",
  );
  const url = new URL(REFACT_LUNA_ORIGIN);
  insist(
    /^http:\/\/127\.0\.0\.1:[0-9]+$/.test(REFACT_LUNA_ORIGIN) &&
      Number(url.port) >= 1024 &&
      url.port !== "8001",
    "Refusing a non-owned or reserved loopback address",
  );
  return {
    origin: url.origin,
    workerInstanceId: REFACT_LUNA_ENGINE_INSTANCE_ID,
    engineSha: REFACT_LUNA_ENGINE_SHA256,
    jsSha: REFACT_LUNA_GUI_JS_SHA256,
    cssSha: REFACT_LUNA_GUI_CSS_SHA256,
    evidenceSpool: REFACT_LUNA_EVIDENCE_SPOOL,
  };
}

function allowedBrowserGet(url: URL, chatId: string): boolean {
  const path = url.pathname;
  if (path === "/" || path === "/index.html") {
    return url.searchParams.get("chat") === chatId;
  }
  if (
    path === "/favicon.ico" ||
    path === EMBEDDED.script ||
    path === EMBEDDED.stylesheet
  )
    return !url.search;
  if (
    /^\/dist\/chat\/(?:[\w-]+\/)*[\w.-]+\.(?:woff2?|ttf|png|svg|webp|jpg|ico)$/.test(
      path,
    )
  )
    return !url.search;
  return (
    !url.search &&
    (BROWSER_GET.has(path) ||
      path === `/v1/trajectories/${chatId}` ||
      path === `/v1/trajectories/${chatId}/path` ||
      path === `/v1/chats/${chatId}/app-workspace`)
  );
}

async function assertBrowserAsset(
  page: Page,
  plan: Plan,
  kind: keyof typeof EMBEDDED,
  expected: string,
) {
  const response = await page.waitForResponse(
    (entry) =>
      entry.url() === plan.origin + EMBEDDED[kind] &&
      entry.request().resourceType() === kind,
    { timeout: 35_000 },
  );
  insist(
    response.status() === 200 &&
      !response.request().redirectedFrom() &&
      !response.fromServiceWorker(),
    `Embedded GUI ${kind} did not come directly from the owned engine`,
  );
  const actual = createHash("sha256")
    .update(await response.body())
    .digest("hex");
  insist(actual === expected, `Embedded GUI ${kind} SHA256 mismatch`);
}

async function openPinnedChat(page: Page, plan: Plan, chatId: string) {
  await Promise.all([
    assertBrowserAsset(page, plan, "script", plan.jsSha),
    assertBrowserAsset(page, plan, "stylesheet", plan.cssSha),
    page.goto(`${plan.origin}/?chat=${chatId}`, {
      timeout: 35_000,
      waitUntil: "load",
    }),
  ]);
}

function localFetch(plan: Plan, path: string, init: RequestInit = {}) {
  return fetch(plan.origin + path, {
    signal: AbortSignal.timeout(PHASE_MS),
    ...init,
    redirect: "error",
  });
}

async function localJson(
  plan: Plan,
  path: string,
  expected: number,
  init?: RequestInit,
) {
  const response = await localFetch(plan, path, init);
  insist(
    response.status === expected,
    `Owned engine ${path} returned HTTP ${response.status}`,
  );
  return record(await response.json());
}

function localPost(body: Json): RequestInit {
  return {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  };
}

async function* busRecords(body: ReadableStream<Uint8Array>) {
  const reader = body.getReader();
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let buffer = "";
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) {
        insist(!buffer, "Incomplete Luna bus record");
        return;
      }
      buffer += decoder.decode(value, { stream: true });
      let end: RegExpExecArray | null;
      while ((end = /\r?\n\r?\n/.exec(buffer))) {
        const frame = buffer.slice(0, end.index);
        buffer = buffer.slice(end.index + end[0].length);
        insist(
          Buffer.byteLength(frame) <= MAX_RECORD_BYTES + 16,
          "Luna bus record exceeded its limit",
        );
        const data = frame
          .split(/\r?\n/)
          .filter((line) => line.startsWith("data:"))
          .map((line) => line.slice(5).replace(/^ /, ""));
        if (!data.length) continue;
        const envelope = record(JSON.parse(data.join("\n")));
        insist(envelope.v === 1, "Expected a Luna v1 bus envelope");
        yield envelope;
      }
      insist(
        buffer.length <= MAX_RECORD_BYTES + 16,
        "Incomplete Luna bus record exceeded its limit",
      );
    }
  } finally {
    void reader.cancel().catch(() => undefined);
    reader.releaseLock();
  }
}

async function workerHello(
  feed: AsyncGenerator<Json>,
  { workerInstanceId }: Plan,
) {
  const hello = record((await feed.next()).value);
  const payload = record(hello.payload);
  const identity = record(payload.identity);
  const connectionId = text(payload.connection_id);
  const projectId = text(identity.project_id);
  insist(
    hello.topic === "_bus" &&
      hello.type === "hello" &&
      identity.kind === "worker" &&
      identity.instance_id === workerInstanceId &&
      SYNTHETIC_CHAT_ID.test(connectionId) &&
      /^[\w-]{1,128}$/.test(projectId),
    "Owned worker bus hello did not match",
  );
  return { connectionId, projectId };
}

function isEventStream(contentType?: string | null) {
  return /^text\/event-stream(?:[;\s]|$)/i.test(contentType ?? "");
}

function topicMatches(scope: Json, projectId: string, chatId?: string) {
  return (
    scope.kind === "project" &&
    scope.project_id === projectId &&
    scope.chat_id === chatId &&
    scope.resource_id === undefined &&
    scope.variant === undefined
  );
}

function snapshotParts(envelope: Json) {
  const { encoding, byte_length, chunk_count } = record(envelope.payload);
  insist(
    encoding === "base64-json" &&
      typeof byte_length === "number" &&
      Number.isSafeInteger(byte_length) &&
      byte_length > 0 &&
      byte_length <= MAX_SYNTHETIC_SNAPSHOT_BYTES &&
      typeof chunk_count === "number" &&
      Number.isSafeInteger(chunk_count) &&
      chunk_count > 0 &&
      chunk_count <= 32,
    "Luna chunked snapshot exceeded the synthetic run limit",
  );
  return {
    byteLength: byte_length,
    count: chunk_count,
    bytes: 0,
    chunks: [] as Buffer[],
  };
}

async function* topicEvents(
  feed: AsyncGenerator<Json>,
  topic: "catalog.caps" | "chat.thread",
  projectId: string,
  chatId?: string,
  expectedRevision?: number,
) {
  let cursor: { epoch: string; seq: string } | undefined;
  let parts: ReturnType<typeof snapshotParts> | undefined;
  let ready = false;
  let revision = 0;
  for await (const frame of feed) {
    const payload = record(frame.payload);
    if (frame.topic === "_bus") {
      insist(
        frame.type === "heartbeat" ||
          frame.type === "subscription_ack" ||
          (frame.type === "topic_error" &&
            (payload.topic !== topic ||
              !topicMatches(record(payload.scope), projectId, chatId))),
        "The Luna bus closed or rejected the measured topic",
      );
      if (frame.type === "subscription_ack") {
        const ackRevision = payload.subscription_revision;
        insist(
          typeof ackRevision === "number" &&
            Number.isSafeInteger(ackRevision) &&
            ackRevision >= revision &&
            (expectedRevision === undefined ||
              (payload.request_id === 1 && ackRevision === expectedRevision)),
          "Unexpected Luna subscription acknowledgement",
        );
        revision = ackRevision;
      }
      continue;
    }
    if (frame.topic !== topic) continue;
    insist(
      topicMatches(record(frame.scope), projectId, chatId) &&
        typeof frame.epoch === "string" &&
        frame.epoch.length > 0 &&
        typeof frame.seq === "string" &&
        /^(?:0|[1-9][0-9]{0,19})$/.test(frame.seq) &&
        revision > 0 &&
        frame.subscription_revision === revision,
      "Luna bus record did not belong to the acknowledged topic scope",
    );
    if (!cursor) cursor = { epoch: frame.epoch, seq: frame.seq };
    insist(
      frame.epoch === cursor.epoch,
      "Luna bus epoch changed during observation",
    );
    if (ready) {
      insist(
        frame.type === "delta" && BigInt(frame.seq) === BigInt(cursor.seq) + 1n,
        "Luna topic was resnapshotted or lost a delta during observation",
      );
      cursor = { epoch: frame.epoch, seq: frame.seq };
      insist(
        !chatId || payload.chat_id === chatId,
        "Luna chat delta had a different chat ID",
      );
      yield payload;
    } else {
      insist(
        frame.seq === cursor.seq,
        "Luna snapshot cursor changed during assembly",
      );
      let snapshot: Json;
      switch (frame.type) {
        case "snapshot":
          insist(!parts, "Luna snapshot interrupted an unfinished snapshot");
          snapshot = payload;
          break;
        case "snapshot_begin":
          insist(!parts, "Duplicate Luna chunked snapshot start");
          parts = snapshotParts(frame);
          continue;
        case "snapshot_chunk": {
          insist(
            parts &&
              payload.index === parts.chunks.length &&
              parts.chunks.length < parts.count &&
              typeof payload.data === "string",
            "Unexpected Luna snapshot chunk",
          );
          const bytes = Buffer.from(payload.data, "base64");
          parts.bytes += bytes.length;
          insist(
            bytes.toString("base64") === payload.data &&
              parts.bytes <= parts.byteLength,
            "Invalid Luna snapshot chunk",
          );
          parts.chunks.push(bytes);
          continue;
        }
        case "snapshot_end":
          insist(
            parts &&
              payload.chunk_count === parts.count &&
              parts.chunks.length === parts.count &&
              parts.bytes === parts.byteLength,
            "Incomplete Luna chunked snapshot",
          );
          snapshot = record(
            JSON.parse(
              new TextDecoder("utf-8", { fatal: true }).decode(
                Buffer.concat(parts.chunks),
              ),
            ),
          );
          break;
        default:
          throw new AcceptanceError("Expected a fresh Luna bus topic snapshot");
      }
      insist(
        !chatId ||
          (snapshot.type === "snapshot" && snapshot.chat_id === chatId),
        "Luna snapshot had a different chat ID",
      );
      ready = true;
      yield snapshot;
    }
  }
}

async function verifyOwnedWorker(plan: Plan) {
  const controller = new AbortController();
  const deadline = setTimeout(() => controller.abort(), PHASE_MS);
  let feed: AsyncGenerator<Json> | undefined;
  try {
    const response = await localFetch(plan, BUS, {
      signal: controller.signal,
      headers: { accept: "text/event-stream" },
    });
    insist(
      response.ok &&
        isEventStream(response.headers.get("content-type")) &&
        response.body,
      "Cannot open the owned Luna event bus",
    );
    feed = busRecords(response.body);
    const { connectionId, projectId } = await workerHello(feed, plan);
    const ack = await localJson(
      plan,
      BUS_CONTROL,
      200,
      localPost({
        connection_id: connectionId,
        request_id: 1,
        replace: [
          {
            topic: "catalog.caps",
            scope: { kind: "project", project_id: projectId },
          },
        ],
      }),
    );
    insist(
      ack.request_id === 1 && ack.subscription_revision === 1,
      "Cannot subscribe to the owned Luna catalog",
    );
    const snapshot = record(
      (await topicEvents(feed, "catalog.caps", projectId, undefined, 1).next())
        .value,
    );
    const caps = record(record(snapshot.sections).caps);
    insist(
      snapshot.schema_version === 1 &&
        Object.keys(record(caps.chat_models)).join() === MODEL &&
        record(record(caps.chat_models)[MODEL]).enabled === true &&
        caps.chat_default_model === "",
      "Exact Luna must be the sole enabled chat model with no default; no Send attempted",
    );
    return projectId;
  } finally {
    clearTimeout(deadline);
    controller.abort();
    await feed?.return(undefined);
  }
}

async function tapBrowserBus(page: Page, plan: Plan, signal: AbortSignal) {
  const session = await page.context().newCDPSession(page);
  let stream!: ReadableStreamDefaultController<Uint8Array>;
  const body = new ReadableStream<Uint8Array>(
    {
      start(controller) {
        stream = controller;
      },
      cancel() {
        dispose();
      },
    },
    new ByteLengthQueuingStrategy({ highWaterMark: 8 * 1024 * 1024 }),
  );
  let stopped = false;
  let requestId: string | undefined;
  let enabled = false;
  let queued: Buffer[] = [];
  let queuedBytes = 0;
  function dispose() {
    if (stopped) return;
    stopped = true;
    signal.removeEventListener("abort", abort);
    void session.detach().catch(() => undefined);
  }
  function fail() {
    if (stopped) return;
    stream.error(
      new AcceptanceError(
        "Could not continuously observe the browser Luna bus",
      ),
    );
    dispose();
  }
  function abort() {
    fail();
  }
  function enqueue(bytes: Buffer) {
    if (stopped || bytes.length === 0) return;
    if ((stream.desiredSize ?? 0) < bytes.length) {
      fail();
      return;
    }
    stream.enqueue(bytes);
  }
  signal.addEventListener("abort", abort, { once: true });
  if (signal.aborted) abort();
  session.on("Network.responseReceived", ({ requestId: id, response }) => {
    if (stopped || response.url !== plan.origin + BUS) return;
    if (
      requestId ||
      response.status !== 200 ||
      !isEventStream(response.mimeType) ||
      response.fromServiceWorker
    ) {
      fail();
      return;
    }
    requestId = id;
    void session
      .send("Network.streamResourceContent", { requestId: id })
      .then(({ bufferedData }) => {
        enqueue(Buffer.from(bufferedData, "base64"));
        for (const bytes of queued) enqueue(bytes);
        queued = [];
        enabled = true;
      })
      .catch(fail);
  });
  session.on("Network.dataReceived", ({ requestId: id, data }) => {
    if (stopped || id !== requestId || data === undefined) return;
    const bytes = Buffer.from(data, "base64");
    if (enabled) enqueue(bytes);
    else {
      queuedBytes += bytes.length;
      if (queuedBytes > 8 * 1024 * 1024) {
        fail();
        return;
      }
      queued.push(bytes);
    }
  });
  for (const event of [
    "Network.loadingFinished",
    "Network.loadingFailed",
  ] as const) {
    session.on(event, ({ requestId: id }) => {
      if (id === requestId) fail();
    });
  }
  try {
    await session.send("Network.enable");
  } catch {
    fail();
  }
  const feed = busRecords(body);
  return { feed, close: dispose, isActive: () => !stopped };
}

type Command = { requestId: string; messageId: string; revision: string };
type CanonicalMessage = { id: string; content: string };

async function terminalTurn(
  feed: AsyncIterable<Json>,
  submission: () => Command | undefined,
  prompt: string,
  answer: string,
  onTerminal: (at: number) => void,
) {
  let user: CanonicalMessage | undefined;
  let assistant: CanonicalMessage | undefined;
  let assistantId = "";
  let stopped = false;
  let idle = false;
  let progressId: unknown;
  let acknowledged = false;
  let completed = false;
  let streamed = "";
  for await (const event of feed) {
    const command = submission();
    switch (event.type) {
      case "snapshot":
      case "snapshot_chunk":
        throw new AcceptanceError(
          "Luna chat thread was resnapshotted during the measured turn",
        );
      case "ack":
        if (command && event.client_request_id === command.requestId) {
          insist(event.accepted === true, "Engine rejected the browser's Send");
          const acknowledgment = record(event.result);
          insist(
            !acknowledged &&
              acknowledgment.status === "queued" &&
              acknowledgment.settings_revision === command.revision,
            "Luna bus ACK did not match the queued browser submission and its revision",
          );
          acknowledged = true;
        }
        break;
      case "thread_updated":
        insist(
          (event.model === undefined || event.model === MODEL) &&
            (event.mode === undefined || event.mode === MODE),
          "The engine switched model or mode during the run",
        );
        break;
      case "runtime_updated":
        insist(
          !event.error && !event.paused && event.state !== "error",
          "The chat entered an error or paused runtime",
        );
        if (command) idle = event.state === "idle";
        break;
      case "turn_progress_updated": {
        if (!command) break;
        const { stage, turn_id } = record(event.turn_progress);
        insist(
          stage !== "failed" && stage !== "blocked" && stage !== "cancelled",
          "The measured turn did not complete successfully",
        );
        if (stage === "queued") {
          insist(
            progressId === undefined && turn_id !== undefined,
            "Unexpected duplicate or unidentified turn",
          );
          progressId = turn_id;
        }
        if (stage === "completed" && turn_id === progressId) completed = true;
        break;
      }
      case "message_added": {
        const message = record(event.message);
        insist(
          message.role !== "error" &&
            message.role !== "tool" &&
            message.role !== "context_file",
          "The prompts-only turn produced an error, tool call or context attachment",
        );
        if (message.role === "user") {
          insist(
            command &&
              !user &&
              typeof message.content === "string" &&
              text(message.content) === prompt &&
              typeof message.message_id === "string" &&
              text(message.message_id) &&
              command.messageId === message.client_message_id,
            "Canonical user message did not correlate to the browser Send",
          );
          user = { id: message.message_id, content: message.content };
        }
        if (message.role === "assistant") {
          insist(
            !assistant &&
              stopped &&
              message.message_id === assistantId &&
              !record(message.extra).interrupted &&
              (!Array.isArray(message.tool_calls) ||
                message.tool_calls.length === 0) &&
              typeof message.content === "string" &&
              text(message.content) === answer &&
              text(streamed) === answer,
            "Canonical assistant did not match the correlated stream and unique expected reply",
          );
          assistant = { id: assistantId, content: message.content };
        }
        break;
      }
      case "stream_started":
        insist(
          user &&
            !assistantId &&
            typeof event.message_id === "string" &&
            text(event.message_id),
          "Unexpected assistant stream for this chat",
        );
        assistantId = event.message_id;
        idle = false;
        break;
      case "stream_delta":
        insist(
          assistantId && event.message_id === assistantId,
          "Assistant delta did not belong to the measured stream",
        );
        if (Array.isArray(event.ops)) {
          for (const item of event.ops as unknown[]) {
            const op = record(item);
            if (op.op === "append_content" && typeof op.text === "string")
              streamed += op.text;
          }
        }
        break;
      case "stream_finished":
        insist(
          !stopped &&
            assistantId &&
            event.message_id === assistantId &&
            event.finish_reason === "stop",
          "The measured assistant stream did not finish normally",
        );
        stopped = true;
        break;
    }
    if (
      command &&
      acknowledged &&
      user &&
      assistant &&
      idle &&
      (progressId === undefined || completed)
    ) {
      const at = performance.now();
      onTerminal(at);
      return {
        user,
        assistant,
        requestId: command.requestId,
        at,
      };
    }
  }
  throw new AcceptanceError(
    "Luna chat bus ended without a successful terminal turn",
  );
}

function assertReopenSnapshot(
  snapshot: Json,
  chatId: string,
  { user, assistant }: Awaited<ReturnType<typeof terminalTurn>>,
) {
  const thread = record(snapshot.thread);
  const runtime = record(snapshot.runtime);
  const progress = record(snapshot.turn_progress);
  insist(
    snapshot.type === "snapshot" &&
      thread.id === chatId &&
      thread.model === MODEL &&
      thread.mode === MODE &&
      runtime.state === "idle" &&
      !runtime.error &&
      !runtime.paused &&
      runtime.queue_size === 0 &&
      (runtime.queued_items === undefined ||
        (Array.isArray(runtime.queued_items) &&
          runtime.queued_items.length === 0)) &&
      (snapshot.turn_progress === undefined ||
        progress.stage === "completed") &&
      Array.isArray(snapshot.messages),
    "Reopened chat did not return a fresh, idle Luna snapshot with no queued turn",
  );
  const messages = (snapshot.messages as unknown[])
    .map(record)
    .filter((message) => message.role !== "event");
  insist(
    user.id !== assistant.id &&
      messages.length === 2 &&
      messages[0].role === "user" &&
      messages[0].message_id === user.id &&
      messages[0].content === user.content &&
      messages[1].role === "assistant" &&
      messages[1].message_id === assistant.id &&
      messages[1].content === assistant.content &&
      !record(messages[1].extra).interrupted,
    "Fresh snapshot did not contain exactly the previously correlated canonical turn",
  );
}

async function assertReopenRender(
  page: Page,
  { user, assistant }: Awaited<ReturnType<typeof terminalTurn>>,
) {
  const rows = page.locator(ROW);
  const matches = [user, assistant].map(({ id, content }) => {
    const row = page.locator(
      `${ROW}[data-chat-scroll-anchor-key=${JSON.stringify(id)}]`,
    );
    const options = { exact: true };
    return {
      row,
      textInRow: row.getByText(content, options),
      copies: rows.getByText(content, options),
    };
  });
  const composer = page.getByTestId("chat-form-textarea");
  await Promise.all([
    ...matches.map(({ textInRow }) =>
      textInRow.waitFor({ state: "visible", timeout: 15_000 }),
    ),
    composer.waitFor({ state: "visible", timeout: 15_000 }),
  ]);
  for (const { row, copies } of matches)
    insist(
      (await row.count()) === 1 && (await copies.count()) === 1,
      "Reopened GUI did not render each canonical message exactly once",
    );
  const visibleMessages = page.locator(`${ROW}:visible`).filter({
    hasNot: page.getByTestId("event-row"),
  });
  insist(
    (await visibleMessages.count()) === 2,
    "Reopened GUI rendered an unexpected visible message row",
  );
  insist(
    (await composer.inputValue()) === "",
    "Reopened GUI restored a nonempty composer",
  );
  const ghosts = page.locator(
    `ul[aria-label="Pending message submissions"], ${QUEUE}, [data-testid="queue-header"]`,
  );
  insist((await ghosts.count()) === 0, "Reopened GUI showed a pending ghost");
}

async function armRenderProbe(send: Locator, prompt: string, answer: string) {
  const [marker] = answer.split(" ", 1);
  insist(marker, "Expected the synthetic reply to start with a marker");
  return send.evaluateHandle(
    (
      button,
      {
        rowSelector,
        pendingSelector,
        queueSelector,
        prompt,
        answer,
        marker,
        timeout,
      },
    ) => {
      type FirstVisible = {
        at: number;
        surface: "pending" | "canonical";
        key: string;
      };
      const state = {
        click: -1,
        trusted: false,
        hidden: false,
        user: null as FirstVisible | null,
        queued: new Map<string, number>(),
        assistant: new Map<string, number>(),
      };
      const visible = (node: HTMLElement) => {
        const rect = node.getBoundingClientRect();
        const clip = node
          .closest('[data-testid="chat-virtuoso-scroller"]')
          ?.getBoundingClientRect();
        return (
          node.checkVisibility({
            visibilityProperty: true,
            opacityProperty: true,
          }) &&
          rect.width > 0 &&
          rect.height > 0 &&
          rect.bottom > Math.max(0, clip?.top ?? 0) &&
          rect.top <
            Math.min(window.innerHeight, clip?.bottom ?? window.innerHeight) &&
          rect.right > 0 &&
          rect.left < window.innerWidth
        );
      };
      const readableRange = (node: HTMLElement, range: Range) => {
        const text = range.getBoundingClientRect();
        if (text.width <= 0 || text.height <= 0) return false;

        const viewport =
          document.compatMode === "BackCompat"
            ? document.body
            : document.documentElement;
        let top = 0;
        let left = 0;
        let bottom = viewport.clientHeight;
        let right = viewport.clientWidth;
        for (let el: HTMLElement | null = node; el; el = el.parentElement) {
          const { display, overflowX, overflowY } = getComputedStyle(el);
          if (
            display === "contents" ||
            display === "inline" ||
            (overflowX === "visible" && overflowY === "visible")
          )
            continue;
          const box = el.getBoundingClientRect();
          if (overflowX !== "visible") {
            const edge = box.left + el.clientLeft;
            left = Math.max(left, edge);
            right = Math.min(right, edge + el.clientWidth);
          }
          if (overflowY !== "visible") {
            const edge = box.top + el.clientTop;
            top = Math.max(top, edge);
            bottom = Math.min(bottom, edge + el.clientHeight);
          }
        }
        return (
          text.left >= left &&
          text.right <= right &&
          text.top >= top &&
          text.bottom <= bottom
        );
      };
      const readablePreview = (node: HTMLElement) => {
        if (!visible(node) || node.scrollWidth > node.clientWidth) return false;
        const range = document.createRange();
        range.selectNodeContents(node);
        return readableRange(node, range);
      };
      const readableMarker = (part: HTMLElement) => {
        if (part.childElementCount !== 0 || !visible(part)) return false;
        const leadingText = part.firstChild;
        if (!(leadingText instanceof Text)) return false;
        const start = leadingText.length - leadingText.data.trimStart().length;
        if (!leadingText.data.startsWith(marker, start)) return false;
        const range = document.createRange();
        range.setStart(leadingText, start);
        range.setEnd(leadingText, start + marker.length);
        return readableRange(part, range);
      };
      const assistantProseSelector =
        ':scope > .rt-ContainerInner > .rf-enter-rise:has(> [data-testid="message-footer"][data-overlay="false"])' +
        " > .rt-Box.rt-r-py-4 > div > div:first-child";
      document.addEventListener(
        "click",
        (event) => {
          if (
            !(event.target instanceof Element) ||
            !event.target.closest('button[aria-label="Send message"]')
          )
            return;
          if (state.click !== -1) return;
          state.click = event.timeStamp;
          state.trusted = event.isTrusted;
          const sample = () => {
            const at = performance.now();
            if (at - state.click > timeout) return;
            if (document.visibilityState !== "visible") state.hidden = true;
            if (!state.user) {
              for (const node of document.querySelectorAll<HTMLElement>(
                pendingSelector,
              )) {
                if (node.textContent?.trim() === prompt && visible(node)) {
                  state.user = { at, surface: "pending", key: "" };
                  break;
                }
              }
            }
            for (const row of document.querySelectorAll<HTMLElement>(
              queueSelector,
            )) {
              const key = row.dataset.deliveryId;
              const preview = row.querySelector<HTMLElement>(
                "button[aria-controls] > span:last-child",
              );
              if (
                key &&
                !state.queued.has(key) &&
                preview?.innerText.trim() === prompt &&
                readablePreview(preview)
              )
                state.queued.set(key, at);
            }
            for (const row of document.querySelectorAll<HTMLElement>(
              rowSelector,
            )) {
              const key = row.dataset.chatScrollAnchorKey;
              if (!key || !visible(row)) continue;
              if (!state.user && row.innerText.includes(prompt))
                state.user = { at, surface: "canonical", key };
              if (state.assistant.has(key)) continue;
              for (const part of row.querySelectorAll<HTMLElement>(
                assistantProseSelector,
              )) {
                const prose = part.innerText.trim();
                if (
                  prose.startsWith(marker) &&
                  answer.startsWith(prose) &&
                  !part.closest(
                    '[data-assistant-lead], [data-testid="reasoning-content"]',
                  ) &&
                  readableMarker(part)
                ) {
                  state.assistant.set(key, at);
                  break;
                }
              }
            }
            requestAnimationFrame(sample);
          };
          requestAnimationFrame(sample);
        },
        { capture: true },
      );
      if (!button.isConnected)
        throw new Error("Send button detached before probe installation");
      return state;
    },
    {
      rowSelector: ROW,
      pendingSelector: PENDING,
      queueSelector: QUEUE,
      prompt,
      answer,
      marker,
      timeout: PHASE_MS,
    },
  );
}

type Sample = BrowserSample & {
  receipt_at: number;
  terminal_at: number;
};

function earliestUserSurface(
  user: { surface: "pending" | "canonical"; at: number } | null,
  queued: number | undefined,
): { surface: Surface; at: number } | null {
  return queued !== undefined && (!user || queued < user.at)
    ? { surface: "queued", at: queued }
    : user;
}

function matchesSend(
  body: Json,
  prompt: string,
  revision: string,
  expectedMutation?: string,
) {
  const settings = record(body.settings);
  const mutation = record(settings.pending_patch);
  const patch = record(mutation.patch);
  const settingsMatch =
    expectedMutation === undefined
      ? settings.revision === revision
      : Object.keys(mutation).length === 3 &&
        mutation.mutation_id === expectedMutation &&
        SYNTHETIC_CHAT_ID.test(expectedMutation) &&
        mutation.expected_revision === revision &&
        patch.model === MODEL &&
        patch.mode === MODE &&
        Object.entries(patch).every(
          ([key, value]) =>
            key === "model" ||
            key === "mode" ||
            (key === "tool_use" && value === "agent") ||
            ([
              "include_project_info",
              "boost_reasoning",
              "auto_enrichment_enabled",
              "auto_compact_enabled",
            ].includes(key) &&
              typeof value === "boolean"),
        );
  return (
    Object.keys(body).every((key) =>
      [
        "type",
        "content",
        "client_request_id",
        "client_message_id",
        "settings",
        "priority",
        "attachments",
        "context_files",
        "app_context_ids",
        "suppress_auto_enrichment",
      ].includes(key),
    ) &&
    body.type === "user_message_versioned" &&
    body.content === prompt &&
    typeof body.client_request_id === "string" &&
    SYNTHETIC_CHAT_ID.test(body.client_request_id) &&
    body.client_message_id === body.client_request_id &&
    body.priority === false &&
    (body.suppress_auto_enrichment === undefined ||
      typeof body.suppress_auto_enrichment === "boolean") &&
    ["attachments", "context_files", "app_context_ids"].every(
      (key) =>
        body[key] === undefined ||
        (Array.isArray(body[key]) && body[key].length === 0),
    ) &&
    settingsMatch &&
    Object.keys(settings).length === 1
  );
}

function matchesBusControl(
  body: Json,
  connectionId: string,
  projectId: string,
  chatId?: string,
) {
  const entries = [body.replace, body.reset];
  return (
    body.connection_id === connectionId &&
    typeof body.request_id === "number" &&
    Number.isSafeInteger(body.request_id) &&
    body.request_id > 0 &&
    Object.keys(body).every((key) =>
      ["connection_id", "request_id", "replace", "reset"].includes(key),
    ) &&
    entries.some(Array.isArray) &&
    entries.every(
      (list: unknown) =>
        list === undefined ||
        (Array.isArray(list) &&
          list.length <= 128 &&
          list.every((interest: unknown) => {
            const scope = record(record(interest).scope);
            return (
              scope.kind === "project" &&
              scope.project_id === projectId &&
              (scope.chat_id === undefined || scope.chat_id === chatId)
            );
          })),
    )
  );
}

function advancesSettingsRevision(previous: string, next: unknown) {
  return (
    typeof next === "string" &&
    /^[a-f0-9]{32}\.[a-f0-9]{16}$/.test(next) &&
    next.slice(0, 33) === previous.slice(0, 33) &&
    next > previous
  );
}

function firstSendAutoFlipRevision(
  request: { url: URL; method: string; body: Json },
  expected: {
    origin: string;
    chatId: string;
    receipt: Promise<string> | undefined;
    usedIds: ReadonlySet<string>;
    alreadyAttempted: boolean;
  },
) {
  const { url, method, body } = request;
  const mutation = record(body.mutation);
  const patch = record(mutation.patch);
  const requestId = body.client_request_id;
  const mutationId = mutation.mutation_id;
  if (
    !expected.alreadyAttempted &&
    expected.receipt &&
    url.origin === expected.origin &&
    url.pathname === `/v1/chats/${expected.chatId}/commands` &&
    !url.search &&
    method === "POST" &&
    Object.keys(body).length === 3 &&
    body.type === "set_params_versioned" &&
    typeof requestId === "string" &&
    SYNTHETIC_CHAT_ID.test(requestId) &&
    typeof mutationId === "string" &&
    SYNTHETIC_CHAT_ID.test(mutationId) &&
    requestId !== mutationId &&
    !expected.usedIds.has(requestId) &&
    !expected.usedIds.has(mutationId) &&
    Object.keys(mutation).length === 3 &&
    typeof mutation.expected_revision === "string" &&
    Object.keys(patch).length === 1 &&
    patch.auto_enrichment_enabled === false
  ) {
    return expected.receipt.then((sendRevision) =>
      mutation.expected_revision === sendRevision ? sendRevision : undefined,
    );
  }
  return undefined;
}

function matchesFirstSendAutoFlipReceipt(
  status: number,
  receipt: Json,
  command: Json,
  sendRevision: string,
) {
  const settings = record(receipt.settings);
  return (
    status === 200 &&
    receipt.status === "applied" &&
    settings.status === "applied" &&
    settings.mutation_id === record(command.mutation).mutation_id &&
    settings.result_revision === settings.current_revision &&
    advancesSettingsRevision(sendRevision, settings.result_revision)
  );
}

async function verifyNewChatModel(
  browser: Browser,
  plan: Plan,
  projectId: string,
) {
  const context = await browser.newContext({ serviceWorkers: "block" });
  const signal = AbortSignal.timeout(PHASE_MS);
  try {
    const page = await context.newPage();
    const tap = await tapBrowserBus(page, plan, signal);
    const hello = workerHello(tap.feed, plan);
    void hello.catch(() => undefined);
    const answer = `Luna ${randomUUID().slice(0, 8)}`;
    const prompt = `Reply exactly: ${answer}\n`;
    let busOpened = false;
    let violation = false;
    let armed = false;
    let chatId: string | undefined;
    let revision: string | undefined;
    let openId: string | undefined;
    let sendId: string | undefined;
    let mutationId: string | undefined;
    let sawSendResponse = false;
    let receipt: Promise<string> | undefined;
    let flip: Promise<void> | undefined;
    await context.routeWebSocket("**/*", (socket) => socket.close());
    await context.route("**/*", async (route) => {
      const request = route.request();
      const url = new URL(request.url());
      if (url.origin !== plan.origin) return route.abort();
      if (request.method() === "GET") {
        if (url.pathname === BUS && !url.search) {
          if (busOpened) {
            violation = true;
            return route.abort();
          }
          busOpened = true;
        }
        return (url.pathname === "/" && !url.search) ||
          allowedBrowserGet(url, chatId ?? "absolutely-no-chat-id")
          ? route.continue()
          : route.abort();
      }
      if (
        request.method() === "POST" &&
        url.pathname === BUS_CONTROL &&
        !url.search
      ) {
        const identity = await hello.catch(() => undefined);
        if (
          identity?.projectId === projectId &&
          matchesBusControl(
            record(request.postDataJSON()),
            identity.connectionId,
            projectId,
            revision ? chatId : undefined,
          )
        )
          return route.continue();
        violation = true;
      } else if (url.pathname.endsWith("/commands")) {
        const body = record(request.postDataJSON());
        const candidate = url.pathname.split("/")[3] ?? "";
        if (
          armed &&
          !violation &&
          SYNTHETIC_CHAT_ID.test(candidate) &&
          url.pathname === `/v1/chats/${candidate}/commands` &&
          request.method() === "POST" &&
          !url.search
        ) {
          if (
            !chatId &&
            body.type === "open_chat" &&
            Object.keys(body).length === 2 &&
            SYNTHETIC_CHAT_ID.test(text(body.client_request_id))
          ) {
            chatId = candidate;
            openId = text(body.client_request_id);
            const response = await route.fetch({ maxRedirects: 0 });
            const opened = record(await response.json());
            const openedRevision = text(opened.settings_revision);
            const incarnation = text(opened.incarnation);
            insist(
              response.status() === 200 &&
                opened.status === "created" &&
                opened.client_request_id === body.client_request_id &&
                /^[a-f0-9]{32}\.[a-f0-9]{16}$/.test(openedRevision) &&
                openedRevision.startsWith(`${incarnation}.`),
              "Unseeded browser Open did not create the expected session",
            );
            revision = openedRevision;
            return route.fulfill({ response });
          }
          const candidateMutation = text(
            record(record(body.settings).pending_patch).mutation_id,
          );
          if (
            candidate === chatId &&
            revision &&
            !sendId &&
            matchesSend(body, prompt, revision, candidateMutation)
          ) {
            sendId = text(body.client_request_id);
            mutationId = candidateMutation;
            return route.continue();
          }
          const flipRevision = chatId
            ? firstSendAutoFlipRevision(
                { url, method: request.method(), body },
                {
                  origin: plan.origin,
                  chatId,
                  receipt: sawSendResponse ? receipt : undefined,
                  usedIds: new Set(
                    [chatId, openId, sendId, mutationId].map(text),
                  ),
                  alreadyAttempted: flip !== undefined,
                },
              )
            : undefined;
          if (flipRevision) {
            flip = flipRevision
              .then(async (sendRevision) => {
                insist(
                  !violation && sendRevision !== undefined,
                  "Unseeded Luna preflight attempted a disallowed settings write",
                );
                const response = await route.fetch({ maxRedirects: 0 });
                insist(
                  matchesFirstSendAutoFlipReceipt(
                    response.status(),
                    record(await response.json()),
                    body,
                    sendRevision,
                  ),
                  "First-Send auto-enrichment flip did not advance its settings revision",
                );
                await route.fulfill({ response });
              })
              .catch(async (error: unknown) => {
                violation = true;
                await route.abort();
                throw error;
              });
            void flip.catch(() => undefined);
            return;
          }
        }
        violation = true;
      }
      return route.abort();
    });
    await Promise.all([
      assertBrowserAsset(page, plan, "script", plan.jsSha),
      assertBrowserAsset(page, plan, "stylesheet", plan.cssSha),
      page.goto(plan.origin, { timeout: PHASE_MS, waitUntil: "load" }),
    ]);
    await page
      .getByRole("button", { name: "New Chat", exact: true })
      .click({ timeout: PHASE_MS });
    await page
      .getByTestId("chat-form-textarea")
      .waitFor({ state: "visible", timeout: PHASE_MS });
    await page
      .getByTitle(MODEL, { exact: true })
      .waitFor({ state: "visible", timeout: PHASE_MS });
    insist(
      busOpened &&
        (await hello).projectId === projectId &&
        !violation &&
        !chatId,
      "Luna was not preselected on an unopened new chat with only global subscriptions",
    );
    await page.getByRole("button", { name: /^Mode: / }).click();
    await page.getByRole("button", { name: /Luna Acceptance/ }).click();
    await page.getByTitle(MODEL, { exact: true }).waitFor({ state: "visible" });
    await page.getByTestId("chat-form-textarea").fill(prompt.trimEnd());
    receipt = page
      .waitForResponse(
        (response) => {
          const request = response.request();
          const matches =
            sendId !== undefined &&
            response.url() === `${plan.origin}/v1/chats/${chatId}/commands` &&
            request.method() === "POST" &&
            record(request.postDataJSON()).client_request_id === sendId;
          if (matches) sawSendResponse = true;
          return matches;
        },
        { timeout: PHASE_MS },
      )
      .then(async (response) => {
        insist(
          response.status() === 202 &&
            !response.request().redirectedFrom() &&
            !response.fromServiceWorker(),
          `First unseeded Luna Send was not admitted: HTTP ${response.status()}`,
        );
        const queued = record(await response.json());
        const settings = record(queued.settings);
        const sendRevision = queued.settings_revision;
        insist(
          queued.status === "queued" &&
            queued.client_request_id === sendId &&
            settings.mutation_id === mutationId &&
            settings.status === "applied" &&
            settings.result_revision === sendRevision &&
            settings.current_revision === sendRevision &&
            revision &&
            typeof sendRevision === "string" &&
            advancesSettingsRevision(revision, sendRevision),
          "First Luna Send receipt did not confirm its staged model mutation",
        );
        return sendRevision;
      });
    armed = true;
    await Promise.all([
      receipt,
      page.getByRole("button", { name: "Send message", exact: true }).click(),
    ]);
    await page
      .locator(ROW)
      .getByText(answer, { exact: true })
      .waitFor({ state: "visible", timeout: PHASE_MS });
    await page
      .getByRole("button", { name: "Stop generation", exact: true })
      .waitFor({ state: "hidden", timeout: PHASE_MS });
    await flip;
    insist(
      !violation,
      "Unseeded Luna preflight attempted a disallowed request",
    );
  } finally {
    await context.close();
  }
}

test(
  "offline: first-Send auto-flip permits only one exact post after its validated receipt",
  { tag: "@luna-offline" },
  async () => {
    const origin = "http://127.0.0.1:43123";
    const chatId = randomUUID();
    const incarnation = randomUUID().replace(/-/g, "");
    const openRevision = `${incarnation}.0000000000000000`;
    const sendRevision = `${incarnation}.0000000000000001`;
    const flipRevision = `${incarnation}.0000000000000002`;
    const mutation = {
      expected_revision: sendRevision,
      mutation_id: randomUUID(),
      patch: { auto_enrichment_enabled: false },
    };
    const body = {
      type: "set_params_versioned",
      client_request_id: randomUUID(),
      mutation,
    };
    const request = {
      url: new URL(`${origin}/v1/chats/${chatId}/commands`),
      method: "POST",
      body,
    };
    let validate = (_revision: string) => {
      throw new Error("receipt promise not initialized");
    };
    const receipt = new Promise<string>((resolve) => {
      validate = resolve;
    });
    const expected = {
      origin,
      chatId,
      receipt,
      usedIds: new Set([chatId, randomUUID()]),
      alreadyAttempted: false,
    };
    expect(
      firstSendAutoFlipRevision(request, { ...expected, receipt: undefined }),
    ).toBeUndefined();
    const first = firstSendAutoFlipRevision(request, expected);
    expect(first).toBeInstanceOf(Promise);
    expect(
      firstSendAutoFlipRevision(request, {
        ...expected,
        alreadyAttempted: true,
      }),
    ).toBeUndefined();
    const stale = firstSendAutoFlipRevision(
      {
        ...request,
        body: {
          ...body,
          mutation: { ...mutation, expected_revision: openRevision },
        },
      },
      expected,
    );
    for (const invalid of [
      { url: new URL(`${origin}/v1/chats/${randomUUID()}/commands`) },
      { url: new URL(`http://127.0.0.1:43124/v1/chats/${chatId}/commands`) },
      {
        body: {
          ...body,
          mutation: { ...mutation, patch: { ...mutation.patch, model: MODEL } },
        },
      },
      { body: { ...body, client_request_id: chatId } },
      { body: { ...body, client_request_id: mutation.mutation_id } },
    ]) {
      expect(
        firstSendAutoFlipRevision({ ...request, ...invalid }, expected),
      ).toBeUndefined();
    }
    validate(sendRevision);
    await expect(first).resolves.toBe(sendRevision);
    await expect(stale).resolves.toBeUndefined();

    const settings = {
      status: "applied",
      mutation_id: mutation.mutation_id,
      result_revision: flipRevision,
      current_revision: flipRevision,
    };
    const applied = { status: "applied", settings };
    expect(
      matchesFirstSendAutoFlipReceipt(200, applied, body, sendRevision),
    ).toBe(true);
    expect(
      matchesFirstSendAutoFlipReceipt(202, applied, body, sendRevision),
    ).toBe(false);
    for (const invalid of [
      { status: "replayed" },
      { mutation_id: randomUUID() },
      { current_revision: sendRevision },
      { result_revision: sendRevision, current_revision: sendRevision },
      { result_revision: openRevision, current_revision: openRevision },
    ]) {
      expect(
        matchesFirstSendAutoFlipReceipt(
          200,
          { ...applied, settings: { ...settings, ...invalid } },
          body,
          sendRevision,
        ),
      ).toBe(false);
    }
  },
);

async function prepareChat(
  browser: Browser,
  plan: Plan,
  projectId: string,
  spool: EvidenceSpool,
  slot: Slot,
) {
  const chatId = randomUUID();
  const evidence = spool.forChat(slot, chatId);
  const marker = `Luna-${randomUUID().replace(/-/g, "").slice(0, 16)}`;
  const answer = `${marker} acceptance confirmed`;
  const prompt = `Reply with exactly this single line and nothing else: ${answer}`;
  const path = `/v1/chats/${chatId}/commands`;
  const title = `Luna acceptance ${chatId.slice(0, 8)}`;
  const controller = new AbortController();
  const context = await browser.newContext({ serviceWorkers: "block" });
  const hellos = new Map<Page, ReturnType<typeof workerHello>>();
  const busPages = new Set<Page>();
  const busActive = new Map<Page, () => boolean>();
  let outstandingPhases: Promise<unknown> | undefined;
  let outstandingSend: Promise<Sample> | undefined;
  const close = async () => {
    controller.abort();
    try {
      await context.close();
    } finally {
      await Promise.allSettled([outstandingPhases, outstandingSend]);
    }
  };
  const openPage = async (signal: AbortSignal) => {
    const page = await context.newPage();
    const tap = await tapBrowserBus(page, plan, signal);
    const hello = workerHello(tap.feed, plan).then((identity) => {
      insist(
        identity.projectId === projectId,
        "Luna browser worker project did not match preflight",
      );
      return identity;
    });
    hellos.set(page, hello);
    busActive.set(page, tap.isActive);
    const feed = topicEvents(tap.feed, "chat.thread", projectId, chatId);
    const first = hello.then(() => feed.next());
    const [, snapshot] = await Promise.all([
      openPinnedChat(page, plan, chatId),
      first,
    ]);
    insist(!snapshot.done, "Luna browser bus closed before its chat snapshot");
    return { page, feed, tap, snapshot: snapshot.value };
  };
  let expire = setTimeout(() => controller.abort(), PHASE_MS * 2);
  try {
    const openId = randomUUID();
    const setup = await localJson(
      plan,
      path,
      200,
      localPost({
        type: "open_chat",
        client_request_id: openId,
        seed: {
          model: MODEL,
          mode: MODE,
          include_project_info: false,
          auto_enrichment_enabled: false,
          auto_compact_enabled: false,
        },
      }),
    );
    const openRevision = text(setup.settings_revision);
    const incarnation = text(setup.incarnation);
    insist(
      setup.status === "created" &&
        setup.client_request_id === openId &&
        /^[a-f0-9]{32}$/.test(incarnation) &&
        openRevision.startsWith(`${incarnation}.`),
      "Could not prepare the exact synthetic chat with strict open_chat",
    );
    const titled = await localJson(
      plan,
      path,
      200,
      localPost({
        type: "set_params",
        client_request_id: randomUUID(),
        patch: { title, is_title_generated: true },
      }),
    );
    const revision = text(titled.settings_revision);
    insist(
      titled.status === "applied" && revision.startsWith(`${incarnation}.`),
      "Could not pin synthetic title metadata before the measured Send",
    );

    let armed = false;
    let completedTurn: Awaited<ReturnType<typeof terminalTurn>> | undefined;
    let submission: Command | undefined;
    let violation = false;
    await context.routeWebSocket("**/*", (socket) => socket.close());
    await context.route("**/*", async (route) => {
      const request = route.request();
      const url = new URL(request.url());
      if (url.origin !== plan.origin) return route.abort();
      if (request.method() === "GET") {
        if (url.pathname === BUS && !url.search) {
          const page = request.frame().page();
          if (!hellos.has(page) || busPages.has(page)) {
            violation = true;
            return route.abort();
          }
          busPages.add(page);
        }
        return allowedBrowserGet(url, chatId)
          ? route.continue()
          : route.abort();
      }
      if (request.method() !== "POST" || url.search) return route.abort();
      if (
        ![
          path,
          BUS_CONTROL,
          "/v1/at-command-preview",
          "/v1/at-command-completion",
        ].includes(url.pathname)
      )
        return route.abort();
      let body: Json;
      try {
        body = record(request.postDataJSON());
      } catch {
        violation = true;
        return route.abort();
      }
      if (url.pathname === BUS_CONTROL) {
        const hello = await hellos
          .get(request.frame().page())
          ?.catch(() => undefined);
        if (
          hello &&
          matchesBusControl(body, hello.connectionId, projectId, chatId)
        )
          return route.continue();
      } else if (url.pathname === "/v1/at-command-completion") {
        return text(body.query) === prompt ? route.continue() : route.abort();
      } else if (url.pathname === "/v1/at-command-preview") {
        const meta = record(body.meta);
        const messages: unknown[] = Array.isArray(body.messages)
          ? body.messages
          : [];
        const message = record(messages[0]);
        return body.model === MODEL &&
          meta.chat_id === chatId &&
          messages.length === 1 &&
          message.role === "user" &&
          text(message.content) === prompt
          ? route.continue()
          : route.abort();
      } else if (
        armed &&
        !submission &&
        !violation &&
        busActive.get(request.frame().page())?.() &&
        matchesSend(body, `${prompt}\n`, revision)
      ) {
        submission = {
          requestId: text(body.client_request_id),
          messageId: text(body.client_message_id),
          revision,
        };
        return route.continue();
      }
      violation = true;
      return route.abort();
    });
    const { page, feed, tap, snapshot } = await openPage(controller.signal);
    const thread = record(snapshot.thread);
    const runtime = record(snapshot.runtime);
    insist(
      !violation &&
        snapshot.settings_revision === revision &&
        thread.id === chatId &&
        thread.model === MODEL &&
        thread.mode === MODE &&
        thread.title === title &&
        thread.is_title_generated === true &&
        thread.include_project_info === false &&
        thread.auto_enrichment_enabled === false &&
        thread.auto_compact_enabled === false &&
        runtime.state === "idle" &&
        runtime.queue_size === 0 &&
        !runtime.error &&
        !runtime.paused &&
        Array.isArray(snapshot.messages) &&
        snapshot.messages.every(
          (message: unknown) => record(message).role === "event",
        ),
      "Synthetic bus snapshot did not pin chat, settings revision, and prompts-only idle settings",
    );
    evidence.assetsVerified();
    const draft = page.getByTestId("chat-form-textarea");
    const send = page.getByRole("button", {
      name: "Send message",
      exact: true,
    });
    await draft.fill(prompt, { timeout: 20_000 });
    const probe = await armRenderProbe(send, prompt, answer);
    const chat = {
      close: async () => {
        clearTimeout(expire);
        await close();
      },
      observeSend: async (): Promise<Sample> => {
        clearTimeout(expire);
        expire = setTimeout(() => controller.abort(), PHASE_MS + 5_000);
        const receipt = page
          .waitForResponse(
            (response) => {
              const request = response.request();
              return (
                request.url() === plan.origin + path &&
                request.method() === "POST" &&
                submission !== undefined &&
                record(request.postDataJSON()).client_request_id ===
                  submission.requestId
              );
            },
            { timeout: PHASE_MS },
          )
          .then(async (response) => {
            const at = performance.now();
            insist(
              response.status() === 202 &&
                !response.request().redirectedFrom() &&
                !response.fromServiceWorker(),
              `Browser Send returned HTTP ${response.status()}`,
            );
            const result = record(await response.json());
            insist(
              result.status === "queued" &&
                result.client_request_id === submission?.requestId &&
                result.settings_revision === revision &&
                result.settings === undefined,
              "Browser Send receipt did not match the submission and seeded revision",
            );
            evidence.receipt(at);
            return at;
          });
        const outcome = terminalTurn(
          feed,
          () => submission,
          prompt,
          answer,
          evidence.terminal,
        );
        armed = true;
        const click = send.click({ timeout: 15_000 });
        outstandingPhases = Promise.allSettled([receipt, outcome, click]);
        const [receiptAt, terminal] = await Promise.all([
          receipt,
          outcome,
          click,
        ]);
        await page
          .locator(
            `${ROW}[data-chat-scroll-anchor-key="${terminal.assistant.id}"]`,
          )
          .getByText(answer, { exact: true })
          .waitFor({ state: "visible", timeout: 5000 });
        await page.evaluate(
          () =>
            new Promise<void>((resolve) => {
              requestAnimationFrame(() => resolve());
            }),
        );
        const timing = await probe.evaluate(
          (state, { userId, assistantId, requestId }) => ({
            click: state.click,
            trusted: state.trusted,
            hidden: state.hidden,
            user:
              state.user &&
              (state.user.surface === "pending" || state.user.key === userId)
                ? state.user
                : null,
            queued: state.queued.get(requestId),
            assistant: state.assistant.get(assistantId),
          }),
          {
            userId: terminal.user.id,
            assistantId: terminal.assistant.id,
            requestId: terminal.requestId,
          },
        );
        const firstVisible = earliestUserSurface(timing.user, timing.queued);
        insist(
          !violation &&
            timing.trusted &&
            !timing.hidden &&
            firstVisible &&
            timing.assistant !== undefined &&
            firstVisible.at >= timing.click &&
            timing.assistant >= firstVisible.at,
          "Missing or inconsistent browser render observations on the correlated transcript",
        );
        completedTurn = terminal;
        const sample = {
          surface: firstVisible.surface,
          click_to_visible_ms: firstVisible.at - timing.click,
          visible_to_useful_assistant_ms: timing.assistant - firstVisible.at,
        };
        evidence.sample(sample);
        return { ...sample, receipt_at: receiptAt, terminal_at: terminal.at };
      },
      reopen: async () => {
        insist(completedTurn, "No completed serial turn to reopen");
        armed = false;
        tap.close();
        await page.close();
        hellos.delete(page);
        busActive.delete(page);
        busPages.delete(page);
        const reopened = await openPage(AbortSignal.timeout(15_000));
        try {
          assertReopenSnapshot(reopened.snapshot, chatId, completedTurn);
          await assertReopenRender(reopened.page, completedTurn);
        } finally {
          reopened.tap.close();
        }
        insist(!violation, "Reopened GUI attempted a disallowed chat command");
        evidence.reopenVerified();
        return { slot, chat_id: chatId };
      },
    };
    return {
      close: chat.close,
      reopen: chat.reopen,
      send: () => {
        outstandingSend = chat.observeSend();
        return outstandingSend;
      },
    };
  } catch (error) {
    clearTimeout(expire);
    await close();
    throw error;
  }
}

function summarize(samples: Sample[]) {
  function stats(
    key: "click_to_visible_ms" | "visible_to_useful_assistant_ms",
  ) {
    const values = samples.map((sample) => sample[key]).sort((a, b) => a - b);
    const rank = (quantile: number) =>
      values[Math.ceil(values.length * quantile) - 1];
    return {
      n: values.length,
      p50: rank(0.5),
      p95: rank(0.95),
      samples: values,
    };
  }
  return {
    first_visible_surface: samples.map((sample) => sample.surface),
    click_to_visible_ms: stats("click_to_visible_ms"),
    visible_to_useful_assistant_ms: stats("visible_to_useful_assistant_ms"),
  };
}

test(
  "offline: Luna evidence spool keeps crossed observations paired and retains an early receipt on failure",
  { tag: "@luna-offline" },
  async () => {
    const path = test.info().outputPath("synthetic-evidence.ndjson");
    await writeFile(path, "", { flag: "wx", mode: 0o600 });
    const engineSha = "a".repeat(64);
    const jsSha = "b".repeat(64);
    const cssSha = "c".repeat(64);
    const left = { slot: "concurrent-1", chat_id: randomUUID() } as const;
    const right = { slot: "concurrent-2", chat_id: randomUUID() } as const;
    const partial = { slot: "serial-2", chat_id: randomUUID() } as const;
    const failure = new AcceptanceError("Synthetic later phase failure");
    const leftSample = {
      surface: "queued",
      click_to_visible_ms: 4,
      visible_to_useful_assistant_ms: 33,
    } as const;
    const rightSample = {
      surface: "pending",
      click_to_visible_ms: 13,
      visible_to_useful_assistant_ms: 9,
    } as const;

    await expect(
      EvidenceSpool.collect(path, (spool) => {
        spool.identity({ engineSha, jsSha, cssSha });
        const a = spool.forChat(left.slot, left.chat_id);
        const b = spool.forChat(right.slot, right.chat_id);
        const p = spool.forChat(partial.slot, partial.chat_id);
        a.assetsVerified();
        b.assetsVerified();
        a.receipt(10);
        b.terminal(26);
        b.receipt(14);
        a.terminal(30);
        b.sample(rightSample);
        const sampleWithRawFields = {
          ...leftSample,
          prompt: "discard this private fixture text",
          client_request_id: randomUUID(),
        };
        a.sample(sampleWithRawFields);
        p.assetsVerified();
        p.receipt(40);
        throw failure;
      }),
    ).rejects.toBe(failure);

    const raw = await readFile(path, "utf8");
    const lines = raw.split("\n");
    expect(lines.pop()).toBe("");
    expect(lines.map((line): unknown => JSON.parse(line))).toEqual([
      {
        kind: "browser_identity",
        engine_sha256: engineSha,
        gui_js_sha256: jsSha,
        gui_css_sha256: cssSha,
        model: MODEL,
        worker_identity_matched: true,
      },
      { kind: "assets_verified", ...left },
      { kind: "assets_verified", ...right },
      { kind: "receipt", ...left, driver_ms: 10 },
      { kind: "terminal", ...right, driver_ms: 26 },
      { kind: "receipt", ...right, driver_ms: 14 },
      { kind: "terminal", ...left, driver_ms: 30 },
      { kind: "sample", ...right, ...rightSample },
      { kind: "sample", ...left, ...leftSample },
      { kind: "assets_verified", ...partial },
      { kind: "receipt", ...partial, driver_ms: 40 },
    ]);
    await expect(EvidenceSpool.collect(path, () => undefined)).rejects.toThrow(
      "Expected a fresh private Luna evidence spool",
    );
  },
);

test(
  "offline: Luna browser reads are explicit and do not include lifecycle controls",
  { tag: "@luna-offline" },
  () => {
    const chatId = "7aef496d-11f5-4ab6-bf64-88d197ffec28";
    const base = "http://127.0.0.1:18191";
    const allows = (path: string) =>
      allowedBrowserGet(new URL(path, base), chatId);
    for (const path of [
      `/?chat=${chatId}`,
      EMBEDDED.script,
      EMBEDDED.stylesheet,
      BUS,
      `/v1/trajectories/${chatId}/path`,
    ])
      expect(allows(path), path).toBe(true);
    for (const path of [
      "/",
      "/v1/graceful-shutdown",
      "/v1/providers/openai_codex/oauth/callback",
      "/v1/mcp/oauth/callback",
      "/daemon/v1/projects/example/restart",
      "/v1/browser/start",
      "/v1/ping",
      "/v1/caps",
      "/v1/client-state/subscribe",
      "/v1/sidebar/subscribe",
      `/v1/chats/subscribe?chat_id=${chatId}`,
      `/v1/chats/subscribe-many?chat_ids=${encodeURIComponent(
        JSON.stringify([chatId]),
      )}`,
      `${BUS}?chat_id=${chatId}`,
      BUS_CONTROL,
      "/v1/trajectories/unrelated/path",
      "/dist/chat/unapproved-script.js",
    ])
      expect(allows(path), path).toBe(false);
  },
);

test(
  "offline: strict Luna Send rejects stale revisions, injected metadata and non-synthetic input",
  { tag: "@luna-offline" },
  () => {
    const requestId = randomUUID();
    const prompt = "A synthetic prompt";
    const revision = `${"a".repeat(32)}.1`;
    const command = {
      type: "user_message_versioned",
      client_request_id: requestId,
      client_message_id: requestId,
      priority: false,
      content: prompt,
      settings: { revision },
    };
    expect(matchesSend(command, prompt, revision)).toBe(true);
    const mutationId = randomUUID();
    const patch = { model: MODEL, mode: MODE };
    const pending = (fields: Json = {}, pendingPatch: Json = {}) => ({
      ...command,
      settings: {
        pending_patch: {
          expected_revision: revision,
          mutation_id: mutationId,
          patch: { ...patch, ...fields },
          ...pendingPatch,
        },
      },
    });
    expect(matchesSend(pending(), prompt, revision, mutationId)).toBe(true);
    expect(
      matchesSend(
        pending({ model: "another/model" }),
        prompt,
        revision,
        mutationId,
      ),
    ).toBe(false);
    expect(
      matchesSend(pending({ mode: "agent" }), prompt, revision, mutationId),
    ).toBe(false);
    expect(
      matchesSend(
        pending({ system_prompt: "override" }),
        prompt,
        revision,
        mutationId,
      ),
    ).toBe(false);
    expect(
      matchesSend(
        pending({}, { expected_revision: `${revision}0` }),
        prompt,
        revision,
        mutationId,
      ),
    ).toBe(false);
    expect(matchesSend(pending(), prompt, revision, randomUUID())).toBe(false);
    expect(matchesSend(pending(), prompt, revision)).toBe(false);
    for (const invalid of [
      { type: "user_message" },
      { settings: { revision: `${revision}0` } },
      { settings: { revision, pending_patch: {} } },
      { client_message_id: randomUUID() },
      { priority: true },
      { content: "Unapproved input" },
      { context_files: [{}] },
      { native_approval_guard: {} },
    ])
      expect(matchesSend({ ...command, ...invalid }, prompt, revision)).toBe(
        false,
      );
  },
);

test(
  "offline: Luna bus requires the matching acknowledged scope and a contiguous stream",
  { tag: "@luna-offline" },
  async () => {
    const chatId = randomUUID();
    const projectId = "local";
    const connectionId = randomUUID();
    const scope = { kind: "project", project_id: projectId, chat_id: chatId };
    const control = {
      connection_id: connectionId,
      request_id: 1,
      replace: [{ topic: "chat.thread", scope }],
    };
    expect(matchesBusControl(control, connectionId, projectId, chatId)).toBe(
      true,
    );
    expect(matchesBusControl(control, randomUUID(), projectId, chatId)).toBe(
      false,
    );
    expect(
      matchesBusControl(control, connectionId, projectId, randomUUID()),
    ).toBe(false);
    const ack = {
      v: 1,
      topic: "_bus",
      type: "subscription_ack",
      payload: {
        request_id: 1,
        subscription_revision: 1,
      },
    };
    const base = {
      v: 1,
      topic: "chat.thread",
      scope,
      epoch: "a",
      subscription_revision: 1,
    };
    const snapshot = { type: "snapshot", chat_id: chatId };
    const delta = { type: "runtime_updated", chat_id: chatId, state: "idle" };
    const bytes = Buffer.from(JSON.stringify(snapshot));
    const seq = "9007199254740992";
    const start = {
      ...base,
      type: "snapshot_begin",
      seq,
      payload: {
        encoding: "base64-json",
        byte_length: bytes.length,
        chunk_count: 2,
      },
    };
    const chunk = (index: number, data: Buffer) => ({
      ...base,
      type: "snapshot_chunk",
      seq,
      payload: { index, data: data.toString("base64") },
    });
    const end = {
      ...base,
      type: "snapshot_end",
      seq,
      payload: { chunk_count: 2 },
    };
    const follow = {
      ...base,
      type: "delta",
      seq: "9007199254740993",
      payload: delta,
    };
    const frames = [
      ack,
      start,
      chunk(0, bytes.subarray(0, 4)),
      chunk(1, bytes.subarray(4)),
      end,
    ];
    const observe = async (...records: Json[]) => {
      const wire = Buffer.from(
        records
          .map((frame) => `data: ${JSON.stringify(frame)}\r\n\r\n`)
          .join(""),
      );
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(wire.subarray(0, 3));
          controller.enqueue(wire.subarray(3));
          controller.close();
        },
      });
      const observed: Json[] = [];
      for await (const event of topicEvents(
        busRecords(body),
        "chat.thread",
        projectId,
        chatId,
      ))
        observed.push(event);
      return observed;
    };
    await expect(observe(...frames, follow)).resolves.toEqual([
      snapshot,
      delta,
    ]);
    for (const invalid of [
      { seq: "9007199254740994" },
      { subscription_revision: 0 },
      { scope: { ...scope, chat_id: randomUUID() } },
      { type: "gap" },
      { type: "snapshot" },
    ])
      await expect(
        observe(...frames, { ...follow, ...invalid }),
      ).rejects.toBeInstanceOf(AcceptanceError);
    await expect(observe(...frames.slice(1))).rejects.toBeInstanceOf(
      AcceptanceError,
    );
  },
);

test(
  "offline: reopen snapshot oracle rejects changed or duplicate messages and queued work",
  { tag: "@luna-offline" },
  () => {
    const chatId = randomUUID();
    const user = { id: randomUUID(), content: "A synthetic prompt" };
    const assistant = { id: randomUUID(), content: "A synthetic reply\n" };
    const terminal = { user, assistant, requestId: randomUUID(), at: 0 };
    const reply = {
      role: "assistant",
      message_id: assistant.id,
      content: assistant.content,
    };
    const snapshot = {
      type: "snapshot",
      thread: { id: chatId, model: MODEL, mode: MODE },
      runtime: { state: "idle", queue_size: 0 },
      messages: [
        { role: "event" },
        { role: "user", message_id: user.id, content: user.content },
        reply,
      ],
    };
    assertReopenSnapshot(snapshot, chatId, terminal);
    for (const invalid of [
      { messages: [...snapshot.messages, reply] },
      {
        messages: [
          ...snapshot.messages.slice(0, -1),
          { ...reply, message_id: randomUUID() },
        ],
      },
      {
        messages: [
          ...snapshot.messages.slice(0, -1),
          { ...reply, content: assistant.content.trim() },
        ],
      },
      { runtime: { ...snapshot.runtime, queued_items: [{}] } },
      { turn_progress: { stage: "queued" } },
    ])
      expect(() =>
        assertReopenSnapshot({ ...snapshot, ...invalid }, chatId, terminal),
      ).toThrow(AcceptanceError);
  },
);

test(
  "offline: reopen render oracle rejects a partial third row or a nonempty composer",
  { tag: "@luna-offline" },
  async ({ page }) => {
    const user = { id: "user", content: "A synthetic prompt" };
    const assistant = { id: "assistant", content: "A synthetic reply" };
    const terminal = { user, assistant, requestId: "request", at: 0 };
    const markup = `
      <div data-testid="chat-virtuoso-item" data-chat-scroll-anchor-key="event">
        <div data-testid="event-row">A synthetic notice</div>
      </div>
      <div data-testid="chat-virtuoso-item" data-chat-scroll-anchor-key="${user.id}">
        <p>${user.content}</p>
      </div>
      <div data-testid="chat-virtuoso-item" data-chat-scroll-anchor-key="${assistant.id}">
        <p>${assistant.content}</p>
      </div>
      <textarea data-testid="chat-form-textarea"></textarea>`;

    await page.setContent(markup);
    await assertReopenRender(page, terminal);

    await page.setContent(`${markup}
      <div data-testid="chat-virtuoso-item" data-chat-scroll-anchor-key="other-assistant">
        <p>A synthetic</p>
      </div>`);
    await expect(assertReopenRender(page, terminal)).rejects.toThrow(
      "Reopened GUI rendered an unexpected visible message row",
    );

    await page.setContent(markup);
    await page.getByTestId("chat-form-textarea").fill(user.content);
    await expect(assertReopenRender(page, terminal)).rejects.toThrow(
      "Reopened GUI restored a nonempty composer",
    );
  },
);

test(
  "offline: an earlier correlated queue frame wins over the canonical row",
  { tag: "@luna-offline" },
  () => {
    expect(earliestUserSurface({ surface: "canonical", at: 25 }, 12)).toEqual({
      surface: "queued",
      at: 12,
    });
    expect(earliestUserSurface({ surface: "pending", at: 10 }, 12)).toEqual({
      surface: "pending",
      at: 10,
    });
    expect(earliestUserSurface(null, 12)).toEqual({
      surface: "queued",
      at: 12,
    });
    expect(earliestUserSurface(null, undefined)).toBeNull();
  },
);

test(
  "offline: queue timing requires readable prompt text",
  { tag: "@luna-offline" },
  async ({ page }) => {
    await page.setContent(`
      <style>
        .preview { display: block; width: 300px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
      </style>
      <button aria-label="Send message">Send</button>
      <div data-testid="queued-item" data-delivery-id="clipped">
        <button aria-controls="details-a"><span class="preview" style="width: 20px">A synthetic prompt</span></button>
      </div>
      <div data-testid="queued-item" data-delivery-id="hidden">
        <button aria-controls="details-b"><span class="preview" style="visibility: hidden">A synthetic prompt</span></button>
      </div>
      <div data-testid="queued-item" data-delivery-id="unrelated">
        <button aria-controls="details-c"><span class="preview">Another prompt</span></button>
      </div>
      <div data-testid="queued-item" data-delivery-id="visible">
        <button aria-controls="details-d"><span class="preview">A synthetic prompt</span></button>
      </div>
    `);
    const send = page.getByRole("button", { name: "Send message" });
    const probe = await armRenderProbe(send, "A synthetic prompt", "Answer");
    const sampledIds = () =>
      probe.evaluate((state) => [...state.queued.keys()]);
    await send.click();
    await expect.poll(sampledIds).toEqual(["visible"]);
    await page
      .locator('[data-delivery-id="clipped"] .preview')
      .evaluate((el) => {
        el.setAttribute("style", "width: 300px");
      });
    await expect.poll(sampledIds).toEqual(["visible", "clipped"]);
  },
);

test(
  "offline: a queue preview below the list clip is not sampled until readable",
  { tag: "@luna-offline" },
  async ({ page }) => {
    await page.setContent(`<!doctype html>
      <style>
        [data-testid="queue-list"] { height: 48px; width: 350px; overflow-x: hidden; overflow-y: auto; }
        .preview { display: block; width: 300px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
      </style>
      <button aria-label="Send message">Send</button>
      <div data-testid="queue-list">
        <div data-testid="queued-item" data-delivery-id="visible">
          <button aria-controls="details-a"><span class="preview">A synthetic prompt</span></button>
        </div>
        <div style="height: 80px"></div>
        <div data-testid="queued-item" data-delivery-id="below-fold">
          <button aria-controls="details-b"><span class="preview">A synthetic prompt</span></button>
        </div>
      </div>
    `);
    const list = page.getByTestId("queue-list");
    const preview = list.locator('[data-delivery-id="below-fold"] .preview');
    const send = page.getByRole("button", { name: "Send message" });
    const probe = await armRenderProbe(send, "A synthetic prompt", "Answer");
    const sampledIds = () =>
      probe.evaluate((state) => [...state.queued.keys()]);

    expect(
      await preview.evaluate((el, listSelector) => {
        const rect = el.getBoundingClientRect();
        const clip = el.closest(listSelector);
        return {
          laidOut: rect.width > 0 && rect.height > 0,
          textFits: el.scrollWidth <= el.clientWidth,
          insideViewport:
            rect.top >= 0 &&
            rect.left >= 0 &&
            rect.bottom <= window.innerHeight &&
            rect.right <= window.innerWidth,
          belowList: !!clip && rect.top >= clip.getBoundingClientRect().bottom,
        };
      }, '[data-testid="queue-list"]'),
    ).toEqual({
      laidOut: true,
      textFits: true,
      insideViewport: true,
      belowList: true,
    });

    await send.click();
    await expect.poll(sampledIds, { timeout: 2_000 }).toEqual(["visible"]);
    expect(
      await list.evaluate(async (el) => {
        const range = document.createRange();
        const text = el.querySelector(
          '[data-delivery-id="below-fold"] .preview',
        );
        if (!text) throw new Error("Missing queue preview fixture");
        range.selectNodeContents(text);
        const rect = range.getBoundingClientRect();
        const bottom = el.getBoundingClientRect().top + el.clientHeight;
        el.scrollTop = rect.top + rect.height / 2 - bottom;
        await new Promise<void>((resolve) => {
          requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
        });
        const partial = range.getBoundingClientRect();
        return partial.top < bottom && partial.bottom > bottom;
      }),
    ).toBe(true);
    expect(await sampledIds()).toEqual(["visible"]);
    await list.evaluate((el) => {
      el.scrollTop = el.scrollHeight;
    });
    await expect.poll(sampledIds).toEqual(["visible", "below-fold"]);
  },
);

test(
  "offline: assistant prose DOM fixture requires a readable reply marker",
  { tag: "@luna-offline" },
  async ({ page }) => {
    const marker = "Luna-0123456789abcdef";
    const prefix = `${marker} acceptance`;
    const answer = `${prefix} confirmed`;
    const assistantId = "assistant";
    await page.setContent(`<!doctype html>
      <button aria-label="Send message">Send</button>
      <div class="rt-Container" data-testid="chat-virtuoso-item" data-chat-scroll-anchor-key="${assistantId}">
        <div class="rt-ContainerInner">
          <div class="rf-enter-rise">
            <div class="rt-Box rt-r-py-4" data-assistant-lead><div><div>${marker}</div></div></div>
            <div class="rt-Box rt-r-py-4" data-testid="reasoning-content"><div><div>${marker}</div></div></div>
            <div class="rt-Box rt-r-py-4">
              <div style="width: 50ch; overflow: hidden; font: 16px monospace; white-space: nowrap">
                <div id="prose">${marker.slice(0, -1)}</div>
                <div>${marker}</div>
              </div>
            </div>
            <div class="rt-Box"><div><div>${marker}</div></div></div>
            <div data-testid="message-footer" data-overlay="false"></div>
          </div>
        </div>
      </div>
      <div class="rt-Container" data-testid="chat-virtuoso-item" data-chat-scroll-anchor-key="unrelated">
        <div class="rt-ContainerInner">
          <div class="rf-enter-rise">
            <div class="rt-Box rt-r-py-4"><div><div>${marker}</div></div></div>
            <div><div data-testid="message-footer" data-overlay="false"></div></div>
          </div>
        </div>
      </div>`);
    const send = page.getByRole("button", { name: "Send message" });
    const probe = await armRenderProbe(send, "A synthetic prompt", answer);
    const afterFrames = () =>
      probe.evaluate(async (state) => {
        await new Promise<void>((resolve) => {
          requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
        });
        return { trusted: state.trusted, keys: [...state.assistant.keys()] };
      });
    const setProse = (content: string, width: number) =>
      page.locator("#prose").evaluate(
        (part, { content, width }) => {
          part.textContent = content;
          const clip = part.parentElement;
          if (!clip) throw new Error("Missing assistant prose clip fixture");
          clip.style.width = `${width}ch`;
        },
        { content, width },
      );

    await send.click();
    expect(await afterFrames()).toEqual({ trusted: true, keys: [] });
    await setProse(`${marker} unrelated`, 50);
    expect(await afterFrames()).toEqual({ trusted: true, keys: [] });
    await setProse(prefix, marker.length - 2);
    expect(await afterFrames()).toEqual({ trusted: true, keys: [] });
    await setProse(prefix, marker.length + 2);
    expect(await afterFrames()).toEqual({ trusted: true, keys: [assistantId] });
  },
);

test.describe("real Luna", () => {
  test.beforeAll(() => {
    planFromRunner();
  });

  test("owned embedded GUI: exact Luna, two serial and two overlapping Send turns", async ({
    browser,
  }, testInfo) => {
    let stage = "runner opt-in and owned engine identity";
    try {
      const plan = planFromRunner();
      const report = await EvidenceSpool.collect(
        plan.evidenceSpool,
        async (spool) => {
          const projectId = await verifyOwnedWorker(plan);
          stage = "lone Luna preselection in an unopened New Chat";
          await verifyNewChatModel(browser, plan, projectId);
          spool.identity(plan);
          const serial = [];
          for (const [index, slot] of SERIAL_SLOTS.entries()) {
            stage = `serial chat ${
              index + 1
            }: setup, browser Send, and terminal observation`;
            const chat = await prepareChat(
              browser,
              plan,
              projectId,
              spool,
              slot,
            );
            try {
              serial.push(await chat.send());
              if (index === 0) {
                stage =
                  "same-engine page reopen of the completed first serial chat";
                await testInfo.attach("luna-same-engine-page-reopen", {
                  contentType: "application/json",
                  body: JSON.stringify(await chat.reopen()),
                });
              }
            } finally {
              await chat.close();
            }
          }
          stage =
            "two distinct concurrent chats: setup, parallel browser Sends, and terminal observations";
          const [leftSlot, rightSlot] = CONCURRENT_SLOTS;
          const left = await prepareChat(
            browser,
            plan,
            projectId,
            spool,
            leftSlot,
          );
          let concurrent: Sample[];
          try {
            const right = await prepareChat(
              browser,
              plan,
              projectId,
              spool,
              rightSlot,
            );
            try {
              concurrent = await Promise.all([left.send(), right.send()]);
            } finally {
              await right.close();
            }
          } finally {
            await left.close();
          }
          insist(
            Math.max(...concurrent.map((sample) => sample.receipt_at)) <=
              Math.min(...concurrent.map((sample) => sample.terminal_at)),
            "Concurrent run did not observe both successful receipt headers before the first matching terminal bus observation",
          );
          spool.overlapVerified();
          return {
            model: MODEL,
            engine_sha256: plan.engineSha,
            browser_consumed_gui_js_sha256: plan.jsSha,
            browser_consumed_gui_css_sha256: plan.cssSha,
            model_evidence:
              "sole enabled discovered caps model and chat thread model; not upstream response model metadata",
            worker_identity_matched: true,
            send_command: "user_message_versioned",
            timing:
              "Per-page monotonic trusted click timestamp to the earliest RAF with pending prompt text, a matching queue delivery ID with its full prompt text range within the viewport and overflow clips, or matching canonical user text, then to the first expected reply prefix in correlated assistant prose with the complete leading request marker within the viewport and overflow clips. RAF is a render-opportunity proxy, not physical paint.",
            overlap:
              "Both successful HTTP receipt headers observed in the driver before the first matching terminal state on the browser event bus (before observer cleanup), on the driver clock only. Not proof of server-side execution overlap, wire overlap, or physical provider request counts.",
            percentile:
              "nearest rank; N=2 per run group is descriptive, not a performance gate",
            serial: summarize(serial),
            concurrent: summarize(concurrent),
          };
        },
      );
      stage = "browser timing report";
      const output = JSON.stringify(report, null, 2);
      await testInfo.attach("luna-browser-timing", {
        contentType: "application/json",
        body: output,
      });
      process.stdout.write(`${output}\n`);
    } catch (error) {
      const detail =
        error instanceof AcceptanceError ? ` ${error.message}` : "";
      throw new Error(
        `Luna browser acceptance failed during ${stage}.${detail} No retry was attempted.`,
      );
    }
  });
});
