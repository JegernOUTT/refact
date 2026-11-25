import { describe, expect, it } from "vitest";
import { setupListeners } from "@reduxjs/toolkit/query";
import { act } from "react-dom/test-utils";
import { within } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { render, screen, waitFor } from "../../../utils/test-utils";
import { server } from "../../../utils/mockServer";
import { MemoryInboxPanel } from "./MemoryInboxPanel";
import {
  taskMemoriesApi,
  type TaskMemoriesResponse,
} from "../../../services/refact/taskMemoriesApi";
import { updateConfig } from "../../Config/configSlice";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";

HTMLElement.prototype.hasPointerCapture = () => false;

const CONFIG_STATE = {
  config: {
    apiKey: "test",
    lspPort: 8001,
    themeProps: {},
    host: "web" as const,
  },
};

const memoriesResponse: TaskMemoriesResponse = {
  task_id: "task-1",
  since: "2026-05-22T00:00:00Z",
  new_count: 5,
  warnings: [],
  memories: [
    {
      filename: "decision.md",
      created_at: "2026-05-22T01:00:00Z",
      created_at_known: true,
      title: "Use scoped memory index",
      content:
        "Keep memory search local to the current task. This preview has enough detail to invite expansion when future agents need the full context without making the inbox noisy by default. Extra words keep it long.",
      tags: ["planner", "search", "index", "agent", "handoff"],
      kind: "decision",
      namespace: "task",
      pinned: false,
      status: "active",
    },
    {
      filename: "risk.md",
      created_at: "2026-05-22T02:00:00Z",
      created_at_known: true,
      title: "Archive stale notes",
      content: "Old progress notes can confuse future agents.",
      tags: ["cleanup"],
      kind: "risk",
      namespace: "card:T-2",
      pinned: true,
      status: "active",
    },
  ],
};

function mockMemories(response: TaskMemoriesResponse = memoriesResponse) {
  const namespaces = [
    ...new Set(response.memories.map((m) => m.namespace)),
  ].sort();
  const tags = [...new Set(response.memories.flatMap((m) => m.tags))].sort();
  const kinds = [...new Set(response.memories.map((m) => m.kind))].sort();
  const pinned_count = response.memories.filter((m) => m.pinned).length;
  server.use(
    http.get("*/v1/task/:taskId/memories", () => HttpResponse.json(response)),
    http.get("*/v1/task/:taskId/memories/facets", ({ params }) =>
      HttpResponse.json({
        task_id: String(params.taskId),
        namespaces,
        tags,
        kinds,
        total_count: response.memories.length,
        pinned_count,
      }),
    ),
  );
}

type TestUser = ReturnType<typeof render>["user"];

async function openTagCloud(user: TestUser) {
  await user.click(
    await screen.findByRole("button", { name: /Show all \d+ tags/ }),
  );
}

describe("MemoryInboxPanel", () => {
  it("clicking a row toggles expansion", async () => {
    mockMemories();

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    const card = await screen.findByTestId("memory-card-decision.md");
    expect(
      within(card).queryByTestId("memory-card-expanded-decision.md"),
    ).not.toBeInTheDocument();

    await user.click(
      within(card).getByRole("button", {
        name: /Expand memory Use scoped memory index/i,
      }),
    );

    expect(
      within(card).getByTestId("memory-card-expanded-decision.md"),
    ).toBeInTheDocument();
    expect(within(card).getByText("handoff")).toBeInTheDocument();
    expect(within(card).getByText("created_at")).toBeInTheDocument();
  });

  it("expanding row B collapses row A", async () => {
    mockMemories();

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    const firstCard = await screen.findByTestId("memory-card-decision.md");
    const secondCard = await screen.findByTestId("memory-card-risk.md");

    await user.click(
      within(firstCard).getByRole("button", {
        name: /Expand memory Use scoped memory index/i,
      }),
    );
    expect(
      within(firstCard).getByTestId("memory-card-expanded-decision.md"),
    ).toBeInTheDocument();

    await user.click(
      within(secondCard).getByRole("button", {
        name: /Expand memory Archive stale notes/i,
      }),
    );

    await waitFor(() =>
      expect(
        within(firstCard).queryByTestId("memory-card-expanded-decision.md"),
      ).not.toBeInTheDocument(),
    );
    expect(
      within(secondCard).getByTestId("memory-card-expanded-risk.md"),
    ).toBeInTheDocument();
  });

  it("pin and archive actions call mutations", async () => {
    const pinRequests: unknown[] = [];
    const archiveRequests: string[] = [];
    mockMemories();
    server.use(
      http.post(
        "*/v1/task/:taskId/memories/:filename/pin",
        async ({ request }) => {
          pinRequests.push(await request.json());
          return HttpResponse.json({
            ok: true,
            filename: "decision.md",
            pinned: true,
            changed: true,
          });
        },
      ),
      http.post(
        "*/v1/task/:taskId/memories/:filename/archive",
        ({ params }) => {
          archiveRequests.push(String(params.filename));
          return HttpResponse.json({
            ok: true,
            filename: "decision.md",
            archived_filename: "decision.md",
          });
        },
      ),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await user.click(await screen.findByRole("button", { name: "Pin" }));
    await waitFor(() => expect(pinRequests).toEqual([{ pinned: true }]));

    await user.click(screen.getAllByRole("button", { name: "Archive" })[0]);
    await user.click(
      await screen.findByRole("button", { name: "Confirm archive" }),
    );
    await waitFor(() => expect(archiveRequests).toEqual(["decision.md"]));
  });

  it("filters by server-backed kind, namespace, and tag chips", async () => {
    const queryStrings: string[] = [];
    mockMemories();
    server.use(
      http.get("*/v1/task/:taskId/memories", ({ request }) => {
        queryStrings.push(new URL(request.url).search);
        return HttpResponse.json(memoriesResponse);
      }),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await screen.findByText("Use scoped memory index");
    await user.click(
      screen.getByRole("combobox", { name: "Memory kind filter" }),
    );
    await user.click(await screen.findByRole("option", { name: "risk" }));
    await user.click(
      screen.getByRole("combobox", { name: "Memory namespace filter" }),
    );
    await user.click(await screen.findByRole("option", { name: "card:T-2" }));
    await openTagCloud(user);
    await user.click(screen.getByRole("button", { name: "cleanup" }));

    await waitFor(() => {
      expect(queryStrings.some((query) => query.includes("kind=risk"))).toBe(
        true,
      );
      expect(
        queryStrings.some((query) => query.includes("namespace=card%3AT-2")),
      ).toBe(true);
      expect(
        screen.queryByText("Use scoped memory index"),
      ).not.toBeInTheDocument();
      expect(screen.getByText("Archive stale notes")).toBeInTheDocument();
    });
  });

  it("memory_inbox_filter_options_persist_under_active_filters", async () => {
    server.use(
      http.get("*/v1/task/:taskId/memories", ({ request }) => {
        const url = new URL(request.url);
        const response =
          url.searchParams.get("kind") === "risk"
            ? {
                ...memoriesResponse,
                memories: [memoriesResponse.memories[1]],
              }
            : memoriesResponse;
        return HttpResponse.json(response);
      }),
      http.get("*/v1/task/:taskId/memories/facets", ({ params }) =>
        HttpResponse.json({
          task_id: String(params.taskId),
          namespaces: ["card:T-2", "task"],
          tags: ["agent", "cleanup", "handoff", "index", "planner", "search"],
          kinds: ["decision", "risk"],
          total_count: 2,
          pinned_count: 1,
        }),
      ),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await screen.findByText("Use scoped memory index");
    await user.click(
      screen.getByRole("combobox", { name: "Memory kind filter" }),
    );
    await user.click(await screen.findByRole("option", { name: "risk" }));
    await openTagCloud(user);

    await waitFor(() => {
      expect(
        screen.queryByText("Use scoped memory index"),
      ).not.toBeInTheDocument();
      expect(screen.getByText("Archive stale notes")).toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: "planner" }),
      ).toBeInTheDocument();
    });

    await user.click(
      screen.getByRole("combobox", { name: "Memory namespace filter" }),
    );

    expect(
      await screen.findByRole("option", { name: "task" }),
    ).toBeInTheDocument();
  });

  it("search filters immediately and explicitly requests the debounced server query", async () => {
    mockMemories();
    const searches: (string | null)[] = [];
    server.use(
      http.get("*/v1/task/:taskId/memories", ({ request }) => {
        searches.push(new URL(request.url).searchParams.get("search"));
        return HttpResponse.json(memoriesResponse);
      }),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await screen.findByText("Use scoped memory index");
    await user.type(screen.getByLabelText("Search memories"), "stale");

    await waitFor(() => {
      expect(
        screen.queryByText("Use scoped memory index"),
      ).not.toBeInTheDocument();
      expect(screen.getByText("Archive stale notes")).toBeInTheDocument();
    });
    await waitFor(() => expect(searches).toEqual([null, "stale"]));
  });

  it("clicking all tags reveals the chip cloud", async () => {
    mockMemories();

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await openTagCloud(user);

    expect(screen.getByLabelText("Filter tags")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "cleanup" })).toBeInTheDocument();
  });

  it("tag search input filters visible chips", async () => {
    mockMemories();

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await openTagCloud(user);
    await user.type(screen.getByLabelText("Filter tags"), "clean");

    expect(screen.getByRole("button", { name: "cleanup" })).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "planner" }),
    ).not.toBeInTheDocument();
  });

  it("isolates optimistic pin state across task ids", async () => {
    mockMemories();
    let resolvePin: (response: HttpResponse) => void = () => undefined;
    server.use(
      http.get("*/v1/task/:taskId/memories", ({ params }) =>
        HttpResponse.json({
          ...memoriesResponse,
          task_id: String(params.taskId),
          memories: [
            {
              ...memoriesResponse.memories[0],
              pinned: false,
            },
          ],
        }),
      ),
      http.post("*/v1/task/:taskId/memories/:filename/pin", async () => {
        const response = await new Promise<HttpResponse>((resolve) => {
          resolvePin = resolve;
        });
        return response;
      }),
    );

    const { rerender, user, store } = render(
      <MemoryInboxPanel taskId="task-1" />,
      {
        preloadedState: CONFIG_STATE,
      },
    );

    await user.click(await screen.findByRole("button", { name: "Pin" }));
    expect(
      await screen.findByRole("button", { name: "Unpin" }),
    ).toBeInTheDocument();
    const requests = store.dispatch(
      taskMemoriesApi.util.getRunningMutationsThunk(),
    );
    expect(requests).toHaveLength(1);

    rerender(<MemoryInboxPanel taskId="task-2" />);

    expect(
      await screen.findByRole("button", { name: "Pin" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Unpin" }),
    ).not.toBeInTheDocument();
    await act(async () => {
      resolvePin(
        HttpResponse.json({ error: "old task failed" }, { status: 500 }),
      );
      await Promise.all(requests);
    });
    expect(screen.queryByText(/Could not confirm/)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Pin" })).toBeEnabled();
  });

  it("memory_inbox_pin_disabled_while_in_flight", async () => {
    const pinRequests: unknown[] = [];
    let resolvePin: (response: HttpResponse) => void = () => undefined;
    mockMemories({
      ...memoriesResponse,
      memories: [memoriesResponse.memories[0]],
    });
    server.use(
      http.post(
        "*/v1/task/:taskId/memories/:filename/pin",
        async ({ request }) => {
          pinRequests.push(await request.json());
          return new Promise<HttpResponse>((resolve) => {
            resolvePin = resolve;
          });
        },
      ),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await user.click(await screen.findByRole("button", { name: "Pin" }));

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Unpin" })).toBeDisabled();
      expect(screen.getByText("Updating")).toBeInTheDocument();
      expect(pinRequests).toEqual([{ pinned: true }]);
    });

    await user.click(screen.getByRole("button", { name: "Unpin" }));
    expect(pinRequests).toHaveLength(1);

    resolvePin(
      HttpResponse.json({
        ok: true,
        filename: "decision.md",
        pinned: true,
        changed: true,
      }),
    );

    await waitFor(() => {
      expect(screen.queryByText("Updating")).not.toBeInTheDocument();
    });
  });

  it("retains a confirmed pin until an explicit refresh replaces it", async () => {
    server.use(
      http.get("*/v1/task/:taskId/memories", () =>
        HttpResponse.json({
          ...memoriesResponse,
          memories: [{ ...memoriesResponse.memories[0], pinned: false }],
        }),
      ),
      http.get("*/v1/task/:taskId/memories/facets", ({ params }) =>
        HttpResponse.json({
          task_id: String(params.taskId),
          namespaces: ["task"],
          tags: [],
          kinds: ["decision"],
          total_count: 1,
          pinned_count: 0,
        }),
      ),
      http.post("*/v1/task/:taskId/memories/:filename/pin", () =>
        HttpResponse.json({
          ok: true,
          filename: "decision.md",
          pinned: true,
          changed: true,
        }),
      ),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await screen.findByRole("button", { name: "Pin" });
    await user.click(screen.getByRole("button", { name: "Pin" }));

    await screen.findByText("Server confirmed pinning “decision.md”.");
    expect(screen.getByRole("button", { name: "Unpin" })).toBeEnabled();

    await user.click(screen.getByRole("button", { name: "Refresh memories" }));
    expect(await screen.findByRole("button", { name: "Pin" })).toBeEnabled();
  });

  it("pin_failure_rolls_back_to_previous_value", async () => {
    let pinRequests = 0;
    server.use(
      http.get("*/v1/task/:taskId/memories", () =>
        HttpResponse.json({
          ...memoriesResponse,
          memories: [{ ...memoriesResponse.memories[1] }],
        }),
      ),
      http.get("*/v1/task/:taskId/memories/facets", ({ params }) =>
        HttpResponse.json({
          task_id: String(params.taskId),
          namespaces: ["card:T-2"],
          tags: ["cleanup"],
          kinds: ["risk"],
          total_count: 1,
          pinned_count: 1,
        }),
      ),
      http.post("*/v1/task/:taskId/memories/:filename/pin", () => {
        pinRequests += 1;
        return HttpResponse.json({ error: "server error" }, { status: 500 });
      }),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    expect(
      await screen.findByRole("button", { name: "Unpin" }),
    ).toBeInTheDocument();
    await user.type(screen.getByLabelText("Search memories"), "stale");
    await user.click(
      screen.getByRole("button", { name: /Expand memory Archive stale notes/ }),
    );
    await user.click(screen.getByRole("button", { name: "Unpin" }));

    expect(
      await screen.findByText("Could not confirm unpinning “risk.md”."),
    ).toBeInTheDocument();
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Unpin" })).toBeEnabled();
    });
    expect(screen.getByLabelText("Search memories")).toHaveValue("stale");
    expect(
      screen.getByRole("button", {
        name: /Collapse memory Archive stale notes/,
      }),
    ).toHaveAttribute("aria-expanded", "true");
    expect(pinRequests).toBe(1);
    await user.click(screen.getByRole("button", { name: "Unpin" }));
    await waitFor(() => expect(pinRequests).toBe(2));
  });

  it("removes a confirmed archive until an explicit refresh replaces the results", async () => {
    server.use(
      http.get("*/v1/task/:taskId/memories", () =>
        HttpResponse.json({
          ...memoriesResponse,
          memories: [{ ...memoriesResponse.memories[0], pinned: false }],
        }),
      ),
      http.get("*/v1/task/:taskId/memories/facets", ({ params }) =>
        HttpResponse.json({
          task_id: String(params.taskId),
          namespaces: ["task"],
          tags: [],
          kinds: ["decision"],
          total_count: 1,
          pinned_count: 0,
        }),
      ),
      http.post("*/v1/task/:taskId/memories/:filename/archive", () =>
        HttpResponse.json({
          ok: true,
          filename: "decision.md",
          archived_filename: "archived/decision.md",
        }),
      ),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await screen.findByText("Use scoped memory index");

    await user.click(screen.getAllByRole("button", { name: "Archive" })[0]);
    await user.click(
      await screen.findByRole("button", { name: "Confirm archive" }),
    );

    await screen.findByText("Server confirmed archiving “decision.md”.");
    expect(
      screen.queryByText("Use scoped memory index"),
    ).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Refresh memories" }));
    expect(
      await screen.findByText("Use scoped memory index"),
    ).toBeInTheDocument();
  });

  it("archive_failure_rolls_back", async () => {
    let resolveArchive: (response: HttpResponse) => void = () => undefined;
    let archiveRequests = 0;
    let archived = false;
    mockMemories();
    server.use(
      http.get("*/v1/task/:taskId/memories", () =>
        HttpResponse.json({
          ...memoriesResponse,
          memories: archived
            ? [memoriesResponse.memories[1]]
            : memoriesResponse.memories,
        }),
      ),
      http.post(
        "*/v1/task/:taskId/memories/:filename/archive",
        ({ params }) => {
          archiveRequests += 1;
          if (archiveRequests === 1) {
            return new Promise<HttpResponse>((resolve) => {
              resolveArchive = resolve;
            });
          }
          archived = true;
          return HttpResponse.json({
            ok: true,
            filename: params.filename,
            archived_filename: `archived/${String(params.filename)}`,
          });
        },
      ),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await user.click(
      await screen.findByRole("button", {
        name: /Expand memory Use scoped memory index/,
      }),
    );
    await user.click(
      within(screen.getByTestId("memory-card-decision.md")).getByRole(
        "button",
        {
          name: "Archive",
        },
      ),
    );
    await user.click(
      await screen.findByRole("button", { name: "Confirm archive" }),
    );

    await waitFor(() => expect(archiveRequests).toBe(1));
    expect(
      screen.getByText(
        "Request pending: archiving “decision.md”. Not yet confirmed.",
      ),
    ).toBeInTheDocument();
    const pendingCard = screen.getByTestId("memory-card-decision.md");
    expect(
      within(pendingCard).getByRole("button", { name: "Archive" }),
    ).toBeDisabled();
    expect(
      within(pendingCard).getByRole("button", { name: "Pin" }),
    ).toBeDisabled();
    expect(screen.getByRole("button", { name: "Unpin" })).toBeEnabled();
    expect(screen.getByLabelText("Search memories")).toBeEnabled();
    resolveArchive(
      HttpResponse.json({ error: "server error" }, { status: 500 }),
    );

    expect(
      await screen.findByText("Could not confirm archiving “decision.md”."),
    ).toBeInTheDocument();
    await waitFor(() => {
      expect(
        within(screen.getByTestId("memory-card-decision.md")).getByRole(
          "button",
          {
            name: "Archive",
          },
        ),
      ).toBeEnabled();
    });
    expect(
      screen.getByRole("button", {
        name: /Collapse memory Use scoped memory index/,
      }),
    ).toHaveAttribute("aria-expanded", "true");
    expect(archiveRequests).toBe(1);
    await user.click(
      within(screen.getByTestId("memory-card-decision.md")).getByRole(
        "button",
        {
          name: "Archive",
        },
      ),
    );
    expect(archiveRequests).toBe(1);
    await user.click(
      await screen.findByRole("button", { name: "Confirm archive" }),
    );
    await waitFor(() =>
      expect(
        screen.queryByTestId("memory-card-decision.md"),
      ).not.toBeInTheDocument(),
    );
    expect(screen.getByTestId("memory-card-risk.md")).toBeInTheDocument();
    expect(
      screen.getByText("Server confirmed archiving “decision.md”."),
    ).toBeInTheDocument();
    expect(archiveRequests).toBe(2);
  });

  it("mark all triaged calls triage mutation", async () => {
    const triageRequests: unknown[] = [];
    let resolveTriage: (response: HttpResponse) => void = () => undefined;
    let triaged = false;
    mockMemories();
    server.use(
      http.get("*/v1/task/:taskId/memories", () =>
        HttpResponse.json({ ...memoriesResponse, new_count: triaged ? 0 : 5 }),
      ),
      http.post(
        "*/v1/task/:taskId/memories/triage-done",
        async ({ request }) => {
          triageRequests.push(await request.json());
          if (triageRequests.length === 1) {
            return new Promise<HttpResponse>((resolve) => {
              resolveTriage = resolve;
            });
          }
          triaged = true;
          return HttpResponse.json({
            ok: true,
            cursor: "2026-05-22T03:00:00.000Z",
          });
        },
      ),
    );

    const { user } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });

    await screen.findByText("Use scoped memory index");
    await user.type(screen.getByLabelText("Search memories"), "stale");
    await waitFor(() =>
      expect(
        screen.queryByText("Use scoped memory index"),
      ).not.toBeInTheDocument(),
    );
    expect(
      screen.getByText(/including memories hidden by filters/),
    ).toBeInTheDocument();
    await user.click(
      await screen.findByRole("button", { name: "Mark all triaged" }),
    );

    await waitFor(() => {
      expect(triageRequests).toHaveLength(1);
      const request = triageRequests[0] as { cursor?: unknown };
      expect(typeof request.cursor).toBe("string");
    });
    expect(
      screen.getByRole("button", { name: "Mark all triaged" }),
    ).toBeDisabled();
    expect(
      screen.getByText(
        "Marking memories triaged for the entire task… Not yet confirmed.",
      ),
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Search memories")).toBeEnabled();
    await user.click(screen.getByRole("button", { name: "Mark all triaged" }));
    expect(triageRequests).toHaveLength(1);
    resolveTriage(HttpResponse.json({ ok: false }));
    expect(
      await screen.findByText("Could not confirm task-wide triage."),
    ).toBeInTheDocument();
    expect(screen.getByText(/5 new since/)).toBeInTheDocument();
    expect(screen.getByLabelText("Search memories")).toHaveValue("stale");
    expect(triageRequests).toHaveLength(1);
    await user.click(screen.getByRole("button", { name: "Mark all triaged" }));
    expect(
      await screen.findByText(
        "Server confirmed task-wide triage. Filters did not limit its scope.",
      ),
    ).toBeInTheDocument();
    expect(triageRequests).toHaveLength(2);
    await screen.findByText(/0 new since/);
  });

  it("marks changed memories stale without fetching on bus traffic, focus, or reconnect", async () => {
    const memoryTopic = {
      topic: "task.memories" as const,
      resource_id: "task-1",
    };
    const otherTopic = { ...memoryTopic, resource_id: "task-2" };
    const bus = coreBusFixture([
      { ...memoryTopic, payload: { revision: 1 } },
      { ...otherTopic, payload: { revision: 3 } },
    ]);
    const reads: string[] = [];
    mockMemories();
    server.use(
      ...bus.handlers,
      http.get("*/v1/task/:taskId/memories", () => {
        reads.push("list");
        return HttpResponse.json(memoriesResponse);
      }),
      http.get("*/v1/task/:taskId/memories/facets", ({ params }) => {
        reads.push("facets");
        return HttpResponse.json({
          task_id: params.taskId,
          namespaces: ["task"],
          tags: ["planner"],
          kinds: ["decision"],
          total_count: 1,
          pinned_count: 0,
        });
      }),
    );

    const { user, store, unmount } = render(
      <MemoryInboxPanel taskId="task-1" />,
      {
        preloadedState: {
          config: { ...CONFIG_STATE.config, engineServed: true },
        },
      },
    );
    const stopListeners = setupListeners(store.dispatch);
    try {
      act(() => {
        store.dispatch(startEventBus());
      });
      await screen.findByText("Use scoped memory index");
      const refresh = await screen.findByRole("button", {
        name: "Refresh memories",
      });
      await waitFor(() => expect(refresh).toBeEnabled());
      await waitFor(() => {
        expect(
          Object.values(store.getState().eventBus.byKey).some(
            (projection) =>
              projection?.frame?.topic === "task.memories" &&
              projection.frame.seq === "0",
          ),
        ).toBe(true);
      });
      expect([...reads].sort()).toEqual(["facets", "list"]);
      expect(screen.queryByText(/may be out of date/)).not.toBeInTheDocument();
      expect(
        bus.controls.some(
          ({ replace }) =>
            replace?.some(
              ({ topic, scope }) =>
                topic === "task.memories" &&
                scope.kind === "project" &&
                scope.resource_id === "task-1",
            ),
        ),
      ).toBe(true);

      act(() => {
        bus.push({ ...otherTopic, payload: { revision: 4 } });
        bus.push({ ...memoryTopic, payload: { revision: 1 } });
      });
      await waitFor(() => {
        expect(
          Object.values(store.getState().eventBus.byKey).some(
            (projection) =>
              projection?.frame?.topic === "task.memories" &&
              projection.frame.seq === "1",
          ),
        ).toBe(true);
      });
      expect(screen.queryByText(/may be out of date/)).not.toBeInTheDocument();

      act(() => {
        bus.push({ ...memoryTopic, payload: { revision: 2 } });
      });
      await screen.findByText(/may be out of date/);
      expect(screen.getByText("Use scoped memory index")).toBeInTheDocument();
      act(() => {
        window.dispatchEvent(new Event("blur"));
        window.dispatchEvent(new Event("focus"));
        window.dispatchEvent(new Event("offline"));
        window.dispatchEvent(new Event("online"));
        bus.close();
      });
      await waitFor(() => expect(bus.requests.length).toBeGreaterThan(1), {
        timeout: 4000,
      });
      expect([...reads].sort()).toEqual(["facets", "list"]);

      await user.click(refresh);
      await waitFor(() =>
        expect(
          screen.queryByText(/may be out of date/),
        ).not.toBeInTheDocument(),
      );
      expect([...reads].sort()).toEqual(["facets", "facets", "list", "list"]);

      const key = bus.controls
        .flatMap(({ replace }) => replace ?? [])
        .find(
          ({ topic, scope }) =>
            topic === "task.memories" &&
            scope.kind === "project" &&
            scope.resource_id === "task-1",
        );
      expect(key).toBeDefined();
      act(() => {
        bus.send({
          v: 1,
          topic: "_bus",
          type: "topic_error",
          payload: {
            topic: key?.topic,
            scope: key?.scope,
            code: "unauthorized",
          },
        });
      });
      await screen.findByText("Task memories are no longer available");
      expect(
        screen.queryByText("Use scoped memory index"),
      ).not.toBeInTheDocument();
      expect(reads).toHaveLength(4);

      unmount();
      await waitFor(() => expect(bus.controls.at(-1)?.replace).toEqual([]));
      act(() => {
        bus.push({ ...memoryTopic, payload: { revision: 3 } });
      });
      expect(reads).toHaveLength(4);
    } finally {
      stopListeners();
      act(() => {
        store.dispatch(stopEventBus());
      });
      bus.close();
    }
  });

  it("fences memory feedback when the engine endpoint changes", async () => {
    let resolvePin: (response: HttpResponse) => void = () => undefined;
    mockMemories({
      ...memoriesResponse,
      memories: [memoriesResponse.memories[0]],
    });
    server.use(
      http.post("*/v1/task/:taskId/memories/:filename/pin", async () => {
        const response = await new Promise<HttpResponse>((resolve) => {
          resolvePin = resolve;
        });
        return response;
      }),
    );
    const { user, store } = render(<MemoryInboxPanel taskId="task-1" />, {
      preloadedState: CONFIG_STATE,
    });
    await user.click(await screen.findByRole("button", { name: "Pin" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Unpin" })).toBeDisabled(),
    );
    const requests = store.dispatch(
      taskMemoriesApi.util.getRunningMutationsThunk(),
    );
    expect(requests).toHaveLength(1);
    act(() => {
      store.dispatch(updateConfig({ lspUrl: "http://new-engine.local:8001" }));
    });
    expect(screen.queryByText(/Request pending:/)).not.toBeInTheDocument();
    await act(async () => {
      resolvePin(
        HttpResponse.json({ error: "old endpoint failed" }, { status: 500 }),
      );
      await Promise.all(requests);
    });
    expect(screen.queryByText(/Could not confirm/)).not.toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Mark all triaged" }),
    ).toBeEnabled();
  });
});
