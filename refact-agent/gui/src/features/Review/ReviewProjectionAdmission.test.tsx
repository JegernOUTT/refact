import { cleanup, fireEvent, screen, waitFor } from "@testing-library/react";
import { useLayoutEffect } from "react";
import { afterEach, describe, expect, it } from "vitest";
import {
  useGetReviewByChatQuery,
  useGetReviewDeliveriesQuery,
  useGetReviewQuery,
  useGetReviewStackByChatQuery,
  type StackManifest,
} from "../../services/refact/review";
import { render } from "../../utils/test-utils";
import { updateConfig } from "../Config/configSlice";
import { makeReview } from "./reviewFixtures";
import { serveReviewBus, stopReviewBus } from "./reviewTestBus";

const stores: ReturnType<typeof render>["store"][] = [];
afterEach(() => {
  cleanup();
  stores.splice(0).forEach(stopReviewBus);
});

const stack: StackManifest = {
  schema_version: 1,
  id: "stack",
  owner_chat_id: "a",
  revision: 1,
  title: "Stack",
  repository: "/fixture",
  source: { kind: "provided_manifest", reference: null },
  root_base_ref: "main",
  root_base_oid: null,
  scope_choice: {
    scope: "whole",
    selected_member_id: "member",
    confirmed: true,
    explicit_request: true,
  },
  members: [],
};

function ReviewProbe({
  id,
  label = "review",
  onCommit,
}: {
  id: string;
  label?: string;
  onCommit?: (text: string) => void;
}) {
  const review = useGetReviewQuery({ reviewId: id });
  const byChat = useGetReviewByChatQuery({ chatId: id });
  const byStack = useGetReviewStackByChatQuery({ chatId: id });
  const deliveries = useGetReviewDeliveriesQuery({ reviewId: id });
  const text = [review, byChat, byStack, deliveries]
    .map(({ data }) =>
      Array.isArray(data)
        ? data.map(({ contribution_id }) => contribution_id).join(",")
        : data?.title ?? "-",
    )
    .join(" / ");
  useLayoutEffect(() => onCommit?.(text), [onCommit, text]);
  return (
    <>
      <output aria-label={label}>{text}</output>
      {[review, byChat, byStack, deliveries].map(({ error, refetch }, index) =>
        error && "code" in error && error.code === "revoked" ? (
          <button key={index} onClick={refetch} type="button">
            Retry revoked scope
          </button>
        ) : null,
      )}
    </>
  );
}

function reviewFeed() {
  let phase: string | undefined = "original";
  const bus = serveReviewBus(({ topic, scope }) => {
    if (!phase || scope.kind !== "project") return undefined;
    const id = scope.resource_id ?? "unknown";
    if (topic === "review.deliveries")
      return [
        {
          id: `delivery-${id}`,
          review_id: id,
          contribution_id: `${phase}-${id}-delivery`,
          owner_chat_id: id,
          delivered: false,
        },
      ];
    const kind = scope.variant ?? "id";
    const title = `${phase}-${id}-${kind}`;
    return kind === "stack"
      ? { ...stack, owner_chat_id: id, title }
      : makeReview({ id, owner_chat_id: id, title });
  });
  return {
    ...bus,
    setPhase: (value: typeof phase) => {
      phase = value;
    },
  };
}

const empty = "- / - / - / -";
const textFor = (phase: string, id: string) =>
  ["id", "chat", "stack", "delivery"]
    .map((kind) => `${phase}-${id}-${kind}`)
    .join(" / ");

describe("Review projection admission", () => {
  it.each(["revoked", "fresh"] as const)(
    "does not render the prior cut after an offline remount (%s response)",
    async (result) => {
      const bus = reviewFeed();
      const view = render(<ReviewProbe id="a" />);
      stores.push(view.store);
      bus.start(view.store);
      await screen.findByText(textFor("original", "a"));
      bus.disconnect();
      await waitFor(() =>
        expect(view.store.getState().eventBus.status).toBe("reconnecting"),
      );

      view.rerender(<></>);
      bus.setPhase(undefined);
      const remountCommits: string[] = [];
      view.rerender(
        <ReviewProbe
          id="a"
          onCommit={(text) => {
            remountCommits.push(text);
          }}
        />,
      );
      expect(screen.getByLabelText("review")).toHaveTextContent(empty);
      bus.recover();
      await waitFor(() =>
        expect(view.store.getState().eventBus.status).toBe("connected"),
      );
      const interests = bus.controls.at(-1)?.replace;
      expect(interests).toHaveLength(4);
      expect(interests?.every(({ cursor }) => cursor === undefined)).toBe(true);
      expect(screen.getByLabelText("review")).toHaveTextContent(empty);

      if (result === "revoked") {
        bus.revoke("a");
        await waitFor(() =>
          expect(screen.getAllByText("Retry revoked scope")).toHaveLength(4),
        );
        expect(screen.getByLabelText("review")).toHaveTextContent(empty);
        bus.setPhase("fresh");
        for (const retry of screen.getAllByText("Retry revoked scope"))
          fireEvent.click(retry);
      } else {
        bus.setPhase("fresh");
        bus.push();
      }
      await screen.findByText(textFor("fresh", "a"));
      expect(remountCommits[0]).toBe(empty);
      expect(remountCommits.join(" ")).not.toContain("original");
    },
  );

  it("preserves a continuously observed scope but not a scope revisited after switching away", async () => {
    const bus = reviewFeed();
    const view = render(
      <>
        <ReviewProbe id="a" />
        <ReviewProbe id="a" label="sibling" />
      </>,
    );
    stores.push(view.store);
    bus.start(view.store);
    await waitFor(() =>
      expect(screen.getAllByText(textFor("original", "a"))).toHaveLength(2),
    );

    bus.setPhase(undefined);
    view.rerender(<ReviewProbe id="a" label="sibling" />);
    expect(screen.getByLabelText("sibling")).toHaveTextContent(
      textFor("original", "a"),
    );

    bus.setPhase("new-scope");
    view.rerender(<ReviewProbe id="b" label="sibling" />);
    await screen.findByText(textFor("new-scope", "b"));

    bus.setPhase(undefined);
    view.rerender(<ReviewProbe id="a" label="sibling" />);
    expect(screen.getByLabelText("sibling")).toHaveTextContent(empty);
    await waitFor(() => {
      const interests = bus.controls.at(-1)?.replace;
      expect(interests).toHaveLength(4);
      expect(
        interests?.every(
          ({ scope, cursor }) =>
            scope.kind === "project" &&
            scope.resource_id === "a" &&
            cursor === undefined,
        ),
      ).toBe(true);
    });
    bus.setPhase("fresh");
    bus.push();
    await screen.findByText(textFor("fresh", "a"));
  });

  it("waits for a new runtime cut for the same Review identifiers", async () => {
    const bus = reviewFeed();
    const view = render(<ReviewProbe id="a" />);
    stores.push(view.store);
    bus.start(view.store);
    await screen.findByText(textFor("original", "a"));

    bus.setPhase(undefined);
    view.store.dispatch(updateConfig({ lspUrl: "http://127.0.0.1:24482" }));
    await waitFor(() => {
      expect(bus.requests.at(-1)?.url).toBe(
        "http://127.0.0.1:24482/v1/event-bus",
      );
      expect(view.store.getState().eventBus.status).toBe("connected");
    });
    expect(screen.getByLabelText("review")).toHaveTextContent(empty);
    const interests = bus.controls.at(-1)?.replace;
    expect(interests).toHaveLength(4);
    expect(interests?.every(({ cursor }) => cursor === undefined)).toBe(true);

    bus.setPhase("new-runtime");
    bus.push();
    await screen.findByText(textFor("new-runtime", "a"));
  });

  it("does not admit a pre-remount control revision or its frames", async () => {
    const bus = reviewFeed();
    const remountCommits: string[] = [];
    const record = (text: string) => {
      remountCommits.push(text);
    };
    const panes = (mount: string, extra = false) => (
      <>
        <ReviewProbe
          key={mount}
          id="a"
          onCommit={mount === "remounted" ? record : undefined}
        />
        <ReviewProbe key="witness" id="witness" label="witness" />
        {extra && <ReviewProbe key="extra" id="extra" label="extra" />}
      </>
    );
    const view = render(panes("original"));
    stores.push(view.store);
    bus.start(view.store);
    await screen.findByText(textFor("original", "a"));
    await screen.findByText(textFor("original", "witness"));

    const previousCount = bus.controls.length;
    const ackPrior = bus.holdNextControl();
    try {
      view.rerender(panes("original", true));
      await waitFor(() => expect(bus.controls).toHaveLength(previousCount + 1));
      view.rerender(panes("remounted", true));
      expect(screen.getByLabelText("review")).toHaveTextContent(empty);
      expect(remountCommits).toEqual([empty]);
      const ackFresh = bus.holdNextControl();
      try {
        ackPrior();
        bus.setPhase("prior-revision");
        await screen.findByText(textFor("prior-revision", "extra"));
        bus.push();
        await screen.findByText(textFor("prior-revision", "witness"));
        expect(screen.getByLabelText("review")).toHaveTextContent(empty);
        await waitFor(() => {
          const control = bus.controls.at(-1);
          expect(control?.request_id).toBeGreaterThan(previousCount + 1);
          const interests = control?.reset ?? control?.replace;
          expect(
            interests?.filter(
              ({ scope }) =>
                scope.kind === "project" && scope.resource_id === "a",
            ),
          ).toHaveLength(4);
        });
        bus.setPhase("fresh");
        ackFresh();
        await screen.findByText(textFor("fresh", "a"));
        expect(remountCommits.join(" ")).not.toMatch(/original|prior-revision/);
      } finally {
        ackFresh();
      }
    } finally {
      ackPrior();
    }
  });
});
