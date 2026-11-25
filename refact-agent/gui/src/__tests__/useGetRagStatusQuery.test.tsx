import * as testUtils from "react-dom/test-utils";
import { cleanup, fireEvent, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { afterEach, expect, it } from "vitest";

import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { updateConfig } from "../features/Config/configSlice";
import {
  isIndexingStatus,
  type FileIndexStatus,
} from "../services/refact/clientState";
import { workingIndexingStatus } from "../services/refact/clientStateFixture";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { useIndexingStatus } from "../services/refact/ragStatus";
import { server } from "../utils/mockServer";
import { render } from "../utils/test-utils";

const { act } = testUtils as unknown as { act: (callback: () => void) => void };

const inventory: FileIndexStatus = {
  state: "degraded",
  entries: 12,
  hard_linked_identities: 3,
  bytes: 512,
  cap_bytes: 512,
  scanned: 18,
  skipped_over_cap: 6,
  complete: false,
  started_at_ms: 1000,
  finished_at_ms: 1010,
  last_walk_outcome: "cap_limited",
  incomplete_reason: "cap_limited",
  last_walk_duration_ms: 10,
  consecutive_incomplete_walks: 1,
  walk_running: false,
  rebuild_pending: true,
  next_walk_not_before_ms: 1100,
};

afterEach(cleanup);

it("validates measured inventory, while accepting a null inventory for an unmeasured generation", () => {
  const graph = {
    ...workingIndexingStatus,
    parse_failures: 1,
    parse_failure_note: "Symbols may be missing.",
  };
  expect(isIndexingStatus({ ...graph, file_index: inventory })).toBe(true);
  expect(isIndexingStatus({ ...graph, file_index: null })).toBe(true);
  expect(
    isIndexingStatus({ ...graph, file_index: { ...inventory, entries: -1 } }),
  ).toBe(false);
  expect(
    isIndexingStatus({
      ...graph,
      file_index: { ...inventory, incomplete_reason: "private path" },
    }),
  ).toBe(false);
});

function Consumer() {
  const feed = useIndexingStatus();
  return (
    <>
      {feed.status === "ready" && (
        <p>{feed.data.file_index?.entries} files in the live inventory</p>
      )}
      <button onClick={feed.refetch}>Refresh</button>
      {feed.refreshError && <p role="alert">{feed.refreshError}</p>}
    </>
  );
}

it("reports refresh rate limiting without replacing the live indexing projection", async () => {
  const bus = catalogEventBus({
    "workspace.indexing": {
      schema_version: 1,
      sections: {
        indexing: { ...workingIndexingStatus, file_index: inventory },
      },
    },
  });
  let refreshes = 0;
  server.use(
    http.post("*/v1/indexing/refresh", () => {
      refreshes += 1;
      return new HttpResponse("private server detail", { status: 429 });
    }),
  );
  const { store } = render(<Consumer />, {
    preloadedState: {
      config: {
        host: "web",
        lspPort: 0,
        lspUrl: "https://engine.example/p/project-fixture",
        apiKey: "test-token",
        themeProps: {},
      },
    },
  });
  act(() => {
    store.dispatch(startEventBus());
  });
  try {
    const current = await screen.findByText("12 files in the live inventory");
    expect(refreshes).toBe(0);
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("rate limited");
    expect(current).toBeInTheDocument();
    expect(refreshes).toBe(1);
    expect(bus.controls).toHaveLength(1);
    expect(JSON.stringify(store.getState().ragStatusApi)).not.toContain(
      "private server detail",
    );

    act(() => {
      store.dispatch(
        updateConfig({ lspUrl: "https://second.example/p/project-fixture" }),
      );
    });
    await waitFor(() => expect(bus.opens).toHaveLength(2));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  } finally {
    act(() => {
      store.dispatch(stopEventBus());
    });
  }
});
