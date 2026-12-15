import { chromium } from "@playwright/test";
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { readFileSync, readlinkSync, statSync } from "node:fs";
import { access, mkdir, readFile, utimes, writeFile } from "node:fs/promises";
import { createServer, type IncomingMessage } from "node:http";
import { createServer as createNetServer } from "node:net";
import { isAbsolute, join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { EventBusClient } from "../../../src/services/refact/eventBus/client";
import {
  topicKeyId,
  type Ack,
  type Identity,
  type TopicKey,
} from "../../../src/services/refact/eventBus/protocol";
import {
  BusTransportError,
  fetchBusTransport,
  type BusTransport,
} from "../../../src/services/refact/eventBus/transport";
import { isRecord } from "../../../src/utils/isRecord";

export type BrowserFrame = {
  runtime_id: string;
  tab_id: string;
  url: string;
  title: string;
  width: number;
  height: number;
  viewport: { width: number; height: number; device_scale_factor: number };
  spatial_input: boolean;
  spatial_revision: string;
};

export type BrowserStatus = {
  running: boolean;
  connected: boolean;
  busy?: boolean;
  runtime_id?: string;
  tabs: {
    tab_id: string;
    url: string;
    title: string;
    name: string | null;
    opened_by_chat: string | null;
    last_chat: string | null;
  }[];
};

type BrowserBusError = {
  tab_id: string;
  code: string;
  at: number;
  detail?: string;
};
export type BrowserBusObservation =
  | { type: "hello" }
  | {
      type: "diagnostic";
      topic: string;
      at: number;
      code: string;
      request_id?: number;
      resource_id?: string;
      chat_id?: string;
    }
  | { type: "frame"; frame: BrowserFrame }
  | { type: "status"; status: BrowserStatus }
  | { type: "error"; error: BrowserBusError };

export function installBrowserBusObserver() {
  const nativeFetch = window.fetch;
  const report = (record: BrowserBusObservation) =>
    (
      window as Window & {
        __projectBrowserRecord?: (
          value: BrowserBusObservation,
        ) => Promise<void>;
      }
    ).__projectBrowserRecord?.(record);
  window.fetch = async (...args) => {
    const response = await nativeFetch(...args);
    const signal =
      args[1]?.signal ??
      (args[0] instanceof Request ? args[0].signal : undefined);
    if (
      !new URL(response.url, location.href).pathname.endsWith(
        "/v1/event-bus",
      ) ||
      !response.ok ||
      !response.body
    )
      return response;
    const reader = response.clone().body!.getReader();
    const cancel = () => {
      void reader.cancel().catch(() => undefined);
    };
    signal?.addEventListener("abort", cancel, { once: true });
    void (async () => {
      let buffer = "";
      const decoder = new TextDecoder();
      const chunks = new Map<string, string[]>();
      type Wire = {
        type: string;
        topic: string;
        scope?: { kind: string; project_id?: string; resource_id?: string };
        epoch?: string;
        seq?: string;
        payload?: unknown;
      };
      const snapshot = async (record: Wire, payload: unknown) => {
        if (record.topic === "browser.status") {
          await report({ type: "status", status: payload as BrowserStatus });
        } else {
          const {
            runtime_id,
            tab_id,
            url,
            title,
            width,
            height,
            viewport,
            spatial_input,
            spatial_revision,
          } = payload as BrowserFrame;
          if (
            typeof spatial_input !== "boolean" ||
            typeof spatial_revision !== "string" ||
            spatial_input !== spatial_revision.length > 0
          )
            throw new Error(
              "Invalid Browser frame spatial proof on the event bus",
            );
          await report({
            type: "frame",
            frame: {
              runtime_id,
              tab_id,
              url,
              title,
              width,
              height,
              viewport,
              spatial_input,
              spatial_revision,
            },
          });
        }
      };
      const read = async (record: Wire) => {
        if (record.type === "hello") await report({ type: "hello" });
        if (record.type === "gap" && record.topic === "browser.frame")
          await report({
            type: "diagnostic",
            topic: record.topic,
            at: Date.now(),
            code: (record.payload as { reason: string }).reason,
            resource_id: record.scope?.resource_id,
          });
        if (record.type === "topic_error") {
          const error = record.payload as {
            topic: string;
            scope?: Wire["scope"] & { chat_id?: string };
            code: string;
            request_id?: number;
          };
          const at = Date.now();
          if (error.topic === "browser.frame")
            await report({
              type: "error",
              error: {
                tab_id: error.scope?.resource_id ?? "",
                code: error.code,
                at,
              },
            });
          await report({
            type: "diagnostic",
            topic: error.topic,
            at,
            code: error.code,
            resource_id: error.scope?.resource_id,
            chat_id: error.scope?.chat_id,
            request_id: error.request_id,
          });
        }
        if (
          record.topic !== "browser.status" &&
          record.topic !== "browser.frame"
        )
          return;
        const key = JSON.stringify([
          record.topic,
          record.scope,
          record.epoch,
          record.seq,
        ]);
        if (record.type === "snapshot") await snapshot(record, record.payload);
        else if (record.type === "snapshot_begin") chunks.set(key, []);
        else if (record.type === "snapshot_chunk") {
          const payload = record.payload as { index: number; data: string };
          const pending = chunks.get(key);
          if (pending) pending[payload.index] = payload.data;
        } else if (record.type === "snapshot_end") {
          const pending = chunks.get(key);
          chunks.delete(key);
          if (pending) {
            const parts = pending.map((part) =>
              Uint8Array.from(atob(part), (char) => char.charCodeAt(0)),
            );
            const bytes = new Uint8Array(
              parts.reduce((size, part) => size + part.length, 0),
            );
            let offset = 0;
            for (const part of parts) {
              bytes.set(part, offset);
              offset += part.length;
            }
            await snapshot(
              record,
              JSON.parse(new TextDecoder().decode(bytes)) as unknown,
            );
          }
        }
      };
      try {
        for (;;) {
          const { value, done } = await reader.read();
          if (done) break;
          buffer += decoder.decode(value, { stream: true });
          let boundary = /\r?\n\r?\n/.exec(buffer);
          while (boundary) {
            const data = buffer
              .slice(0, boundary.index)
              .split(/\r?\n/)
              .filter((line) => line.startsWith("data:"))
              .map((line) => line.slice(5).trimStart())
              .join("\n");
            buffer = buffer.slice(boundary.index + boundary[0].length);
            if (data) await read(JSON.parse(data) as Wire);
            boundary = /\r?\n\r?\n/.exec(buffer);
          }
        }
      } catch (error) {
        if (!signal?.aborted && !(error instanceof TypeError))
          await report({
            type: "error",
            error: {
              tab_id: "",
              code: "observer_error",
              detail: String(error),
              at: Date.now(),
            },
          });
      } finally {
        signal?.removeEventListener("abort", cancel);
        reader.releaseLock();
      }
    })();
    return response;
  };
}

export const FIXTURE_MODEL = "custom/fixture-model";
export const NON_LOOPBACK_HOST = "192.0.2.1";

function required(name: string): string {
  const path = process.env[name];
  if (!path || !isAbsolute(path)) throw new Error(`Missing absolute ${name}`);
  return path;
}

export function assertIsolated() {
  const hostNet = process.env.REFACT_PROJECT_BROWSER_HOST_NET;
  const interfaces = readFileSync("/proc/net/dev", "utf8")
    .split("\n")
    .flatMap((line) => (line.includes(":") ? [line.split(":")[0].trim()] : []));
  if (
    !hostNet ||
    readlinkSync("/proc/self/ns/net") === hostNet ||
    interfaces.sort().join(",") !== "fixture0,lo" ||
    execFileSync("ip", ["-details", "link", "show", "fixture0"], {
      encoding: "utf8",
    }).includes("\n    dummy ") === false ||
    execFileSync("ip", ["-4", "route", "show", "table", "main"], {
      encoding: "utf8",
    }).trim() !== "" ||
    execFileSync("ip", ["-6", "route", "show", "table", "main"], {
      encoding: "utf8",
    }).trim() !== ""
  ) {
    throw new Error(
      "Project Browser acceptance requires a fresh unrouted namespace with only loopback and a dummy carrier",
    );
  }
}

export type Fixture = ReturnType<typeof fixtureEnvironment>;

export function fixtureEnvironment() {
  assertIsolated();
  const scratch = required("REFACT_PROJECT_BROWSER_SCRATCH");
  const tmp = statSync("/tmp", { bigint: true });
  const ownedTmp = statSync(join(scratch, "tmp"), { bigint: true });
  if (tmp.dev !== ownedTmp.dev || tmp.ino !== ownedTmp.ino)
    throw new Error("Fixture /tmp is not the isolated scratch mount");
  const home = required("HOME");
  if (home !== join(scratch, "home"))
    throw new Error("Fixture HOME is not isolated");
  for (const [key, dir] of Object.entries({
    XDG_CACHE_HOME: "cache",
    XDG_CONFIG_HOME: "config",
    XDG_DATA_HOME: "data",
    XDG_RUNTIME_DIR: "runtime",
  })) {
    if (required(key) !== join(scratch, dir))
      throw new Error(`Fixture ${key} is not isolated`);
  }
  return {
    scratch,
    home,
    engine: required("REFACT_PROJECT_BROWSER_ENGINE"),
    chrome: required("REFACT_PROJECT_BROWSER_CHROME"),
    cache: join(home, ".cache", "refact"),
    env: {
      PATH: "/usr/bin:/bin:/usr/sbin",
      HOME: home,
      XDG_CACHE_HOME: join(scratch, "cache"),
      XDG_CONFIG_HOME: join(scratch, "config"),
      XDG_DATA_HOME: join(scratch, "data"),
      XDG_RUNTIME_DIR: join(scratch, "runtime"),
      TMPDIR: "/tmp",
    },
  };
}

export async function poll<T>(
  read: () => Promise<T | undefined>,
  name: string,
  timeout = 30_000,
): Promise<T> {
  const end = Date.now() + timeout;
  while (Date.now() < end) {
    const value = await read();
    if (value !== undefined) return value;
    await delay(100);
  }
  throw new Error(`Timed out waiting for ${name}`);
}

async function readBusIdentity(url: string, token?: string): Promise<Identity> {
  const abort = new AbortController();
  const helloReceived = new Error("Event bus hello received");
  let identity: Identity | undefined;
  try {
    await fetchBusTransport(url, token).open(
      AbortSignal.any([abort.signal, AbortSignal.timeout(2_000)]),
      (frame) => {
        if (frame.type !== "hello")
          throw new Error("Expected event bus hello as the first frame");
        identity = frame.payload.identity;
        throw helloReceived;
      },
    );
  } catch (error) {
    if (error !== helloReceived) throw error;
  } finally {
    abort.abort();
  }
  if (!identity) throw new Error("Event bus ended before hello");
  return identity;
}

function toolMessageFields(messages: Record<string, unknown>[]) {
  return messages
    .filter((message) => message.role === "tool")
    .map((message) => ({
      tool_call_id: message.tool_call_id,
      keys: Object.keys(message).sort(),
      top_level_browser_project: message.browser_project ?? null,
      extra_browser_project: isRecord(message.extra)
        ? message.extra.browser_project ?? null
        : null,
    }));
}

function readWireToolMessages(
  transport: BusTransport,
  instanceId: string,
  chatId: string,
) {
  const projectId = "local";
  const key: TopicKey = {
    topic: "chat.thread",
    scope: { kind: "project", project_id: projectId, chat_id: chatId },
  };
  const keyId = topicKeyId(key);
  return new Promise<ReturnType<typeof toolMessageFields>>(
    (resolve, reject) => {
      let sawHello = false;
      let streamAck: Ack | undefined;
      let httpAck: Ack | undefined;
      let messages: ReturnType<typeof toolMessageFields> | undefined;
      const client = new EventBusClient(
        {
          open(signal, onFrame) {
            return transport.open(signal, (frame) => {
              if (signal.aborted) return;
              if (frame.type === "hello") {
                if (sawHello) return fail("unexpected second HELLO");
                const { identity } = frame.payload;
                if (
                  identity.kind !== "worker" ||
                  identity.project_id !== projectId ||
                  identity.instance_id !== instanceId
                )
                  return fail(
                    "HELLO did not identify the launched standalone worker",
                  );
                sawHello = true;
              } else if (!sawHello) {
                return fail("expected HELLO as the first frame");
              }
              if (frame.type === "subscription_ack") {
                if (streamAck) return fail("unexpected second stream ACK");
                streamAck = frame.payload;
              }
              onFrame(frame);
              if (frame.type === "subscription_ack") complete();
            });
          },
          async control(request, signal) {
            try {
              const ack = await transport.control(request, signal);
              if (signal.aborted) return undefined;
              if (!ack) {
                fail("missing HTTP ACK");
                return undefined;
              }
              httpAck = ack;
              complete();
              return ack;
            } catch (error) {
              if (!signal.aborted)
                fail(
                  error instanceof BusTransportError
                    ? error.message
                    : "invalid HTTP control response",
                );
              return undefined;
            }
          },
        },
        {
          hello() {},
          status(status, error) {
            if (status === "failed")
              queueMicrotask(() => fail(error?.message ?? "stream failed"));
            else if (status === "reconnecting")
              queueMicrotask(() =>
                fail("stream ended or failed protocol checks"),
              );
          },
          frame(id, frame) {
            if (id !== keyId) return;
            if (frame.type === "unavailable")
              return fail("snapshot unavailable");
            if (frame.type !== "snapshot" || messages !== undefined) return;
            const payload = frame.payload;
            if (
              !isRecord(payload) ||
              payload.type !== "snapshot" ||
              payload.chat_id !== chatId ||
              !Array.isArray(payload.messages) ||
              !payload.messages.every(isRecord)
            )
              return fail("invalid snapshot payload for the requested chat");
            messages = toolMessageFields(payload.messages);
            complete();
          },
          topicError(id, error) {
            if (id === keyId) fail(error.message);
          },
          refreshing(id) {
            if (id === keyId) fail("snapshot was incomplete or needed a reset");
          },
          invalidate() {},
        },
      );
      const deadline = setTimeout(
        () => fail("timed out waiting for HELLO, ACKs, or snapshot"),
        15_000,
      );
      function stop() {
        clearTimeout(deadline);
        client.stop();
      }
      function fail(detail: string) {
        stop();
        reject(new Error(`Browser chat.thread witness: ${detail}`));
      }
      function complete() {
        if (!httpAck || !streamAck) return;
        if (
          httpAck.request_id !== streamAck.request_id ||
          httpAck.subscription_revision !== streamAck.subscription_revision
        )
          return fail("HTTP and stream ACKs disagree");
        if (messages === undefined) return;
        stop();
        resolve(messages);
      }
      client.replace([key]);
      client.start();
    },
  );
}

export type Project = {
  project_id: string;
  root: string;
  worker: { pid: number; http_port: number };
};

export async function createProjectRoot(fixture: Fixture, name: string) {
  // run.sh bind-mounts the private scratch tmp here. Keep synthetic projects
  // outside the checkout so their chats never inherit its ancestor AGENTS.md.
  const root = join(fixture.env.TMPDIR, name);
  await mkdir(root);
  execFileSync("git", ["init", "--quiet"], { cwd: root, env: fixture.env });
  return root;
}

export async function writeEngineConfig(fixture: Fixture, siteOrigin: string) {
  const engineConfig = join(fixture.home, ".config", "refact");
  const providers = join(engineConfig, "providers.d");
  await mkdir(providers, { recursive: true });
  await writeFile(
    join(providers, "custom.yaml"),
    JSON.stringify({
      enabled: true,
      chat_endpoint: `${siteOrigin}/v1/chat/completions`,
      wire_format: "openai_chat_completions",
      enabled_models: ["fixture-model"],
      custom_models: {
        "fixture-model": {
          n_ctx: 400_000,
          supports_tools: true,
          tokenizer: "fake",
          max_output_tokens: 4096,
        },
      },
    }),
  );
  await writeFile(
    join(engineConfig, "browser.yaml"),
    JSON.stringify({
      launch: {
        chrome_path: fixture.chrome,
        chromium_sandbox: false,
        extra_args: ["--password-store=basic"],
      },
    }),
  );
}

async function freePort(): Promise<number> {
  const server = createNetServer();
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "0.0.0.0", resolve);
  });
  const address = server.address();
  await new Promise<void>((resolve) => server.close(() => resolve()));
  if (!address || typeof address === "string")
    throw new Error("No free port for the worker");
  return address.port;
}

class OwnedProcess {
  protected child?: ChildProcess;
  protected exited?: Promise<{
    code: number | null;
    signal: NodeJS.Signals | null;
  }>;
  protected output = "";

  protected spawnOwned(
    command: string,
    args: string[],
    cwd: string,
    env: NodeJS.ProcessEnv,
  ) {
    const child = spawn(command, args, {
      cwd,
      env,
      stdio: ["ignore", "pipe", "pipe"],
    });
    this.child = child;
    for (const pipe of [child.stdout, child.stderr]) {
      pipe?.on("data", (chunk: Buffer) => {
        this.output = (this.output + chunk.toString()).slice(-16_777_216);
      });
    }
    this.exited = new Promise((resolve, reject) => {
      child.on("error", reject);
      child.on("exit", (code, signal) => resolve({ code, signal }));
    });
    void this.exited.catch(() => undefined);
    return child;
  }

  protected exitedEarly(label: string) {
    if (!this.exited) throw new Error(`${label} was not started`);
    return this.exited.then(() => {
      throw new Error(`${label} exited before readiness`);
    });
  }

  get pid() {
    return this.child?.pid;
  }

  async stop(label: string) {
    const child = this.child;
    const exited = this.exited;
    if (
      !child ||
      !exited ||
      child.exitCode !== null ||
      child.signalCode !== null
    )
      return;
    child.kill("SIGTERM");
    const outcome = await Promise.race([
      exited,
      delay(35_000, undefined, { ref: false }),
    ]);
    if (!outcome) {
      child.kill("SIGKILL");
      await exited;
      throw new Error(`${label} did not shut down gracefully`);
    }
    if (outcome.code !== 0 && outcome.signal !== "SIGTERM") {
      throw new Error(
        `${label} did not exit cleanly (${outcome.code ?? outcome.signal})`,
      );
    }
  }
}

/** The user's setup: one standalone worker for one project, no daemon. */
export class Worker extends OwnedProcess {
  private instanceId?: string;
  origin = "";
  port = 0;

  constructor(
    private readonly fixture: Fixture,
    readonly root: string,
  ) {
    super();
  }

  async start(port?: number) {
    this.port = port ?? (await freePort());
    this.output += `\n===== worker start on port ${
      this.port
    } at ${new Date().toISOString()} =====\n`;
    this.spawnOwned(
      this.fixture.engine,
      [
        "worker",
        "--http-port",
        String(this.port),
        "--http-host",
        "0.0.0.0",
        "--workspace-folder",
        this.root,
        "--no-scheduler",
        "--logs-stderr",
      ],
      this.root,
      this.fixture.env,
    );
    this.origin = `http://${NON_LOOPBACK_HOST}:${this.port}`;
    this.instanceId = await Promise.race([
      this.exitedEarly("Standalone worker"),
      poll(
        async () => {
          try {
            const identity = await readBusIdentity(
              `${this.origin}/v1/event-bus`,
            );
            return identity.kind === "worker" && identity.project_id === "local"
              ? identity.instance_id
              : undefined;
          } catch {
            return undefined;
          }
        },
        "standalone worker readiness on the non-loopback address",
        90_000,
      ),
    ]);
  }

  wireToolMessages(chatId: string) {
    // An isolated standalone worker has no daemon bearer. Pin the witness to
    // the live instance that answered readiness, not just a reusable port.
    assertIsolated();
    if (
      !this.instanceId ||
      this.child?.exitCode !== null ||
      this.child.signalCode !== null
    )
      throw new Error(
        "Browser chat.thread witness requires a live fixture worker",
      );
    return readWireToolMessages(
      fetchBusTransport(`${this.origin}/v1/event-bus`),
      this.instanceId,
      chatId,
    );
  }

  async request(
    path: string,
    body?: object,
    method = body === undefined ? "GET" : "POST",
  ) {
    const response = await fetch(`${this.origin}${path}`, {
      method,
      headers: { "Content-Type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
      redirect: "error",
      signal: AbortSignal.timeout(125_000),
    });
    if (!response.ok)
      throw new Error(
        `${path}: HTTP ${response.status}: ${await response.text()}`,
      );
    return response;
  }

  stopWorker() {
    return this.stop("Standalone worker");
  }

  diagnostics() {
    return this.output;
  }
}

export class Daemon extends OwnedProcess {
  readonly token = randomBytes(32).toString("hex");
  readonly dir: string;
  private authEnabled = true;
  origin = "";

  constructor(
    private readonly fixture: Fixture,
    name: string,
  ) {
    super();
    this.dir = join(fixture.scratch, name);
  }

  async start(options: { authEnabled: boolean }) {
    this.authEnabled = options.authEnabled;
    const launchNonce = randomUUID();
    await mkdir(this.dir, { recursive: true, mode: 0o700 });
    await writeFile(
      join(this.dir, "daemon.yaml"),
      JSON.stringify({
        bind: "127.0.0.1",
        auth: {
          enabled: this.authEnabled,
          ...(this.authEnabled ? { token: this.token } : {}),
        },
        mdns: { enabled: false },
      }),
      { mode: 0o600 },
    );
    const child = this.spawnOwned(
      this.fixture.engine,
      ["daemon", "--foreground", "--port", "0"],
      this.fixture.scratch,
      {
        ...this.fixture.env,
        REFACT_DAEMON_DIR: this.dir,
        REFACT_DAEMON_LAUNCH_NONCE: launchNonce,
      },
    );
    const port = await Promise.race([
      this.exitedEarly("Disposable daemon"),
      poll(async () => {
        const path = join(this.dir, "daemon.json");
        try {
          await access(path);
        } catch (error) {
          if ((error as NodeJS.ErrnoException).code === "ENOENT")
            return undefined;
          throw error;
        }
        const info = JSON.parse(await readFile(path, "utf8")) as {
          pid: number;
          port: number;
        };
        return info.pid === child.pid && info.port > 0 ? info.port : undefined;
      }, "owned daemon PID and port"),
    ]);
    this.origin = `http://127.0.0.1:${port}`;
    await Promise.race([
      this.exitedEarly("Disposable daemon"),
      poll(async () => {
        try {
          const identity = await readBusIdentity(
            `${this.origin}/daemon/v1/event-bus`,
            this.authEnabled ? this.token : undefined,
          );
          return identity.kind === "daemon" &&
            identity.project_id === undefined &&
            identity.launch_nonce === launchNonce
            ? true
            : undefined;
        } catch {
          return undefined;
        }
      }, "owned daemon event bus readiness"),
    ]);
  }

  async request(
    path: string,
    body?: object,
    method = body === undefined ? "GET" : "POST",
  ) {
    const response = await fetch(`${this.origin}${path}`, {
      method,
      headers: {
        ...(this.authEnabled ? { Authorization: `Bearer ${this.token}` } : {}),
        "Content-Type": "application/json",
      },
      body: body === undefined ? undefined : JSON.stringify(body),
      redirect: "error",
      signal: AbortSignal.timeout(125_000),
    });
    if (!response.ok) {
      const detail = (await response.text()).replaceAll(
        this.token,
        "[fixture token]",
      );
      throw new Error(`${path}: HTTP ${response.status}: ${detail}`);
    }
    return response;
  }

  async openProject(root: string) {
    return (
      await this.request("/daemon/v1/projects/open", { root })
    ).json() as Promise<Project>;
  }

  /** The normal UI login: the daemon token bootstrap that issues the scoped project cookie. */
  async loginCookie(projectId: string) {
    const path = `/p/${projectId}/`;
    const response = await fetch(
      `${this.origin}${path}?daemon_token=${this.token}`,
      { redirect: "manual", signal: AbortSignal.timeout(20_000) },
    );
    if (response.status !== 303 || response.headers.get("location") !== path) {
      throw new Error(
        `Daemon project-cookie bootstrap returned HTTP ${response.status}`,
      );
    }
    const cookie = response.headers
      .getSetCookie()
      .find((header) => header.includes(`Path=${path}`));
    const pair = cookie?.match(/^([^=]+)=([^;]+); HttpOnly; SameSite=Strict; /);
    if (!pair)
      throw new Error("Daemon did not issue an HttpOnly scoped project cookie");
    return {
      domain: "127.0.0.1",
      path,
      name: pair[1],
      value: pair[2],
      httpOnly: true,
      sameSite: "Strict" as const,
    };
  }

  stopDaemon() {
    return this.stop("Disposable daemon");
  }

  diagnostics() {
    return this.output.replaceAll(this.token, "[fixture token]");
  }
}

const styles = `body{margin:0;font:20px system-ui;color:white;background:rgb(20,30,40)}
main{padding:12px 16px;min-height:950px;box-sizing:border-box}h1{margin:0 0 22px;font-size:24px}
form{position:absolute;left:16px;top:70px;display:flex;align-items:center;gap:12px}input{box-sizing:border-box;width:150px;height:34px}
button{width:75px;height:34px}`;

export type Visit = {
  at: number;
  path: string;
  user: string | null;
  cookie: string;
  userAgent: string;
};

export type LlmCall = {
  script: string | null;
  responded: "tool_call" | "final" | "text";
  toolCallId?: string;
  roles: string[];
  users: string[];
  tools: number;
  hasChrome: boolean;
  hasPython: boolean;
  at: number;
  /** Text of the tool result the model received on this turn, if any. */
  toolResult?: string;
  resultCallId?: string;
};

type ChatMessage = {
  role: string;
  content?: unknown;
  tool_calls?: unknown[];
  tool_call_id?: string;
};

function messageText(content: unknown): string {
  if (typeof content === "string") return content;
  if (Array.isArray(content))
    return content
      .map((part) =>
        typeof part === "object" && part && "text" in part
          ? String((part as { text: unknown }).text)
          : "",
      )
      .join("\n");
  return "";
}

/** Only a whole typed user message selects a script, never context that quotes one. */
const SCRIPT =
  /^\s*(?:Please browse|Just answer, no browsing): fixture script ([a-z0-9-]+)\s*$/;

async function readBody(req: IncomingMessage) {
  const chunks: Buffer[] = [];
  for await (const chunk of req) chunks.push(chunk as Buffer);
  return Buffer.concat(chunks).toString("utf8");
}

/**
 * Local site plus an OpenAI-compatible streaming model. A user message that says
 * `fixture script <key>` calls `chrome` once through the model-facing `python` tool;
 * the next model turn after that tool call answers with a short final message.
 */
export async function startSite() {
  const visits: Visit[] = [];
  const llmCalls: LlmCall[] = [];
  const scripts = new Map<string, object>();
  let callCounter = 0;
  let cyclePhase = 0;
  let unblockInput: (() => void) | undefined;

  const completion = (body: string) => {
    const payload = JSON.parse(body) as {
      messages?: ChatMessage[];
      tools?: { function?: { name?: string } }[];
      stream?: boolean;
      model?: string;
    };
    const messages = payload.messages ?? [];
    const tools = (payload.tools ?? []).map((tool) => tool.function?.name);
    const hasPython = tools.includes("python");
    let asked = -1;
    let script: string | null = null;
    for (const [index, message] of messages.entries()) {
      const match =
        message.role === "user"
          ? SCRIPT.exec(messageText(message.content))
          : null;
      if (!match) continue;
      asked = index;
      script = match[1];
    }
    const answered =
      asked >= 0 &&
      messages
        .slice(asked + 1)
        .some(
          (message) =>
            message.role === "tool" ||
            (message.role === "assistant" &&
              (message.tool_calls?.length ?? 0) > 0),
        );
    const request = script ? scripts.get(script) : undefined;
    const toolResult =
      request && asked >= 0
        ? messages.slice(asked + 1).find((message) => message.role === "tool")
        : undefined;
    const seen = {
      roles: messages.map((message) => message.role),
      users: messages
        .filter((message) => message.role === "user")
        .map((message) => messageText(message.content).slice(0, 160)),
      tools: tools.length,
      hasChrome: tools.includes("chrome"),
      hasPython,
      at: Date.now(),
      resultCallId: toolResult?.tool_call_id,
      toolResult: toolResult
        ? messageText(toolResult.content).slice(0, 20_000)
        : undefined,
    };
    let delta: Record<string, unknown>;
    let finish: string;
    if (request && hasPython && !answered) {
      callCounter += 1;
      const id = `call_fixture_${callCounter}_${randomUUID().slice(0, 8)}`;
      llmCalls.push({
        script,
        responded: "tool_call",
        toolCallId: id,
        ...seen,
      });
      delta = {
        role: "assistant",
        content: null,
        tool_calls: [
          {
            index: 0,
            id,
            type: "function",
            function: {
              name: "python",
              arguments: JSON.stringify({
                code: [
                  `result = await chrome(request=json.loads(${JSON.stringify(
                    JSON.stringify(request),
                  )}))`,
                  'assert result["ok"], result["text"]',
                  'print("fixture chrome:", result["text"])',
                ].join("\n"),
              }),
            },
          },
        ],
      };
      finish = "tool_calls";
    } else {
      llmCalls.push({
        script,
        responded: answered ? "final" : "text",
        ...seen,
      });
      delta = {
        role: "assistant",
        content: answered
          ? `Fixture browsing done (${script ?? "no script"}).`
          : `Fixture model reply (${script ?? "no script"}).`,
      };
      finish = "stop";
    }
    const base = {
      id: `fixture-${randomUUID()}`,
      created: Math.floor(Date.now() / 1000),
      model: payload.model ?? "fixture-model",
    };
    if (!payload.stream) {
      return {
        type: "application/json",
        text: JSON.stringify({
          ...base,
          object: "chat.completion",
          choices: [{ index: 0, finish_reason: finish, message: delta }],
          usage: { prompt_tokens: 10, completion_tokens: 5, total_tokens: 15 },
        }),
      };
    }
    const chunk = (choice: object, extra: object = {}) =>
      `data: ${JSON.stringify({
        ...base,
        object: "chat.completion.chunk",
        choices: [choice],
        ...extra,
      })}\n\n`;
    return {
      type: "text/event-stream",
      text:
        chunk({ index: 0, delta, finish_reason: null }) +
        chunk(
          { index: 0, delta: {}, finish_reason: finish },
          {
            usage: {
              prompt_tokens: 10,
              completion_tokens: 5,
              total_tokens: 15,
            },
          },
        ) +
        "data: [DONE]\n\n",
    };
  };

  const server = createServer((req, res) => {
    const url = new URL(req.url ?? "/", "http://127.0.0.1");
    const { pathname: path } = url;
    if (path === "/favicon.ico") {
      res.writeHead(204).end();
      return;
    }
    if (path === "/v1/models") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
          object: "list",
          data: [{ id: "fixture-model", object: "model" }],
        }),
      );
      return;
    }
    if (path === "/v1/chat/completions" && req.method === "POST") {
      void readBody(req)
        .then((body) => {
          const reply = completion(body);
          res.writeHead(200, {
            "Content-Type": reply.type,
            "Cache-Control": "no-store",
          });
          res.end(reply.text);
        })
        .catch((error: unknown) => {
          res.writeHead(500).end(String(error));
        });
      return;
    }
    const cookie = req.headers.cookie ?? "";
    const user = url.searchParams.get("user");
    visits.push({
      at: Date.now(),
      path,
      user,
      cookie,
      userAgent: req.headers["user-agent"] ?? "",
    });
    if (path === "/cycle-tick") {
      res
        .writeHead(200, { "Cache-Control": "no-store" })
        .end(String(cyclePhase));
      return;
    }
    if (path === "/input-blocker.js") {
      res.writeHead(200, {
        "Content-Type": "text/javascript",
        "Cross-Origin-Embedder-Policy": "require-corp",
      }).end(`
        onmessage = async ({data}) => {
          const response = await fetch('/input-blocked');
          if (response.ok) Atomics.store(new Int32Array(data), 0, 1);
        };`);
      return;
    }
    if (path === "/input-blocked") {
      unblockInput = () => res.writeHead(204).end();
      const limit = setTimeout(() => res.writeHead(504).end(), 30_000);
      res.once("close", () => {
        clearTimeout(limit);
        unblockInput = undefined;
      });
      return;
    }
    if (path === "/input-trace") {
      res.writeHead(204).end();
      return;
    }
    const traceInput = path === "/regression" && url.searchParams.has("trace");
    const observeCycle = path === "/cycle" && url.searchParams.has("observe");
    if (traceInput) {
      res.setHeader("Cross-Origin-Opener-Policy", "same-origin");
      res.setHeader("Cross-Origin-Embedder-Policy", "require-corp");
    }
    const signedIn = cookie
      .split("; ")
      .find((pair) => pair.startsWith("fixture_login="))
      ?.slice("fixture_login=".length);
    const pageTitle =
      path === "/signin" && user
        ? `Signed in as ${user}`
        : path === "/check"
          ? signedIn
            ? `Signed in as ${signedIn}`
            : "Signed out"
          : path === "/login"
            ? "Fixture login"
            : `Fixture page ${path}`;
    res.setHeader("Content-Type", "text/html; charset=utf-8");
    res.setHeader("Cache-Control", "no-store");
    res.setHeader(
      "Content-Security-Policy",
      `default-src 'none'; ${
        (path === "/login" && url.searchParams.has("wait")) ||
        path === "/cadence" ||
        path === "/regression" ||
        observeCycle
          ? "connect-src 'self';"
          : ""
      } ${
        path === "/cadence" || path === "/regression" || path === "/cycle"
          ? "script-src 'unsafe-inline';"
          : ""
      } ${
        traceInput ? "worker-src 'self';" : ""
      } style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'`,
    );
    if (path === "/signin" && user) {
      res.setHeader(
        "Set-Cookie",
        `fixture_login=${encodeURIComponent(
          user,
        )}; Max-Age=86400; Path=/; HttpOnly; SameSite=Lax`,
      );
      const next = url.searchParams.get("next");
      if (next === "/check") {
        res.writeHead(303, { Location: "/check" }).end();
        return;
      }
    }
    const legacy = /^\/seed-(older|newer)$/.exec(path)?.[1];
    if (legacy) {
      res.setHeader(
        "Set-Cookie",
        `fixture_legacy=${legacy}; Max-Age=86400; Path=/; HttpOnly; SameSite=Lax`,
      );
    }
    if (path === "/cadence") {
      res.end(`<!doctype html><html><meta charset="utf-8"><title>Cadence fixture</title>
        <style>body{margin:0;background:#18304c}button{position:fixed;top:20px;left:20px;width:200px;height:80px;font-size:24px;z-index:2;background:#b02030}#marker{position:fixed;top:120px;left:30px;width:180px;height:120px;background:#d02030}.running button{background:#20d050}.running #marker{animation:move .7s linear infinite alternate}@keyframes move{to{transform:translateX(220px);background:#20e050}}#stripes{height:4000px;background:linear-gradient(to bottom,#193858 0 470px,#e8d048 470px 4000px)}</style>
        <button onclick="document.body.classList.add('running');this.textContent='Running'">Start animation</button><div id="marker"></div><div id="stripes"></div>
        <script>let reported=false;addEventListener('scroll',()=>{if(!reported){reported=true;fetch('/cadence-scrolled')}})</script></html>`);
      return;
    }
    if (path === "/regression") {
      const cross = new URL(url.searchParams.get("cross") ?? origin);
      if (cross.hostname !== "127.0.0.1" || cross.protocol !== "http:") {
        res.writeHead(400).end("Invalid local fixture origin");
        return;
      }
      res.end(`<!doctype html><html><meta charset="utf-8"><title>Browser regression fixture</title>
        <style>body{margin:0;background:#1b3049;font:14px sans-serif;color:white}a,input,button{position:absolute;box-sizing:border-box;height:36px;font:14px sans-serif}a{top:20px;left:20px;width:230px;background:#d05030;color:white}#cross{top:65px}input{top:110px;left:20px;width:230px}button{top:155px;left:20px;width:230px}</style>
        <a id="same" href="/regression-target-same">Same origin target</a>
        <a id="cross" href="${
          cross.origin
        }/regression-target-cross">Cross origin target</a>
        <input id="entry" aria-label="entry"><button id="repaint">Repaint</button>
        <script>
        ${
          traceInput
            ? `
        const trace = [];
        let reports = Promise.resolve();
        const report = (kind, value) => {
          trace.push({kind, value});
          const snapshot = encodeURIComponent(JSON.stringify(trace));
          reports = reports.then(() => fetch('/input-trace?user=' + snapshot));
        };`
            : `const report = (kind, value) => fetch('/regression-event?user=' + encodeURIComponent(JSON.stringify({kind,value})), {keepalive:true});`
        }
        addEventListener('click', e => report('click', {id:e.target.id, x:e.clientX, y:e.clientY}), true);
        const field = document.getElementById('entry');
        field.addEventListener('input', () => report('input', field.value));
        field.addEventListener('keydown', e => report('keydown', e.key));
        ${
          traceInput
            ? `
        const worker = new Worker('/input-blocker.js');
        function blockRenderer() {
          const gate = new Int32Array(new SharedArrayBuffer(4));
          worker.postMessage(gate.buffer);
          const limit = performance.now() + 30_000;
          while (!Atomics.load(gate, 0) && performance.now() < limit) {}
          return Atomics.load(gate, 0) === 1;
        }
        field.addEventListener('keyup', e => report('keyup', e.key));
        field.addEventListener('keydown', e => {
          if (e.key === 'Enter') report('unblocked', blockRenderer());
        });
        field.addEventListener('input', e => {
          // Only block layout sampling after the input handler has returned and
          // the fixture has acknowledged its trace. No key is awaiting an ACK.
          if (e.data === '!') reports.then(() => report('layout-released', blockRenderer()));
        });`
            : ""
        }
        field.addEventListener('paste', e => report('paste', {trusted:e.isTrusted, text:e.clipboardData.getData('text')}));
        document.getElementById('repaint').addEventListener('click', () => {document.body.style.background='#20d050'; report('repaint','green')});
        </script></html>`);
      return;
    }
    if (
      path === "/regression-target-same" ||
      path === "/regression-target-cross"
    ) {
      const color = path.endsWith("same") ? "#d02030" : "#20d050";
      res.end(
        `<!doctype html><html><title>${pageTitle}</title><body style="margin:0;background:${color}"></body></html>`,
      );
      return;
    }
    if (path === "/cycle") {
      const label = url.searchParams.get("label") === "B" ? "B" : "A";
      res.end(
        `<!doctype html><html><meta charset="utf-8"><title>Cycle ${label}</title><style>body{margin:0;background:${
          label === "A" ? "#c02030" : "#2040c0"
        };color:white;font:14px sans-serif}canvas{position:fixed;inset:0;width:100%;height:100%}#marker{position:fixed;left:20px;top:20px;width:200px;height:100px;background:#d02030}</style>${
          observeCycle
            ? "<canvas></canvas>"
            : `<span id="marker">${label}</span>`
        }<p style="position:absolute;top:140px;font-size:12px">Twelve pixel text</p><p style="position:absolute;top:170px;font-size:14px">Fourteen pixel text</p><script>${
          observeCycle
            ? `
          const canvas = document.querySelector('canvas');
          const ctx = canvas.getContext('2d');
          let ticks = 0, frames = 0, phase = 0;
          function paint(now) {
            frames++;
            if (canvas.width !== innerWidth || canvas.height !== innerHeight) {
              canvas.width = innerWidth;
              canvas.height = innerHeight;
            }
            ctx.clearRect(0, 0, canvas.width, canvas.height);
            ctx.fillStyle = Math.floor(now / 350) % 2 ? '#20d050' : '#d02030';
            ctx.fillRect(20, 20, 200, 100);
            ctx.fillStyle = ['#d52ec4', '#f3cb26', '#19d9df'][phase];
            ctx.fillRect(canvas.width * .74, canvas.height * .12, canvas.width * .2, canvas.height * .18);
            const until = performance.now() + 12;
            while (performance.now() < until) {}
            requestAnimationFrame(paint);
          }
          requestAnimationFrame(paint);
          async function tick() {
            const state = {ticks: ++ticks, frames, phase, visibility: document.visibilityState};
            const response = await fetch('/cycle-tick?user=' + encodeURIComponent(JSON.stringify(state)));
            phase = Number(await response.text());
            setTimeout(tick, 250);
          }
          void tick();`
            : `let n=0;setInterval(()=>{document.getElementById('marker').style.background=++n%2?'#20d050':'#d02030'},350);`
        }</script></html>`,
      );
      return;
    }
    if (path === "/detail") {
      res.end(
        `<!doctype html><html><meta charset="utf-8"><title>Detail fixture</title><style>body{margin:0;background:white;color:black;font-family:sans-serif}p{position:absolute;left:20px;margin:0}#small{top:20px;font-size:12px}#large{top:60px;font-size:14px}</style><p id="small">12px detail MMWV 0123456789</p><p id="large">14px detail MMWV 0123456789</p></html>`,
      );
      return;
    }
    const form =
      path === "/login"
        ? `<form action="/signin"><input name="user" aria-label="User">${
            url.searchParams.has("wait")
              ? `<input type="hidden" name="next" value="/check">`
              : ""
          }<button type="submit">Sign in</button></form>`
        : "";
    res.end(
      `<!doctype html><html lang="en"><meta charset="utf-8"><title>${pageTitle}</title><style>${styles}</style><main><h1>${pageTitle}</h1>${form}</main></html>`,
    );
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  if (!address || typeof address === "string")
    throw new Error("Missing fixture address");
  const origin = `http://127.0.0.1:${address.port}`;
  return {
    origin,
    visits,
    llmCalls,
    setCyclePhase(phase: 1 | 2) {
      cyclePhase = phase;
    },
    releaseInputBlock() {
      unblockInput?.();
    },
    /** Registers the chrome request the model issues for `fixture script <key>`. */
    script(key: string, request: object) {
      scripts.set(key, request);
      return `Please browse: fixture script ${key}`;
    },
    lastVisit(path: string, since = 0) {
      return visits
        .slice(since)
        .filter((visit) => visit.path === path)
        .at(-1);
    },
    close: () =>
      new Promise<void>((resolve, reject) => {
        server.closeAllConnections();
        server.close((error) => (error ? reject(error) : resolve()));
      }),
  };
}

export type Site = Awaited<ReturnType<typeof startSite>>;

export function trajectory(id: string, title: string) {
  const now = new Date().toISOString();
  return {
    id,
    title,
    created_at: now,
    updated_at: now,
    model: FIXTURE_MODEL,
    // New chats use the current contract; legacy ones run a reconstruction subchat first.
    model_contract_version: 1,
    mode: "agent",
    tool_use: "agent",
    messages: [],
  };
}

/** Writes a chat trajectory directly into the project's storage (before a worker starts). */
export async function writeChat(
  root: string,
  title: string,
  id: string = randomUUID(),
) {
  const dir = join(root, ".refact", "trajectories");
  await mkdir(dir, { recursive: true });
  await writeFile(
    join(dir, `${id}.json`),
    JSON.stringify(trajectory(id, title)),
  );
  return id;
}

/**
 * A pre-upgrade per-chat profile `<cache>/browser_profiles/<chat_id>` of a chat in this
 * project, carrying a synthetic cookie, with a controlled last-use time.
 */
export async function seedLegacyProfile(
  fixture: Fixture,
  root: string,
  site: Site,
  which: "older" | "newer",
  modified: Date,
) {
  const id = `legacy-${which}-chat`;
  const path = join(fixture.cache, "browser_profiles", id);
  await mkdir(path, { recursive: true });
  const context = await chromium.launchPersistentContext(path, {
    executablePath: fixture.chrome,
    env: fixture.env,
    args: ["--password-store=basic"],
  });
  try {
    await context.pages()[0].goto(`${site.origin}/seed-${which}`);
  } finally {
    await context.close();
  }
  await writeChat(root, `Legacy ${which} chat`, id);
  await utimes(path, modified, modified);
  return { id, path };
}
