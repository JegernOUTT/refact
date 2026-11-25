import { fireEvent, screen, waitFor } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { EditorView } from "@codemirror/view";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { serveReviewBus, stopReviewBus } from "./reviewTestBus";
import { render } from "../../utils/test-utils";
import { anchor, bytes, makeReview } from "./reviewFixtures";
import { server } from "../../utils/mockServer";
import { topicKeyId } from "../../services/refact/eventBus/protocol";
import {
  useGetReviewQuery,
  type StackManifest,
} from "../../services/refact/review";
import {
  isRichReviewContribution,
  ReviewChatContribution,
} from "./ReviewChatContribution";

const blocks = [
  {
    id: "b1",
    revision: 1,
    content: { kind: "markdown" as const, body: "Canonical rich reply" },
  },
];
const extra = {
  review: { id: "r1", thread_id: "t1", contribution_id: "c1", blocks },
};
const review = makeReview({
  threads: [
    {
      id: "t1",
      anchors: [],
      annotation_id: null,
      resolved: false,
      contributions: [
        {
          id: "c1",
          thread_id: "t1",
          actor: { kind: "agent", id: "agent" },
          body: "canonical body",
          blocks,
          created_at_ms: 1,
          chat_message_id: null,
          context: {
            candidate_id: "older",
            run_id: null,
            applicability: "historical",
            privacy: [],
          },
        },
      ],
    },
  ],
});

const manifest: StackManifest = {
  schema_version: 1,
  id: "stack",
  owner_chat_id: "chat-1",
  revision: 1,
  title: "Review stack",
  repository: "/repo",
  source: { kind: "provided_manifest", reference: null },
  root_base_ref: "main",
  root_base_oid: "base",
  scope_choice: {
    scope: "whole",
    selected_member_id: "member",
    confirmed: true,
    explicit_request: true,
  },
  members: [
    {
      id: "member",
      branch_ref: "branch",
      parent_member_id: null,
      declared_base_ref: "main",
      resolved_base_oid: "base",
      head_oid: "head",
      pr_identity: null,
      review_id: "r1",
      state: "ready",
      reason: null,
    },
  ],
};

const reviewInterest = {
  topic: "review.status",
  scope: {
    kind: "project",
    project_id: "project-review-fixture",
    resource_id: "r1",
  },
} as const;
const stackInterest = {
  topic: "review.status",
  scope: {
    ...reviewInterest.scope,
    resource_id: "chat-1",
    variant: "stack",
  },
} as const;
const exactKey = topicKeyId(reviewInterest);
const stackKey = topicKeyId(stackInterest);

function KeepReviewObserved() {
  useGetReviewQuery({ reviewId: "r1" });
  return null;
}

const stores: ReturnType<typeof render>["store"][] = [];
afterEach(() => stores.splice(0).forEach(stopReviewBus));
function serveCanonicalReview() {
  return serveReviewBus(({ topic, scope }) => {
    if (topic !== "review.status" || scope.kind !== "project") return;
    if (scope.variant === "stack") return null;
    if (scope.resource_id === "r1") return review;
  });
}
function start(
  bus: ReturnType<typeof serveReviewBus>,
  store: ReturnType<typeof render>["store"],
) {
  stores.push(store);
  bus.start(store);
}

describe("ReviewChatContribution", () => {
  it("keeps text-only authored contributions readable without revision actions", () => {
    const plainExtra = { review: { ...extra.review, blocks: [] } };
    expect(isRichReviewContribution(plainExtra)).toBe(false);
    render(
      <ReviewChatContribution
        extra={plainExtra}
        chatId="chat-1"
        fallback={<p>Saved authored change request</p>}
      />,
    );
    expect(screen.getByText("Saved authored change request")).toBeVisible();
    expect(screen.queryByRole("button")).not.toBeInTheDocument();
  });

  it("ignores ordinary, legacy and malformed metadata", () => {
    for (const value of [
      undefined,
      {},
      { review: null },
      { review: { ...extra.review, blocks: [] } },
      { review: { ...extra.review, id: 1 } },
    ])
      expect(isRichReviewContribution(value)).toBe(false);
    expect(isRichReviewContribution(extra)).toBe(true);
  });
  it("loads only the canonical owning contribution and navigates the same thread", async () => {
    const bus = serveCanonicalReview();
    const open = vi.fn();
    const { user, store } = render(
      <ReviewChatContribution
        extra={extra}
        chatId="chat-1"
        fallback={<p>Fallback body</p>}
        onOpenDiscussion={open}
      />,
    );
    start(bus, store);
    expect(screen.getByText("Fallback body")).toBeInTheDocument();
    expect(await screen.findByText("Canonical rich reply")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Load interactive block" }),
    ).not.toBeInTheDocument();
    expect(screen.queryByText("Fallback body")).not.toBeInTheDocument();
    expect(screen.getByText(/Historical candidate/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Open discussion" }));
    expect(open).toHaveBeenCalledWith("t1");
    expect(bus.controls[0]?.replace).toEqual([stackInterest]);
    expect(bus.controls.at(-1)?.replace).toEqual([
      stackInterest,
      reviewInterest,
    ]);
  });
  it("keeps fallback for a different owning chat", async () => {
    const bus = serveCanonicalReview();
    const { store } = render(
      <ReviewChatContribution
        extra={extra}
        chatId="another-chat"
        fallback={<p>Fallback body</p>}
      />,
    );
    start(bus, store);
    await waitFor(() =>
      expect(store.getState().eventBus.byKey[exactKey]?.ready).toBe(true),
    );
    expect(screen.getByText("Fallback body")).toBeInTheDocument();
    expect(screen.queryByText("Canonical rich reply")).not.toBeInTheDocument();
  });

  it("retries the denied transcript key without re-admitting its parent", async () => {
    const bus = serveCanonicalReview();
    const { store, user } = render(
      <ReviewChatContribution
        extra={extra}
        chatId="chat-1"
        fallback={<p>Saved transcript</p>}
      />,
    );
    start(bus, store);
    await screen.findByText("Canonical rich reply");
    const stackFrame = store.getState().eventBus.byKey[stackKey]?.frame;
    bus.revoke("r1");
    const retry = await screen.findByRole("button", {
      name: "Retry Review contribution",
    });
    expect(screen.getByText("Saved transcript")).toBeVisible();
    expect(screen.queryByText("Canonical rich reply")).not.toBeInTheDocument();
    await user.click(retry);
    expect(await screen.findByText("Canonical rich reply")).toBeVisible();
    expect(store.getState().eventBus.byKey[stackKey]?.frame).toBe(stackFrame);
  });

  it.each(["bound", "healthy sibling", "unlisted standalone"] as const)(
    "applies a changed stack manifest to a %s historical contribution",
    async (binding) => {
      const bound = binding === "bound";
      let stack: StackManifest | undefined;
      let sendReview = true;
      const bus = serveReviewBus(({ topic, scope }) => {
        if (topic !== "review.status" || scope.kind !== "project") return;
        if (scope.variant === "stack") return stack;
        if (scope.resource_id === "r1" && sendReview) return review;
      });
      const transcript = (observed: boolean) => (
        <>
          <ReviewChatContribution
            extra={extra}
            chatId="chat-1"
            fallback={<p>Saved transcript</p>}
          />
          {observed && <KeepReviewObserved />}
        </>
      );
      const view = render(transcript(false));
      start(bus, view.store);
      await waitFor(() =>
        expect(view.store.getState().eventBus.status).toBe("connected"),
      );
      expect(bus.controls.flatMap(({ replace }) => replace ?? [])).toHaveLength(
        1,
      );
      expect(
        screen.queryByText("Canonical rich reply"),
      ).not.toBeInTheDocument();
      stack = {
        ...manifest,
        members: manifest.members.flatMap((member) => {
          const primary = {
            ...member,
            review_id: bound ? review.id : "other-review",
          };
          return binding === "healthy sibling"
            ? [
                primary,
                {
                  ...member,
                  id: "sibling",
                  branch_ref: "sibling-branch",
                  review_id: review.id,
                },
              ]
            : [primary];
        }),
      };
      bus.push();
      const rich = await screen.findByText("Canonical rich reply");
      const exact = view.store.getState().eventBus.byKey[exactKey];
      expect(exact?.ready).toBe(true);
      view.rerender(transcript(true));
      sendReview = false;
      stack = {
        ...stack,
        revision: 2,
        members: stack.members.map((member) =>
          member.id === "member"
            ? { ...member, state: "unauthorized" }
            : member,
        ),
      };
      bus.push();
      await waitFor(() => {
        expect(
          view.store.getState().eventBus.byKey[stackKey]?.frame?.payload,
        ).toMatchObject({ revision: 2 });
        if (bound) {
          expect(screen.getByText("Saved transcript")).toBeVisible();
          expect(
            screen.queryByText("Canonical rich reply"),
          ).not.toBeInTheDocument();
          expect(
            screen.queryByRole("button", { name: "Open discussion" }),
          ).not.toBeInTheDocument();
        } else {
          expect(screen.getByText("Canonical rich reply")).toBe(rich);
          expect(
            screen.getByRole("button", { name: "Open discussion" }),
          ).toBeEnabled();
        }
      });
      expect(view.store.getState().eventBus.byKey[exactKey]).toBe(exact);
    },
  );

  it.each(["review", "stack"] as const)(
    "keeps transcript comments editable while the exact %s snapshot is held",
    async (heldKey) => {
      let stage: "initial" | "hold" | "release" = "initial";
      const sourceAnchor = anchor("c1", "src/a.ts", "head", 1);
      const draftReview = {
        ...review,
        threads: review.threads.map((thread) => ({
          ...thread,
          contributions: thread.contributions.map((contribution) => ({
            ...contribution,
            blocks: [
              {
                id: "code",
                revision: 1,
                content: { kind: "code" as const, anchor: sourceAnchor },
              },
            ],
          })),
        })),
      };
      const bus = serveReviewBus(({ topic, scope }) => {
        if (topic !== "review.status" || scope.kind !== "project") return;
        const isStack = scope.variant === "stack";
        const selected = isStack === (heldKey === "stack");
        if (
          (stage === "hold" && selected) ||
          (stage === "release" && !selected)
        )
          return;
        if (isStack) return heldKey === "stack" ? manifest : null;
        if (scope.resource_id === "r1") return draftReview;
      });
      const comments = vi.fn();
      server.use(
        http.get("*/v1/reviews/r1/files", () =>
          HttpResponse.json({
            path: "src/a.ts",
            base: bytes("old\n"),
            head: bytes("new\n"),
            diff: "",
          }),
        ),
        http.post("*/v1/reviews/r1/anchors", () =>
          HttpResponse.json(sourceAnchor),
        ),
        http.post("*/v1/reviews/r1/comments", () => {
          comments();
          return HttpResponse.json(draftReview);
        }),
      );
      const { user, store } = render(
        <ReviewChatContribution
          extra={extra}
          chatId="chat-1"
          fallback={<p>Fallback body</p>}
        />,
      );
      start(bus, store);
      await user.click(
        await screen.findByRole("button", { name: "Load interactive block" }),
      );
      const head = await screen.findByLabelText(/^Head/);
      const editor = EditorView.findFromDOM(head);
      if (!editor) throw new Error("Missing transcript diff editor");
      act(() => editor.dispatch({ selection: { anchor: 0, head: 3 } }));
      await user.click(
        await screen.findByRole("button", { name: "Comment on selection" }),
      );
      const draft = await screen.findByLabelText("New comment on src/a.ts");
      const form = draft.closest("form");
      if (!form) throw new Error("Missing transcript comment form");
      stage = "hold";
      bus.disconnect();
      await waitFor(() =>
        expect(store.getState().eventBus.status).toBe("reconnecting"),
      );
      bus.recover();
      await waitFor(() =>
        expect(store.getState().eventBus.status).toBe("connected"),
      );
      await user.type(draft, "Local draft");
      expect(draft).toHaveValue("Local draft");
      expect(screen.getByLabelText("New comment on src/a.ts")).toBe(draft);
      expect(screen.getByRole("button", { name: "Comment" })).toBeDisabled();
      fireEvent.submit(form);
      expect(comments).not.toHaveBeenCalled();
      stage = "release";
      bus.push();
      await waitFor(() =>
        expect(screen.getByRole("button", { name: "Comment" })).toBeEnabled(),
      );
      await user.click(screen.getByRole("button", { name: "Comment" }));
      await waitFor(() => expect(comments).toHaveBeenCalledTimes(1));
    },
  );
});
