import { createServer, type ServerResponse } from "node:http";
import { expect, test } from "@playwright/test";
import { STUB_CAPS_RESPONSE } from "../../src/__fixtures__/caps";
import type { IndexingStatus } from "../../src/services/refact/clientState";

const SUBSCRIBE = "/v1/client-state/subscribe";
const STATUS_PATHS = [
  "/v1/rag-status",
  "/v1/codegraph-status",
  "/v1/ast-status",
  "/v1/client-state/indexing/refresh",
] as const;
const IDLE_MS = 11_000;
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

function writeFrame(
  response: ServerResponse,
  event: "snapshot" | "change",
  seq: number,
  data: object,
) {
  response.write(
    `id: ${EPOCH}:${seq}\nevent: ${event}\ndata: ${JSON.stringify({
      schema_version: 1,
      ...data,
    })}\n\n`,
  );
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
  const activeStreams = new Set<ServerResponse>();
  const server = createServer((request, response) => {
    response.setHeader("Access-Control-Allow-Origin", assets);
    const path = new URL(request.url ?? "/", assets).pathname;
    if (request.method === "GET" && path === SUBSCRIBE) {
      recordSubscription("open");
      activeStreams.add(response);
      response.on("close", () => {
        activeStreams.delete(response);
        recordSubscription("close");
      });
      response.writeHead(200, { "Content-Type": "text/event-stream" });
      writeFrame(response, "snapshot", 1, {
        sections: {
          indexing: initial,
          modes: { modes: [] },
          caps: STUB_CAPS_RESPONSE,
        },
      });
      return;
    }
    if (path === "/v1/ping") {
      response.writeHead(200, { "Content-Type": "text/plain" }).end("pong");
      return;
    }
    if (path === "/v1/providers") {
      response.writeHead(200, { "Content-Type": "application/json" }).end(
        JSON.stringify({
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
        }),
      );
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
    const [stream] = activeStreams;
    const idleBaseline = requests.length;

    const idleStart = performance.now();
    await new Promise<void>((resolve) => setTimeout(resolve, IDLE_MS));
    const idleMs = performance.now() - idleStart;
    await expect(indexing).toBeVisible();
    expect(await page.evaluate(() => document.visibilityState)).toBe("visible");
    const idlePings = requests
      .slice(idleBaseline)
      .filter((path) => path === "/v1/ping").length;
    expect(idlePings).toBeGreaterThan(0);

    expect(activeStreams.size).toBe(1);
    expect(activeStreams.has(stream)).toBe(true);
    writeFrame(stream, "change", 2, { section: "indexing", value: finished });
    await expect(working).toBeVisible();
    await expect(indexing).toHaveCount(0);
    expect(activeStreams.size).toBe(1);
    expect(activeStreams.has(stream)).toBe(true);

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
    });
  } finally {
    await new Promise<void>((resolve) => {
      server.close(() => resolve());
      server.closeAllConnections();
    });
  }
});
