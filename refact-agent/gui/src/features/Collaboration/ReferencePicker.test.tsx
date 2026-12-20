import { readFileSync } from "node:fs";
import { join } from "node:path";
import type { ComponentProps } from "react";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { coreBusFixture } from "../../__tests__/coreBusFixture";
import { setUpStore, type AppStore } from "../../app/store";
import { Markdown } from "../../components/Markdown";
import { InternalLinkProvider } from "../../contexts/InternalLinkContext";
import type { ChatEventEnvelope } from "../../services/refact/chatSubscription";
import { chatAccessDenied } from "../../services/refact/eventBus/account";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { workspaceExample } from "../../services/refact/pythonWorkspace.fixture";
import type { TrajectoryMeta } from "../../services/refact/trajectories";
import { parseArtifactLink } from "../../utils/artifactLinks";
import { server } from "../../utils/mockServer";
import { render, screen, within } from "../../utils/test-utils";
import { activityTestConfig } from "../Workspace/activitySse.fixture";
import { applyChatEvent } from "../Chat";
import { updateConfig } from "../Config/configSlice";
import { hydrateHistoryFromMeta } from "../History/historySlice";
import { ReferencePicker, type Reference } from "./ReferencePicker";
import {
  committedMessages,
  insertReference,
  parseReferenceLink,
  referenceFromEventTarget,
  referenceMarkdown,
} from "./referenceMarkdown";
import type { Snapshot } from "./types";

const CHAT = "chat-1";
const me = { id: "acc-me", name: "Me", kind: "user" as const };
const bob = { id: "acc-bob", name: "Bob", kind: "user" as const };

function snapshot(overrides: Partial<Snapshot> = {}): Snapshot {
  return {
    chat_id: CHAT,
    revision: 3,
    me,
    members: [me, bob],
    agents: [
      {
        id: "agent-fern",
        name: "fern-27",
        kind: "agent",
        status: "running",
        summary: "inspecting eval.py",
      },
    ],
    threads: [],
    reactions: [],
    decisions: [
      {
        id: "dec-1",
        message_id: "m-1",
        body: "Evaluate the 16:50 checkpoint",
        author: bob,
        sources: ["m-1"],
        scope: "thread",
        status: "accepted",
        created_at_ms: 2,
      },
    ],
    questions: [],
    assignments: [],
    presence: [],
    runs: [],
    ...overrides,
  };
}

function chatSnapshot(): ChatEventEnvelope {
  return {
    chat_id: CHAT,
    seq: "0",
    type: "snapshot",
    thread: {
      id: CHAT,
      title: "Heavy2",
      model: "",
      mode: "AGENT",
      tool_use: "agent",
      boost_reasoning: false,
      context_tokens_cap: null,
      include_project_info: true,
      is_title_generated: false,
    },
    runtime: {
      state: "idle",
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    messages: [
      { role: "user", message_id: "m-1", content: "Which checkpoint?" },
      {
        role: "assistant",
        message_id: "m-2",
        content:
          "Checkpoint 16:50. Details: [report](refact://artifact/chat-1/report.md).",
      },
      { role: "user", content: "row without an id" },
    ],
    background_agents: [],
    goal: {
      content: "Ship the eval fix",
      version: 1,
      active: true,
      status: "active",
      budget: { cooldown_ms: 0, no_progress_token_threshold: 0 },
      progress: {
        turns_used: 0,
        tokens_used: 0,
        started_at_ms: 0,
        no_progress_turns: 0,
        last_nudge_at_ms: 0,
      },
      attempts: [],
      events: [],
    },
  } as ChatEventEnvelope;
}

function meta(
  id: string,
  title: string,
  extra: Partial<TrajectoryMeta> = {},
): TrajectoryMeta {
  return {
    id,
    title,
    created_at: "2024-01-01T00:00:00Z",
    updated_at: "2024-01-02T00:00:00Z",
    model: "",
    mode: "AGENT",
    message_count: 3,
    total_lines_added: 0,
    total_lines_removed: 0,
    tasks_total: 0,
    tasks_done: 0,
    tasks_failed: 0,
    ...extra,
  };
}

function setup(props: Partial<ComponentProps<typeof ReferencePicker>> = {}) {
  const store = setUpStore();
  store.dispatch(applyChatEvent(chatSnapshot()));
  store.dispatch(
    hydrateHistoryFromMeta([
      meta(CHAT, "Heavy2", { alias: "self-1" }),
      meta("chat-2", "Secret roadmap", { alias: "oak-12" }),
      meta("chat-task", "Planner", { mode: "TASK_AGENT" }),
      meta("chat-pending", "Draft", { persistence_pending: true }),
    ]),
  );
  const onPick = vi.fn<(ref: Reference) => void>();
  const view = render(
    <ReferencePicker
      snapshot={snapshot()}
      chatId={CHAT}
      messageId="m-1"
      onPick={onPick}
      {...props}
    />,
    { store },
  );
  return { ...view, store, onPick };
}

async function openPicker(user: ReturnType<typeof setup>["user"]) {
  await user.click(screen.getByRole("button", { name: "Insert reference" }));
  return screen.getByRole("dialog", { name: "Insert reference" });
}

let frames: NonNullable<Parameters<typeof coreBusFixture>[0]>;
let bus: ReturnType<typeof coreBusFixture>;
const busStores = new Set<AppStore>();

beforeEach(() => {
  frames = [
    {
      topic: "python.workspace",
      chat_id: CHAT,
      payload: {
        ...workspaceExample,
        chat_id: CHAT,
        artifacts: [
          {
            path: "/python/artifacts/plots/loss curve.png",
            rel_path: "plots/loss curve.png",
            bytes: 10,
            modified_at_ms: 5,
          },
        ],
      },
    },
  ];
  bus = coreBusFixture(frames);
  server.use(...bus.handlers);
});

afterEach(() => {
  for (const store of busStores) store.dispatch(stopEventBus());
  busStores.clear();
  bus.close();
});

const workspaceSubscriptions = () =>
  bus.controls
    .flatMap((control) => control.replace ?? [])
    .filter(({ topic }) => topic === "python.workspace");

describe("referenceMarkdown", () => {
  it("links typed targets through existing internal links with neutral labels", () => {
    expect(
      referenceMarkdown({
        kind: "message",
        id: "m-2",
        chatId: CHAT,
        label: "Message 2 (assistant)",
      }),
    ).toBe('[Message 2 (assistant)](refact://chat/chat-1 "message m-2")');
    expect(
      referenceMarkdown({
        kind: "decision",
        id: "dec-1",
        chatId: CHAT,
        label: "Decision by Bob (accepted)",
      }),
    ).toBe(
      '[Decision by Bob (accepted)](refact://chat/chat-1 "decision dec-1")',
    );
    expect(
      referenceMarkdown({ kind: "chat", id: "chat-2", label: "Chat oak-12" }),
    ).toBe('[Chat oak-12](refact://chat/chat-2 "chat chat-2")');
    expect(
      referenceMarkdown({
        kind: "goal",
        id: CHAT,
        chatId: CHAT,
        label: "Goal (active)",
      }),
    ).toBe('[Goal (active)](refact://chat/chat-1 "goal chat-1")');
    const artifact = referenceMarkdown({
      kind: "artifact",
      id: "plots/loss curve.png",
      chatId: CHAT,
      label: "loss curve.png",
    });
    expect(artifact).toBe(
      "[loss curve.png](refact://artifact/chat-1/plots/loss%20curve.png)",
    );
    expect(
      parseArtifactLink("refact://artifact/chat-1/plots/loss%20curve.png"),
    ).toEqual({ chatId: CHAT, relPath: "plots/loss curve.png" });
  });

  it("keeps members and agents as plain mention tokens", () => {
    expect(
      referenceMarkdown({ kind: "member", id: "acc-bob", label: "Bob" }),
    ).toBe("@Bob");
    expect(
      referenceMarkdown({ kind: "agent", id: "agent-fern", label: "fern-27" }),
    ).toBe("@fern-27");
  });

  it("neutralises hostile labels and refuses unsafe targets", () => {
    const hostile = referenceMarkdown({
      kind: "chat",
      id: "chat-2",
      label: "x](javascript:alert(1)) @Bob\n# `code` *bold* $x$",
    });
    expect(hostile).not.toContain("@");
    expect(hostile).not.toContain("\n");
    expect(
      hostile.startsWith("[x\\](javascript:alert(1)) Bob \\# \\`code\\`"),
    ).toBe(true);
    // Not a valid internal chat id: inert escaped text, no link at all.
    expect(
      referenceMarkdown({ kind: "chat", id: "../other", label: "Chat [x]" }),
    ).toBe("Chat \\[x\\]");
    expect(
      referenceMarkdown({
        kind: "message",
        id: "m-1",
        label: "Message 1 (user)",
      }),
    ).toBe("Message 1 (user)");
    expect(
      referenceMarkdown({
        kind: "artifact",
        id: "../secret.txt",
        chatId: CHAT,
        label: "secret.txt",
      }),
    ).toBe("secret.txt");
    // Odd ids keep the chat link but drop the typed title.
    expect(
      referenceMarkdown({
        kind: "message",
        id: 'm "1"',
        chatId: CHAT,
        label: "Message 1 (user)",
      }),
    ).toBe("[Message 1 (user)](refact://chat/chat-1)");
  });

  it("renders as one internal link that uses the existing navigation", async () => {
    const store = setUpStore();
    store.dispatch(updateConfig({ host: "vscode" }));
    const onInternalLink = vi.fn(() => true);
    const markdown = [
      referenceMarkdown({
        kind: "message",
        id: "m-2",
        chatId: CHAT,
        label: "x](javascript:alert(1)) Message 2",
      }),
    ].join(" ");
    const { user } = render(
      <InternalLinkProvider onInternalLink={onInternalLink}>
        <Markdown>{markdown}</Markdown>
      </InternalLinkProvider>,
      { store },
    );
    const links = screen.getAllByRole("link");
    expect(links).toHaveLength(1);
    expect(links[0]).toHaveAttribute("href", "refact://chat/chat-1");
    expect(links[0]).toHaveAttribute("title", "message m-2");
    expect(parseReferenceLink("refact://chat/chat-1", "message m-2")).toEqual({
      kind: "message",
      id: "m-2",
      chatId: CHAT,
    });
    expect(referenceFromEventTarget(links[0])).toEqual({
      kind: "message",
      id: "m-2",
      chatId: CHAT,
    });
    await user.click(links[0]);
    expect(onInternalLink).toHaveBeenCalledWith(
      "refact://chat/chat-1",
      undefined,
    );
  });

  it("parses only well-formed reference links", () => {
    expect(parseReferenceLink("refact://chat/chat-2")).toEqual({
      kind: "chat",
      id: "chat-2",
      chatId: "chat-2",
    });
    expect(
      parseReferenceLink("refact://chat/chat-2", "goal chat-3"),
    ).toBeNull();
    expect(parseReferenceLink("refact://chat/chat-2", "unknown")).toEqual({
      kind: "chat",
      id: "chat-2",
      chatId: "chat-2",
    });
    expect(
      parseReferenceLink("refact://artifact/chat-1/plots/a%20b.png"),
    ).toEqual({ kind: "artifact", id: "plots/a b.png", chatId: CHAT });
    expect(parseReferenceLink("refact://chat/../x", "message m-1")).toBeNull();
    expect(parseReferenceLink("https://example.com", "message m-1")).toBeNull();
    expect(referenceFromEventTarget(null)).toBeNull();
  });

  it("inserts at the caret with word spacing", () => {
    expect(insertReference("see now", 3, 3, "[x](refact://chat/a)")).toEqual({
      text: "see [x](refact://chat/a) now",
      caret: 24,
    });
    expect(insertReference("", 0, 0, "@Bob")).toEqual({
      text: "@Bob ",
      caret: 5,
    });
    expect(insertReference("pick X here", 5, 6, "ref")).toEqual({
      text: "pick ref here",
      caret: 8,
    });
  });

  it("only offers committed user and assistant rows", () => {
    const rows = [
      { role: "user", message_id: "a", content: "hello" },
      { role: "tool", message_id: "t", content: "out" },
      {
        role: "assistant",
        message_id: "b",
        content: [{ type: "text", text: "hi" }],
      },
      {
        role: "user",
        message_id: "d",
        content: "deferred",
        deferred_history_row: true,
      },
      { role: "user", content: "no id" },
      { role: "assistant", message_id: "c", content: "streaming…" },
    ];
    expect(committedMessages(rows, false).map((row) => row.id)).toEqual([
      "a",
      "b",
      "c",
    ]);
    expect(committedMessages(rows, true).map((row) => row.id)).toEqual([
      "a",
      "b",
    ]);
    expect(committedMessages(rows, true)[1]).toMatchObject({
      role: "assistant",
      position: 2,
      preview: "hi",
    });
  });
});

describe("ReferencePicker", () => {
  it("opens from a compact icon with an exact name, popup state and hint", async () => {
    const { user } = setup();
    const trigger = screen.getByRole("button", { name: "Insert reference" });
    expect(trigger).toHaveTextContent("");
    expect(trigger.querySelector("svg")).not.toBeNull();
    expect(trigger).toHaveAttribute("aria-haspopup", "dialog");
    expect(trigger).toHaveAttribute("aria-expanded", "false");
    expect(trigger).not.toHaveAttribute("aria-controls");
    act(() => trigger.focus());
    expect(await screen.findByRole("tooltip")).toHaveTextContent(
      "Insert reference",
    );
    const dialog = await openPicker(user);
    expect(trigger).toHaveAttribute("aria-expanded", "true");
    expect(trigger).toHaveAttribute("aria-controls", dialog.id);
  });

  it("keeps its hint closed while the picker is open", async () => {
    const { user } = setup();
    const trigger = screen.getByRole("button", { name: "Insert reference" });
    await user.hover(trigger);
    expect(await screen.findByRole("tooltip")).toHaveTextContent(
      "Insert reference",
    );
    await openPicker(user);
    await user.pointer([
      { target: trigger, coords: { x: 3, y: 3 } },
      { target: trigger, coords: { x: 5, y: 3 } },
    ]);
    await new Promise((resolve) => setTimeout(resolve, 400));
    expect(screen.queryByRole("tooltip")).toBeNull();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(trigger).toHaveFocus();
  });

  it("lists every accessible reference kind", async () => {
    const { user } = setup();
    const dialog = within(await openPicker(user));
    const names = dialog
      .getAllByRole("option")
      .map((option) => option.textContent ?? "");
    expect(names.some((name) => name.startsWith("Bob"))).toBe(true);
    expect(names).not.toContain("Me");
    expect(names.some((name) => name.startsWith("fern-27"))).toBe(true);
    expect(names).toContain(
      "Message 2 (assistant)Checkpoint 16:50. Details: [report](refact://artifact/chat-1/report.md).",
    );
    expect(
      names.some((name) => name.startsWith("Message 1 (user)Thread anchor")),
    ).toBe(true);
    expect(names.some((name) => name.includes("row without an id"))).toBe(
      false,
    );
    expect(
      names.some((name) => name.startsWith("Decision by Bob (accepted)")),
    ).toBe(true);
    expect(names.some((name) => name.startsWith("Goal (active)"))).toBe(true);
    expect(names.some((name) => name.startsWith("Chat oak-12"))).toBe(true);
    expect(names.some((name) => name.includes("Planner"))).toBe(false);
    expect(names.some((name) => name.includes("Draft"))).toBe(false);
    expect(names.some((name) => name.startsWith("Chat self-1"))).toBe(false);
    expect(names.some((name) => name.startsWith("report.md"))).toBe(true);
  });

  it("subscribes to this chat's artifacts only while open and links them", async () => {
    const store = setUpStore({ config: activityTestConfig });
    busStores.add(store);
    store.dispatch(applyChatEvent(chatSnapshot()));
    const onPick = vi.fn<(ref: Reference) => void>();
    const { user } = render(
      <ReferencePicker
        snapshot={snapshot()}
        chatId={CHAT}
        messageId="m-1"
        onPick={onPick}
      />,
      { store },
    );
    act(() => {
      store.dispatch(startEventBus());
    });
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(workspaceSubscriptions()).toEqual([]);
    await openPicker(user);
    const artifact = await screen.findByRole("option", {
      name: /^loss curve\.png/,
    });
    expect(workspaceSubscriptions()).toContainEqual(
      expect.objectContaining({
        scope: expect.objectContaining({ chat_id: CHAT }) as unknown,
      }),
    );
    await user.click(artifact);
    const picked = onPick.mock.calls[0][0];
    expect(picked).toEqual({
      kind: "artifact",
      id: "plots/loss curve.png",
      chatId: CHAT,
      label: "loss curve.png",
    });
    expect(referenceMarkdown(picked)).toBe(
      "[loss curve.png](refact://artifact/chat-1/plots/loss%20curve.png)",
    );
  });

  it("hands a member to the owner as a typed mention without any request", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const { user, onPick } = setup();
    await openPicker(user);
    await user.click(screen.getByRole("option", { name: /^Bob/ }));
    expect(onPick).toHaveBeenCalledWith({
      kind: "member",
      id: "acc-bob",
      label: "Bob",
    });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(
      screen.getByRole("button", { name: "Insert reference" }),
    ).toHaveFocus();
    await openPicker(user);
    await user.click(screen.getByRole("option", { name: /^fern-27/ }));
    expect(onPick).toHaveBeenLastCalledWith({
      kind: "agent",
      id: "agent-fern",
      label: "fern-27",
    });
    expect(fetchSpy).not.toHaveBeenCalled();
    fetchSpy.mockRestore();
  });

  it("searches and picks with the keyboard", async () => {
    const { user, onPick } = setup();
    await openPicker(user);
    const search = screen.getByRole("combobox", { name: "Search references" });
    expect(search).toHaveFocus();
    await user.type(search, "message");
    const options = screen.getAllByRole("option");
    expect(options).toHaveLength(2);
    expect(options[0]).toHaveAttribute("aria-selected", "true");
    await user.keyboard("{ArrowDown}{Enter}");
    const picked = onPick.mock.calls[0][0];
    expect(picked).toEqual({
      kind: "message",
      id: "m-1",
      chatId: CHAT,
      label: "Message 1 (user)",
    });
    expect(referenceMarkdown(picked)).toBe(
      '[Message 1 (user)](refact://chat/chat-1 "message m-1")',
    );
    expect(referenceMarkdown(picked)).not.toContain("Which checkpoint");
  });

  it("never copies a chat title or decision text into the inserted reference", async () => {
    const { user, onPick } = setup();
    await openPicker(user);
    const search = screen.getByRole("combobox", { name: "Search references" });
    await user.type(search, "roadmap");
    expect(screen.getAllByRole("option")).toHaveLength(1);
    await user.keyboard("{Enter}");
    const chat = onPick.mock.calls[0][0];
    expect(chat).toEqual({ kind: "chat", id: "chat-2", label: "Chat oak-12" });
    expect(referenceMarkdown(chat)).not.toContain("roadmap");

    await openPicker(user);
    await user.type(
      screen.getByRole("combobox", { name: "Search references" }),
      "checkpoint decision",
    );
    await user.keyboard("{Enter}");
    const decision = onPick.mock.calls[1][0];
    expect(decision).toEqual({
      kind: "decision",
      id: "dec-1",
      chatId: CHAT,
      label: "Decision by Bob (accepted)",
    });
    expect(referenceMarkdown(decision)).not.toContain("16:50");
  });

  it("closes on Escape and returns focus to the trigger", async () => {
    const { user, onPick } = setup();
    await openPicker(user);
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(
      screen.getByRole("button", { name: "Insert reference" }),
    ).toHaveFocus();
    expect(onPick).not.toHaveBeenCalled();
  });

  it("drops chats as soon as access is revoked", async () => {
    const { user, store } = setup();
    await openPicker(user);
    expect(screen.getByRole("option", { name: /^Chat oak-12/ })).toBeVisible();
    act(() => {
      store.dispatch(chatAccessDenied({ id: "chat-2" }));
    });
    expect(screen.queryByRole("option", { name: /^Chat oak-12/ })).toBeNull();
  });

  it("ignores a snapshot that belongs to another chat", async () => {
    const { user } = setup({ snapshot: snapshot({ chat_id: "chat-9" }) });
    await openPicker(user);
    expect(screen.queryByRole("option", { name: /^Bob/ })).toBeNull();
    expect(screen.queryByRole("option", { name: /^Decision/ })).toBeNull();
    expect(
      screen.getByRole("option", { name: /^Message 2 \(assistant\)/ }),
    ).toBeVisible();
  });

  it("closes on Escape from the trigger without reaching the surrounding pane", async () => {
    const outer = vi.fn<(key: string) => void>();
    const store = setUpStore();
    store.dispatch(applyChatEvent(chatSnapshot()));
    const { user } = render(
      <div onKeyDown={(event) => outer(event.key)}>
        <ReferencePicker
          snapshot={snapshot()}
          chatId={CHAT}
          messageId="m-1"
          onPick={vi.fn()}
        />
      </div>,
      { store },
    );
    await openPicker(user);
    await user.keyboard("{Shift>}{Tab}{/Shift}");
    const trigger = screen.getByRole("button", { name: "Insert reference" });
    expect(trigger).toHaveFocus();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(trigger).toHaveFocus();
    expect(outer).not.toHaveBeenCalledWith("Escape");
  });

  it("keeps focus in the search field when the dialog body is clicked", async () => {
    const { user, onPick } = setup();
    const dialog = await openPicker(user);
    const search = screen.getByRole("combobox", { name: "Search references" });
    await user.click(
      within(dialog).getByText(/Inserts a link into your draft/),
    );
    expect(search).toHaveFocus();
    expect(screen.getByRole("dialog")).toBeInTheDocument();
    expect(onPick).not.toHaveBeenCalled();
  });

  it("fits its container and uses readable type tokens", () => {
    const source = readFileSync(
      join(
        process.cwd(),
        "src/features/Collaboration/ReferencePicker.module.css",
      ),
      "utf8",
    );
    const popover = source.slice(
      source.indexOf("\n.popover {"),
      source.indexOf("}", source.indexOf("\n.popover {")),
    );
    // Sized by the thread pane, not the viewport, so it never overflows it.
    expect(popover).toContain("calc(100cqi - 2 * var(--rf-space-3))");
    expect(popover).toContain("var(--reference-picker-room");
    expect(popover).not.toContain("100vw");
    expect(source).not.toMatch(/font-size:\s*[\d.]+em/);
    expect(source).not.toMatch(/font-weight:\s*\d/);
  });

  it("cannot be opened while disabled", () => {
    setup({ disabled: true });
    expect(
      screen.getByRole("button", { name: "Insert reference" }),
    ).toBeDisabled();
  });
});
