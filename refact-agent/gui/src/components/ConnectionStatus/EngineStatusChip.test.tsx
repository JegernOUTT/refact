import { afterEach, describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { cleanup } from "@testing-library/react";

import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import type { AppStore } from "../../app/store";
import type { IndexingStatus } from "../../services/refact/clientState";
import { workingIndexingStatus } from "../../services/refact/clientStateFixture";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { render, screen, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { EngineStatusChip } from "./EngineStatusChip";

const config = {
  host: "web" as const,
  lspPort: 8001,
  lspUrl: "https://engine.example.com/refact/v1/ping/Refact",
  themeProps: {},
};
const stores: AppStore[] = [];

const indexingSnapshot = (indexing: IndexingStatus | null) => ({
  schema_version: 1,
  sections: { indexing },
});
const indexingChange = (value: IndexingStatus | null) => ({
  schema_version: 1,
  section: "indexing",
  value,
});

function mockIndexing() {
  return catalogEventBus({
    "workspace.indexing": indexingSnapshot(workingIndexingStatus),
  });
}

function recordRequests() {
  const requests: string[] = [];
  server.events.on("request:start", ({ request }) => {
    requests.push(`${request.method} ${new URL(request.url).pathname}`);
  });
  return requests;
}

function renderChip() {
  const view = render(<EngineStatusChip />, { preloadedState: { config } });
  stores.push(view.store);
  act(() => {
    view.store.dispatch(startEventBus());
  });
  return view;
}

afterEach(() => {
  cleanup();
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  server.events.removeAllListeners();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("EngineStatusChip", () => {
  it("renders a pill trigger with the engine host label", () => {
    window.__REFACT_ENGINE_ORIGIN_CANDIDATES__ = [];
    mockIndexing();
    renderChip();

    const chip = screen.getByRole("button", { name: "Engine status" });
    expect(chip).toBeInTheDocument();
    expect(chip).toHaveTextContent("engine.example.com/refact");
  });

  it("updates the chip and its open details from a single bus connection", async () => {
    const bus = mockIndexing();
    const requests = recordRequests();
    const view = renderChip();
    expect(
      await screen.findByLabelText("Indexing: working"),
    ).toBeInTheDocument();
    await view.user.click(
      screen.getByRole("button", { name: "Engine status" }),
    );
    expect(
      await screen.findByRole("img", { name: "CodeGraph status: success" }),
    ).toBeInTheDocument();
    await waitFor(() => expect(bus.controls).toHaveLength(2));

    act(() => {
      bus.update("tasks.list", {
        type: "task_deleted",
        seq: 7,
        task_id: "task-fixture",
      });
      bus.update(
        "workspace.indexing",
        indexingChange({
          ...workingIndexingStatus,
          state: "indexing",
          counts: null,
          queued: 4,
        }),
      );
    });
    expect(
      await screen.findByLabelText("Indexing: indexing"),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("img", { name: "CodeGraph status: working" }),
    ).toBeInTheDocument();

    act(() => {
      bus.update("workspace.indexing", indexingChange(null));
    });
    expect(
      await screen.findByLabelText("Indexing: unavailable"),
    ).toBeInTheDocument();
    await waitFor(() =>
      expect(
        screen.getByRole("img", { name: "CodeGraph status: warning" }),
      ).toBeInTheDocument(),
    );
    expect(bus.opens).toEqual([
      "https://engine.example.com/refact/v1/event-bus",
    ]);
    expect(
      requests.filter(
        (request) => !/\/v1\/event-bus(\/control)?$/.test(request),
      ),
    ).toEqual([]);
  });

  it("opens the daemon page from the popover action", async () => {
    window.__REFACT_ENGINE_ORIGIN_CANDIDATES__ = [];
    mockIndexing();
    const view = renderChip();

    await view.user.click(
      screen.getByRole("button", { name: "Engine status" }),
    );
    await view.user.click(
      await screen.findByRole("button", { name: "Refact Daemon" }),
    );

    expect(view.store.getState().pages.at(-1)).toEqual({
      name: "refact daemon",
    });
  });

  it("opens the secure project link even when only loopback TLS is available", async () => {
    const url = "https://127.0.0.1:8443/p/demo";
    vi.stubGlobal("__REFACT_ENGINE_ORIGIN_CANDIDATES__", [`${url}/`]);
    mockIndexing();
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    const view = renderChip();
    await view.user.click(
      screen.getByRole("button", { name: "Engine status" }),
    );
    await view.user.click(await screen.findByLabelText(`Engine URL ${url}`));
    expect(open).toHaveBeenCalledWith(url, "_blank", "noopener,noreferrer");
  });

  it("opens the engine URL externally instead of navigating", async () => {
    window.__REFACT_ENGINE_ORIGIN_CANDIDATES__ = [];
    mockIndexing();
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    const view = renderChip();

    await view.user.click(
      screen.getByRole("button", { name: "Engine status" }),
    );
    await view.user.click(
      await screen.findByLabelText(
        "Engine URL https://engine.example.com/refact",
      ),
    );

    expect(open).toHaveBeenCalledWith(
      "https://engine.example.com/refact",
      "_blank",
      "noopener,noreferrer",
    );
  });
});
