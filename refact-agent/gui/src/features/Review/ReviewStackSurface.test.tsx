import {
  cleanup,
  fireEvent,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it } from "vitest";
import { server } from "../../utils/mockServer";
import { createDefaultChatState, render } from "../../utils/test-utils";
import {
  reviewApi,
  useGetReviewStackByChatQuery,
  type StackManifest,
} from "../../services/refact/review";
import { serveReviewBus, stopReviewBus } from "./reviewTestBus";
import { ReviewStackSurface } from "./ReviewStackSurface";
import { anchor, bytes, makeReview } from "./reviewFixtures";

HTMLElement.prototype.hasPointerCapture = () => false;
HTMLElement.prototype.scrollIntoView = () => undefined;

const stack: StackManifest = {
  schema_version: 1,
  id: "stack",
  owner_chat_id: "chat-1",
  revision: 7,
  title: "Stack",
  repository: "/repo",
  source: { kind: "provided_manifest", reference: "user" },
  root_base_ref: "main",
  root_base_oid: "base",
  scope_choice: {
    scope: "whole",
    selected_member_id: "a",
    confirmed: true,
    explicit_request: true,
  },
  members: ["a", "b"].map((id) => ({
    id,
    branch_ref: `branch-${id}`,
    parent_member_id: id === "b" ? "a" : null,
    declared_base_ref: id === "b" ? "branch-a" : "main",
    resolved_base_oid: "base",
    head_oid: "head",
    pr_identity: null,
    review_id: `review-${id}`,
    state: "ready",
    reason: null,
  })),
};
const a = makeReview({ id: "review-a" });
const b = makeReview({ id: "review-b" });
const stores: ReturnType<typeof render>["store"][] = [];
let bus: ReturnType<typeof serveReviewBus>;
let currentManifest = stack;
afterEach(() => {
  cleanup();
  stores.splice(0).forEach((store) => {
    stopReviewBus(store);
    store.dispatch(reviewApi.util.resetApiState());
  });
});

function setup(manifest: StackManifest = stack) {
  const calls: { method: string; path: string; query: string }[] = [];
  const comments: Record<string, unknown>[] = [];
  currentManifest = manifest;
  let second: typeof b | undefined = b;
  server.use(
    http.all("*/v1/*", async ({ request }) => {
      const url = new URL(request.url);
      calls.push({
        method: request.method,
        path: url.pathname,
        query: url.search,
      });
      const path = url.pathname;
      if (path.endsWith("/cumulative/a/files"))
        return HttpResponse.json({
          path: "src/a.ts",
          base: bytes("stack old\n"),
          head: bytes("stack new\n"),
          diff: "",
        });
      if (path.endsWith("/cumulative/a"))
        return HttpResponse.json({
          comparison_id: "combined",
          stack_id: "stack",
          stack_revision: 7,
          member_id: "a",
          read_only: true,
          annotation_target: null,
          candidate: a.candidates[0],
        });
      if (path.endsWith("/files"))
        return HttpResponse.json({
          path: "src/a.ts",
          base: bytes("old\n"),
          head: bytes(`new ${path}\n`),
          diff: "",
        });
      if (path.endsWith("/anchors"))
        return HttpResponse.json(anchor("c1", "src/a.ts", "head", 1));
      if (path.endsWith("/comments")) {
        comments.push((await request.json()) as Record<string, unknown>);
        return comments.length === 1
          ? HttpResponse.error()
          : HttpResponse.json(a);
      }
      return HttpResponse.json({ ok: true });
    }),
  );
  bus = serveReviewBus(({ topic, scope }) => {
    if (scope.kind !== "project") return;
    if (topic === "review.deliveries") return [];
    if (topic !== "review.status") return;
    if (scope.resource_id === "chat-1" && scope.variant === "stack")
      return currentManifest;
    if (scope.resource_id === a.id) return a;
    if (scope.resource_id === b.id) return second;
  });
  return {
    calls,
    comments,
    delaySecond: () => {
      second = undefined;
    },
    publishSecond: (review: typeof b) => {
      second = review;
      bus.push();
    },
    publishManifest: (manifest: StackManifest) => {
      currentManifest = manifest;
      bus.push();
    },
  };
}
function StackHarness({ review }: { review: typeof a | null }) {
  const query = useGetReviewStackByChatQuery({ chatId: "chat-1" });
  return (
    <ReviewStackSurface
      chatId="chat-1"
      stack={query.data ?? null}
      review={review}
      stale={query.isFetching || query.isError}
    />
  );
}
function mount(review: typeof a | null = a) {
  const chat = createDefaultChatState();
  const runtime = chat.threads[chat.current_thread_id];
  runtime.thread.id = "chat-1";
  chat.threads = { "chat-1": runtime };
  chat.current_thread_id = "chat-1";
  chat.open_thread_ids = ["chat-1"];
  const result = render(
    <>
      <textarea aria-label="Chat composer" />
      <StackHarness review={review} />
    </>,
    { preloadedState: { chat } },
  );
  stores.push(result.store);
  bus.start(result.store);
  return result;
}
async function choose(user: ReturnType<typeof render>["user"], id: string) {
  await user.click(
    screen.getByRole("combobox", { name: "Browse stack branch" }),
  );
  await user.click(
    await screen.findByRole("option", {
      name: id === "a" ? /branch-a.*main/ : /branch-b/,
    }),
  );
}

describe("ReviewStackSurface integration", () => {
  it.each([1, 2])(
    "retains an unvisited member thread reveal through delayed fetch (version %s)",
    async (version) => {
      const { calls, delaySecond, publishSecond } = setup();
      delaySecond();
      const historical = {
        version: 1,
        title: "Historical destination",
        body: "",
        anchors: [],
        candidate_id: "c1",
        blocks: [
          {
            id: "destination",
            revision: 1,
            content: {
              kind: "markdown" as const,
              body: "Historical block content",
            },
          },
        ],
      };
      const current = {
        ...historical,
        version: 2,
        title: "Current destination",
        blocks: [
          {
            ...historical.blocks[0],
            content: {
              kind: "markdown" as const,
              body: "Current block content",
            },
          },
        ],
      };
      const member = makeReview({
        id: "review-b",
        tour: [{ id: "destination-topic", current, history: [historical] }],
        threads: [
          {
            id: "destination-thread",
            anchors: [],
            annotation_id: null,
            resolved: false,
            target: {
              candidate_id: "c1",
              step_id: "destination-topic",
              version,
              block_id: "destination",
              block_revision: 1,
            },
            contributions: [
              {
                id: "destination-contribution",
                thread_id: "destination-thread",
                actor: { kind: "user", id: "user" },
                body: "Exact delayed discussion",
                created_at_ms: 1,
                chat_message_id: null,
              },
            ],
          },
        ],
      });
      const requested = () =>
        bus.controls.some(
          (control) =>
            control.replace?.some(
              (key) =>
                key.scope.kind === "project" &&
                key.scope.resource_id === "review-b" &&
                key.topic === "review.status",
            ),
        );
      mount();
      await screen.findByRole("combobox", { name: "Browse stack branch" });
      expect(requested()).toBe(false);
      fireEvent(
        window,
        new CustomEvent("refact:review-reveal", {
          detail: { reviewId: "review-b", threadId: "destination-thread" },
        }),
      );
      await waitFor(() => expect(requested()).toBe(true));
      expect(
        screen.queryByText("Exact delayed discussion"),
      ).not.toBeInTheDocument();
      publishSecond(member);
      expect(
        await screen.findByRole("heading", {
          name:
            version === 1 ? "Historical destination" : "Current destination",
        }),
      ).toBeVisible();
      expect(await screen.findByText("Exact delayed discussion")).toBeVisible();
      expect(
        screen.getByRole("combobox", { name: /Version of/ }),
      ).toHaveTextContent(
        `v${version} · ${version === 2 ? "latest" : "historical"}`,
      );
      expect(
        screen.getByRole("combobox", { name: "Browse stack branch" }),
      ).toHaveTextContent("branch-b");
      expect(
        calls.filter((call) => /context|activate/.test(call.path)),
      ).toEqual([]);
    },
  );
  it("offers no comparison or refresh controls for a captured stack", async () => {
    const history = {
      ...stack,
      members: stack.members.map((member) => ({
        ...member,
        reason: "entry:recorded_comparisons:history",
      })),
    };
    const { calls } = setup(history);
    const { user } = mount();
    const branch = await screen.findByRole("combobox", {
      name: "Browse stack branch",
    });
    await user.click(await screen.findByRole("radio", { name: /^Changes/ }));
    await screen.findByLabelText(/^Head/);
    expect(screen.queryByRole("radio", { name: "Whole stack" })).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Refresh stack refs" }),
    ).toBeNull();
    await choose(user, "b");
    await waitFor(() => expect(branch).toHaveTextContent("branch-b"));
    const chat = screen.getByLabelText("Chat composer");
    await user.click(chat);
    expect(chat).toHaveFocus();
    expect(screen.getAllByText("2 of 2").at(-1)).toHaveAttribute(
      "title",
      expect.stringContaining("Head: head"),
    );
    expect(
      calls.filter((call) => /cumulative|refresh/.test(call.path)),
    ).toEqual([]);
  });

  it("retains a pending comment and exact retry identity across browse without activating execution", async () => {
    const { calls, comments } = setup();
    const { user } = mount();
    await screen.findByRole("combobox", { name: "Browse stack branch" });
    await user.click(
      await screen.findByRole("radio", { name: /^Changes/, checked: false }),
    );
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
    const draft = await screen.findByLabelText("New comment on src/a.ts");
    await user.type(draft, "unsent draft");
    await user.click(screen.getByRole("button", { name: "Comment" }));
    await screen.findByRole("button", { name: "Retry" });
    await choose(user, "b");
    expect(
      (
        await screen.findAllByLabelText("Current execution member: branch-a")
      )[0],
    ).toBeInTheDocument();
    const chat = screen.getByLabelText("Chat composer");
    await user.click(chat);
    await choose(user, "a");
    await user.click(chat);
    expect(await screen.findByLabelText("New comment on src/a.ts")).toHaveValue(
      "unsent draft",
    );
    expect(chat).toHaveFocus();
    await user.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(comments).toHaveLength(2));
    expect(comments[1]).toEqual(comments[0]);
    expect(calls.filter((c) => /context|activate/.test(c.path))).toEqual([]);
  });

  it("pins cumulative requests to the stack revision and offers no comment or anchor controls", async () => {
    const { calls } = setup();
    const { user } = mount();
    await screen.findByRole("combobox", { name: "Browse stack branch" });
    await user.click(await screen.findByRole("radio", { name: /^Changes/ }));
    await screen.findByLabelText(/^Head/);
    expect(
      screen.getByRole("button", { name: "Refresh stack refs" }),
    ).toBeEnabled();
    await user.click(screen.getByRole("radio", { name: "Whole stack" }));
    const region = await screen.findByRole("region", {
      name: "Cumulative stack comparison",
    });
    await waitFor(() =>
      expect(calls.some((c) => c.path.endsWith("/cumulative/a/files"))).toBe(
        true,
      ),
    );
    expect(
      calls
        .filter((c) => c.path.includes("/cumulative/"))
        .every(
          (c) => new URLSearchParams(c.query).get("expected_revision") === "7",
        ),
    ).toBe(true);
    expect(
      within(region).queryByRole("button", { name: /comment/i }),
    ).not.toBeInTheDocument();
    expect(region.querySelector('[aria-label^="Comment on line"]')).toBeNull();
    expect(
      calls.filter(
        (c) => c.method !== "GET" && /anchors|comments|context/.test(c.path),
      ),
    ).toEqual([]);
  });

  it("renders a selected stack member without an active legacy review", async () => {
    const { calls } = setup();
    const { user } = mount(null);
    await user.click(await screen.findByRole("radio", { name: /^Changes/ }));
    await screen.findByLabelText(/^Head/);
    expect(
      screen.getByRole("combobox", { name: "Browse stack branch" }),
    ).toHaveTextContent("branch-a");
    expect(calls.filter((c) => /context|activate/.test(c.path))).toEqual([]);
  });

  it("retires a member marked unauthorized without retiring healthy siblings", async () => {
    const { calls, publishManifest } = setup();
    const { user } = mount();
    const browse = await screen.findByRole("combobox", {
      name: "Browse stack branch",
    });
    expect(browse).toHaveTextContent("branch-a");
    const canvas = () => screen.findByRole("region", { name: "Review canvas" });
    const visibleHead = async () =>
      within(await canvas()).findByLabelText(/^Head/);
    const openChanges = async () => {
      const pane = await canvas();
      await waitFor(() =>
        expect(pane).toHaveAttribute("data-read-only", "false"),
      );
      const view = within(pane);
      const tab = view.getByRole("radio", {
        name: /^Changes/,
        checked: false,
      });
      fireEvent.click(tab);
      await view.findByRole("radio", { name: /^Changes/, checked: true });
      return view.findByLabelText(/^Head/);
    };
    const first = await openChanges();
    expect(first).toHaveTextContent("new /v1/reviews/review-a/files");
    await choose(user, "b");
    const healthy = await openChanges();
    expect(healthy).toHaveTextContent("new /v1/reviews/review-b/files");
    await choose(user, "a");
    expect(await visibleHead()).toBe(first);
    publishManifest({
      ...stack,
      revision: stack.revision + 1,
      members: stack.members.map((member) =>
        member.id === "a" ? { ...member, state: "unauthorized" } : member,
      ),
    });
    await screen.findByText("This branch is not ready for review.");
    expect(screen.queryByRole("region", { name: "Review canvas" })).toBeNull();
    expect(
      screen.getByRole("button", { name: "Refresh stack refs" }),
    ).toBeEnabled();
    await choose(user, "b");
    expect(await visibleHead()).toBe(healthy);
    expect(
      calls.filter(({ path }) => path.endsWith("/reviews/review-b/files")),
    ).toHaveLength(1);
    expect(calls.filter(({ path }) => /anchors|comments/.test(path))).toEqual(
      [],
    );
  });

  it("clears revoked member data and actions", async () => {
    const state = setup();
    const { user } = mount();
    await screen.findByRole("combobox", { name: "Browse stack branch" });
    await user.click(screen.getByRole("radio", { name: /^Changes/ }));
    await screen.findByLabelText(/^Head/);
    bus.revoke(a.id);
    expect(
      await screen.findByText(/topic unavailable \(revoked\)/),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("region", { name: "Review canvas" }),
    ).not.toBeInTheDocument();
    expect(state.calls.filter((c) => /anchors|comments/.test(c.path))).toEqual(
      [],
    );
    expect(
      screen.getByRole("button", { name: "Refresh stack refs" }),
    ).toBeEnabled();
    await choose(user, "b");
    expect(
      await screen.findByRole("region", { name: "Review canvas" }),
    ).toHaveAttribute("data-read-only", "false");
  });
});
