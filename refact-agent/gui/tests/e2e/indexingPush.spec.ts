import { createServer, type ServerResponse } from "node:http";
import { expect, test } from "@playwright/test";
import { STUB_CAPS_RESPONSE } from "../../src/__fixtures__/caps";
import type { IndexingStatus } from "../../src/services/refact/clientState";
import {
  topicKeyId,
  type BusFrame,
  type ControlRequest,
  type TopicKey,
} from "../../src/services/refact/eventBus/protocol";

const SUBSCRIBE = "/v1/event-bus";
const STATUS_PATHS = [
  "/v1/rag-status",
  "/v1/codegraph-status",
  "/v1/ast-status",
  "/v1/client-state/indexing/refresh",
  "/v1/indexing/refresh",
] as const;
const HEARTBEAT_MS = 15_000;
const IDLE_MS = HEARTBEAT_MS + 1_000;
const EPOCH = "c85fa54f-1b89-4c45-9e6d-ad0dd08bf12a";
const initial: IndexingStatus = {
  state: "indexing",
  counts: { files: 3, nodes: 12, edges: 17, fts_docs: 3 },
  queued: 8,
  cross_file_edges: 0,
  cross_file_ready: false,
  throughput_files_per_min: 30,
  eta_seconds: 16,
  parse_failures: 0,
};
const finished: IndexingStatus = {
  ...initial,
  state: "working",
  counts: { files: 11, nodes: 49, edges: 65, fts_docs: 11 },
  queued: 0,
  cross_file_edges: 6,
  cross_file_ready: true,
  throughput_files_per_min: 0,
  eta_seconds: null,
};

function writeFrame(response: ServerResponse, frame: BusFrame) {
  response.write(`data: ${JSON.stringify(frame)}\n\n`);
}

test.use({ serviceWorkers: "block" });

test("visible idle chat toolbar receives indexing updates without status polling", async ({
  page,
  baseURL,
}, testInfo) => {
  test.setTimeout(60_000);
  const assets = new URL(baseURL ?? "").origin;
  const requests: string[] = [];
  const started = performance.now();
  const subscriptionEvents: { event: string; elapsedMs: number }[] = [];
  const recordSubscription = (event: string) => {
    subscriptionEvents.push({
      event,
      elapsedMs: Math.round(performance.now() - started),
    });
  };
  const activeStreams = new Map<
    string,
    {
      response: ServerResponse;
      revision: number;
      sequences: Map<string, number>;
      keys: TopicKey[];
    }
  >();
  const providers = {
    providers: [
      {
        name: "openai",
        base_provider: "openai",
        display_name: "Fixture provider",
        enabled: true,
        readonly: false,
        has_credentials: true,
        status: "active",
        model_count: 1,
      },
    ],
  };
  let connectionCount = 0;
  let indexingStatus = initial;
  function sendProjection(
    stream: typeof activeStreams extends Map<string, infer S> ? S : never,
    key: TopicKey,
    type: "snapshot" | "delta",
    payload: object,
  ) {
    const id = topicKeyId(key);
    const seq = (stream.sequences.get(id) ?? -1) + 1;
    stream.sequences.set(id, seq);
    writeFrame(stream.response, {
      v: 1,
      ...key,
      type,
      epoch: EPOCH,
      seq: String(seq),
      subscription_revision: stream.revision,
      payload: { schema_version: 1, ...payload },
    });
  }
  let heartbeats = 0;
  const heartbeat = setInterval(() => {
    for (const { response } of activeStreams.values()) {
      writeFrame(response, {
        v: 1,
        topic: "_bus",
        type: "heartbeat",
        payload: {},
      });
      heartbeats++;
    }
  }, HEARTBEAT_MS);
  const server = createServer((request, response) => {
    response.setHeader("Access-Control-Allow-Origin", assets);
    const path = new URL(request.url ?? "/", assets).pathname;
    if (request.method === "GET" && path === SUBSCRIBE) {
      recordSubscription("open");
      const connectionId = `indexing-fixture-${++connectionCount}`;
      activeStreams.set(connectionId, {
        response,
        revision: 0,
        sequences: new Map(),
        keys: [],
      });
      response.on("close", () => {
        activeStreams.delete(connectionId);
        recordSubscription("close");
      });
      response.writeHead(200, { "Content-Type": "text/event-stream" });
      writeFrame(response, {
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: connectionId,
          identity: {
            kind: "worker",
            instance_id: EPOCH,
            project_id: "indexing-fixture",
          },
          heartbeat_interval_ms: 15_000,
          heartbeat_deadline_ms: 45_000,
        },
      });
      return;
    }
    if (path === `${SUBSCRIBE}/control` && request.method === "OPTIONS") {
      response
        .writeHead(204, {
          "Access-Control-Allow-Methods": "POST, OPTIONS",
          "Access-Control-Allow-Headers": "content-type",
        })
        .end();
      return;
    }
    if (path === `${SUBSCRIBE}/control` && request.method === "POST") {
      const chunks: Buffer[] = [];
      request.on("data", (chunk: Buffer) => chunks.push(chunk));
      request.on("end", () => {
        const control = JSON.parse(
          Buffer.concat(chunks).toString(),
        ) as ControlRequest;
        const stream = activeStreams.get(control.connection_id);
        if (!stream) {
          response.writeHead(404).end();
          return;
        }
        const previous = new Set(stream.keys.map((key) => topicKeyId(key)));
        if (control.replace)
          stream.keys = control.replace.map(({ topic, scope }) => ({
            topic,
            scope,
          }));
        const ack = {
          request_id: control.request_id,
          subscription_revision: ++stream.revision,
        };
        response
          .writeHead(200, { "Content-Type": "application/json" })
          .end(JSON.stringify(ack));
        writeFrame(stream.response, {
          v: 1,
          topic: "_bus",
          type: "subscription_ack",
          payload: ack,
        });
        const resets = new Set(
          (control.reset ?? []).map((key) => topicKeyId(key)),
        );
        for (const key of stream.keys) {
          const id = topicKeyId(key);
          if (previous.has(id) && !resets.has(id)) continue;
          switch (key.topic) {
            case "workspace.indexing":
              sendProjection(stream, key, "snapshot", {
                sections: { indexing: indexingStatus },
              });
              break;
            case "catalog.caps":
              sendProjection(stream, key, "snapshot", {
                sections: { caps: STUB_CAPS_RESPONSE },
              });
              break;
            case "catalog.modes":
              sendProjection(stream, key, "snapshot", {
                sections: { modes: { modes: [] } },
              });
              break;
            case "provider.catalog":
            case "provider.readiness":
              sendProjection(stream, key, "snapshot", providers);
              break;
            case "worker.health":
              sendProjection(stream, key, "snapshot", {
                state: "ready",
                instance_id: EPOCH,
              });
              break;
          }
        }
      });
      return;
    }
    if (path === "/v1/ping") {
      response.writeHead(200, { "Content-Type": "text/plain" }).end("pong");
      return;
    }
    response.writeHead(404).end();
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });

  try {
    const address = server.address();
    if (address === null || typeof address === "string") {
      throw new Error("Expected an isolated TCP listener");
    }
    const engine = `http://127.0.0.1:${address.port}`;
    page.on("request", (request) => {
      const url = new URL(request.url());
      if (/\/v1(?:\/|$)/.test(url.pathname)) requests.push(url.pathname);
    });
    page.on("requestfailed", (request) => {
      if (new URL(request.url()).pathname.endsWith(SUBSCRIBE)) {
        recordSubscription(request.failure()?.errorText ?? "failed");
      }
    });
    await page.route("**/*", async (route) => {
      const url = new URL(route.request().url());
      if (url.origin === assets && url.pathname === "/src/main.tsx") {
        return route.fulfill({
          contentType: "application/javascript",
          body: `import { render } from "/src/lib/index.ts";
            render(document.getElementById("refact-chat"), {
              host: "web", lspUrl: ${JSON.stringify(engine)}, lspPort: ${
                address.port
              },
              features: { codegraph: true },
            });`,
        });
      }
      if (
        url.origin === engine ||
        (url.origin === assets && !/\/v1(?:\/|$)/.test(url.pathname))
      ) {
        return route.continue();
      }
      return route.abort();
    });
    await page.goto("/");
    await page.bringToFront();

    const chip = page.getByRole("button", {
      name: "Engine status",
      exact: true,
    });
    const indexing = chip.getByLabel("Indexing: indexing", { exact: true });
    const working = chip.getByLabel("Indexing: working", { exact: true });
    await expect(indexing).toBeVisible();
    expect(await page.evaluate(() => document.visibilityState)).toBe("visible");
    await expect.poll(() => activeStreams.size).toBe(1);
    const [connectionId, stream] = [...activeStreams][0];
    const idleBaseline = requests.length;
    const heartbeatBaseline = heartbeats;

    const idleStart = performance.now();
    await new Promise<void>((resolve) => setTimeout(resolve, IDLE_MS));
    const idleMs = performance.now() - idleStart;
    await expect(indexing).toBeVisible();
    expect(await page.evaluate(() => document.visibilityState)).toBe("visible");
    const idlePings = requests
      .slice(idleBaseline)
      .filter((path) => path === "/v1/ping").length;
    expect(heartbeats - heartbeatBaseline).toBeGreaterThan(0);
    expect(idlePings).toBe(0);

    expect(activeStreams.size).toBe(1);
    expect(activeStreams.has(connectionId)).toBe(true);
    const indexingKey = stream.keys.find(
      ({ topic }) => topic === "workspace.indexing",
    );
    if (!indexingKey) throw new Error("Expected an indexing subscription");
    indexingStatus = finished;
    sendProjection(stream, indexingKey, "delta", {
      section: "indexing",
      value: finished,
    });
    await expect(working).toBeVisible();
    await expect(indexing).toHaveCount(0);
    expect(activeStreams.size).toBe(1);
    expect(activeStreams.has(connectionId)).toBe(true);

    const subscriptionRequests = (paths: string[]) =>
      paths.filter((path) => path.endsWith(SUBSCRIBE)).length;
    const startupSubscriptions = subscriptionRequests(
      requests.slice(0, idleBaseline),
    );
    const additionalSubscriptions = subscriptionRequests(
      requests.slice(idleBaseline),
    );
    const statusCounts = Object.fromEntries(
      STATUS_PATHS.map((path) => [
        path,
        requests.filter((request) => request.endsWith(path)).length,
      ]),
    );
    await testInfo.attach("indexing-request-counts", {
      contentType: "application/json",
      body: JSON.stringify({
        idleMs,
        idlePings,
        idleHeartbeats: heartbeats - heartbeatBaseline,
        subscriptionEndpoint: SUBSCRIBE,
        startupSubscriptions,
        additionalSubscriptions,
        subscriptionEvents,
        statusCounts,
      }),
    });
    expect(startupSubscriptions).toBeGreaterThanOrEqual(1);
    expect(additionalSubscriptions).toBe(0);
    expect(statusCounts).toEqual({
      "/v1/rag-status": 0,
      "/v1/codegraph-status": 0,
      "/v1/ast-status": 0,
      "/v1/client-state/indexing/refresh": 0,
      "/v1/indexing/refresh": 0,
    });
  } finally {
    clearInterval(heartbeat);
    await new Promise<void>((resolve) => {
      server.close(() => resolve());
      server.closeAllConnections();
    });
  }
});
