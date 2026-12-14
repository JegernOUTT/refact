import {
  startEventBus,
  stopEventBus,
} from "../../../../services/refact/eventBus/store";
import { coreBusFixture } from "../../../../__tests__/coreBusFixture";
import { upsertChatStub } from "../../../History/historySlice";
import { updateConfig } from "../../../Config/configSlice";
import {
  defaultOrganizationProjection,
  emptyAssignment,
  organizationFixture,
} from "../../organizationTestHandlers";
import { encodeVariant } from "../../../../services/refact/eventBus/variant";
import { act } from "react-dom/test-utils";
import type { Window as HappyWindow } from "happy-dom";
import {
  ORGANIZATION_ASSIGNMENTS_VARIANT,
  type Assignment,
  type OrganizationOperation,
} from "../../../../services/refact/organization";
import {
  OrganizationContext,
  useOrganizationData,
} from "../../hooks/useOrganization";
import { PropertySymbol } from "happy-dom";
import { http, HttpResponse } from "msw";
import { beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import { server } from "../../../../utils/mockServer";
import {
  render as renderWithoutOrganization,
  screen,
  fireEvent,
  waitFor,
  within,
} from "../../../../utils/test-utils";
import { StreamSection } from "./StreamSection";
import { StreamRow } from "./StreamRow";
import { RowPeek } from "./RowPeek";
import { Dashboard } from "../../Dashboard";
import { setBackendStatus } from "../../../Connection/connectionSlice";
import { sidebarSectionSnapshotReceived } from "../../../Sidebar/sidebarSlice";
import {
  createWorkspace,
  selectActiveWorkspaceId,
  switchWorkspace,
} from "../../../Workspace/namedWorkspaces";
import { selectFocusedWorkspaceSurfaceKey } from "../../../Workspace/workspaceSlice";
import { ThreadRail } from "./ThreadRail";
import type { StreamItem } from "../../streamSelectors";
import type { ChatHistoryItem } from "../../../History/historySlice";

const NOW = Date.now();

function makeChat(
  partial: Partial<ChatHistoryItem> & { id: string },
): ChatHistoryItem {
  return {
    title: `chat ${partial.id}`,
    model: "gpt-5",
    mode: "AGENT",
    tool_use: "agent",
    read: true,
    createdAt: new Date(NOW).toISOString(),
    updatedAt: new Date(NOW).toISOString(),
    messages: [],
    new_chat_suggested: { wasSuggested: false },
    ...partial,
  } as ChatHistoryItem;
}

function preloadedStateWith(chats: ChatHistoryItem[]) {
  const byId: Record<string, ChatHistoryItem> = {};
  for (const chat of chats) byId[chat.id] = chat;
  return {
    history: {
      chats: byId,
      isLoading: false,
      loadError: null,
      pagination: {
        cursor: null,
        hasMore: false,
        totalCount: chats.length,
        generation: 1,
      },
    },
  };
}

function trajectoryMeta(id: string, title: string) {
  return {
    id,
    title,
    created_at: new Date(NOW).toISOString(),
    updated_at: new Date(NOW - 60_000).toISOString(),
    model: "gpt-5",
    mode: "agent",
    message_count: 1,
    total_lines_added: 0,
    total_lines_removed: 0,
    tasks_total: 0,
    tasks_done: 0,
    tasks_failed: 0,
  };
}

function OrganizationTestProvider({ children }: { children: React.ReactNode }) {
  const organization = useOrganizationData();
  return (
    <OrganizationContext.Provider value={organization}>
      {children}
    </OrganizationContext.Provider>
  );
}

function render(
  ui: Parameters<typeof renderWithoutOrganization>[0],
  options?: Parameters<typeof renderWithoutOrganization>[1],
) {
  return renderWithoutOrganization(
    <OrganizationTestProvider>{ui}</OrganizationTestProvider>,
    options,
  );
}

function renderOrganizationOnBus(
  ui: Parameters<typeof render>[0],
  options: NonNullable<Parameters<typeof render>[1]>,
) {
  const view = render(ui, {
    ...options,
    preloadedState: {
      ...options.preloadedState,
      config: {
        host: "web",
        engineServed: true,
        lspPort: 8001,
        themeProps: {},
      },
    },
  });
  view.store.dispatch(startEventBus());
  onTestFinished(() => {
    view.store.dispatch(stopEventBus());
  });
  return view;
}

const labeledTaxonomy = (kind: "topics" | "tags") => ({
  revision: 1,
  items:
    kind === "topics"
      ? [{ id: "topic", name: "Interface", archived: false }]
      : [{ id: "tag", name: "Review", archived: false }],
  next_cursor: null,
});

const ALL_FILTER = { kind: "all" as const, query: "" };

function withOlderHistory(chats: ChatHistoryItem[]) {
  const state = preloadedStateWith(chats);
  return {
    history: {
      ...state.history,
      pagination: {
        ...state.history.pagination,
        cursor: "older-page",
        hasMore: true,
      },
    },
  };
}

function historyPage(
  variant: string,
  trajectories: ReturnType<typeof trajectoryMeta>[],
  next_cursor: string | null = null,
) {
  return {
    topic: "history.list" as const,
    variant,
    payload: {
      trajectories,
      pagination: {
        next_cursor,
        has_more: next_cursor !== null,
        total_count: 3,
      },
    },
  };
}

function requestedHistoryPages(bus: ReturnType<typeof coreBusFixture>) {
  return bus.controls.flatMap((control) =>
    (control.replace ?? []).flatMap(({ topic, scope }) =>
      topic === "history.list" && scope.kind === "project" && scope.variant
        ? [scope.variant]
        : [],
    ),
  );
}

function streamRange(endIndex: number) {
  const calls = (globalThis as Record<string, unknown>).__VIRTUOSO_CALLS__ as {
    rangeChanged?: (range: { startIndex: number; endIndex: number }) => void;
  }[];
  const rangeChanged = calls.at(-1)?.rangeChanged;
  if (!rangeChanged)
    throw new Error("Expected a dashboard stream range callback");
  act(() => rangeChanged({ startIndex: 0, endIndex }));
}

describe("StreamSection", () => {
  it.each([true, false])(
    "routes history chat into the selected workspace (explicit: %s)",
    async (explicit) => {
      const { store, user } = renderWithoutOrganization(<Dashboard />, {
        preloadedState: preloadedStateWith([makeChat({ id: "history-chat" })]),
      });
      const workspace = createWorkspace({ name: "Review" });
      act(() => {
        store.dispatch(setBackendStatus({ status: "online" }));
        store.dispatch(
          sidebarSectionSnapshotReceived({ section: "chats", status: "ready" }),
        );
        store.dispatch(
          sidebarSectionSnapshotReceived({ section: "tasks", status: "ready" }),
        );
        store.dispatch(workspace);
        if (explicit) store.dispatch(switchWorkspace("default"));
      });
      if (explicit) {
        await user.click(screen.getByTestId("stream-expand-history-chat"));
        await user.click(
          screen.getByRole("button", { name: /Open in workspace/ }),
        );
        await user.click(screen.getByRole("menuitem", { name: "Review" }));
      } else {
        await user.click(screen.getByTestId("stream-row-history-chat"));
      }
      expect(selectActiveWorkspaceId(store.getState())).toBe(
        explicit ? workspace.payload.id : "default",
      );
      expect(selectFocusedWorkspaceSurfaceKey(store.getState())).toBe(
        "chat:history-chat",
      );
      expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
    },
  );

  it.each(["recent", "oldest", "title"])(
    "preserves ordered nonempty groups when sorting %s",
    (sort) => {
      const today = new Date();
      today.setHours(12, 0, 0, 0);
      const yesterday = new Date(today);
      yesterday.setDate(today.getDate() - 1);
      const earlier = new Date(today);
      earlier.setDate(today.getDate() - 3);
      const { rerender } = render(
        <StreamSection
          filter={{ ...ALL_FILTER, sort }}
          onOpenChat={vi.fn()}
          onOpenTask={vi.fn()}
        />,
        {
          preloadedState: preloadedStateWith([
            makeChat({
              id: "live",
              title: "Z live",
              session_state: "generating",
              updatedAt: earlier.toISOString(),
            }),
            makeChat({
              id: "today",
              title: "B today",
              updatedAt: today.toISOString(),
            }),
            makeChat({
              id: "today2",
              title: "A today",
              updatedAt: new Date(today.getTime() - 1000).toISOString(),
            }),
            makeChat({
              id: "yesterday",
              title: "Yesterday item",
              updatedAt: yesterday.toISOString(),
            }),
            makeChat({
              id: "earlier",
              title: "Earlier item",
              updatedAt: earlier.toISOString(),
            }),
          ]),
        },
      );
      const section = screen.getByTestId("stream-section");
      const content = section.textContent ?? "";
      const labels = ["Active now", "Today", "Yesterday", "Earlier"];
      for (let index = 1; index < labels.length; index++)
        expect(content.indexOf(labels[index])).toBeGreaterThan(
          content.indexOf(labels[index - 1]),
        );
      const rows = within(section)
        .getAllByTestId(/^stream-row-/)
        .map((row) => row.getAttribute("data-testid"));
      expect(rows).toEqual([
        "stream-row-live",
        ...(sort === "recent"
          ? ["stream-row-today", "stream-row-today2"]
          : ["stream-row-today2", "stream-row-today"]),
        "stream-row-yesterday",
        "stream-row-earlier",
      ]);
      rerender(
        <StreamSection
          filter={{ ...ALL_FILTER, sort, status: "streaming" }}
          onOpenChat={vi.fn()}
          onOpenTask={vi.fn()}
        />,
      );
      expect(screen.getByText("Active now")).toBeInTheDocument();
      for (const label of labels.slice(1))
        expect(screen.queryByText(label)).not.toBeInTheDocument();
      rerender(
        <StreamSection
          filter={{ ...ALL_FILTER, query: "nonexistent" }}
          onOpenChat={vi.fn()}
          onOpenTask={vi.fn()}
        />,
      );
      expect(screen.queryByText("Active now")).not.toBeInTheDocument();
    },
  );

  it("silently enriches metadata after failure and deferred success without remounting", async () => {
    const bus = organizationFixture((kind) =>
      kind === "items"
        ? {
            revision: 1,
            truncated: false,
            assignments: [
              {
                item: { kind: "chat", id: "root" },
                topic_id: "topic",
                tag_ids: ["missing"],
                topic_locked: false,
                tags_locked: false,
              },
            ],
          }
        : undefined,
    );
    renderOrganizationOnBus(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({
            id: "root",
            title: "Root",
            total_lines_added: 5,
            total_lines_removed: 2,
          }),
          makeChat({
            id: "child",
            parent_id: "root",
            total_lines_added: 7,
            total_lines_removed: 3,
          }),
        ]),
      },
    );
    const row = screen.getByTestId("stream-row-root");
    expect(within(row).getByText("+12")).toBeInTheDocument();
    expect(within(row).getByText("−5")).toBeInTheDocument();
    expect(within(row).queryByText("AGENT")).not.toBeInTheDocument();
    const variant = encodeVariant("org-taxonomy", { kind: "topics" });
    await waitFor(() =>
      expect(
        bus.controls.flatMap((control) => control.replace ?? []),
      ).toContainEqual(
        expect.objectContaining({
          scope: expect.objectContaining({ variant }) as unknown,
        }),
      ),
    );
    await act(async () => {
      bus.push({
        topic: "workspace.organization",
        variant,
        type: "unavailable",
        payload: { code: "unavailable" },
      });
      await Promise.resolve();
    });
    expect(
      screen.queryByText(/Organization unavailable|Unknown/),
    ).not.toBeInTheDocument();
    expect(screen.getByTestId("stream-row-root")).toBe(row);
    await act(async () => {
      bus.push({
        topic: "workspace.organization",
        variant,
        payload: {
          revision: 1,
          items: [{ id: "topic", name: "Interface", archived: false }],
          next_cursor: null,
        },
      });
      await Promise.resolve();
    });
    await waitFor(() =>
      expect(within(row).getByText("Interface")).toBeInTheDocument(),
    );
    expect(within(row).getByText("+12")).toBeInTheDocument();
    expect(within(row).getByText("−5")).toBeInTheDocument();
    expect(screen.queryByText("missing")).not.toBeInTheDocument();
    expect(
      screen.queryByText(/Organization unavailable|Unknown/),
    ).not.toBeInTheDocument();
  });

  it("shows only the authors of each chat and bounds the visible avatar stack", () => {
    const alice = { id: "a", name: "Alice" };
    const authors = [
      alice,
      { id: "b", name: "Bob" },
      alice,
      { id: "c", name: "Casey" },
      { id: "d", name: "Dana" },
    ];
    render(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "original", authors: [alice] }),
          makeChat({
            id: "root",
            title: "Root",
            parent_id: "original",
            link_type: "branch",
            authors,
          }),
          makeChat({ id: "legacy" }),
        ]),
      },
    );
    const root = within(screen.getByTestId("stream-row-root"));
    const stack = root.getByRole("img", {
      name: "Authors: Alice, Bob, Casey, Dana",
    });
    expect(stack.querySelectorAll("svg")).toHaveLength(3);
    expect(stack).toHaveTextContent("+1");
    expect(
      within(screen.getByTestId("stream-row-legacy")).queryByLabelText(
        /^Authors:/,
      ),
    ).toBeNull();
    fireEvent.click(
      root.getByRole("button", { name: "Toggle thread family for Root" }),
    );
    expect(
      within(screen.getByTestId("stream-rail-row-original")).getByRole("img", {
        name: "Authors: Alice",
      }),
    ).toBeInTheDocument();
  });

  it("shows a chat's alias beside its title and not a task's", () => {
    const chat = { ...makeStreamItem("chat"), alias: "fern-27" };
    const { unmount } = render(
      <StreamRow
        item={chat}
        index={0}
        isPeekOpen={false}
        isFamilyOpen={false}
        onOpen={vi.fn()}
        onTogglePeek={vi.fn()}
        onToggleFamily={vi.fn()}
      />,
    );
    const alias = within(screen.getByTestId("stream-row-content-id")).getByText(
      "fern-27",
    );
    expect(alias).toHaveAttribute(
      "title",
      expect.stringContaining("alias") as string,
    );
    unmount();
    render(
      <StreamRow
        item={{ ...makeStreamItem("task"), alias: "fern-27" }}
        index={0}
        isPeekOpen={false}
        isFamilyOpen={false}
        onOpen={vi.fn()}
        onTogglePeek={vi.fn()}
        onToggleFamily={vi.fn()}
      />,
    );
    expect(screen.queryByText("fern-27")).not.toBeInTheDocument();
  });

  it("preserves collapsed task progress and detailed agents and branch", () => {
    const item = {
      ...makeStreamItem("task"),
      cardsDone: 3,
      cardsTotal: 8,
      cardsFailed: 2,
      agentsActive: 4,
      branch: "feature/home",
    };
    render(
      <>
        <StreamRow
          item={item}
          index={0}
          isPeekOpen
          isFamilyOpen={false}
          onOpen={vi.fn()}
          onTogglePeek={vi.fn()}
          onToggleFamily={vi.fn()}
        />
        <RowPeek
          item={item}
          onOpen={vi.fn()}
          onDelete={vi.fn()}
          onOpenInWorkspace={vi.fn()}
        />
      </>,
    );
    const row = screen.getByTestId("stream-row-content-id");
    expect(within(row).getByText("3/8")).toBeInTheDocument();
    expect(within(row).getByText("2 failed")).toBeInTheDocument();
    const peek = screen.getByTestId("stream-peek-content-id");
    expect(within(peek).getByText("Status")).toBeInTheDocument();
    expect(within(peek).getByText("Idle")).toBeInTheDocument();
    expect(within(peek).getByText("4")).toBeInTheDocument();
    expect(within(peek).getByText("feature/home")).toBeInTheDocument();
  });

  it("keeps the manual create editor enabled with an empty taxonomy", async () => {
    organizationFixture((kind) =>
      kind === "items"
        ? {
            revision: 1,
            truncated: false,
            assignments: [emptyAssignment({ kind: "chat", id: "a" })],
          }
        : defaultOrganizationProjection(kind),
    );
    const { user } = renderOrganizationOnBus(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "a", title: "Editable empty" }),
        ]),
      },
    );
    fireEvent.click(screen.getByTestId("stream-expand-a"));
    await user.click(screen.getByRole("button", { name: "Topic & tags" }));
    await waitFor(() =>
      expect(
        screen.getByRole("combobox", { name: "Item topic" }),
      ).toBeEnabled(),
    );
    await user.type(
      screen.getByRole("textbox", { name: "New topic or tag name" }),
      "My topic",
    );
    expect(
      screen.getByRole("button", { name: "Create and assign" }),
    ).toBeEnabled();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("preserves genuine history paging errors and retry", async () => {
    const bus = coreBusFixture([
      {
        topic: "history.list",
        variant: "older-page",
        type: "unavailable",
        payload: { code: "unavailable" },
      },
    ]);
    server.use(...bus.handlers);
    const state = preloadedStateWith([makeChat({ id: "a", title: "Current" })]);
    const { store } = render(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: {
          ...state,
          config: {
            host: "web",
            engineServed: true,
            lspPort: 8001,
            themeProps: {},
          },
          history: {
            ...state.history,
            pagination: {
              ...state.history.pagination,
              hasMore: true,
              cursor: "older-page",
            },
          },
        },
      },
    );
    store.dispatch(startEventBus());
    onTestFinished(() => {
      store.dispatch(stopEventBus());
      bus.close();
    });
    streamRange(1);
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "Retry loading older chats" }),
      ).toBeInTheDocument(),
    );
    expect(screen.getByText("Current")).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "Retry loading older chats" }),
    );
    await waitFor(() =>
      expect(bus.controls.at(-1)?.reset?.[0].scope).toMatchObject({
        variant: "older-page",
      }),
    );
    bus.push({
      topic: "history.list",
      variant: "older-page",
      payload: {
        trajectories: [trajectoryMeta("older", "Recovered older chat")],
        pagination: { next_cursor: null, has_more: false, total_count: 2 },
      },
    });
    await waitFor(() =>
      expect(screen.getByText("Recovered older chat")).toBeInTheDocument(),
    );
  });

  it("keeps newly loaded uncovered rows visible after an assignment refresh fails", async () => {
    const bus = organizationFixture((kind) => {
      if (kind === "topics") return labeledTaxonomy("topics");
      if (kind === "items")
        return {
          revision: 1,
          truncated: true,
          assignments: [
            {
              ...emptyAssignment({ kind: "chat", id: "a" }),
              topic_id: "topic",
            },
          ],
        };
      return defaultOrganizationProjection(kind);
    });
    const { store } = renderOrganizationOnBus(
      <StreamSection
        filter={{ ...ALL_FILTER, topicId: "topic" }}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "a", title: "Existing" }),
        ]),
      },
    );
    await waitFor(() =>
      expect(screen.getByText("Interface")).toBeInTheDocument(),
    );
    act(() => {
      store.dispatch(upsertChatStub({ id: "new", title: "New uncovered" }));
    });
    expect(screen.getByRole("status")).toHaveTextContent(
      "Some organization assignments are not shown",
    );
    await act(async () => {
      bus.push({
        topic: "workspace.organization",
        variant: ORGANIZATION_ASSIGNMENTS_VARIANT,
        type: "unavailable",
        payload: { code: "unavailable" },
      });
      await Promise.resolve();
    });
    expect(screen.getByText("New uncovered")).toBeInTheDocument();
    expect(screen.getByText("Existing")).toBeInTheDocument();
  });

  it("does not leak retained labels into another project while its metadata loads", async () => {
    let nextProject = false;
    const bus = organizationFixture((kind) => {
      if (nextProject) return undefined;
      if (kind === "topics")
        return {
          revision: 1,
          items: [{ id: "topic", name: "Old project label", archived: false }],
          next_cursor: null,
        };
      if (kind === "items")
        return {
          revision: 1,
          truncated: false,
          assignments: [
            {
              item: { kind: "chat", id: "a" },
              topic_id: "topic",
              tag_ids: [],
              topic_locked: false,
              tags_locked: false,
            },
          ],
        };
      return defaultOrganizationProjection(kind);
    });
    const { store } = renderOrganizationOnBus(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "a", title: "Same item" }),
        ]),
      },
    );
    await waitFor(() =>
      expect(screen.getByText("Old project label")).toBeInTheDocument(),
    );
    nextProject = true;
    act(() => {
      store.dispatch(
        updateConfig({ engineServed: false, lspUrl: "http://127.0.0.1:19027" }),
      );
    });
    expect(screen.queryByText("Old project label")).not.toBeInTheDocument();
    expect(screen.getByText("Same item")).toBeInTheDocument();
    await waitFor(() => expect(bus.requests).toHaveLength(2));
    expect(screen.queryByText("Old project label")).not.toBeInTheDocument();
  });

  it("persists manual tag locks independently and exposes Buddy resumption", async () => {
    let assignment: Assignment = {
      item: { kind: "chat", id: "a" },
      topic_id: null,
      tag_ids: [],
      topic_locked: false,
      tags_locked: false,
    };
    let revision = 1;
    const operations: OrganizationOperation[] = [];
    const bus = organizationFixture((kind) =>
      kind === "items"
        ? { revision, truncated: false, assignments: [assignment] }
        : {
            revision,
            items:
              kind === "tags"
                ? [{ id: "tag", name: "Review", archived: false }]
                : [],
            next_cursor: null,
          },
    );
    server.use(
      http.post("*/v1/organization/apply", async ({ request }) => {
        const body = (await request.json()) as {
          operations: OrganizationOperation[];
          expected_revision: number;
        };
        expect(body.expected_revision).toBe(revision);
        operations.push(...body.operations);
        const operation = body.operations[0];
        if (operation.op === "assign_item") assignment = operation;
        revision++;
        bus.push({
          topic: "workspace.organization",
          variant: ORGANIZATION_ASSIGNMENTS_VARIANT,
          payload: { revision, truncated: false, assignments: [assignment] },
        });
        return HttpResponse.json({ revision, results: [{ op_index: 0 }] });
      }),
    );
    const { user } = renderOrganizationOnBus(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "a", title: "Editable" }),
        ]),
      },
    );
    fireEvent.click(screen.getByTestId("stream-expand-a"));
    await user.click(screen.getByRole("button", { name: "Topic & tags" }));
    await waitFor(() =>
      expect(screen.getByRole("checkbox", { name: "Review" })).toBeEnabled(),
    );
    await user.click(screen.getByRole("checkbox", { name: "Review" }));
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "Let Buddy manage tags" }),
      ).toBeEnabled(),
    );
    expect(operations[0]).toMatchObject({
      op: "assign_item",
      item: { kind: "chat", id: "a" },
      tag_ids: ["tag"],
      tags_locked: true,
      topic_locked: false,
    });
    await user.click(
      screen.getByRole("button", { name: "Let Buddy manage tags" }),
    );
    await waitFor(() => expect(operations).toHaveLength(2));
    expect(operations[1]).toMatchObject({
      tags_locked: false,
      tag_ids: ["tag"],
      topic_locked: false,
    });
  });
  it("applies Topics and Tags to older chats without scrolling", async () => {
    const bus = organizationFixture((kind) =>
      kind === "items"
        ? {
            revision: 1,
            truncated: false,
            assignments: [
              {
                ...emptyAssignment({ kind: "chat", id: "a" }),
                topic_id: "topic",
                tag_ids: ["tag"],
              },
              emptyAssignment({ kind: "chat", id: "b" }),
              {
                ...emptyAssignment({ kind: "chat", id: "older" }),
                topic_id: "topic",
                tag_ids: ["tag"],
              },
            ],
          }
        : labeledTaxonomy(kind),
    );
    const state = withOlderHistory([
      makeChat({ id: "a", title: "Classified" }),
      makeChat({ id: "b", title: "Unclassified" }),
    ]);
    const { rerender } = renderOrganizationOnBus(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      { preloadedState: state },
    );
    await waitFor(() =>
      expect(screen.getByText("Interface")).toBeInTheDocument(),
    );
    expect(screen.getByText("Unclassified")).toBeInTheDocument();
    rerender(
      <StreamSection
        filter={{ ...ALL_FILTER, topicId: "topic", tagIds: ["tag"] }}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
    );
    expect(screen.getByText("Classified")).toBeInTheDocument();
    expect(screen.queryByText("Unclassified")).not.toBeInTheDocument();
    await waitFor(() =>
      expect(requestedHistoryPages(bus)).toEqual(["older-page"]),
    );
    bus.push(
      historyPage("older-page", [
        trajectoryMeta("older", "Older classified chat"),
      ]),
    );
    expect(
      await screen.findByText("Older classified chat"),
    ).toBeInTheDocument();
    rerender(
      <StreamSection
        filter={{ ...ALL_FILTER, topicId: "unclassified" }}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
    );
    expect(screen.getByText("Unclassified")).toBeInTheDocument();
    expect(screen.queryByText("Classified")).not.toBeInTheDocument();
    expect(screen.queryByText("Older classified chat")).not.toBeInTheDocument();
  });
  it("keeps a valid root filterable and editable beside a forbidden orphan", async () => {
    organizationFixture((kind) =>
      kind === "items"
        ? {
            revision: 1,
            truncated: false,
            assignments: [
              {
                ...emptyAssignment({ kind: "chat", id: "root" }),
                topic_id: "topic",
                tag_ids: ["tag"],
              },
            ],
          }
        : labeledTaxonomy(kind),
    );
    const { rerender, user } = renderOrganizationOnBus(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "root", title: "Valid root" }),
          makeChat({ id: "orphan", title: "Legacy orphan" }),
        ]),
      },
    );
    await waitFor(() =>
      expect(screen.getByText("Interface")).toBeInTheDocument(),
    );
    expect(screen.getByText("Review")).toBeInTheDocument();
    expect(screen.getByText("Legacy orphan")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Retry organization" }),
    ).not.toBeInTheDocument();
    fireEvent.click(screen.getByTestId("stream-expand-root"));
    await user.click(screen.getByRole("button", { name: "Topic & tags" }));
    expect(screen.getByRole("combobox", { name: "Item topic" })).toBeEnabled();
    await user.keyboard("{Escape}");
    fireEvent.click(screen.getByTestId("stream-expand-orphan"));
    await user.click(screen.getByRole("button", { name: "Topic & tags" }));
    expect(screen.getByRole("combobox", { name: "Item topic" })).toBeDisabled();
    expect(
      screen.getByRole("combobox", { name: "Item topic" }),
    ).toHaveTextContent("Select topic");
    expect(
      screen.getByRole("button", { name: "Create and assign" }),
    ).toBeDisabled();
    await user.keyboard("{Escape}");
    rerender(
      <StreamSection
        filter={{ ...ALL_FILTER, topicId: "topic", tagIds: ["tag"] }}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
    );
    expect(screen.getByText("Valid root")).toBeInTheDocument();
    expect(screen.getByText("Legacy orphan")).toBeInTheDocument();
    rerender(
      <StreamSection
        filter={{ ...ALL_FILTER, topicId: "unclassified" }}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
    );
    expect(screen.getByText("Legacy orphan")).toBeInTheDocument();
    expect(screen.queryByText("Valid root")).not.toBeInTheDocument();
  });
  it("keeps history visible on organization failure even with topic filters", async () => {
    organizationFixture(() => undefined);
    renderOrganizationOnBus(
      <StreamSection
        filter={{ ...ALL_FILTER, topicId: "missing" }}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "a", title: "Still available" }),
        ]),
      },
    );
    await waitFor(() =>
      expect(screen.getByText("Still available")).toBeInTheDocument(),
    );
    expect(
      screen.queryByRole("button", { name: "Retry organization" }),
    ).not.toBeInTheDocument();
  });
  it("shows truthful coarse chat activity separately from family aggregate status", () => {
    render(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "root", title: "Root", session_state: "completed" }),
          makeChat({
            id: "child",
            title: "Child",
            parent_id: "root",
            session_state: "executing_tools",
          }),
        ]),
      },
    );
    expect(
      within(screen.getByTestId("stream-row-root")).getByLabelText("Completed"),
    ).toBeInTheDocument();
    fireEvent.click(
      screen.getByRole("button", { name: "Toggle thread family for Root" }),
    );
    expect(
      within(screen.getByTestId("stream-rail-row-child")).getByLabelText(
        "Running tools",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByText("Waiting for subagents")).not.toBeInTheDocument();
  });

  it("toggles the thread rail from the family pill", () => {
    render(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "root", title: "Root chat" }),
          makeChat({
            id: "child",
            title: "Child chat",
            parent_id: "root",
            link_type: "subchat",
          }),
        ]),
      },
    );

    expect(screen.queryByTestId("stream-rail-row-child")).toBeNull();
    fireEvent.click(
      screen.getByRole("button", {
        name: "Toggle thread family for Root chat",
      }),
    );
    expect(screen.getByTestId("stream-rail-row-child")).toBeInTheDocument();
    expect(screen.getByText("Child chat")).toBeInTheDocument();
  });

  it("opens the metadata peek from a row click", () => {
    render(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({
            id: "a",
            title: "Peekable",
            model: "gpt-5",
            total_tokens: 1000,
            total_cache_read_tokens: 500,
          }),
        ]),
      },
    );

    expect(screen.queryByTestId("stream-peek-a")).toBeNull();
    fireEvent.click(screen.getByTestId("stream-expand-a"));
    const peek = screen.getByTestId("stream-peek-a");
    expect(peek).toBeInTheDocument();
    expect(screen.getByText("Model")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Open" })).toBeInTheDocument();
  });

  it("gates row deletion behind the DeletePopover confirm", () => {
    render(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: preloadedStateWith([
          makeChat({ id: "a", title: "Deletable" }),
        ]),
      },
    );

    fireEvent.click(screen.getByTestId("stream-expand-a"));
    fireEvent.click(screen.getByRole("button", { name: "Delete Deletable" }));
    expect(screen.getByText("Destructive action")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(screen.getByTestId("stream-peek-a")).toBeInTheDocument();
  });

  it("loads older chats only when browsing reaches the end of the visible list", async () => {
    const bus = coreBusFixture([
      historyPage("older-page", [trajectoryMeta("older", "Older flat chat")]),
    ]);
    server.use(...bus.handlers);
    onTestFinished(() => bus.close());
    const { store } = renderOrganizationOnBus(
      <StreamSection
        filter={ALL_FILTER}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: withOlderHistory([
          makeChat({ id: "current", title: "Current" }),
        ]),
      },
    );
    await waitFor(() => expect(bus.controls.length).toBeGreaterThan(0));
    streamRange(0);
    expect(requestedHistoryPages(bus)).toEqual([]);
    expect(
      screen.queryByRole("button", { name: "Load older chats" }),
    ).not.toBeInTheDocument();

    streamRange(1);
    streamRange(1);
    expect(await screen.findByText("Older flat chat")).toBeInTheDocument();
    expect(screen.getByText("Current")).toBeInTheDocument();
    expect(store.getState().history.pagination.hasMore).toBe(false);
    expect(requestedHistoryPages(bus)).toEqual(["older-page"]);
  });

  it.each([
    { query: "needle", matchOnFirstPage: true, expected: "Needle at the end" },
    { query: "needle", matchOnFirstPage: false, expected: "Needle at the end" },
    { query: "missing", matchOnFirstPage: false, expected: "No matches." },
  ])(
    "searches every history page for $query (initial match: $matchOnFirstPage)",
    async ({ query, matchOnFirstPage, expected }) => {
      const bus = coreBusFixture([
        historyPage(
          "older-page",
          [trajectoryMeta("middle", "An unrelated chat")],
          "last-page",
        ),
      ]);
      server.use(...bus.handlers);
      onTestFinished(() => bus.close());
      const { store } = renderOrganizationOnBus(
        <StreamSection
          filter={{ kind: "chat", query }}
          onOpenChat={vi.fn()}
          onOpenTask={vi.fn()}
        />,
        {
          preloadedState: withOlderHistory([
            makeChat({
              id: "current",
              title: matchOnFirstPage ? "Needle in recent chats" : "Current",
            }),
          ]),
        },
      );
      expect(screen.getByRole("status")).toHaveTextContent(
        "Searching chat history…",
      );
      expect(screen.queryByText("No matches.")).not.toBeInTheDocument();
      await waitFor(() =>
        expect(requestedHistoryPages(bus)).toEqual(["older-page", "last-page"]),
      );
      expect(screen.queryByText("No matches.")).not.toBeInTheDocument();
      expect(screen.queryByText("An unrelated chat")).not.toBeInTheDocument();

      bus.push(
        historyPage("last-page", [trajectoryMeta("last", "Needle at the end")]),
      );
      expect(await screen.findByText(expected)).toBeInTheDocument();
      expect(
        screen.queryByText("Searching chat history…"),
      ).not.toBeInTheDocument();
      expect(store.getState().history.pagination.hasMore).toBe(false);
    },
  );

  it("does not exhaust chat history for a task-only search", async () => {
    const bus = coreBusFixture();
    server.use(...bus.handlers);
    onTestFinished(() => bus.close());
    const { store } = renderOrganizationOnBus(
      <StreamSection
        filter={{ kind: "task", query: "needle" }}
        onOpenChat={vi.fn()}
        onOpenTask={vi.fn()}
      />,
      {
        preloadedState: withOlderHistory([
          makeChat({ id: "current", title: "Current" }),
        ]),
      },
    );
    await waitFor(() => expect(bus.controls.length).toBeGreaterThan(0));
    expect(requestedHistoryPages(bus)).toEqual([]);
    expect(store.getState().history.pagination.hasMore).toBe(true);
    expect(screen.getByText("No matches.")).toBeInTheDocument();
  });
});

function makeStreamItem(kind: StreamItem["kind"]): StreamItem {
  return {
    kind,
    id: "content-id",
    title: "Content title",
    updatedAtMs: NOW,
    createdAtMs: null,
    status: "idle",
    mode: null,
    model: null,
    messageCount: null,
    diff: null,
    branch: null,
    costUsd: null,
    totalTokens: null,
    cacheReadTokens: null,
    familyChildCount: 1,
    cardsDone: null,
    cardsTotal: null,
    cardsFailed: null,
    agentsActive: null,
    linkedChats: null,
  };
}

function expectNativePopup(link: HTMLElement) {
  if (!(link instanceof HTMLAnchorElement)) throw new Error("Expected a link");
  const browserWindow = (
    link as HTMLAnchorElement & { [PropertySymbol.window]: Window }
  )[PropertySymbol.window];
  const open = vi.spyOn(browserWindow, "open").mockReturnValue(null);
  link.target = "_blank";
  try {
    expect(fireEvent.click(link)).toBe(true);
    expect(open).toHaveBeenCalledExactlyOnceWith(link.href, "_blank", "");
  } finally {
    link.removeAttribute("target");
    open.mockRestore();
  }
}

describe("Stream native content links", () => {
  beforeEach(() => {
    const { navigation } = (window as unknown as HappyWindow).happyDOM.settings;
    const { disableMainFrameNavigation, disableChildPageNavigation } =
      navigation;
    navigation.disableMainFrameNavigation = true;
    navigation.disableChildPageNavigation = true;
    onTestFinished(() => {
      navigation.disableMainFrameNavigation = disableMainFrameNavigation;
      navigation.disableChildPageNavigation = disableChildPageNavigation;
    });
  });

  it.each(["chat", "task"] as const)(
    "provides token-free %s title and Open links with one primary callback",
    (kind) => {
      const previousUrl = window.location.href;
      window.history.replaceState({}, "", "/gui?token=secret#/dashboard");
      try {
        const onOpen = vi.fn();
        const item = makeStreamItem(kind);
        render(
          <>
            <StreamRow
              item={item}
              index={0}
              isPeekOpen={false}
              isFamilyOpen={false}
              onOpen={onOpen}
              onTogglePeek={vi.fn()}
              onToggleFamily={vi.fn()}
            />
            <RowPeek
              item={item}
              onOpen={onOpen}
              onDelete={vi.fn()}
              onOpenInWorkspace={vi.fn()}
            />
          </>,
        );

        for (const name of [item.title, "Open"]) {
          const link = screen.getByRole("link", { name });
          expect(link).toHaveAttribute("href", `/gui#/${kind}/${item.id}`);
          expect(link.querySelector("button, [role=button]")).toBeNull();
          onOpen.mockClear();
          expect(fireEvent.click(link)).toBe(false);
          expect(onOpen).toHaveBeenCalledTimes(1);
          onOpen.mockClear();
          for (const modifiers of [
            { ctrlKey: true },
            { metaKey: true },
            { shiftKey: true },
            { altKey: true },
            { button: 1 },
          ]) {
            expect(fireEvent.click(link, modifiers)).toBe(true);
          }
          expect(
            fireEvent(
              link,
              new MouseEvent("auxclick", {
                button: 1,
                bubbles: true,
                cancelable: true,
              }),
            ),
          ).toBe(true);
          expectNativePopup(link);
          fireEvent.keyDown(link, { key: "Enter", ctrlKey: true });
          expect(onOpen).not.toHaveBeenCalled();
        }
        fireEvent.click(screen.getByTestId(`stream-row-${item.id}`));
        expect(onOpen).toHaveBeenCalledTimes(1);
        expect(onOpen).toHaveBeenCalledWith(item);
      } finally {
        window.history.replaceState({}, "", previousUrl);
      }
    },
  );

  it("keeps family and peek controls independent from title navigation", () => {
    const onOpen = vi.fn();
    const onToggleFamily = vi.fn();
    const onTogglePeek = vi.fn();
    const item = makeStreamItem("chat");
    render(
      <StreamRow
        item={item}
        index={0}
        isPeekOpen={false}
        isFamilyOpen={false}
        onOpen={onOpen}
        onTogglePeek={onTogglePeek}
        onToggleFamily={onToggleFamily}
      />,
    );
    const family = screen.getByRole("button", {
      name: `Toggle thread family for ${item.title}`,
    });
    expect(family.closest("a")).toBeNull();
    fireEvent.click(family);
    expect(onToggleFamily).toHaveBeenCalledExactlyOnceWith(item.id);
    const expand = screen.getByTestId(`stream-expand-${item.id}`);
    expect(expand.closest("a")).toBeNull();
    fireEvent.click(expand);
    expect(onTogglePeek).toHaveBeenCalledExactlyOnceWith(item.id);
    fireEvent.keyDown(expand, { key: "Enter" });
    expect(onOpen).not.toHaveBeenCalled();
  });

  it("gives expanded thread titles native links without bubbling to the row", () => {
    const onOpenChat = vi.fn();
    render(<ThreadRail rootId="root" onOpenChat={onOpenChat} />, {
      preloadedState: preloadedStateWith([
        makeChat({ id: "root", title: "Root" }),
        makeChat({ id: "child", title: "Child", parent_id: "root" }),
      ]),
    });
    const link = screen.getByRole("link", { name: "Child" });
    expect(link).toHaveAttribute(
      "href",
      `${window.location.pathname}#/chat/child`,
    );
    expect(fireEvent.click(link, { metaKey: true })).toBe(true);
    expect(fireEvent.click(link, { ctrlKey: true })).toBe(true);
    expect(fireEvent.click(link, { button: 1 })).toBe(true);
    expectNativePopup(link);
    fireEvent.keyDown(link, { key: "Enter" });
    expect(onOpenChat).not.toHaveBeenCalled();
    expect(fireEvent.click(link)).toBe(false);
    expect(onOpenChat).toHaveBeenCalledExactlyOnceWith("child");
  });

  it.each(["ide", "vscode", "jetbrains"] as const)(
    "preserves original %s title and Open elements",
    (host) => {
      const onOpen = vi.fn();
      const onOpenChat = vi.fn();
      const item = makeStreamItem("chat");
      render(
        <>
          <StreamRow
            item={item}
            index={0}
            isPeekOpen={false}
            isFamilyOpen={false}
            onOpen={onOpen}
            onTogglePeek={vi.fn()}
            onToggleFamily={vi.fn()}
          />
          <RowPeek
            item={item}
            onOpen={onOpen}
            onDelete={vi.fn()}
            onOpenInWorkspace={vi.fn()}
          />
          <ThreadRail rootId="root" onOpenChat={onOpenChat} />
        </>,
        {
          preloadedState: {
            ...preloadedStateWith([
              makeChat({ id: "root" }),
              makeChat({ id: "child", title: "Child", parent_id: "root" }),
            ]),
            config: { host, lspPort: 8001, themeProps: {} },
          },
        },
      );
      expect(screen.queryByRole("link")).toBeNull();
      fireEvent.click(screen.getByText(item.title), { ctrlKey: true });
      expect(onOpen).toHaveBeenCalledExactlyOnceWith(item);
      fireEvent.click(screen.getByRole("button", { name: "Open" }));
      expect(onOpen).toHaveBeenCalledTimes(2);
      fireEvent.click(screen.getByText("Child"), { metaKey: true });
      expect(onOpenChat).toHaveBeenCalledExactlyOnceWith("child");
    },
  );
});
