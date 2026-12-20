import { useEffect, useRef } from "react";
import { act } from "react-dom/test-utils";
import { http, HttpResponse } from "msw";
import {
  cleanup,
  fireEvent,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { EditorView } from "@codemirror/view";
import { QueryStatus } from "@reduxjs/toolkit/query";

import { server } from "../../utils/mockServer";
import {
  createDefaultChatState,
  render as renderWithProviders,
} from "../../utils/test-utils";
import type { AppStore } from "../../app/store";
import { applyChatEvent } from "../Chat/Thread";
import {
  reviewApi,
  type Review,
  type StackManifest,
} from "../../services/refact/review";
import {
  topicKeyId,
  type BusFrame,
  type TopicKey,
} from "../../services/refact/eventBus/protocol";
import {
  requestBusTopicReset,
  startEventBus,
} from "../../services/refact/eventBus/store";
import { updateConfig } from "../Config/configSlice";
import { ReviewChatSurface } from "./ReviewChatSurface";
import { groupReviewFiles, reviewFiles } from "./model";
import { anchor, bytes, candidate, makeReview } from "./reviewFixtures";
import { serveReviewBus, stopReviewBus } from "./reviewTestBus";

HTMLElement.prototype.hasPointerCapture = () => false;
HTMLElement.prototype.scrollIntoView = () => undefined;

let mounts = 0;
const stores: AppStore[] = [];
let bus: ReturnType<typeof serveReviewBus> | undefined;

function render(...args: Parameters<typeof renderWithProviders>) {
  const chat = createDefaultChatState();
  const runtime = chat.threads[chat.current_thread_id];
  runtime.thread.id = "chat-1";
  chat.threads = { "chat-1": runtime };
  chat.current_thread_id = "chat-1";
  chat.open_thread_ids = ["chat-1"];
  const result = renderWithProviders(args[0], {
    ...args[1],
    preloadedState: { chat, ...args[1]?.preloadedState },
  });
  stores.push(result.store);
  bus?.start(result.store);
  return result;
}

afterEach(() => {
  cleanup();
  stores.splice(0).forEach((store) => {
    stopReviewBus(store);
    store.dispatch(reviewApi.util.resetApiState());
  });
  bus = undefined;
});

function ChatProbe() {
  const ref = useRef<HTMLTextAreaElement>(null);
  useEffect(() => {
    mounts += 1;
  }, []);
  return <textarea ref={ref} aria-label="Chat composer" />;
}

type Activity = Record<string, unknown>;

const chatReviewTopic = (variant: "chat" | "stack") => ({
  topic: "review.status" as const,
  resource_id: "chat-1",
  variant,
});

const chatReviewKey = (variant: "chat" | "stack") => {
  const { topic, ...selectors } = chatReviewTopic(variant);
  return topicKeyId({
    topic,
    scope: {
      kind: "project",
      project_id: "project-review-fixture",
      ...selectors,
    },
  });
};

function serveReview(state: {
  review: Review | null;
  stack?: StackManifest;
  deliveries?: unknown[];
  hold?: (key: TopicKey) => boolean;
}) {
  const activity: Activity[] = [];
  bus = serveReviewBus((key) => {
    const { topic, scope } = key;
    if (scope.kind !== "project" || state.hold?.(key)) return;
    if (topic === "review.deliveries") return state.deliveries ?? [];
    if (topic !== "review.status") return;
    if (scope.resource_id === "chat-1" && scope.variant === "chat")
      return state.review;
    if (scope.resource_id === "chat-1" && scope.variant === "stack")
      return state.stack ?? null;
    if (scope.resource_id === state.review?.id && scope.variant === undefined)
      return state.review;
  });
  server.use(
    http.get("*/v1/reviews/r1/files", ({ request }) => {
      const params = new URL(request.url).searchParams;
      const id = params.get("candidate_id") ?? "";
      return HttpResponse.json({
        path: params.get("path"),
        base: bytes(`base ${id}\nline\n`),
        head: bytes(`head ${id}\nline\nmore\n`),
        diff: "",
      });
    }),
    http.post("*/v1/reviews/r1/activity", async ({ request }) => {
      activity.push((await request.json()) as Activity);
      return HttpResponse.json({ ok: true });
    }),
  );
  return activity;
}

function twoCandidateReview(revision = 3): Review {
  const file = {
    path: "src/a.ts",
    base: { digest: "a0", size: 1 },
    head: { digest: "a1", size: 1 },
    base_mode: 1,
    head_mode: 1,
  };
  return makeReview({
    revision,
    candidates: [
      candidate("c1", 1, [file]),
      candidate("c2", 2, [{ ...file, head: { digest: "a2", size: 1 } }]),
    ],
    current_candidate_id: "c2",
  });
}

describe("ReviewChatSurface", () => {
  it("makes no recurring requests or PR sync over five minutes with deliveries pending", async () => {
    const review = {
      ...twoCandidateReview(),
      threads: [
        {
          id: "thread-idle",
          anchors: [],
          annotation_id: null,
          resolved: false,
          contributions: [
            {
              id: "comment-idle",
              thread_id: "thread-idle",
              actor: { kind: "user" as const, id: "user" },
              body: "Waiting for delivery",
              created_at_ms: 1,
              chat_message_id: null,
            },
          ],
        },
      ],
    };
    const delivered = {
      id: "delivery-idle",
      review_id: review.id,
      contribution_id: "comment-idle",
      owner_chat_id: "chat-1",
      delivered: false,
    };
    const state = { review, deliveries: [delivered] };
    const requests: string[] = [];
    const record = ({ request }: { request: Request }) =>
      requests.push(`${request.method} ${new URL(request.url).pathname}`);
    server.events.on("request:start", record);
    server.use(
      http.all("*/v1/reviews/:id/pr-sync", () =>
        HttpResponse.json({ available: false, imported: 0, published: 0 }),
      ),
    );
    vi.useFakeTimers({
      toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval"],
    });
    try {
      serveReview(state);
      render(
        <ReviewChatSurface chatId="chat-1">
          <ChatProbe />
        </ReviewChatSurface>,
      );
      await vi.waitFor(() =>
        expect(
          screen.getByRole("region", { name: "Review canvas" }),
        ).toBeInTheDocument(),
      );
      fireEvent.click(screen.getByRole("radio", { name: /^Discussion/ }));
      await vi.waitFor(() =>
        expect(screen.getByText(/awaiting chat delivery/)).toBeVisible(),
      );
      await vi.waitFor(() =>
        expect(requests).toContain("POST /v1/reviews/r1/activity"),
      );
      const baseline = [...requests];
      expect(bus?.requests).toHaveLength(1);
      expect(
        baseline.filter((path) =>
          /pr-sync|delivery-status|reviews\/by-chat|review-stacks\/by-chat/.test(
            path,
          ),
        ),
      ).toEqual([]);
      for (let i = 0; i < 20; i += 1) {
        await act(async () => {
          bus?.heartbeat();
          await vi.advanceTimersByTimeAsync(15_000);
        });
      }
      expect(requests).toEqual(baseline);
      expect(bus?.requests).toHaveLength(1);
      state.deliveries = [{ ...delivered, delivered: true }];
      bus?.push();
      await vi.waitFor(() =>
        expect(
          screen.queryByText(/awaiting chat delivery/),
        ).not.toBeInTheDocument(),
      );
    } finally {
      vi.useRealTimers();
      server.events.removeListener("request:start", record);
    }
  });

  it("renders compact comment navigation with stable labels, titles and disabled state", async () => {
    serveReview({ review: twoCandidateReview() });
    const { user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await screen.findByRole("region", { name: "Review canvas" });
    await user.click(screen.getByRole("radio", { name: /^Changes/ }));
    for (const name of ["Previous comment", "Next comment"]) {
      const button = screen.getByRole("button", { name });
      expect(button).toHaveAttribute("title", name);
      expect(button).toBeDisabled();
      expect(button).toHaveTextContent("");
      expect(button.querySelector("svg")).not.toBeNull();
    }
  });

  it("observes width, hides the divider in narrow layouts, and disconnects", async () => {
    serveReview({ review: twoCandidateReview() });
    let notify: ResizeObserverCallback | undefined;
    const disconnect = vi.fn();
    const original = globalThis.ResizeObserver;
    globalThis.ResizeObserver = class {
      constructor(private callback: ResizeObserverCallback) {}
      observe(element: Element) {
        if (element.className.includes("surfaceContainer"))
          notify = this.callback;
        return undefined;
      }
      unobserve() {
        return undefined;
      }
      disconnect = disconnect;
    };
    try {
      const { unmount } = render(
        <ReviewChatSurface chatId="chat-1">
          <ChatProbe />
        </ReviewChatSurface>,
      );
      await screen.findByRole("region", { name: "Review canvas" });
      const observer = {} as ResizeObserver;
      const entry = (width: number) => [
        { contentRect: { width } } as ResizeObserverEntry,
      ];
      notify?.(entry(1000), observer);
      await waitFor(() =>
        expect(
          screen.getByRole("separator", { name: "Resize chat" }),
        ).toBeInTheDocument(),
      );
      notify?.(entry(600), observer);
      await waitFor(() =>
        expect(
          screen.queryByRole("separator", { name: "Resize chat" }),
        ).not.toBeInTheDocument(),
      );
      unmount();
      expect(disconnect).toHaveBeenCalled();
    } finally {
      globalThis.ResizeObserver = original;
    }
  });
  it("preserves both trees, reader position and chat draft across focus and width changes", async () => {
    const review = twoCandidateReview();
    review.threads.push({
      id: "unplaced",
      anchors: [],
      annotation_id: null,
      contributions: [],
      resolved: false,
    });
    serveReview({ review });
    let notify: ResizeObserverCallback | undefined;
    const original = globalThis.ResizeObserver;
    globalThis.ResizeObserver = class {
      constructor(private callback: ResizeObserverCallback) {}
      observe(element: Element) {
        if (element.className.includes("surfaceContainer"))
          notify = this.callback;
      }
      unobserve() {
        return undefined;
      }
      disconnect() {
        return undefined;
      }
    };
    try {
      mounts = 0;
      const { user } = render(
        <ReviewChatSurface chatId="chat-1">
          <ChatProbe />
        </ReviewChatSurface>,
      );
      const canvas = await screen.findByRole("region", {
        name: "Review canvas",
      });
      const composer = screen.getByLabelText("Chat composer");
      await user.type(composer, "retained draft");
      const resize = (width: number) =>
        act(
          () =>
            notify?.(
              [{ contentRect: { width } } as ResizeObserverEntry],
              {} as ResizeObserver,
            ),
        );
      resize(390);
      expect(composer).toHaveFocus();
      expect(canvas.closest("[hidden]")).not.toBeNull();
      const canvasSwitch = screen.getByRole("radio", {
        name: "Canvas",
      });
      await user.click(canvasSwitch);
      expect(canvasSwitch).toHaveFocus();
      expect(canvas.closest("[hidden]")).toBeNull();
      const reader = canvas.querySelector<HTMLElement>(
        "[data-review-document]",
      );
      if (!reader) throw new Error("Missing reader");
      reader.scrollTop = 75;
      await user.click(screen.getByRole("radio", { name: "Chat" }));
      resize(1000);
      expect(screen.getByRole("region", { name: "Review canvas" })).toBe(
        canvas,
      );
      expect(screen.getByLabelText("Chat composer")).toBe(composer);
      expect(reader.scrollTop).toBe(75);
      expect(composer).toHaveValue("retained draft");
      expect(mounts).toBe(1);
      resize(390);
      fireEvent(
        window,
        new CustomEvent("refact:review-reveal", {
          detail: { reviewId: "other", candidateId: "c2", path: "src/a.ts" },
        }),
      );
      expect(screen.getByRole("radio", { name: "Chat" })).toBeChecked();
      for (const detail of [
        { reviewId: "r1" },
        { reviewId: "r1", threadId: "missing" },
        {
          reviewId: "r1",
          anchor: { ...anchor("c2", "src/a.ts", "head", 1), status: "stalled" },
        },
        { reviewId: "r1", candidateId: "c2", path: "missing" },
      ]) {
        fireEvent(window, new CustomEvent("refact:review-reveal", { detail }));
        expect(screen.getByRole("radio", { name: "Chat" })).toBeChecked();
      }
      await user.click(composer);
      fireEvent(
        window,
        new CustomEvent("refact:review-reveal", {
          detail: { reviewId: "r1", threadId: "unplaced" },
        }),
      );
      expect(screen.getByRole("radio", { name: "Canvas" })).toBeChecked();
      expect(
        await screen.findByRole("region", { name: "Historical comment" }),
      ).toBeVisible();
      expect(composer).toHaveFocus();
      expect(composer).toHaveValue("retained draft");
      expect(mounts).toBe(1);
      await user.click(screen.getByRole("radio", { name: "Chat" }));
      fireEvent(
        window,
        new CustomEvent("refact:review-reveal", {
          detail: { reviewId: "r1", candidateId: "c2", path: "src/a.ts" },
        }),
      );
      expect(screen.getByRole("radio", { name: "Canvas" })).toBeChecked();
      expect(canvas.closest("[hidden]")).toBeNull();
    } finally {
      globalThis.ResizeObserver = original;
    }
  });
  it("reveals a since-last BASE fallback in Split and allows returning to Unified", async () => {
    const review = twoCandidateReview();
    review.threads = [
      {
        id: "base-thread",
        annotation_id: null,
        anchors: [anchor("c2", "src/a.ts", "base", 1)],
        contributions: [],
        resolved: false,
      },
    ];
    serveReview({ review });
    const { user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await user.click(await screen.findByRole("radio", { name: /^Changes/ }));
    await screen.findByLabelText(/^Head/);
    await user.click(screen.getByRole("radio", { name: "Since last" }));
    await user.click(screen.getByRole("radio", { name: "Unified" }));
    const fallback = await screen.findByRole("button", {
      name: "Comment thread",
    });
    await user.click(fallback);
    await waitFor(() =>
      expect(screen.getByRole("radio", { name: "Split" })).toBeChecked(),
    );
    await user.click(screen.getByRole("radio", { name: "Unified" }));
    await waitFor(() =>
      expect(screen.getByRole("radio", { name: "Unified" })).toBeChecked(),
    );
  });
  it("retains a late resolved draft without focusing it after candidate navigation", async () => {
    serveReview({ review: twoCandidateReview() });
    let release: () => void = () => undefined;
    const ready = new Promise<void>((resolve) => {
      release = resolve;
    });
    let requested = false;
    server.use(
      http.post("*/v1/reviews/r1/anchors", async () => {
        requested = true;
        await ready;
        return HttpResponse.json(anchor("c2", "src/a.ts", "head", 1));
      }),
    );
    const { user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await user.click(await screen.findByRole("radio", { name: /^Changes/ }));
    const head = await screen.findByLabelText(/^Head/);
    head.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "m",
        code: "KeyM",
        ctrlKey: true,
        altKey: true,
        bubbles: true,
      }),
    );
    await waitFor(() => expect(requested).toBe(true));
    await user.click(
      screen.getByRole("combobox", { name: "Candidate revision" }),
    );
    await user.click(await screen.findByRole("option", { name: /#1/ }));
    const chat = screen.getByLabelText("Chat composer");
    await user.click(chat);
    release();
    await waitFor(() =>
      expect(
        screen.queryByLabelText("New comment on src/a.ts"),
      ).not.toBeInTheDocument(),
    );
    await user.click(screen.getByRole("button", { name: "Back to current" }));
    await screen.findByLabelText("New comment on src/a.ts");
    expect(screen.getByLabelText("New comment on src/a.ts")).not.toHaveFocus();
  });
  it("loads the review without waiting for the chat transcript and stays read-only until it arrives", async () => {
    serveReview({ review: twoCandidateReview() });
    const chat = createDefaultChatState();
    const runtime = chat.threads[chat.current_thread_id];
    runtime.thread.id = "chat-1";
    runtime.snapshot_received = false;
    chat.threads = { "chat-1": runtime };
    chat.current_thread_id = "chat-1";
    chat.open_thread_ids = ["chat-1"];
    const { store } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
      { preloadedState: { chat } },
    );
    const canvas = await screen.findByRole("region", {
      name: "Review canvas",
    });
    expect(canvas).toHaveAttribute("data-read-only", "true");
    store.dispatch(
      applyChatEvent({
        chat_id: "chat-1",
        seq: "1",
        type: "snapshot",
        thread: {
          id: "chat-1",
          title: "Test",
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
        background_agents: [],
        messages: [],
      }),
    );
    await waitFor(() =>
      expect(canvas).toHaveAttribute("data-read-only", "false"),
    );
  });

  it("subscribes only the saved chat when a local New Chat draft is also open", async () => {
    serveReview({ review: null });
    render(
      <>
        <ReviewChatSurface chatId="draft:local">
          <ChatProbe />
        </ReviewChatSurface>
        <ReviewChatSurface chatId="chat-1">
          <ChatProbe />
        </ReviewChatSurface>
      </>,
    );
    await waitFor(() => expect(bus?.controls[0]?.replace).toBeDefined());
    const topics = bus?.controls[0]?.replace?.map((key) => topicKeyId(key));
    expect(topics?.sort()).toEqual(
      [chatReviewKey("chat"), chatReviewKey("stack")].sort(),
    );
    expect(screen.getAllByLabelText("Chat composer")).toHaveLength(2);
  });

  it("renders only the chat when the chat owns no review", async () => {
    serveReview({ review: null });
    render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    expect(screen.getByLabelText("Chat composer")).toBeInTheDocument();
    await waitFor(() => expect(bus?.controls[0]?.replace).toHaveLength(2));
    await waitFor(() =>
      expect(
        screen.queryByRole("region", { name: "Review canvas" }),
      ).not.toBeInTheDocument(),
    );
  });

  it("opens the canvas on activation without remounting the chat or moving focus", async () => {
    const state: { review: Review | null } = { review: null };
    serveReview(state);
    mounts = 0;
    const { user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    const composer = screen.getByLabelText("Chat composer");
    await user.click(composer);
    await user.type(composer, "draft in progress");

    state.review = twoCandidateReview();
    bus?.push();
    await screen.findByRole("region", { name: "Review canvas" });

    state.review = {
      ...twoCandidateReview(4),
      annotations: [
        {
          id: "an1",
          kind: "finding",
          title: "Unchecked index",
          body: "May overflow.",
          anchors: [anchor("c2", "src/a.ts", "head", 2)],
          severity: "high",
          confidence: "medium",
          assessment: "supported",
          disposition: "open",
          applicability: "current",
          evidence_ids: [],
          run_id: null,
        },
      ],
    };
    bus?.push();
    expect(mounts).toBe(1);
    expect(screen.getByLabelText("Chat composer")).toBe(composer);
    expect(composer).toHaveFocus();
    expect(composer).toHaveValue("draft in progress");
    await user.click(screen.getByRole("radio", { name: /^Changes/ }));
    expect(await screen.findByText("Unchecked index")).toBeVisible();
  });

  it("discovers a tool-imported stack while mounted from the bus or losing the chat draft", async () => {
    const state: { review: Review | null; stack?: StackManifest } = {
      review: null,
    };
    serveReview(state);
    const manifest: StackManifest = {
      schema_version: 1,
      id: "imported-stack",
      owner_chat_id: "chat-1",
      revision: 1,
      title: "Imported stack",
      repository: "/repo",
      source: { kind: "provided_manifest", reference: "user" },
      root_base_ref: "main",
      root_base_oid: "base",
      scope_choice: {
        scope: "whole",
        selected_member_id: "member-0",
        confirmed: true,
        explicit_request: true,
      },
      members: Array.from({ length: 15 }, (_, index) => ({
        id: `member-${index}`,
        branch_ref: `branch-${index}`,
        parent_member_id: index ? `member-${index - 1}` : null,
        declared_base_ref: index ? `branch-${index - 1}` : "main",
        resolved_base_oid: "base",
        head_oid: "head",
        pr_identity: null,
        review_id: index === 0 ? "r1" : null,
        state: "ready",
        reason: null,
      })),
    };
    const mutations: string[] = [];
    server.use(
      http.post("*/v1/review-stacks/by-chat/chat-1/*", ({ request }) => {
        mutations.push(request.url);
        return HttpResponse.json({ ok: true });
      }),
    );
    mounts = 0;
    render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await waitFor(() => expect(bus?.controls[0]?.replace).toHaveLength(2));
    const composer = screen.getByLabelText("Chat composer");
    fireEvent.change(composer, { target: { value: "draft in progress" } });
    composer.focus();
    expect(
      screen.queryByRole("list", { name: "Stack pull requests" }),
    ).toBeNull();
    state.stack = manifest;
    state.review = twoCandidateReview();
    bus?.push();
    await screen.findByRole("region", { name: "Review canvas" });
    expect(mounts).toBe(1);
    expect(screen.getByLabelText("Chat composer")).toBe(composer);
    expect(composer).toHaveFocus();
    expect(composer).toHaveValue("draft in progress");

    const members = within(
      screen.getByRole("list", { name: "Stack pull requests" }),
    ).getAllByRole("button");
    expect(members).toHaveLength(15);
    members.forEach((member, index) => {
      expect(member).toHaveAccessibleName(
        new RegExp(`^branch-${index}, branch-${index},`),
      );
    });
    expect(mutations).toEqual([]);
  });

  it("reports the historical candidate actually being viewed", async () => {
    const activity = serveReview({ review: twoCandidateReview() });
    const { user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await screen.findByRole("region", { name: "Review canvas" });
    await waitFor(() => expect(activity.at(-1)?.candidate_id).toBe("c2"));
    const revision = screen.getByRole("combobox", {
      name: "Candidate revision",
    });
    await waitFor(() =>
      expect(revision).toHaveTextContent(/^#2 headc200 \(current\)$/),
    );

    await user.click(
      screen.getByRole("combobox", { name: "Candidate revision" }),
    );
    await user.click(await screen.findByRole("option", { name: /#1/ }));

    expect(await screen.findByText(/Historical headc100/)).toBeInTheDocument();
    await waitFor(() => expect(activity.at(-1)?.candidate_id).toBe("c1"));
    expect(activity.at(-1)?.path).toBe("src/a.ts");
    expect(revision).toHaveTextContent(/^#1 headc100$/);
    await user.click(screen.getByRole("button", { name: "Back to current" }));
    await waitFor(() =>
      expect(revision).toHaveTextContent(/^#2 headc200 \(current\)$/),
    );
  });

  it.each(["full", "since_last"] as const)(
    "groups files by their %s comparison status without changing order or entries",
    (mode) => {
      const file = (path: string, base: string, head: string) => ({
        path,
        base: { digest: base, size: 1 },
        head: { digest: head, size: 1 },
        base_mode: 1,
        head_mode: 1,
      });
      const previous = candidate("c1", 1, [
        file("z.ts", "base", "head"),
        file("a.ts", "base", "base"),
      ]);
      const current = candidate("c2", 2, [
        file("z.ts", "base", "head"),
        file("a.ts", "base", "next"),
        file("context.ts", "base", "base"),
      ]);
      const review = makeReview({ candidates: [previous, current] });
      const entries = reviewFiles(review, current, mode, true);
      const groups = groupReviewFiles(entries);
      expect(groups.changed.map((entry) => entry.path)).toEqual(
        mode === "full" ? ["a.ts", "z.ts"] : ["a.ts", "context.ts"],
      );
      expect(groups.unchanged.map((entry) => entry.path)).toEqual(
        mode === "full" ? ["context.ts"] : ["z.ts"],
      );
      expect([...groups.changed, ...groups.unchanged]).toEqual(entries);
      for (const entry of [...groups.changed, ...groups.unchanged]) {
        expect(entries).toContain(entry);
      }
      expect(groupReviewFiles([])).toEqual({ changed: [], unchanged: [] });
    },
  );

  it("shows distinct basenames while retaining full paths and changed-file ordering", async () => {
    const paths = [
      "refact-agent/engine/src/review/api.rs",
      "refact-agent/engine/src/review/model.rs",
      "refact-agent/engine/src/review/storage.rs",
      "refact-agent/engine/src/review/unchanged.rs",
    ];
    const review = makeReview({
      target_reference:
        "https://app.graphite.dev/github/pr/owner/repository/861",
      candidates: [
        candidate(
          "c1",
          1,
          paths.map((path, index) => ({
            path,
            base: { digest: "base", size: 1 },
            head: { digest: index === 3 ? "base" : "head", size: 1 },
            base_mode: 1,
            head_mode: 1,
          })),
        ),
      ],
    });
    serveReview({ review });
    const { user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await user.click(await screen.findByRole("radio", { name: /^Changes/ }));
    const list = await screen.findByRole("list", { name: "Changed files" });
    expect(
      within(list)
        .getAllByRole("button")
        .map((button) => button.getAttribute("aria-label")),
    ).toEqual(paths.slice(0, 3));
    expect(screen.queryByRole("list", { name: "Unchanged files" })).toBeNull();
    for (const path of paths.slice(0, 3)) {
      const button = within(list).getByRole("button", {
        name: path,
      });
      expect(button).toHaveAttribute("title", path);
      expect(
        within(button).getByText(path.split("/").at(-1) ?? "", { exact: true }),
      ).toBeVisible();
      expect(
        within(button).getByText("…/src/review", { exact: true }),
      ).toBeVisible();
    }
    const reference = screen.getByRole("link", {
      name: "app.graphite.dev #861",
    });
    expect(reference).toHaveAttribute("href", review.target_reference);
    expect(reference).toHaveAttribute("title", review.target_reference);
    expect(
      screen.getByLabelText(
        "Base basec10000000, head headc10000000, current candidate c1",
      ),
    ).toHaveTextContent("basec100 → headc100");
    await user.click(
      screen.getByRole("button", { name: "More review options" }),
    );
    await user.click(
      screen.getByRole("menuitem", { name: "Show unchanged files" }),
    );
    expect(
      within(list)
        .getAllByRole("button")
        .map((button) => button.getAttribute("aria-label")),
    ).toEqual(paths.slice(0, 3));
    const unchanged = screen.getByRole("list", { name: "Unchanged files" });
    expect(
      within(unchanged)
        .getAllByRole("button")
        .map((button) => button.getAttribute("aria-label")),
    ).toEqual(paths.slice(3));
    await user.click(within(unchanged).getByRole("button", { name: paths[3] }));
    expect(
      within(unchanged).getByRole("button", { name: paths[3] }),
    ).toHaveAttribute("aria-current", "true");
    await user.click(
      screen.getByRole("button", { name: "More review options" }),
    );
    await user.click(
      screen.getByRole("menuitem", { name: "Hide unchanged files" }),
    );
    expect(screen.queryByRole("list", { name: "Unchanged files" })).toBeNull();
    expect(
      screen.queryByRole("heading", { name: "Unchanged files" }),
    ).toBeNull();
  });

  it("keeps the last loaded review read-only on bus reconnect", async () => {
    let holdReview = false;
    const state = {
      review: twoCandidateReview(),
      hold: ({ topic, scope }: TopicKey) =>
        holdReview &&
        topic === "review.status" &&
        scope.kind === "project" &&
        scope.variant === "chat",
    };
    serveReview(state);
    if (!bus) throw new Error("Missing Review fixture");
    const feed = bus;
    const commentCalls: Activity[] = [];
    server.use(
      http.post("*/v1/reviews/r1/anchors", () =>
        HttpResponse.json(anchor("c2", "src/a.ts", "head", 1)),
      ),
      http.post("*/v1/reviews/r1/comments", async ({ request }) => {
        commentCalls.push((await request.json()) as Activity);
        return HttpResponse.json(state.review);
      }),
    );
    mounts = 0;
    const { store, user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    const canvas = await screen.findByRole("region", {
      name: "Review canvas",
    });
    await waitFor(() =>
      expect(canvas).toHaveAttribute("data-read-only", "false"),
    );
    await user.click(screen.getByRole("radio", { name: /^Changes/ }));
    fireEvent.keyDown(await screen.findByLabelText(/^Head/), {
      key: "m",
      code: "KeyM",
      ctrlKey: true,
      altKey: true,
    });
    const draft = await screen.findByLabelText("New comment on src/a.ts");
    await user.type(draft, "unsent review draft");
    const submit = () => screen.getByRole("button", { name: "Comment" });
    const form = draft.closest("form");
    if (!form) throw new Error("Missing Review comment form");
    expect(submit()).toBeEnabled();
    let draftText = "unsent review draft";
    const expectRetainedReadOnly = () => {
      expect(screen.getByRole("region", { name: "Review canvas" })).toBe(
        canvas,
      );
      expect(canvas).toHaveAttribute("data-read-only", "true");
      const retainedDraft = screen.getByLabelText("New comment on src/a.ts");
      expect(retainedDraft).toBe(draft);
      expect(retainedDraft).toHaveValue(draftText);
      expect(submit()).toBeDisabled();
      fireEvent.keyDown(draft, { key: "Enter", ctrlKey: true });
      fireEvent.submit(form);
      expect(commentCalls).toEqual([]);
      expect(mounts).toBe(1);
    };

    holdReview = true;
    const controls = feed.controls.length;
    const requests = feed.requests.length;
    feed.disconnect();
    expect(
      await screen.findByText(/Showing the last loaded state read-only/),
    ).toBeVisible();
    await waitFor(() => expect(feed.requests.length).toBeGreaterThan(requests));
    expect(feed.controls).toHaveLength(controls);
    expectRetainedReadOnly();
    await user.type(draft, " edited offline");
    draftText += " edited offline";
    expectRetainedReadOnly();

    const ack = feed.holdNextControl();
    try {
      feed.recover();
      await waitFor(() => expect(feed.controls).toHaveLength(controls + 1));
      expect(store.getState().eventBus.status).toBe("reconnecting");
      expectRetainedReadOnly();
      const interests = feed.controls.at(-1)?.replace;
      const chatInterest = interests?.find(
        ({ topic, scope }) =>
          topic === "review.status" &&
          scope.kind === "project" &&
          scope.resource_id === "chat-1" &&
          scope.variant === "chat",
      );
      expect(chatInterest).toBeDefined();
      expect(chatInterest?.cursor).toBeUndefined();
      ack();
      await waitFor(() => {
        expect(store.getState().eventBus.status).toBe("connected");
        expect(canvas).toHaveAttribute("data-read-only", "true");
      });
      expectRetainedReadOnly();
    } finally {
      ack();
    }

    holdReview = false;
    state.review = { ...state.review, revision: state.review.revision + 1 };
    feed.push();
    await waitFor(() =>
      expect(
        screen.getByRole("region", { name: "Review canvas" }),
      ).toHaveAttribute("data-read-only", "false"),
    );
    expect(screen.getByRole("region", { name: "Review canvas" })).toBe(canvas);
    expect(screen.getByLabelText("New comment on src/a.ts")).toBe(draft);
    expect(draft).toHaveValue(draftText);
    expect(commentCalls).toEqual([]);
    expect(submit()).toBeEnabled();
    await user.click(submit());
    await waitFor(() => expect(commentCalls).toHaveLength(1));
    expect(commentCalls[0]).toMatchObject({
      body: draftText,
      expected_revision: state.review.revision,
    });
  });

  it("does not render a chat cut before the exact stack mode is known", async () => {
    let holdStack = true;
    const feedState = {
      review: twoCandidateReview(),
      hold: ({ scope }: TopicKey) =>
        holdStack && scope.kind === "project" && scope.variant === "stack",
    };
    serveReview(feedState);
    if (!bus) throw new Error("Missing Review fixture");
    const feed = bus;
    const { store } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await waitFor(() => {
      expect(store.getState().eventBus.status).toBe("connected");
      expect(
        Object.values(store.getState().eventBus.byKey).some(
          (entry) =>
            entry?.ready &&
            entry.frame?.scope.kind === "project" &&
            entry.frame.scope.variant === "chat",
        ),
      ).toBe(true);
      expect(
        screen.queryByRole("region", { name: "Review canvas" }),
      ).toBeNull();
    });
    holdStack = false;
    feed.push();
    expect(
      await screen.findByRole("region", { name: "Review canvas" }),
    ).toHaveAttribute("data-read-only", "false");
  });

  it("waits for the stack and selected member separately, purging a denied member until keyed retry", async () => {
    let holdStack = false;
    let holdMember = false;
    const state: Parameters<typeof serveReview>[0] = {
      review: twoCandidateReview(),
      stack: {
        schema_version: 1,
        id: "stack",
        owner_chat_id: "chat-1",
        revision: 1,
        title: "Stack",
        repository: "/repo",
        source: { kind: "provided_manifest", reference: "user" },
        root_base_ref: "main",
        root_base_oid: "base",
        scope_choice: {
          scope: "whole",
          selected_member_id: "default-member",
          confirmed: true,
          explicit_request: true,
        },
        members: [
          {
            id: "default-member",
            branch_ref: "different default branch",
            declared_base_ref: "main",
            parent_member_id: null,
            resolved_base_oid: "base",
            head_oid: "head",
            pr_identity: null,
            review_id: null,
            state: "ready",
            reason: null,
          },
          {
            id: "member",
            branch_ref: "branch",
            declared_base_ref: "main",
            parent_member_id: null,
            resolved_base_oid: "base",
            head_oid: "head",
            pr_identity: null,
            review_id: "r1",
            state: "ready",
            reason: null,
          },
        ],
      },
      hold: ({ topic, scope }) =>
        topic === "review.status" &&
        scope.kind === "project" &&
        ((holdStack && scope.variant === "stack") ||
          (holdMember && scope.resource_id === "r1")),
    };
    serveReview(state);
    if (!bus) throw new Error("Missing Review fixture");
    const feed = bus;
    const { store } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    const refresh = () =>
      screen.getByRole("button", { name: "Refresh stack refs" });
    const canvas = () => screen.getByRole("region", { name: "Review canvas" });
    await waitFor(() => {
      expect(refresh()).toBeEnabled();
      expect(canvas()).toHaveAttribute("data-read-only", "false");
    });
    const retainedCanvas = canvas();

    holdStack = true;
    holdMember = true;
    feed.disconnect();
    await waitFor(() => {
      expect(store.getState().eventBus.status).toBe("reconnecting");
      expect(refresh()).toBeDisabled();
      expect(canvas()).toHaveAttribute("data-read-only", "true");
    });
    feed.recover();
    await waitFor(() => {
      expect(store.getState().eventBus.status).toBe("connected");
      expect(canvas()).toBe(retainedCanvas);
      expect(canvas()).toHaveAttribute("data-read-only", "true");
      expect(refresh()).toBeDisabled();
    });

    holdStack = false;
    feed.push();
    await waitFor(() => expect(refresh()).toBeEnabled());
    expect(canvas()).toBe(retainedCanvas);
    expect(canvas()).toHaveAttribute("data-read-only", "true");

    feed.revoke("r1", ({ topic }) => topic === "review.status");
    const retry = await screen.findByRole("button", {
      name: "Retry branch review",
    });
    expect(
      screen.queryByRole("region", { name: "Review canvas" }),
    ).not.toBeInTheDocument();
    const controls = feed.controls.length;
    holdMember = false;
    fireEvent.click(retry);
    await waitFor(() =>
      expect(canvas()).toHaveAttribute("data-read-only", "false"),
    );
    expect(canvas()).not.toBe(retainedCanvas);
    expect(
      feed.controls
        .slice(controls)
        .flatMap((control) => control.reset ?? control.replace ?? [])
        .some(
          ({ topic, scope }) =>
            topic === "review.status" &&
            scope.kind === "project" &&
            scope.resource_id === "r1" &&
            scope.variant === undefined,
        ),
    ).toBe(true);

    feed.revoke(
      "chat-1",
      ({ scope }) => scope.kind === "project" && scope.variant === "stack",
    );
    await waitFor(() => {
      expect(
        store.getState().eventBus.byKey[chatReviewKey("stack")]?.error?.code,
      ).toBe("revoked");
      expect(
        screen.queryByRole("region", { name: "Review canvas" }),
      ).not.toBeInTheDocument();
    });
    expect(
      screen.queryByRole("list", { name: "Stack pull requests" }),
    ).not.toBeInTheDocument();
    expect(screen.queryByText(/Stack unavailable.*revoked/)).toBeNull();
    expect(screen.queryByRole("button", { name: "Retry stack" })).toBeNull();
    act(() => {
      store.dispatch(requestBusTopicReset(chatReviewTopic("stack")));
    });
    await waitFor(() => {
      expect(canvas()).toHaveAttribute("data-read-only", "false");
      expect(refresh()).toBeEnabled();
    });
    const branchCanvas = canvas();
    feed.revoke(
      "chat-1",
      ({ scope }) => scope.kind === "project" && scope.variant === "chat",
    );
    await waitFor(() =>
      expect(
        store.getState().eventBus.byKey[chatReviewKey("chat")]?.error?.code,
      ).toBe("revoked"),
    );
    expect(screen.queryByText(/Review unavailable.*revoked/)).toBeNull();
    expect(screen.queryByRole("button", { name: "Retry" })).toBeNull();
    expect(canvas()).toBe(branchCanvas);
    expect(canvas()).toHaveAttribute("data-read-only", "false");
    expect(
      within(screen.getByRole("list", { name: "Stack pull requests" }))
        .getAllByRole("button")
        .find((button) => button.getAttribute("aria-current") === "true"),
    ).toHaveAccessibleName(/^branch, branch,/);
  });

  it("retains a loaded file but waits for freshness before loading an uncached file", async () => {
    const changed = (path: string) => ({
      path,
      base: { digest: "base", size: 1 },
      head: { digest: "head", size: 1 },
      base_mode: 1,
      head_mode: 1,
    });
    serveReview({
      review: makeReview({
        candidates: [candidate("c1", 1, [changed("a.ts"), changed("b.ts")])],
      }),
    });
    if (!bus) throw new Error("Missing Review fixture");
    const feed = bus;
    const fileReads: string[] = [];
    server.use(
      http.get("*/v1/reviews/r1/files", ({ request }) => {
        const path = new URL(request.url).searchParams.get("path") ?? "";
        fileReads.push(path);
        return HttpResponse.json({
          path,
          base: bytes("old\n"),
          head: bytes("new\n"),
          diff: "",
        });
      }),
    );
    const { user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await user.click(await screen.findByRole("radio", { name: /^Changes/ }));
    const head = await screen.findByLabelText(/^Head/);
    feed.disconnect();
    await waitFor(() =>
      expect(
        screen.getByRole("region", { name: "Review canvas" }),
      ).toHaveAttribute("data-read-only", "true"),
    );
    expect(screen.getByLabelText(/^Head/)).toBe(head);
    await user.click(screen.getByRole("button", { name: "b.ts" }));
    expect(fileReads).toEqual(["a.ts"]);
    await user.click(screen.getByRole("button", { name: "a.ts" }));
    expect(await screen.findByLabelText(/^Head/)).toBeInTheDocument();
    expect(fileReads).toEqual(["a.ts"]);
    await user.click(screen.getByRole("button", { name: "b.ts" }));
    feed.recover();
    await screen.findByLabelText(/^Head/);
    expect(fileReads).toEqual(["a.ts", "b.ts"]);
  });

  it.each(["keyed retry", "another worker"] as const)(
    "does not reuse file bytes with matching IDs after %s",
    async (scenario) => {
      serveReview({ review: twoCandidateReview() });
      if (!bus) throw new Error("Missing Review fixture");
      const feed = bus;
      let requested = 0;
      let release: () => void = () => undefined;
      const held = new Promise<void>((resolve) => {
        release = resolve;
      });
      server.use(
        http.get("*/v1/reviews/r1/files", async () => {
          const first = ++requested === 1;
          if (!first) await held;
          return HttpResponse.json({
            path: "src/a.ts",
            base: bytes("base\n"),
            head: bytes(first ? "prior bytes\n" : "current bytes\n"),
            diff: "",
          });
        }),
      );
      const { user, store } = render(
        <ReviewChatSurface chatId="chat-1">
          <ChatProbe />
        </ReviewChatSurface>,
      );
      const openChanges = async () =>
        user.click(await screen.findByRole("radio", { name: /^Changes/ }));
      const enterHead = () => screen.findByLabelText(/^Head/);
      try {
        await openChanges();
        expect(await enterHead()).toHaveTextContent("prior bytes");
        if (scenario === "keyed retry") {
          feed.revoke(
            "chat-1",
            ({ scope }) => scope.kind === "project" && scope.variant === "chat",
          );
          await waitFor(() =>
            expect(screen.queryByLabelText(/^Head/)).not.toBeInTheDocument(),
          );
          act(() => {
            store.dispatch(requestBusTopicReset(chatReviewTopic("chat")));
          });
        } else {
          feed.disconnect();
          await waitFor(() =>
            expect(store.getState().eventBus.status).toBe("reconnecting"),
          );
          expect(screen.getByLabelText(/^Head/)).toHaveTextContent(
            "prior bytes",
          );
          feed.recover("another-review-worker");
          await waitFor(() =>
            expect(store.getState().eventBus.identity?.instance_id).toBe(
              "another-review-worker",
            ),
          );
        }
        await openChanges();
        await waitFor(() => expect(requested).toBe(2));
        expect(screen.queryByText("prior bytes")).not.toBeInTheDocument();
        expect(screen.queryByLabelText(/^Head/)).not.toBeInTheDocument();
        release();
        expect(await enterHead()).toHaveTextContent("current bytes");
      } finally {
        release();
      }
    },
  );

  it.each(["retained", "revoked"] as const)(
    "drops a read that completes during a gap and waits past the ACK (stack authority %s)",
    async (stackAuthority) => {
      let phase: "initial" | "wait-for-chat" | "release-chat" = "initial";
      serveReview({
        review: twoCandidateReview(),
        hold: ({ scope }) => {
          if (scope.kind !== "project" || phase === "initial") return false;
          return phase === "wait-for-chat"
            ? scope.variant === "chat"
            : scope.variant !== "chat";
        },
      });
      if (!bus) throw new Error("Missing Review fixture");
      const feed = bus;
      let release: () => void = () => undefined;
      const held = new Promise<void>((resolve) => {
        release = resolve;
      });
      let releaseFresh: () => void = () => undefined;
      const heldFresh = new Promise<void>((resolve) => {
        releaseFresh = resolve;
      });
      let requested = 0;
      server.use(
        http.get("*/v1/reviews/r1/files", async () => {
          const first = ++requested === 1;
          await (first ? held : heldFresh);
          return HttpResponse.json({
            path: "src/a.ts",
            base: bytes("base\n"),
            head: bytes(first ? "obsolete bytes\n" : "authorized bytes\n"),
            diff: "",
          });
        }),
      );
      const { user, store } = render(
        <ReviewChatSurface chatId="chat-1">
          <ChatProbe />
        </ReviewChatSurface>,
      );
      const chatKey = chatReviewKey("chat");
      const stackKey = chatReviewKey("stack");
      try {
        await user.click(
          await screen.findByRole("radio", { name: /^Changes/ }),
        );
        await waitFor(() => expect(requested).toBe(1));
        phase = "wait-for-chat";
        feed.disconnect();
        await waitFor(() =>
          expect(store.getState().eventBus.status).toBe("reconnecting"),
        );
        release();
        await waitFor(() =>
          expect(
            Object.values(store.getState().reviewApi.queries).some(
              (query) =>
                query?.endpointName === "getReviewFile" &&
                query.status === QueryStatus.rejected,
            ),
          ).toBe(true),
        );
        expect(screen.queryByLabelText(/^Head/)).toBeNull();
        feed.recover();
        await waitFor(() => {
          const { status, byKey } = store.getState().eventBus;
          expect(status).toBe("connected");
          expect(byKey[chatKey]?.refreshing).toBe(true);
          expect(byKey[stackKey]?.frame?.payload).toBeNull();
          expect(byKey[stackKey]?.refreshing).not.toBe(true);
        });
        const admittedStack = store.getState().eventBus.byKey[stackKey]?.frame;
        expect(screen.queryByLabelText(/^Head/)).toBeNull();
        expect(requested).toBe(1);
        phase = "release-chat";
        feed.push();
        await waitFor(() => expect(requested).toBe(2));
        expect(screen.queryByLabelText(/^Head/)).toBeNull();
        if (stackAuthority === "revoked") {
          const pending = Object.values(
            store.getState().reviewApi.queries,
          ).find(
            (query) =>
              query?.endpointName === "getReviewFile" &&
              query.status === QueryStatus.pending,
          );
          const requestId = pending?.requestId;
          expect(requestId).toBeDefined();
          feed.revoke(
            "chat-1",
            ({ scope }) =>
              scope.kind === "project" && scope.variant === "stack",
          );
          await waitFor(() => {
            expect(store.getState().eventBus.byKey[stackKey]?.error?.code).toBe(
              "revoked",
            );
            expect(
              screen.queryByRole("region", { name: "Review canvas" }),
            ).toBeNull();
          });
          releaseFresh();
          await waitFor(() =>
            expect(
              Object.values(store.getState().reviewApi.queries).some(
                (query) =>
                  query?.endpointName === "getReviewFile" &&
                  query.requestId === requestId &&
                  query.status === QueryStatus.rejected,
              ),
            ).toBe(true),
          );
          expect(screen.queryByLabelText(/^Head/)).toBeNull();
          expect(requested).toBe(2);
          return;
        }
        releaseFresh();
        expect(await screen.findByLabelText(/^Head/)).toHaveTextContent(
          "authorized bytes",
        );
        expect(store.getState().eventBus.byKey[stackKey]?.frame).toBe(
          admittedStack,
        );
        expect(requested).toBe(2);
      } finally {
        release();
        releaseFresh();
      }
    },
  );

  it("keeps a changed IDE REST target blocked when the old relay remains open", async () => {
    const control = vi.fn<(message: Record<string, unknown>) => void>();
    let receive: (message: unknown) => void = () => undefined;
    vi.stubGlobal("refactIntellijEventBusV1", {
      send: control,
      subscribe: (callback: typeof receive) => {
        receive = callback;
        return () => {
          receive = () => undefined;
        };
      },
    });
    const session = {
      openId: undefined as unknown,
      sessionId: 1,
      attachmentGeneration: 0,
    };
    const publish = (payload: BusFrame) =>
      receive({ type: "eventBus/frame", ...session, payload });
    const hello = (id: string) =>
      publish({
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: id,
          identity: {
            kind: "worker",
            project_id: "fixture",
            instance_id: "old-relay",
          },
          heartbeat_interval_ms: 15000,
          heartbeat_deadline_ms: 45000,
        },
      });
    const admit = async () => {
      await waitFor(() =>
        expect(control).toHaveBeenCalledWith(
          expect.objectContaining({ type: "eventBus/control" }),
        ),
      );
      publish({
        v: 1,
        topic: "_bus",
        type: "subscription_ack",
        payload: { request_id: 1, subscription_revision: 1 },
      });
      for (const variant of ["chat", "stack"] as const)
        publish({
          v: 1,
          topic: "review.status",
          type: "snapshot",
          epoch: "fixture",
          seq: "1",
          subscription_revision: 1,
          scope: {
            kind: "project",
            project_id: "fixture",
            resource_id: "chat-1",
            variant,
          },
          payload: variant === "chat" ? twoCandidateReview() : null,
        });
    };
    const files = vi.fn();
    server.use(
      http.get("*/v1/reviews/r1/files", () => {
        files();
        return HttpResponse.json({
          path: "src/a.ts",
          base: bytes("base\n"),
          head: bytes("head\n"),
          diff: "",
        });
      }),
      http.post("*/v1/reviews/r1/activity", () =>
        HttpResponse.json({ ok: true }),
      ),
    );
    const { store, user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    try {
      store.dispatch(updateConfig({ host: "jetbrains", lspPort: 24481 }));
      store.dispatch(startEventBus());
      const ready = control.mock.calls.find(
        ([message]) => message.type === "eventBus/ready",
      )?.[0];
      expect(ready?.openId).toEqual(expect.any(Number));
      session.openId = ready?.openId;
      receive({ type: "eventBus/opened", ...session });
      hello("old-cut");
      await admit();
      expect(
        await screen.findByRole("region", { name: "Review canvas" }),
      ).toHaveAttribute("data-read-only", "false");
      store.dispatch(updateConfig({ lspPort: 24482 }));
      expect(await screen.findByRole("alert")).toHaveTextContent(
        "changed IDE connection",
      );
      expect(
        screen.queryByRole("region", { name: "Review canvas" }),
      ).toBeNull();
      control.mockClear();
      hello("later-old-cut");
      await admit();
      await waitFor(() =>
        expect(store.getState().eventBus.status).toBe("connected"),
      );
      expect(
        screen.queryByRole("region", { name: "Review canvas" }),
      ).toBeNull();
      expect(files).not.toHaveBeenCalled();
      const draft = screen.getByRole("textbox", { name: "Chat composer" });
      await user.type(draft, "Draft stays local");
      expect(draft).toHaveValue("Draft stays local");
    } finally {
      stopReviewBus(store);
      vi.unstubAllGlobals();
    }
  });

  it("admits Review when the IDE engine first becomes ready after the relay opened", async () => {
    const control = vi.fn<(message: Record<string, unknown>) => void>();
    let receive: (message: unknown) => void = () => undefined;
    vi.stubGlobal("refactIntellijEventBusV1", {
      send: control,
      subscribe: (callback: typeof receive) => {
        receive = callback;
        return () => {
          receive = () => undefined;
        };
      },
    });
    const session = {
      openId: undefined as unknown,
      sessionId: 1,
      attachmentGeneration: 0,
    };
    const publish = (payload: BusFrame) =>
      receive({ type: "eventBus/frame", ...session, payload });
    const hello = (id: string) =>
      publish({
        v: 1,
        topic: "_bus",
        type: "hello",
        payload: {
          connection_id: id,
          identity: {
            kind: "worker",
            project_id: "fixture",
            instance_id: "old-relay",
          },
          heartbeat_interval_ms: 15000,
          heartbeat_deadline_ms: 45000,
        },
      });
    const admit = async () => {
      await waitFor(() =>
        expect(control).toHaveBeenCalledWith(
          expect.objectContaining({ type: "eventBus/control" }),
        ),
      );
      publish({
        v: 1,
        topic: "_bus",
        type: "subscription_ack",
        payload: { request_id: 1, subscription_revision: 1 },
      });
      for (const variant of ["chat", "stack"] as const)
        publish({
          v: 1,
          topic: "review.status",
          type: "snapshot",
          epoch: "fixture",
          seq: "1",
          subscription_revision: 1,
          scope: {
            kind: "project",
            project_id: "fixture",
            resource_id: "chat-1",
            variant,
          },
          payload: variant === "chat" ? twoCandidateReview() : null,
        });
    };
    const files = vi.fn();
    server.use(
      http.get("*/v1/reviews/r1/files", () => {
        files();
        return HttpResponse.json({
          path: "src/a.ts",
          base: bytes("base\n"),
          head: bytes("head\n"),
          diff: "",
        });
      }),
      http.post("*/v1/reviews/r1/activity", () =>
        HttpResponse.json({ ok: true }),
      ),
    );
    const { store } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    try {
      store.dispatch(
        updateConfig({
          host: "jetbrains",
          lspPort: 0,
          backendReady: false,
          connectionStatus: "connecting",
        }),
      );
      store.dispatch(startEventBus());
      const ready = control.mock.calls.find(
        ([message]) => message.type === "eventBus/ready",
      )?.[0];
      expect(ready?.openId).toEqual(expect.any(Number));
      session.openId = ready?.openId;
      receive({ type: "eventBus/opened", ...session });
      hello("first-cut");
      store.dispatch(
        updateConfig({
          lspPort: 24481,
          backendReady: true,
          connectionStatus: "ready",
        }),
      );
      await admit();
      expect(
        await screen.findByRole("region", { name: "Review canvas" }),
      ).toHaveAttribute("data-read-only", "false");
      expect(screen.queryByText(/changed IDE connection/)).toBeNull();
      store.dispatch(updateConfig({ lspPort: 24482 }));
      expect(await screen.findByRole("alert")).toHaveTextContent(
        "changed IDE connection",
      );
    } finally {
      stopReviewBus(store);
      vi.unstubAllGlobals();
    }
  });

  it("drops an in-flight reattach after the Review cut changes", async () => {
    const review = twoCandidateReview();
    review.threads.push({
      id: "stalled-thread",
      annotation_id: null,
      anchors: [{ ...anchor("c2", "src/a.ts", "head", 1), status: "stalled" }],
      contributions: [],
      resolved: false,
    });
    const state = { review };
    serveReview(state);
    if (!bus) throw new Error("Missing Review fixture");
    const feed = bus;
    let release: () => void = () => undefined;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const anchors = vi.fn();
    const mutations = vi.fn();
    server.use(
      http.post("*/v1/reviews/r1/anchors", async () => {
        anchors();
        await held;
        return HttpResponse.json(anchor("c2", "src/a.ts", "head", 1));
      }),
      http.post("*/v1/reviews/r1/mutations", () => {
        mutations();
        return HttpResponse.json(state.review);
      }),
    );
    const { user, store } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await user.click(await screen.findByRole("radio", { name: /^Changes/ }));
    await user.click(
      screen.getByRole("combobox", { name: "Reattach a stalled item" }),
    );
    await user.click(
      await screen.findByRole("option", { name: /Comment thread/ }),
    );
    const head = await screen.findByLabelText(/^Head/);
    const editor = EditorView.findFromDOM(head);
    if (!editor) throw new Error("Missing Review diff editor");
    act(() => editor.dispatch({ selection: { anchor: 0, head: 3 } }));
    const reattach = screen.getByRole("button", {
      name: "Reattach to selection",
    });
    try {
      await waitFor(() => expect(reattach).toBeEnabled());
      await user.click(reattach);
      await waitFor(() => expect(anchors).toHaveBeenCalledTimes(1));
      feed.disconnect();
      await waitFor(() =>
        expect(store.getState().eventBus.status).toBe("reconnecting"),
      );
      state.review = { ...state.review, revision: state.review.revision + 1 };
      feed.recover();
      await waitFor(() =>
        expect(
          screen.getByRole("region", { name: "Review canvas" }),
        ).toHaveAttribute("data-read-only", "false"),
      );
      await act(async () => {
        release();
        await held;
      });
      await waitFor(() => expect(reattach).toBeEnabled());
      expect(mutations).not.toHaveBeenCalled();
    } finally {
      release();
    }
  });

  it("anchors a since-last left-pane selection to the previous candidate head", async () => {
    serveReview({ review: twoCandidateReview() });
    const anchorRequests: Activity[] = [];
    server.use(
      http.post("*/v1/reviews/r1/anchors", async ({ request }) => {
        const body = (await request.json()) as Activity;
        anchorRequests.push(body);
        return HttpResponse.json(
          anchor(
            String(body.candidate_id),
            String(body.path),
            body.side === "base" ? "base" : "head",
            Number(body.start_line),
            Number(body.end_line),
          ),
        );
      }),
    );
    const { user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await screen.findByRole("region", { name: "Review canvas" });
    await user.click(screen.getByRole("radio", { name: /^Changes/ }));
    await user.click(screen.getByRole("radio", { name: "Since last" }));
    const leftContent = await screen.findByLabelText(/^Candidate head/);
    const leftView = EditorView.findFromDOM(leftContent);
    expect(leftView?.state.doc.line(1).text).toBe("head c1");
    leftView?.dispatch({ selection: { anchor: 0, head: 3 } });

    const comment = await screen.findByRole("button", {
      name: /Comment on Head L1/,
    });
    await user.click(comment);
    await waitFor(() => expect(anchorRequests).toHaveLength(1));
    expect(anchorRequests[0]).toMatchObject({
      candidate_id: "c1",
      side: "head",
      path: "src/a.ts",
      start_line: 1,
    });
  });

  it("never shows the previous file's text under a newly selected file", async () => {
    const review = makeReview({
      candidates: [
        candidate("c1", 1, [
          {
            path: "src/a.ts",
            base: { digest: "a0", size: 1 },
            head: { digest: "a1", size: 1 },
            base_mode: 1,
            head_mode: 1,
          },
          {
            path: "src/b.ts",
            base: { digest: "b0", size: 1 },
            head: { digest: "b1", size: 1 },
            base_mode: 1,
            head_mode: 1,
          },
        ]),
      ],
    });
    serveReview({ review });
    let releaseB: () => void = () => undefined;
    const bReady = new Promise<void>((resolve) => {
      releaseB = resolve;
    });
    let requestedB = false;
    const anchorRequests: Activity[] = [];
    server.use(
      http.get("*/v1/reviews/r1/files", async ({ request }) => {
        const path = new URL(request.url).searchParams.get("path") ?? "";
        if (path === "src/b.ts") {
          requestedB = true;
          await bReady;
        }
        return HttpResponse.json({
          path,
          base: bytes(`old ${path}\n`),
          head: bytes(`new ${path}\n`),
          diff: "",
        });
      }),
      http.post("*/v1/reviews/r1/anchors", async ({ request }) => {
        anchorRequests.push((await request.json()) as Activity);
        return HttpResponse.json(anchor("c1", "src/b.ts", "head", 1));
      }),
    );
    const { user } = render(
      <ReviewChatSurface chatId="chat-1">
        <ChatProbe />
      </ReviewChatSurface>,
    );
    await user.click(await screen.findByRole("radio", { name: /^Changes/ }));
    const firstHead = await screen.findByLabelText(/^Head/);
    expect(EditorView.findFromDOM(firstHead)?.state.doc.toString()).toBe(
      "new src/a.ts\n",
    );

    await user.click(screen.getByRole("button", { name: /src\/b\.ts/ }));
    try {
      await waitFor(() => expect(requestedB).toBe(true));
      expect(screen.getByText("Loading file")).toBeInTheDocument();
      expect(
        screen.queryByTestId("review-diff-editors"),
      ).not.toBeInTheDocument();
      expect(
        screen.queryByRole("button", { name: /Comment on/ }),
      ).not.toBeInTheDocument();
      expect(anchorRequests).toHaveLength(0);
    } finally {
      releaseB();
    }
    const nextHead = await screen.findByLabelText(/^Head/);
    await waitFor(() =>
      expect(EditorView.findFromDOM(nextHead)?.state.doc.toString()).toBe(
        "new src/b.ts\n",
      ),
    );
  });

  it.each(["navigation", "document scrolling"])(
    "leaves follow-tour when the user steps manually in %s without stealing focus",
    async (surface) => {
      const review = {
        ...twoCandidateReview(),
        tour: ["s1", "s2", "s3"].map((id, index) => ({
          id,
          current: {
            version: 1,
            title: `Step ${index + 1}`,
            body: "",
            anchors: [anchor("c2", "src/a.ts", "head", 1)],
          },
          history: [],
        })),
      };
      const state = { review };
      serveReview(state);
      const { user } = render(
        <ReviewChatSurface chatId="chat-1">
          <ChatProbe />
        </ReviewChatSurface>,
      );
      await user.click(
        await screen.findByRole("button", { name: "Follow tour" }),
      );
      expect(
        screen.getByRole("button", { name: "Stop following" }),
      ).toBeInTheDocument();
      const step = (name: RegExp) =>
        within(screen.getByRole("list", { name: "Tour steps" })).getByRole(
          "button",
          { name },
        );
      await waitFor(() =>
        expect(step(/Step 3/)).toHaveAttribute("aria-current", "true"),
      );

      const composer = screen.getByLabelText("Chat composer");
      await user.click(composer);
      if (surface === "navigation") fireEvent.click(step(/Step 2/));
      else {
        const doc = document.querySelector<HTMLElement>(
          "[data-review-document]",
        );
        if (!doc) throw new Error("Missing living document");
        fireEvent.wheel(doc);
      }
      expect(
        screen.getByRole("button", { name: "Follow tour" }),
      ).toHaveAttribute("aria-pressed", "false");
      expect(
        step(surface === "navigation" ? /Step 2/ : /Step 3/),
      ).toHaveAttribute("aria-current", "true");
      expect(composer).toHaveFocus();

      state.review = {
        ...review,
        revision: review.revision + 1,
        tour: [
          ...review.tour,
          {
            ...review.tour[2],
            id: "s4",
            current: {
              ...review.tour[2].current,
              title: "Step 4",
            },
          },
        ],
      };
      bus?.push();
      await waitFor(() => step(/Step 4/));
      expect(
        step(surface === "navigation" ? /Step 2/ : /Step 3/),
      ).toHaveAttribute("aria-current", "true");
      expect(composer).toHaveFocus();

      expect(
        screen.getByRole("heading", {
          name: surface === "navigation" ? "Step 2" : "Step 3",
        }),
      ).toBeInTheDocument();
      expect(
        screen.queryByRole("heading", { name: "Step 1" }),
      ).not.toBeInTheDocument();
      expect(
        Array.from(
          screen.getByRole("region", { name: "Review canvas" }).children,
        ).filter((child) => child.tagName === "HEADER").length,
      ).toBe(1);

      fireEvent.click(screen.getByRole("button", { name: "Follow tour" }));
      await waitFor(() =>
        expect(step(/Step 4/)).toHaveAttribute("aria-current", "true"),
      );
      state.review = {
        ...state.review,
        revision: state.review.revision + 1,
        tour: [
          ...state.review.tour,
          {
            ...review.tour[2],
            id: "s5",
            current: {
              ...review.tour[2].current,
              title: "Step 5",
            },
          },
        ],
      };
      bus?.push();
      await waitFor(() =>
        expect(step(/Step 5/)).toHaveAttribute("aria-current", "true"),
      );
      expect(
        screen.getByRole("button", { name: "Stop following" }),
      ).toHaveAttribute("aria-pressed", "true");
      expect(composer).toHaveFocus();
    },
  );
});
