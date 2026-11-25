import { afterEach, describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import { cleanup, fireEvent, screen, waitFor } from "@testing-library/react";

import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import type { AppStore } from "../../app/store";
import { render } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import type { IndexingStatus } from "../../services/refact/clientState";
import { workingIndexingStatus } from "../../services/refact/clientStateFixture";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { RagStatusIndicators } from "./RagStatusIndicators";

const config = {
  host: "web" as const,
  lspPort: 0,
  lspUrl: "https://engine.example/p/project-fixture",
  apiKey: "test-token",
  themeProps: {},
};
const stores: AppStore[] = [];

function renderIndicator({ start = true } = {}) {
  const view = render(<RagStatusIndicators />, {
    preloadedState: { config },
  });
  stores.push(view.store);
  const startBus = () => {
    act(() => {
      view.store.dispatch(startEventBus());
    });
  };
  if (start) startBus();
  return { ...view, startBus };
}

function recordRequests() {
  const requests: {
    method: string;
    path: string;
    auth: string | null;
    accept: string | null;
  }[] = [];
  server.events.on("request:start", ({ request }) => {
    requests.push({
      method: request.method,
      path: new URL(request.url).pathname,
      auth: request.headers.get("authorization"),
      accept: request.headers.get("accept"),
    });
  });
  return requests;
}

const nonBusRequests = (requests: { method: string; path: string }[]) =>
  requests
    .filter(({ path }) => !/\/v1\/event-bus(\/control)?$/.test(path))
    .map(({ method, path }) => `${method} ${path}`);

const indexingSnapshot = (indexing: IndexingStatus | null) => ({
  schema_version: 1,
  sections: { indexing },
});
const indexingChange = (value: IndexingStatus | null) => ({
  schema_version: 1,
  section: "indexing",
  value,
});

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  server.events.removeAllListeners();
  vi.useRealTimers();
});

describe("RagStatusIndicators", () => {
  it("renders the CodeGraph chip and explicit refresh control, not retired status chips", async () => {
    catalogEventBus({
      "workspace.indexing": indexingSnapshot({
        ...workingIndexingStatus,
        state: "indexing",
      }),
    });

    renderIndicator();

    expect(
      await screen.findByRole("img", { name: "CodeGraph status: working" }),
    ).toBeInTheDocument();
    expect(screen.queryByLabelText(/VecDB status:/i)).not.toBeInTheDocument();
    expect(screen.queryByLabelText(/AST status:/i)).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Refresh indexing status" }),
    ).toBeEnabled();
  });

  it("stays a busy connecting indicator until the first pushed snapshot arrives", async () => {
    catalogEventBus({
      "workspace.indexing": indexingSnapshot(workingIndexingStatus),
    });

    const { startBus } = renderIndicator({ start: false });

    expect(
      screen.getByRole("img", { name: "CodeGraph status: idle" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Refresh indexing status" }),
    ).toBeDisabled();

    startBus();

    expect(
      await screen.findByRole("img", { name: "CodeGraph status: success" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Refresh indexing status" }),
    ).toBeEnabled();
  });

  it("distinguishes an unavailable feed from a CodeGraph error", async () => {
    const bus = catalogEventBus({
      "workspace.indexing": indexingSnapshot(null),
    });

    renderIndicator();

    expect(
      await screen.findByRole("img", { name: "CodeGraph status: warning" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByLabelText("CodeGraph status: error"),
    ).not.toBeInTheDocument();

    act(() => {
      bus.update(
        "workspace.indexing",
        indexingChange({ ...workingIndexingStatus, state: "error" }),
      );
    });
    expect(
      await screen.findByRole("img", { name: "CodeGraph status: error" }),
    ).toBeInTheDocument();

    act(() => {
      bus.update("workspace.indexing", { code: "unavailable" }, "unavailable");
    });
    expect(
      await screen.findByRole("img", { name: "CodeGraph status: warning" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByLabelText("CodeGraph status: error"),
    ).not.toBeInTheDocument();
  });

  it("uses one push connection and one click-only scoped refresh that coalesces repeated clicks", async () => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const bus = catalogEventBus({
      "workspace.indexing": indexingSnapshot(workingIndexingStatus),
    });
    server.use(
      http.post("*/v1/indexing/refresh", async ({ request }) => {
        expect(await request.text()).toBe("");
        await held;
        return new HttpResponse(null, { status: 202 });
      }),
    );
    const requests = recordRequests();
    renderIndicator();
    expect(
      await screen.findByRole("img", { name: "CodeGraph status: success" }),
    ).toBeInTheDocument();
    expect(bus.opens).toEqual([
      "https://engine.example/p/project-fixture/v1/event-bus",
    ]);
    expect(requests[0]).toMatchObject({
      method: "GET",
      auth: "Bearer test-token",
      accept: "text/event-stream",
    });

    vi.useFakeTimers();
    await act(async () => {
      for (let elapsed = 0; elapsed < 60_000; elapsed += 15_000) {
        await vi.advanceTimersByTimeAsync(15_000);
        bus.heartbeat();
      }
    });
    vi.useRealTimers();
    expect(bus.controls).toHaveLength(1);

    const refresh = screen.getByRole("button", {
      name: "Refresh indexing status",
    });
    expect(refresh).toBeEnabled();
    fireEvent.click(refresh);
    fireEvent.click(refresh);
    expect(refresh).toBeDisabled();
    expect(refresh).toHaveAttribute("aria-busy", "true");
    expect(
      screen.getByRole("img", { name: "CodeGraph status: success" }),
    ).toBeInTheDocument();
    expect(bus.controls).toHaveLength(1);

    release();
    await waitFor(() => expect(refresh).toBeEnabled());
    expect(
      screen.getByRole("img", { name: "CodeGraph status: success" }),
    ).toBeInTheDocument();
    act(() => {
      bus.update(
        "workspace.indexing",
        indexingChange({
          ...workingIndexingStatus,
          state: "error",
          counts: { nodes: 20, edges: 6, files: 4, fts_docs: 3 },
          queued: 2,
        }),
      );
    });
    const chip = await screen.findByRole("img", {
      name: "CodeGraph status: error",
    });
    expect(bus.controls).toHaveLength(1);
    expect(requests).toContainEqual(
      expect.objectContaining({
        method: "POST",
        path: "/p/project-fixture/v1/indexing/refresh",
        auth: "Bearer test-token",
      }),
    );
    fireEvent.focus(chip);
    expect(await screen.findByRole("tooltip")).toHaveTextContent(
      /^CodeGraph: error · 4 files · 20 nodes · 2 queued$/,
    );

    vi.useFakeTimers();
    await act(async () => {
      for (let elapsed = 0; elapsed < 60_000; elapsed += 15_000) {
        await vi.advanceTimersByTimeAsync(15_000);
        bus.heartbeat();
      }
    });
    vi.useRealTimers();
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(1);
    expect(nonBusRequests(requests)).toEqual([
      "POST /p/project-fixture/v1/indexing/refresh",
    ]);
  });
});
