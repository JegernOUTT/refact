import { act as rtlAct, renderHook } from "@testing-library/react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  busKey,
  mockChatBus,
  PROJECT,
} from "../../../__tests__/chatBusFixture";
import { setEventBusAccount } from "./account";
import {
  createChatWithId,
  openChatForSubscription,
  selectRuntimeById,
} from "../../../features/Chat/Thread";
import { openTask } from "../../../features/Tasks/tasksSlice";
import { setUpStore } from "../../../app/store";
import {
  agentDisclosureDenied,
  selectAgentRosterSource,
} from "../../../features/AgentsPanel/agentsPanelSlice";
import { setCurrentProjectInfo } from "../../../features/Chat/currentProject";
import { updateConfig } from "../../../features/Config/configSlice";
import { isRecord } from "../../../utils/isRecord";
import { parseWorkspaceRoots } from "../sidebarSubscription";
import { topicKeyId, type BusFrame } from "./protocol";
import {
  captureChatOpenReset,
  requestBusTopicReset,
  selectBusProjection,
  selectBusAccessDenied,
  startEventBus,
  stopEventBus,
  subscribeToBus,
  useBusConnection,
  useBusProjection,
  type ProjectionFrame,
} from "./store";

const act = rtlAct as unknown as (
  callback: () => Promise<void>,
) => Promise<void>;

const rootsInterest = { topic: "workspace.roots" } as const;
const rootsKey = {
  ...rootsInterest,
  scope: { kind: "project", project_id: PROJECT } as const,
};
const agentsInterest = { topic: "agents.status", chat_id: "a" } as const;
const rosterKey = { ...busKey("a"), topic: agentsInterest.topic };

function rootsFrame(root: string, seq: string, revision: number) {
  return {
    ...rootsKey,
    v: 1,
    epoch: "roots-epoch",
    type: "snapshot",
    seq,
    subscription_revision: revision,
    payload: { workspace_roots: root ? [root] : [], project_root: null },
  } satisfies BusFrame;
}

function applyRoots(store: ReturnType<typeof setUpStore>) {
  return store.dispatch(
    subscribeToBus(rootsInterest, (frame) => {
      const roots = parseWorkspaceRoots(frame.payload);
      if (roots)
        store.dispatch(
          setCurrentProjectInfo({
            name: "fixture",
            workspaceRoots: roots.workspace_roots,
            projectRoot: roots.project_root,
          }),
        );
    }),
  );
}

function setup() {
  vi.useFakeTimers();
  const bus = mockChatBus();
  const store = setUpStore({
    config: {
      host: "web",
      lspPort: 0,
      lspUrl: "http://fixture.test",
      themeProps: {},
    },
  });
  const settle = async () => {
    await vi.advanceTimersByTimeAsync(0);
  };
  return { bus, store, settle };
}

afterEach(() => {
  setEventBusAccount(null);
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("account-aware project subscriptions", () => {
  const member = { id: "u-direct", role: "user" } as const;
  const lists = [
    { topic: "history.list" },
    { topic: "history.list", variant: "next-page" },
    { topic: "chat.activity" },
    { topic: "notifications" },
    { topic: "agents.status" },
    agentsInterest,
    { topic: "tasks.list" },
    { topic: "workspace.files", variant: "tree" },
    { topic: "workspace.git", variant: "status" },
    { topic: "codeintel.status", variant: "knowledge-graph" },
    { topic: "codeintel.status", variant: "overview" },
    { topic: "apps.catalog" },
  ] as const;
  it.each(["user", "admin", "legacy"] as const)(
    "scopes lists, paging, workspace, and reset keys for %s",
    async (role) => {
      const { bus, store, settle } = setup();
      setEventBusAccount(role === "legacy" ? null : { ...member, role });
      const scoped = role === "user" ? { resource_id: member.id } : {};
      const expected = lists.map(({ topic, ...selectors }) => ({
        topic,
        scope: { ...rootsKey.scope, ...selectors, ...scoped },
      }));
      const receive = vi.fn();
      const other = vi.fn();
      const adminOnly = [
        "worker.health",
        "settings.defaults",
        "provider.catalog",
        "provider.readiness",
        "daemon.workers",
        "apps.views",
        "exec.list",
        "exec.process",
        "browser.status",
        "browser.frame",
      ];
      const host = ["browser.selection", "daemon.runtime"];
      for (const interest of lists)
        store.dispatch(subscribeToBus(interest, receive));
      store.dispatch(
        subscribeToBus({ topic: "history.list", resource_id: "other" }, other),
      );
      for (const topic of [...adminOnly, ...host]) {
        const interest =
          topic === "exec.process"
            ? { topic, chat_id: "a", resource_id: "session", variant: "raw" }
            : topic === "browser.frame" || topic === "browser.selection"
              ? { topic, resource_id: "resource" }
              : { topic };
        store.dispatch(subscribeToBus(interest, other));
      }
      store.dispatch(subscribeToBus({ topic: "catalog.caps" }, other));
      store.dispatch(startEventBus());
      try {
        await settle();
        bus.emit(rootsFrame("", "0", bus.streams[0].revision));
        await settle();
        const actual = bus.controls.at(-1)?.replace ?? [];
        expect(
          actual.filter((key) =>
            lists.some(({ topic }) => key.topic === topic),
          ),
        ).toEqual(expected);
        const topics = actual.map(({ topic }) => topic);
        expect(topics).toContain("catalog.caps");
        for (const topic of adminOnly)
          expect(topics.includes(topic as (typeof topics)[number])).toBe(
            role !== "user",
          );
        for (const topic of host)
          expect(topics.includes(topic as (typeof topics)[number])).toBe(
            role === "legacy",
          );
        const page = lists[1];
        const payload = { trajectories: [{ id: "allowed" }] };
        bus.emit({
          ...rootsFrame("", "0", bus.streams[0].revision),
          ...expected[1],
          payload,
        });
        await settle();
        expect(receive).toHaveBeenCalledTimes(1);
        expect(selectBusProjection(store.getState(), page)).toEqual(payload);
        expect(
          selectBusProjection(store.getState(), {
            ...page,
            resource_id: "other",
          }),
        ).toBeUndefined();
        store.dispatch(requestBusTopicReset(page));
        await settle();
        expect(bus.controls.at(-1)?.reset).toEqual([expected[1]]);
      } finally {
        store.dispatch(stopEventBus());
      }
    },
  );

  it("forgets member pages on release and never replays a cached page after admission changes", async () => {
    const { bus, store, settle } = setup();
    setEventBusAccount(member);
    const page = lists[1];
    const stop = store.dispatch(subscribeToBus(page, vi.fn()));
    store.dispatch(startEventBus());
    try {
      await settle();
      const key = {
        topic: page.topic,
        scope: {
          ...rootsKey.scope,
          variant: page.variant,
          resource_id: member.id,
        },
      };
      bus.emit({
        ...rootsFrame("", "1", bus.streams[0].revision),
        ...key,
        payload: { title: "old page" },
      });
      await settle();
      expect(selectBusProjection(store.getState(), page)).toEqual({
        title: "old page",
      });
      stop();
      await settle();
      const next = vi.fn();
      store.dispatch(subscribeToBus(page, next));
      await settle();
      expect(next).not.toHaveBeenCalled();
      expect(selectBusProjection(store.getState(), page)).toBeUndefined();
      expect(bus.controls.at(-1)?.replace).toEqual([key]);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("drops stale chat and task state on key revocation without losing sibling subscriptions", async () => {
    const { bus, store, settle } = setup();
    setEventBusAccount(member);
    store.dispatch(
      createChatWithId({ id: "private", title: "Sensitive chat" }),
    );
    store.dispatch(openTask({ id: "board", name: "Sensitive task" }));
    const thread = { topic: "chat.thread", chat_id: "private" };
    const detail = { topic: "task.detail", resource_id: "board" };
    const task = {
      topic: "task.detail",
      scope: { ...rootsKey.scope, resource_id: "board" },
    } as const;
    const sibling = vi.fn();
    store.dispatch(subscribeToBus(thread, vi.fn()));
    store.dispatch(subscribeToBus(detail, vi.fn()));
    store.dispatch(subscribeToBus({ ...thread, chat_id: "other" }, sibling));
    store.dispatch(startEventBus());
    try {
      await settle();
      expect(selectRuntimeById(store.getState(), "private")?.thread.title).toBe(
        "Sensitive chat",
      );
      bus.emit({
        ...rootsFrame("", "1", bus.streams[0].revision),
        ...task,
        payload: { meta: { name: "Sensitive task" } },
      });
      await settle();
      expect(selectBusProjection(store.getState(), detail)).toBeDefined();
      for (const key of [task, busKey("private")])
        bus.emit({
          v: 1,
          topic: "_bus",
          type: "topic_error",
          payload: { ...key, code: "revoked" },
        });
      await settle();
      const state = store.getState();
      expect(selectBusAccessDenied(state, thread)).toBe(true);
      expect(selectBusAccessDenied(state, detail)).toBe(true);
      expect(selectBusProjection(state, detail)).toBeUndefined();
      expect(state.history.chats.private).toBeUndefined();
      expect(selectRuntimeById(state, "private")?.thread.title).toBe(
        "Private chat",
      );
      expect(state.tasksUI.openTasks[0].name).toBe("Private task");
      bus.chat({ type: "snapshot", chat_id: "other" }, "2");
      await settle();
      expect(sibling).toHaveBeenCalledOnce();
      expect(bus.streams).toHaveLength(1);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it.each([false, true])(
    "preserves legacy web data but clears a verified owner after denial (engineServed: %s)",
    async (engineServed) => {
      const { bus, store, settle } = setup();
      store.dispatch(updateConfig({ engineServed }));
      store.dispatch(
        createChatWithId({ id: "kept", title: "Work in progress" }),
      );
      store.dispatch(openTask({ id: "board", name: "Open task" }));
      store.dispatch(subscribeToBus(rootsInterest, vi.fn()));
      store.dispatch(startEventBus());
      try {
        await settle();
        const before = store.getState();
        expect(before.chat.open_thread_ids).toContain("kept");
        expect(before.tasksUI.openTasks).toHaveLength(1);
        bus.emit({
          v: 1,
          topic: "_bus",
          type: "closing",
          payload: { code: "revoked" },
        });
        await settle();
        const after = store.getState();
        expect(after.eventBus.error?.code).toBe("unauthorized");
        expect(after.chat.open_thread_ids).toEqual(
          engineServed ? [] : before.chat.open_thread_ids,
        );
        expect(after.tasksUI.openTasks).toEqual(
          engineServed ? [] : before.tasksUI.openTasks,
        );
      } finally {
        store.dispatch(stopEventBus());
      }
    },
  );

  it.each(["role", "account", "session"])(
    "invalidates projections and local data on %s loss",
    async (change) => {
      const { bus, store, settle } = setup();
      setEventBusAccount({ id: member.id, role: "admin" });
      store.dispatch(createChatWithId({ id: "private", title: "Sensitive" }));
      store.dispatch(openTask({ id: "board", name: "Sensitive" }));
      store.dispatch(subscribeToBus(rootsInterest, vi.fn()));
      store.dispatch(startEventBus());
      try {
        await settle();
        bus.emit(rootsFrame("/sensitive", "0", bus.streams[0].revision));
        await settle();
        expect(
          selectBusProjection(store.getState(), rootsInterest),
        ).toBeDefined();
        if (change === "session")
          bus.emit({
            v: 1,
            topic: "_bus",
            type: "closing",
            payload: { code: "revoked" },
          });
        else
          setEventBusAccount(
            change === "role" ? member : { id: "other", role: "admin" },
          );
        await settle();
        expect(bus.streams[0].signal?.aborted).toBe(true);
        const state = store.getState();
        expect(state.eventBus.byKey).toEqual({});
        expect(state.chat.open_thread_ids).toEqual([]);
        expect(state.tasksUI.openTasks).toEqual([]);
        expect(state.workspace.tabs).toEqual([]);
        expect(state.history.chats).toEqual({});
        if (change === "session")
          expect(state.eventBus.error?.code).toBe("unauthorized");
      } finally {
        store.dispatch(stopEventBus());
      }
    },
  );
});

describe("event bus store", () => {
  it.each([
    "before start",
    "before hello",
    "connected",
    "Open failure",
    "prestart reconnect",
  ])(
    "holds new restored-chat interests while opening without blocking other chats: %s",
    async (order) => {
      const { bus, store, settle } = setup();
      const chatId = "restored";
      const incarnation = "12345678123442348223123456789abc";
      const original = bus.fetchMock.getMockImplementation();
      if (!original) throw new Error("Missing mock fetch");
      let release: () => void = () => {
        throw new Error("Open did not start");
      };
      const open = vi.fn((init?: RequestInit) => {
        const body = JSON.parse(String(init?.body)) as {
          type: string;
          client_request_id: string;
        };
        expect(body.type).toBe("open_chat");
        return new Promise<Response>((resolve) => {
          release = () =>
            resolve(
              order === "Open failure"
                ? new Response(null, { status: 503 })
                : Response.json({
                    status: "existing",
                    client_request_id: body.client_request_id,
                    settings_revision: `${incarnation}.0000000000000000`,
                    incarnation,
                  }),
            );
        });
      });
      bus.fetchMock.mockImplementation((input, init) =>
        String(input).endsWith(`/v1/chats/${chatId}/commands`)
          ? open(init)
          : original(input, init),
      );
      const topics = ["exec.list", "chat.persistence", "chat.thread"] as const;
      const other = busKey("other");
      const receive = vi.fn();
      const prestart =
        order === "before start" || order === "prestart reconnect";
      if (!prestart) store.dispatch(startEventBus());
      try {
        if (order === "connected" || order === "Open failure") await settle();
        store.dispatch(createChatWithId({ id: chatId }));
        for (const topic of topics)
          store.dispatch(subscribeToBus({ topic, chat_id: chatId }, receive));
        const opened = openChatForSubscription(store, chatId);
        expect(openChatForSubscription(store, chatId)).toBe(opened);
        if (prestart) store.dispatch(startEventBus());
        store.dispatch(
          subscribeToBus({ topic: "chat.thread", chat_id: "other" }, receive),
        );
        await settle();
        expect(openChatForSubscription(store, chatId)).toBe(opened);
        expect(open).toHaveBeenCalledOnce();
        expect(bus.controls.at(-1)?.replace).toEqual([other]);
        expect(
          bus.controls.flatMap(({ replace = [], reset = [] }) => [
            ...replace,
            ...reset,
          ]),
        ).toEqual([other]);
        bus.chat({ type: "snapshot", chat_id: "other" }, "1");
        await settle();
        expect(receive).toHaveBeenCalledOnce();
        const expected = [
          ...topics.map((topic) => ({ ...busKey(chatId), topic })),
          other,
        ];
        if (order === "prestart reconnect") {
          bus.end();
          await vi.advanceTimersByTimeAsync(500);
          expect(bus.streams).toHaveLength(2);
          expect(bus.controls.at(-1)?.replace).toEqual(expected);
        }
        const controls = bus.controls.length;
        release();
        if (order === "Open failure")
          await expect(opened).rejects.toMatchObject({ status: 503 });
        else await opened;
        await settle();
        expect(bus.controls.at(-1)?.replace).toEqual(expected);
        if (order === "prestart reconnect")
          expect(bus.controls).toHaveLength(controls);
        else expect(bus.streams).toHaveLength(1);
        bus.chat({ type: "snapshot", chat_id: chatId }, "1");
        await settle();
        expect(receive).toHaveBeenCalledTimes(2);
      } finally {
        store.dispatch(stopEventBus());
      }
    },
  );

  it("does not let an unsubscribed prestart Open hold a replacement connection", async () => {
    const { bus, store, settle } = setup();
    const chatId = "restored";
    const releases: (() => void)[] = [];
    const delayOpen = () =>
      new Promise<Response>((resolve) => {
        releases.push(() => resolve(new Response(null, { status: 503 })));
      });
    bus.fetchMock.mockImplementationOnce(delayOpen);
    const first = openChatForSubscription(store, chatId);
    store.dispatch(
      subscribeToBus({ topic: "chat.thread", chat_id: "other" }, vi.fn()),
    );
    store.dispatch(startEventBus());
    try {
      await settle();
      expect(bus.controls.at(-1)?.replace).toEqual([busKey("other")]);
      bus.end();
      await vi.advanceTimersByTimeAsync(500);
      expect(bus.streams).toHaveLength(2);
      expect(bus.controls).toHaveLength(2);
      expect(bus.controls.at(-1)?.replace).toEqual([busKey("other")]);
      store.dispatch(
        subscribeToBus({ topic: "chat.thread", chat_id: chatId }, vi.fn()),
      );
      await settle();
      expect(bus.controls.at(-1)?.replace).toEqual([
        busKey("other"),
        busKey(chatId),
      ]);
      bus.fetchMock.mockImplementationOnce(delayOpen);
      const second = openChatForSubscription(store, chatId);
      expect(second).not.toBe(first);
      expect(releases).toHaveLength(2);
      releases[0]();
      await expect(first).rejects.toMatchObject({ status: 503 });
      expect(openChatForSubscription(store, chatId)).toBe(second);
      releases[1]();
      await expect(second).rejects.toMatchObject({ status: 503 });
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("unsubscribes without a reset and resubscribes the live topic without its cursor", async () => {
    const { bus, store, settle } = setup();
    const interest = { topic: "chat.thread", chat_id: "a" };
    const onFrame = vi.fn();
    const unsubscribe = store.dispatch(subscribeToBus(interest, onFrame));
    store.dispatch(startEventBus());
    try {
      await settle();
      bus.chat({ type: "snapshot", chat_id: "a" }, "2");
      await settle();
      expect(onFrame).toHaveBeenCalledOnce();
      unsubscribe();
      await settle();
      store.dispatch(subscribeToBus(interest, onFrame));
      await settle();
      expect(
        bus.controls.map(({ replace, reset }) => ({ replace, reset })),
      ).toEqual([
        { replace: [busKey("a")] },
        { replace: [] },
        { replace: [busKey("a")] },
      ]);
      expect(bus.streams).toHaveLength(1);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("keeps initial workspace roots hydration on the same stream and re-admits an established project change", async () => {
    const { bus, store, settle } = setup();
    const onFrame = vi.fn();
    const roster = vi.fn();
    const agentsKey = { ...busKey("a"), topic: "agents.status" } as const;
    applyRoots(store);
    store.dispatch(subscribeToBus(rootsInterest, onFrame));
    store.dispatch(
      subscribeToBus({ topic: agentsKey.topic, chat_id: "a" }, roster),
    );
    const sendRoots = (root: string, seq: string) => {
      const frame = rootsFrame(root, seq, bus.streams.at(-1)?.revision ?? 0);
      bus.emit(frame);
      return frame.payload;
    };
    const projection = () =>
      selectBusProjection(store.getState(), rootsInterest);
    store.dispatch(startEventBus());
    try {
      await settle();
      expect(bus.controls.map(({ replace }) => replace)).toEqual([[rootsKey]]);
      const initial = sendRoots("/old-project", "0");
      await settle();
      expect(projection()).toEqual(initial);
      expect(onFrame).toHaveBeenCalledOnce();
      expect(bus.streams).toHaveLength(1);
      expect(bus.streams[0].signal?.aborted).toBe(false);
      expect(bus.controls).toHaveLength(2);
      expect(bus.controls[1].replace).toEqual([rootsKey, agentsKey]);
      store.dispatch(
        setCurrentProjectInfo({
          name: "renamed",
          workspaceRoots: ["/old-project", "/secondary"],
          projectRoot: "/old-project",
        }),
      );
      await settle();
      expect(bus.streams).toHaveLength(1);

      const oldOwner = store.dispatch(captureChatOpenReset("a"));
      expect(oldOwner?.isCurrent()).toBe(true);
      sendRoots("", "1");
      await settle();
      expect(bus.streams).toHaveLength(2);
      expect(bus.streams[0].signal?.aborted).toBe(true);
      expect(bus.streams[1].signal?.aborted).toBe(false);
      expect(bus.controls).toHaveLength(3);
      expect(bus.controls[2].replace).toEqual([rootsKey]);
      expect(store.getState().eventBus.identity?.project_id).toBe(PROJECT);
      expect(oldOwner?.isCurrent()).toBe(false);
      expect(onFrame).toHaveBeenCalledOnce();
      expect(projection()).toBeUndefined();

      const empty = sendRoots("", "0");
      await settle();
      expect(onFrame).toHaveBeenCalledTimes(2);
      expect(projection()).toEqual(empty);
      expect(bus.streams).toHaveLength(2);
      expect(bus.controls).toHaveLength(4);
      expect(bus.controls[3].replace).toEqual([rootsKey, agentsKey]);
      expect(roster).not.toHaveBeenCalled();

      sendRoots("/new-project", "1");
      await settle();
      expect(bus.streams).toHaveLength(3);
      expect(bus.streams[1].signal?.aborted).toBe(true);
      expect(bus.streams[2].signal?.aborted).toBe(false);
      expect(bus.controls).toHaveLength(5);
      expect(bus.controls[4].replace).toEqual([rootsKey]);
      expect(onFrame).toHaveBeenCalledTimes(2);
      expect(projection()).toBeUndefined();

      const fresh = sendRoots("/new-project", "0");
      await settle();
      expect(onFrame).toHaveBeenCalledTimes(3);
      expect(projection()).toEqual(fresh);
      expect(bus.streams).toHaveLength(3);
      expect(bus.controls).toHaveLength(6);
      expect(bus.controls[5].replace).toEqual([rootsKey, agentsKey]);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("does not adopt a queued old stream frame or another wire scope after changing endpoint", async () => {
    const { bus, store, settle } = setup();
    const agents = { topic: "agents.status", chat_id: "a" } as const;
    const agentsKey = { ...busKey("a"), topic: agents.topic };
    const chat = { topic: "chat.thread", chat_id: "a" };
    const roster = vi.fn();
    const projection = () =>
      selectBusProjection(store.getState(), rootsInterest);
    const sendRoots = (root: string, seq: string) =>
      bus.emit(rootsFrame(root, seq, bus.streams.at(-1)?.revision ?? 0));
    applyRoots(store);
    store.dispatch(subscribeToBus(chat, vi.fn()));
    store.dispatch(subscribeToBus(agents, roster));
    store.dispatch(startEventBus());
    try {
      await settle();
      sendRoots("/old-project", "0");
      await settle();
      const owner = store.dispatch(captureChatOpenReset("a"));
      expect(owner?.isCurrent()).toBe(true);
      sendRoots("/late-old-project", "1");
      store.dispatch(updateConfig({ lspUrl: "http://replacement.test" }));
      await settle();
      expect(bus.streams).toHaveLength(2);
      expect(bus.streams[0].signal?.aborted).toBe(true);
      expect(store.getState().current_project.workspaceRoots).toEqual([
        "/old-project",
      ]);
      expect(projection()).toBeUndefined();
      expect(bus.controls[2].replace).toEqual([rootsKey, busKey("a")]);
      expect(owner?.isCurrent()).toBe(false);
      owner?.reset();

      const wrongScope = {
        ...rootsFrame("/wrong-project", "0", bus.streams[1].revision),
        scope: { kind: "project", project_id: "different-project" } as const,
      };
      bus.emit(wrongScope);
      await settle();
      expect(projection()).toBeUndefined();
      expect(roster).not.toHaveBeenCalled();
      expect(bus.controls).toHaveLength(3);

      store.dispatch(
        setCurrentProjectInfo({ name: "held", projectRoot: "/held-root" }),
      );
      await settle();
      expect(bus.streams).toHaveLength(2);
      expect(bus.controls).toHaveLength(3);

      sendRoots("/replacement-project", "0");
      await settle();
      expect(store.getState().current_project.workspaceRoots).toEqual([
        "/replacement-project",
      ]);
      expect(bus.controls).toHaveLength(4);
      expect(bus.controls[3].replace).toEqual([
        rootsKey,
        busKey("a"),
        agentsKey,
      ]);
      bus.emit({
        ...bus.meta("a", "0"),
        ...agentsKey,
        scope: { ...agentsKey.scope, project_id: "different-project" },
        v: 1,
        type: "snapshot",
        payload: ["stale"],
      });
      bus.emit({
        ...bus.meta("a", "0"),
        ...agentsKey,
        v: 1,
        type: "snapshot",
        payload: ["current"],
      });
      await settle();
      expect(roster).toHaveBeenCalledExactlyOnceWith(
        expect.objectContaining({
          scope: agentsKey.scope,
          payload: ["current"],
        }),
      );
      expect(bus.streams).toHaveLength(2);
      expect(bus.controls).toHaveLength(4);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("admits initial empty roots without a sidebar and releases the roots key with the last roster", async () => {
    const { bus, store, settle } = setup();
    const roster = vi.fn<(frame: ProjectionFrame) => void>();
    const second = vi.fn();
    const stopFirst = store.dispatch(subscribeToBus(agentsInterest, roster));
    const stopSecond = store.dispatch(subscribeToBus(agentsInterest, second));
    store.dispatch(startEventBus());
    try {
      await settle();
      expect(bus.controls.map(({ replace }) => replace)).toEqual([[rootsKey]]);
      const empty = rootsFrame("", "0", bus.streams[0].revision);
      bus.emit(empty);
      await settle();
      expect(selectBusProjection(store.getState(), rootsInterest)).toEqual(
        empty.payload,
      );
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey, rosterKey]);
      bus.emit({
        ...bus.meta("a", "0"),
        ...rosterKey,
        v: 1,
        type: "snapshot",
        payload: [],
      });
      await settle();
      expect(roster).toHaveBeenCalledOnce();
      expect(second).toHaveBeenCalledOnce();
      stopFirst();
      await settle();
      expect(bus.controls).toHaveLength(2);
      stopSecond();
      await settle();
      expect(bus.controls.map(({ replace }) => replace)).toEqual([
        [rootsKey],
        [rootsKey, rosterKey],
        [],
      ]);
      expect(
        selectBusProjection(store.getState(), rootsInterest),
      ).toBeUndefined();
      expect(bus.streams).toHaveLength(1);
      expect(bus.streams[0].signal?.aborted).toBe(false);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("re-admits fresh empty and a new root without a sidebar, including across an endpoint gap", async () => {
    const { bus, store, settle } = setup();
    const roster = vi.fn<(frame: ProjectionFrame) => void>();
    const publishRoots = (root: string, seq = "0") =>
      bus.emit(rootsFrame(root, seq, bus.streams.at(-1)?.revision ?? 0));
    const publishRoster = (title: string) =>
      bus.emit({
        ...bus.meta("a", "0"),
        ...rosterKey,
        v: 1,
        type: "snapshot",
        payload: [title],
      });
    store.dispatch(subscribeToBus(agentsInterest, roster));
    store.dispatch(startEventBus());
    try {
      await settle();
      publishRoots("/A");
      await settle();
      expect(store.getState().current_project.workspaceRoots).toEqual(["/A"]);
      publishRoster("A");
      await settle();
      expect(roster).toHaveBeenCalledOnce();

      publishRoots("", "1");
      await settle();
      expect(bus.streams[0].signal?.aborted).toBe(true);
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey]);
      publishRoster("before-empty-admission");
      publishRoots("");
      await settle();
      expect(store.getState().current_project.workspaceRoots).toEqual([]);
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey, rosterKey]);
      publishRoster("unrooted");
      await settle();
      expect(roster.mock.calls.map(([frame]) => frame)).toEqual([
        expect.objectContaining({ payload: ["A"] }),
        expect.objectContaining({ payload: ["unrooted"] }),
      ]);

      publishRoots("/B", "1");
      await settle();
      expect(bus.streams).toHaveLength(3);
      expect(bus.streams[1].signal?.aborted).toBe(true);
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey]);
      publishRoots("/B");
      await settle();
      expect(store.getState().current_project.workspaceRoots).toEqual(["/B"]);
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey, rosterKey]);

      store.dispatch(updateConfig({ lspUrl: "" }));
      await settle();
      expect(bus.streams).toHaveLength(3);
      expect(bus.streams[2].signal?.aborted).toBe(true);
      store.dispatch(updateConfig({ lspUrl: "http://replacement.test" }));
      await settle();
      expect(bus.streams).toHaveLength(4);
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey]);
      expect(store.getState().current_project.workspaceRoots).toEqual(["/B"]);
      publishRoster("before-replacement-admission");
      publishRoots("/C");
      await settle();
      expect(store.getState().current_project.workspaceRoots).toEqual(["/C"]);
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey, rosterKey]);
      publishRoster("C");
      await settle();
      expect(roster).toHaveBeenCalledTimes(3);
      expect(roster).toHaveBeenLastCalledWith(
        expect.objectContaining({ payload: ["C"] }),
      );
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it.each(["new authoritative roots", "explicit retry"])(
    "reconciles an unconfirmed local root after %s",
    async (recovery) => {
      const { bus, store, settle } = setup();
      const roster = vi.fn();
      store.dispatch(subscribeToBus(agentsInterest, roster));
      store.dispatch(startEventBus());
      try {
        await settle();
        bus.emit(rootsFrame("/A", "0", bus.streams[0].revision));
        await settle();
        store.dispatch(setCurrentProjectInfo({ name: "B", projectRoot: "/B" }));
        await settle();
        const revision = bus.streams[1].revision;
        bus.emit(rootsFrame("/A", "0", revision));
        await settle();
        expect(roster).toHaveBeenCalledExactlyOnceWith(
          expect.objectContaining({ type: "unavailable" }),
        );
        expect(bus.controls.at(-1)?.replace).toEqual([rootsKey]);
        expect(
          selectBusProjection(store.getState(), rootsInterest),
        ).toBeUndefined();
        expect(store.getState().current_project.projectRoot).toBe("/B");
        const root = recovery === "explicit retry" ? "/A" : "/C";
        if (recovery === "explicit retry") {
          store.dispatch(requestBusTopicReset(agentsInterest));
          await settle();
          expect(bus.controls.at(-1)?.reset).toEqual([rootsKey]);
        }
        bus.emit(rootsFrame(root, "1", bus.streams[1].revision));
        await settle();
        expect(store.getState().current_project.workspaceRoots).toEqual([root]);
        expect(bus.controls.at(-1)?.replace).toEqual([rootsKey, rosterKey]);
        expect(bus.streams).toHaveLength(2);
      } finally {
        store.dispatch(stopEventBus());
      }
    },
  );

  it("does not re-add denied prerequisite roots until an explicit exact-key retry", async () => {
    const { bus, store, settle } = setup();
    const roster = vi.fn();
    store.dispatch(subscribeToBus(agentsInterest, roster));
    store.dispatch(startEventBus());
    try {
      await settle();
      bus.emit({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...rootsKey, code: "revoked" },
      });
      await settle();
      bus.emit(rootsFrame("/unadmitted", "0", bus.streams[0].revision));
      await settle();
      expect(roster).toHaveBeenCalledExactlyOnceWith(
        expect.objectContaining({ type: "unavailable" }),
      );
      expect(bus.controls.map(({ replace }) => replace)).toEqual([[rootsKey]]);
      store.dispatch(
        requestBusTopicReset({ ...agentsInterest, chat_id: "foreign" }),
      );
      await settle();
      expect(bus.controls).toHaveLength(1);
      store.dispatch(requestBusTopicReset(agentsInterest));
      await settle();
      expect(bus.controls.map(({ replace }) => replace)).toEqual([
        [rootsKey],
        [rootsKey],
      ]);
      bus.emit(rootsFrame("", "0", bus.streams[0].revision));
      await settle();
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey, rosterKey]);
      expect(bus.controls).toHaveLength(3);
      expect(bus.streams).toHaveLength(1);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("can cache a roots projection without accepting it as roster authority", async () => {
    const { bus, store, settle } = setup();
    const roster = vi.fn();
    store.dispatch(subscribeToBus(agentsInterest, roster));
    store.dispatch(startEventBus());
    try {
      await settle();
      const payload = { paths: ["/not-authority"] };
      bus.emit({ ...rootsFrame("", "0", bus.streams[0].revision), payload });
      await settle();
      expect(selectBusProjection(store.getState(), rootsInterest)).toEqual(
        payload,
      );
      expect(roster).toHaveBeenCalledExactlyOnceWith(
        expect.objectContaining({ type: "unavailable" }),
      );
      expect(bus.controls.map(({ replace }) => replace)).toEqual([[rootsKey]]);

      bus.emit(rootsFrame("", "1", bus.streams[0].revision));
      await settle();
      expect(bus.controls.map(({ replace }) => replace)).toEqual([
        [rootsKey],
        [rootsKey, rosterKey],
      ]);
      expect(bus.streams).toHaveLength(1);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("preserves keyed denial through a roots error and reconnect before subscriber cleanup", async () => {
    const { bus, store, settle } = setup();
    const error = { status: "CUSTOM_ERROR", error: "Denied" } as const;
    const roster = vi.fn();
    const unsubscribe = store.dispatch(
      subscribeToBus(agentsInterest, (frame) => {
        roster(frame);
        if (frame.type === "unavailable")
          store.dispatch(
            agentDisclosureDenied({
              source: selectAgentRosterSource(store.getState()),
              error,
            }),
          );
      }),
    );
    store.dispatch(startEventBus());
    try {
      await settle();
      bus.emit(rootsFrame("", "0", bus.streams[0].revision));
      await settle();
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey, rosterKey]);
      const from = bus.controls.length;
      for (const key of [rosterKey, rootsKey]) {
        bus.emit({
          v: 1,
          topic: "_bus",
          type: "topic_error",
          payload: { ...key, code: "revoked" },
        });
      }
      await settle();
      expect(roster).toHaveBeenCalledOnce();
      expect(store.getState().agentsPanel).toMatchObject({
        denied: true,
        failure: error,
        disclosure: 1,
      });

      bus.end();
      await vi.advanceTimersByTimeAsync(500);
      expect(bus.streams).toHaveLength(2);
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey]);
      bus.emit(rootsFrame("", "0", bus.streams[1].revision));
      await settle();
      expect(store.getState().agentsPanel).toMatchObject({
        denied: true,
        failure: error,
        disclosure: 1,
      });
      expect(
        bus.controls.slice(from).flatMap(({ replace }) => replace ?? []),
      ).not.toContainEqual(rosterKey);
      expect(roster).toHaveBeenCalledOnce();
      unsubscribe();
      await settle();
      expect(bus.controls.at(-1)?.replace).toEqual([]);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("keeps the implicit roots key through cache pressure without a reset", async () => {
    const { bus, store, settle } = setup();
    const releaseRoster = store.dispatch(
      subscribeToBus(agentsInterest, vi.fn()),
    );
    store.dispatch(startEventBus());
    try {
      await settle();
      const roots = rootsFrame("", "0", bus.streams[0].revision);
      bus.emit(roots);
      await settle();
      expect(bus.controls.at(-1)?.replace).toEqual([rootsKey, rosterKey]);

      const histories = Array.from({ length: 132 }, (_, i) => ({
        topic: "history.list" as const,
        variant: `page-${i}`,
      }));
      for (let offset = 0; offset < histories.length; offset += 33) {
        const batch = histories.slice(offset, offset + 33);
        const release = batch.map((interest) =>
          store.dispatch(subscribeToBus(interest, vi.fn())),
        );
        await settle();
        for (const { topic, variant } of batch) {
          bus.emit({
            ...rootsFrame("", "0", bus.streams[0].revision),
            topic,
            scope: { ...rootsKey.scope, variant },
            payload: { page: variant },
          });
        }
        await settle();
        release.forEach((unsubscribe) => unsubscribe());
        await settle();
      }
      expect(
        selectBusProjection(store.getState(), histories[0]),
      ).toBeUndefined();
      expect(selectBusProjection(store.getState(), histories[131])).toEqual({
        page: "page-131",
      });
      expect(selectBusProjection(store.getState(), rootsInterest)).toEqual(
        roots.payload,
      );
      expect(bus.streams).toHaveLength(1);
      expect(bus.controls).toHaveLength(10);
      expect(bus.controls.flatMap(({ reset }) => reset ?? [])).toEqual([]);

      releaseRoster();
      await settle();
      expect(bus.controls.at(-1)?.replace).toEqual([]);
      expect(bus.controls.flatMap(({ reset }) => reset ?? [])).toEqual([]);
      expect(
        selectBusProjection(store.getState(), rootsInterest),
      ).toBeUndefined();
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("updates admitted roots in place when there are no roster dependents", async () => {
    const { bus, store, settle } = setup();
    applyRoots(store);
    store.dispatch(startEventBus());
    try {
      await settle();
      bus.emit(rootsFrame("/A", "0", bus.streams[0].revision));
      await settle();
      const next = rootsFrame("/B", "1", bus.streams[0].revision);
      bus.emit(next);
      await settle();
      expect(store.getState().current_project.workspaceRoots).toEqual(["/B"]);
      expect(selectBusProjection(store.getState(), rootsInterest)).toEqual(
        next.payload,
      );
      expect(bus.streams).toHaveLength(1);
      expect(bus.streams[0].signal?.aborted).toBe(false);
      expect(bus.controls).toHaveLength(1);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("reconnects immediately when native host config reports backend readiness", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const store = setUpStore({
      config: {
        host: "ide",
        backendReady: false,
        connectionStatus: "starting",
        lspPort: 0,
        themeProps: {},
      },
    });
    const send = vi.fn<(message: Record<string, unknown>) => void>();
    send.mockImplementationOnce(() => {
      throw new Error("Native transport unavailable");
    });
    vi.stubGlobal("refactIntellijEventBusV1", {
      send,
      subscribe: () => () => undefined,
    });
    const openCount = () =>
      send.mock.calls.filter(([message]) => message.type === "eventBus/ready")
        .length;
    store.dispatch(startEventBus());
    try {
      await Promise.resolve();
      expect(openCount()).toBe(1);
      expect(store.getState().eventBus.error?.message).toBe(
        "Waiting to reconnect to event bus",
      );
      store.dispatch(updateConfig({ connectionStatus: "starting" }));
      expect(openCount()).toBe(1);
      store.dispatch(
        updateConfig({ backendReady: true, connectionStatus: "ready" }),
      );
      expect(openCount()).toBe(2);
      store.dispatch(
        updateConfig({ backendReady: true, connectionStatus: "ready" }),
      );
      expect(openCount()).toBe(2);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("keeps the native host stream and publishes the first workspace roots", async () => {
    const { bus, store, settle } = setup();
    store.dispatch(updateConfig({ host: "ide" }));
    store.dispatch(
      setCurrentProjectInfo({ name: "host", projectRoot: "/host" }),
    );
    const host = vi.fn<(message: Record<string, unknown>) => void>();
    let receive: (message: unknown) => void = () => undefined;
    vi.stubGlobal("refactIntellijEventBusV1", {
      send: host,
      subscribe: (callback: typeof receive) => {
        receive = callback;
        return () => {
          receive = () => undefined;
        };
      },
    });
    const projection = () =>
      selectBusProjection(store.getState(), rootsInterest);
    applyRoots(store);
    store.dispatch(startEventBus());
    try {
      const ready = host.mock.calls.at(0)?.[0];
      const openId = ready?.openId;
      expect(typeof openId).toBe("number");
      expect(ready).toEqual({ type: "eventBus/ready", openId });
      const session = {
        openId,
        sessionId: 1,
        attachmentGeneration: 0,
      };
      const publish = (payload: BusFrame) =>
        receive({ type: "eventBus/frame", ...session, payload });
      receive({ type: "eventBus/opened", ...session });
      publish({
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: "native-connection",
          identity: {
            kind: "worker",
            instance_id: "native",
            project_id: PROJECT,
          },
          heartbeat_interval_ms: 15000,
          heartbeat_deadline_ms: 45000,
        },
      });
      await settle();
      publish({
        v: 1,
        topic: "_bus",
        type: "subscription_ack",
        payload: { request_id: 1, subscription_revision: 1 },
      });
      const initial = rootsFrame("/native", "0", 1);
      publish(initial);
      await settle();
      expect(projection()).toEqual(initial.payload);
      const later = rootsFrame("/native-later", "1", 1);
      publish(later);
      await settle();
      expect(projection()).toEqual(later.payload);
      const eventBusMessages = host.mock.calls
        .map<unknown>(([message]) => message)
        .filter(
          (message) =>
            isRecord(message) &&
            typeof message.type === "string" &&
            message.type.startsWith("eventBus/"),
        );
      expect(eventBusMessages).toEqual([
        { type: "eventBus/ready", openId: session.openId },
        {
          type: "eventBus/control",
          ...session,
          connectionId: "native-connection",
          payload: { request_id: 1, replace: [rootsKey] },
        },
      ]);
      expect(bus.streams).toHaveLength(0);
    } finally {
      store.dispatch(stopEventBus());
      vi.unstubAllGlobals();
    }
  });

  it.each(["dashboard", "routed workspace"])(
    "leaves %s connections under their existing transport ownership",
    async (surface) => {
      const { bus, store, settle } = setup();
      store.dispatch(
        updateConfig(
          surface === "dashboard"
            ? { surface: "dashboard" }
            : { lspUrl: `http://fixture.test/p/${PROJECT}` },
        ),
      );
      applyRoots(store);
      store.dispatch(startEventBus());
      try {
        await settle();
        bus.emit(rootsFrame("/old-project", "0", bus.streams[0].revision));
        await settle();
        const next = rootsFrame("/new-project", "1", bus.streams[0].revision);
        bus.emit(next);
        await settle();
        expect(selectBusProjection(store.getState(), rootsInterest)).toEqual(
          next.payload,
        );
        expect(bus.streams).toHaveLength(1);
        expect(bus.streams[0].signal?.aborted).toBe(false);
        expect(bus.controls).toHaveLength(1);
      } finally {
        store.dispatch(stopEventBus());
      }
    },
  );

  it("reports a revoked chat only on its key and continues streaming the other chat without another GET", async () => {
    const { bus, store, settle } = setup();
    const subscribe = (chat_id: string) => {
      const onFrame = vi.fn();
      store.dispatch(
        subscribeToBus({ topic: "chat.thread", chat_id }, onFrame),
      );
      return onFrame;
    };
    const a = subscribe("a");
    const b = subscribe("b");
    store.dispatch(startEventBus());
    try {
      await settle();
      for (const chat_id of ["a", "b"])
        bus.chat({ type: "snapshot", chat_id }, "0");
      await settle();
      bus.emit({
        v: 1,
        topic: "_bus",
        type: "topic_error",
        payload: { ...busKey("a"), code: "revoked" },
      });
      await settle();
      bus.chat({ type: "delta", chat_id: "b" }, "1");
      await settle();
      expect(a).toHaveBeenCalledTimes(2);
      expect(a).toHaveBeenLastCalledWith(
        expect.objectContaining({
          type: "unavailable",
          payload: { code: "revoked" },
        }),
      );
      expect(b).toHaveBeenCalledTimes(2);
      expect(b).toHaveBeenLastCalledWith(
        expect.objectContaining({ type: "delta", seq: "1" }),
      );
      expect(store.getState().eventBus).toMatchObject({
        status: "connected",
        byKey: {
          [topicKeyId(busKey("a"))]: {
            error: { code: "revoked", status: 403 },
          },
          [topicKeyId(busKey("b"))]: { ready: true },
        },
      });
      expect(
        bus.fetchMock.mock.calls.filter(
          ([, opts]) => !opts?.method || opts.method === "GET",
        ),
      ).toHaveLength(1);
    } finally {
      store.dispatch(stopEventBus());
    }
  });

  it("exposes a connection failure separately while preserving cached projections", async () => {
    const { bus, store, settle } = setup();
    const view = renderHook(
      () => ({
        connection: useBusConnection(),
        roots: useBusProjection<{ paths: string[] }>({
          topic: "workspace.roots",
        }),
      }),
      {
        wrapper: ({ children }) => (
          <Provider store={store}>{children}</Provider>
        ),
      },
    );
    try {
      await act(async () => {
        store.dispatch(startEventBus());
        await settle();
        bus.emit({
          ...bus.meta("unused", "0"),
          v: 1,
          topic: "workspace.roots",
          scope: { kind: "project", project_id: PROJECT },
          type: "snapshot",
          payload: { paths: ["/project"] },
        });
        await settle();
      });
      expect(view.result.current.roots.data).toEqual({ paths: ["/project"] });
      await act(async () => {
        bus.end();
        await settle();
      });
      expect(view.result.current.connection).toMatchObject({
        status: "reconnecting",
        error: { message: "Waiting to reconnect to event bus" },
      });
      expect(view.result.current.roots).toMatchObject({
        isError: false,
        error: undefined,
        data: { paths: ["/project"] },
      });
    } finally {
      view.unmount();
      store.dispatch(stopEventBus());
    }
  });
  it("never exposes the previous engine's projections or connection under a new endpoint", async () => {
    const { bus, store, settle } = setup();
    store.dispatch(subscribeToBus(rootsInterest, vi.fn()));
    store.dispatch(startEventBus());
    try {
      await settle();
      bus.emit(rootsFrame("/engine-a", "0", bus.streams[0].revision));
      await settle();
      expect(selectBusProjection(store.getState(), rootsInterest)).toEqual({
        workspace_roots: ["/engine-a"],
        project_root: null,
      });
      expect(store.getState().eventBus.status).toBe("connected");
      const leaks: unknown[] = [];
      const unsubscribe = store.subscribe(() => {
        const state = store.getState();
        if (state.config.lspUrl !== "http://replacement.test") return;
        const { status, identity } = state.eventBus;
        const roots = selectBusProjection(state, rootsInterest);
        if (status === "connected" || identity !== undefined || roots)
          leaks.push({ status, identity, roots });
      });
      store.dispatch(updateConfig({ lspUrl: "http://replacement.test" }));
      unsubscribe();
      expect(leaks).toEqual([]);
      expect(store.getState().eventBus.byKey).toEqual({});
      store.dispatch(updateConfig({ shiftEnterToSubmit: true }));
      await settle();
      expect(bus.streams).toHaveLength(2);
    } finally {
      store.dispatch(stopEventBus());
    }
  });
});
