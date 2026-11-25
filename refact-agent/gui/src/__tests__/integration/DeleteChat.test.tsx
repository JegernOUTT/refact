import { render, waitFor } from "../../utils/test-utils";
import { act } from "react-dom/test-utils";
import { describe, expect, it, onTestFinished } from "vitest";
import { http, HttpResponse } from "msw";
import {
  server,
  chatLinks,
  trajectorySave,
  chatSessionCommand,
  chatSessionAbort,
} from "../../utils/mockServer";
import { InnerApp } from "../../features/App";
import { deleteChatById } from "../../features/History/historySlice";
import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { activeProvider } from "../../__fixtures__/providers";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import type { TrajectoryMeta } from "../../services/refact/trajectories";
import { coreBusFixture } from "../coreBusFixture";

const now = new Date().toISOString();
const trajectory: TrajectoryMeta = {
  id: "abc123",
  title: "Test title",
  created_at: now,
  updated_at: now,
  model: "foo",
  mode: "AGENT",
  message_count: 0,
  total_lines_added: 0,
  total_lines_removed: 0,
  tasks_total: 0,
  tasks_done: 0,
  tasks_failed: 0,
};

function setup(options: { deleteStatus?: number } = {}) {
  let deleteRequests = 0;
  localStorage.setItem("refact-trajectories-migrated", "true");
  const bus = coreBusFixture([
    {
      topic: "workspace.roots",
      payload: {
        workspace_roots: ["/tmp/refact-test"],
        project_root: "/tmp/refact-test",
      },
    },
    {
      topic: "history.list",
      payload: {
        trajectories: [trajectory],
        pagination: { next_cursor: null, has_more: false, total_count: 1 },
      },
    },
    { topic: "tasks.list", payload: { type: "snapshot", seq: 0, tasks: [] } },
    {
      topic: "worker.health",
      payload: { state: "ready", instance_id: "worker-test" },
    },
    { topic: "provider.catalog", payload: { providers: [activeProvider] } },
    { topic: "provider.readiness", payload: { providers: [activeProvider] } },
    {
      topic: "catalog.caps",
      payload: { schema_version: 1, sections: { caps: STUB_CAPS_RESPONSE } },
    },
    {
      topic: "catalog.modes",
      payload: { schema_version: 1, sections: { modes: { modes: [] } } },
    },
    { topic: "chat.activity", payload: { chats: [] } },
  ]);

  server.use(
    ...bus.handlers,
    http.get("*/v1/buddy", () => HttpResponse.json({ enabled: false })),
    chatLinks,
    trajectorySave,
    http.delete("*/v1/trajectories/:id", () => {
      deleteRequests += 1;
      const status = options.deleteStatus ?? 200;
      return status === 200
        ? HttpResponse.json({ success: true })
        : HttpResponse.json({ detail: "delete failed" }, { status });
    }),
    chatSessionCommand,
    chatSessionAbort,
  );

  const rendered = render(<InnerApp />, {
    preloadedState: {
      pages: [{ name: "history" }],
      config: {
        apiKey: "test",
        lspPort: 8001,
        themeProps: {},
        host: "web",
        engineServed: true,
        currentWorkspaceName: "refact-test",
      },
    },
  });

  act(() => {
    rendered.store.dispatch(startEventBus());
  });
  onTestFinished(() => {
    rendered.store.dispatch(stopEventBus());
    bus.close();
    localStorage.removeItem("refact-trajectories-migrated");
  });

  return { ...rendered, bus, getDeleteRequests: () => deleteRequests };
}

async function deleteChat(app: ReturnType<typeof setup>) {
  await app.findAllByText(trajectory.title);
  app.store.dispatch(deleteChatById(trajectory.id));
}

describe("Delete a Chat form history", () => {
  it("can delete a chat", async () => {
    const app = setup();

    await deleteChat(app);
    await waitFor(() => {
      expect(app.store.getState().history.chats).toEqual({});
      expect(app.getDeleteRequests()).toBe(1);
    });
  });

  it("removes a server-deleted chat locally without another DELETE", async () => {
    const app = setup();
    await app.findAllByText(trajectory.title);
    app.bus.push({
      topic: "history.list",
      type: "delta",
      payload: { type: "deleted", id: trajectory.id },
    });
    await waitFor(() => {
      expect(app.store.getState().history.chats).toEqual({});
      expect(app.getDeleteRequests()).toBe(0);
    });
  });

  it("keeps a chat removed without an error when DELETE returns 404", async () => {
    const app = setup({ deleteStatus: 404 });

    await deleteChat(app);
    await waitFor(() => {
      expect(app.store.getState().history.chats).toEqual({});
      expect(app.getDeleteRequests()).toBe(1);
    });
    expect(
      app.queryByText(
        "Failed to delete chat on the server — the list may resync.",
      ),
    ).not.toBeInTheDocument();
  });

  it("still sends DELETE for a chat that is not in local history", async () => {
    const app = setup();

    await app.findAllByText(trajectory.title);
    app.store.dispatch(deleteChatById("not-in-history"));

    await waitFor(() => {
      expect(app.getDeleteRequests()).toBe(1);
    });
    expect(app.store.getState().history.chats.abc123).toBeDefined();
  });

  it("restores a chat and shows an error when DELETE returns 500", async () => {
    const app = setup({ deleteStatus: 500 });

    await deleteChat(app);
    await waitFor(() => {
      expect(app.store.getState().error.message).toBe(
        "Failed to delete chat on the server — the list may resync.",
      );
      expect(app.store.getState().history.chats.abc123).toBeDefined();
      expect(app.getDeleteRequests()).toBe(1);
    });
  });
});
