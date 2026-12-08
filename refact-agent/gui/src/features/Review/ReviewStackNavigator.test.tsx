import { screen, within } from "@testing-library/react";
import { describe, expect, it, onTestFinished, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { render } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import {
  isStackManifest,
  useGetReviewStackByChatQuery,
  isPreparedStack,
  isReviewHandoff,
  isReviewStackCumulative,
  type StackManifest,
  type StackMember,
} from "../../services/refact/review";
import { serveReviewBus, stopReviewBus } from "./reviewTestBus";
import { readableBranch } from "./labels";
import { ReviewStackNavigator } from "./ReviewStackNavigator";

function member(id: string, parent: string | null = null): StackMember {
  return {
    id,
    branch_ref: `branch-${id}`,
    parent_member_id: parent,
    declared_base_ref: parent ? `branch-${parent}` : "main",
    resolved_base_oid: "base",
    head_oid: "head",
    pr_identity: null,
    review_id: `review-${id}`,
    state: "ready",
    reason: null,
  };
}
function manifest(): StackManifest {
  return {
    schema_version: 1,
    id: "stack",
    owner_chat_id: "chat",
    revision: 2,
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
    members: [member("a"), member("b", "a"), member("c", "a")],
  };
}

describe("Review stack DTO guards", () => {
  it("validates nested members, scope and pending question rather than trusting arrays", () => {
    const stack = manifest();
    expect(isStackManifest(stack)).toBe(true);
    expect(isStackManifest({ ...stack, members: [{}] })).toBe(false);
    expect(isStackManifest({ ...stack, revision: NaN })).toBe(false);
    expect(
      isStackManifest({
        ...stack,
        scope_choice: { ...stack.scope_choice, scope: "all" },
      }),
    ).toBe(false);
    const prepared = {
      status: "pending_scope_choice",
      manifest: stack,
      question: {
        id: "scope",
        type: "single_select",
        text: "Choose",
        options: ["Only PR", "Whole stack"],
      },
      fingerprint: "digest",
      acquisition: "local only",
    };
    expect(isPreparedStack(prepared)).toBe(true);
    expect(
      isPreparedStack({
        ...prepared,
        question: { ...prepared.question, options: [true] },
      }),
    ).toBe(false);
    expect(
      isReviewHandoff({
        review_id: "r",
        revision: 2,
        stack_revision: null,
        markdown: "# Review",
        filename: "review.md",
        scope: "review",
      }),
    ).toBe(true);
    expect(isReviewHandoff({ review_id: "r", revision: 2 })).toBe(false);
    expect(
      isReviewStackCumulative({
        comparison_id: "c",
        stack_id: "s",
        stack_revision: 1,
        member_id: "a",
        read_only: true,
        annotation_target: null,
        candidate: {},
      }),
    ).toBe(false);
  });

  it("returns structured shape errors without leaking response data", async () => {
    const bus = serveReviewBus(({ topic }) =>
      topic === "review.status"
        ? { private_payload: "secret-marker" }
        : undefined,
    );
    function Probe() {
      const { error } = useGetReviewStackByChatQuery({ chatId: "chat" });
      return error ? <p role="alert">{JSON.stringify(error)}</p> : null;
    }
    const { store } = render(<Probe />);
    bus.start(store);
    try {
      const error = JSON.parse(
        (await screen.findByRole("alert")).textContent ?? "null",
      ) as unknown;
      expect(error).toMatchObject({
        status: "CUSTOM_ERROR",
        data: { code: "invalid_review_response" },
      });
      expect(JSON.stringify(error)).not.toContain("secret-marker");
    } finally {
      stopReviewBus(store);
    }
  });
});

describe("ReviewStackNavigator", () => {
  const list = () => screen.getByRole("list", { name: "Stack pull requests" });
  const current = () =>
    within(list())
      .getAllByRole("button")
      .find((button) => button.getAttribute("aria-current") === "true");

  it("shows a captured stack by position and offers no stack comparison", () => {
    const stack = manifest();
    stack.members[1].reason = "entry:recorded_comparisons:history";
    stack.members[1].declared_base_ref = "saved-base";
    stack.members[1].pr_identity = {
      host: "github.com",
      repository: "acme/widgets",
      number: 12,
    };
    render(
      <ReviewStackNavigator
        stack={stack}
        selectedMemberId="b"
        onSelect={vi.fn()}
        comparison="cumulative"
        onComparisonChange={vi.fn()}
      />,
    );
    expect(screen.queryByRole("radio")).toBeNull();
    expect(screen.getByText("2 of 3")).toHaveAttribute(
      "title",
      expect.stringContaining("Base: saved-base (base)\nHead: head"),
    );
    expect(current()).toHaveAccessibleName(
      /^#12 branch-b, branch-b, saved base saved-base/,
    );
    expect(within(list()).getAllByRole("button")).toHaveLength(3);
  });

  it("browses forks without activating execution or making API requests", async () => {
    const requests = vi.fn();
    server.use(
      http.all("*/v1/review-stacks/*", () => {
        requests();
        return HttpResponse.json(null);
      }),
    );
    const onSelect = vi.fn();
    const onComparisonChange = vi.fn();
    const { user } = render(
      <ReviewStackNavigator
        stack={manifest()}
        selectedMemberId="b"
        onSelect={onSelect}
        comparison="parent"
        onComparisonChange={onComparisonChange}
        activeReviewId="review-a"
      />,
    );
    expect(
      screen.getByLabelText("Current execution member: branch-a"),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", {
        name: /branch-a.*current execution member/,
      }),
    ).toBeEnabled();
    const b = screen.getByRole("button", { name: /branch-b.*parent branch-a/ });
    const c = screen.getByRole("button", { name: /branch-c.*parent branch-a/ });
    expect(b.closest("li")?.style.getPropertyValue("--stack-depth")).toBe("0");
    expect(c.closest("li")?.style.getPropertyValue("--stack-depth")).toBe("1");
    await user.click(c);
    expect(onSelect).toHaveBeenCalledWith("c");
    expect(current()).toBe(b);
    await user.click(screen.getByRole("button", { name: "Next pull request" }));
    expect(onSelect).toHaveBeenLastCalledWith("c");
    await user.click(
      screen.getByRole("button", { name: "Previous pull request" }),
    );
    expect(onSelect).toHaveBeenLastCalledWith("a");
    b.focus();
    await user.keyboard("{ArrowDown}");
    expect(c).toHaveFocus();
    expect(
      screen.getByRole("radio", { name: "Parent-relative" }),
    ).toBeEnabled();
    expect(screen.getByRole("radio", { name: "Whole stack" })).toBeEnabled();
    await user.click(screen.getByRole("radio", { name: "Whole stack" }));
    expect(onComparisonChange).toHaveBeenCalledWith("cumulative");
    expect(requests).not.toHaveBeenCalled();
  });

  it("retains unavailable historical members and disables outside-scope branches", async () => {
    const stack = manifest();
    stack.scope_choice.scope = "single";
    const onSelect = vi.fn();
    const { user, rerender } = render(
      <ReviewStackNavigator
        stack={stack}
        selectedMemberId="a"
        onSelect={onSelect}
        comparison="parent"
        onComparisonChange={vi.fn()}
      />,
    );
    expect(screen.getByRole("radio", { name: "Whole stack" })).toBeDisabled();
    const outside = screen.getByRole("button", {
      name: /branch-b.*outside selected scope/,
    });
    expect(outside).toBeDisabled();
    expect(outside).toHaveAttribute(
      "title",
      expect.stringContaining("outside selected scope"),
    );
    expect(
      screen.getByRole("button", { name: "Next pull request" }),
    ).toBeDisabled();
    await user.click(outside);
    stack.scope_choice.scope = "whole";
    stack.members[1].state = "unauthorized";
    stack.members[2].state = "removed";
    rerender(
      <ReviewStackNavigator
        stack={stack}
        selectedMemberId="a"
        onSelect={onSelect}
        comparison="parent"
        onComparisonChange={vi.fn()}
      />,
    );
    expect(
      screen.getByRole("button", { name: /branch-b.*unauthorized/ }),
    ).toBeDisabled();
    expect(
      screen.getByRole("button", { name: /branch-c.*Historical · removed/ }),
    ).toBeDisabled();
    expect(onSelect).not.toHaveBeenCalled();
  });

  it("names pull requests by title and reads Graphite branch names", () => {
    const stack = manifest();
    stack.title = "Parser hardening";
    stack.members[0].title = "Teach the parser to skip comments";
    stack.members[0].pr_identity = {
      host: "github.com",
      repository: "acme/widgets",
      number: 7,
    };
    stack.members[1].branch_ref = "12-03-lsm_use_a_job_s_service_token";
    stack.members[2].branch_ref = "origin/feature/plain-name";
    render(
      <ReviewStackNavigator
        stack={stack}
        selectedMemberId="a"
        onSelect={vi.fn()}
        comparison="parent"
        onComparisonChange={vi.fn()}
      />,
    );
    expect(screen.getByText("Parser hardening")).toBeInTheDocument();
    expect(current()).toHaveAccessibleName(
      /^#7 Teach the parser to skip comments, branch-a, parent main/,
    );
    expect(
      within(list()).getByText("lsm use a job s service token"),
    ).toBeInTheDocument();
    expect(within(list()).getByText("feature/plain-name")).toBeInTheDocument();
    expect(readableBranch("main")).toBe("main");
    expect(readableBranch("12-03-hotfix")).toBe("12-03-hotfix");
  });

  it("keeps a linear stack flat and indents only forks", () => {
    const stack = manifest();
    stack.members = [member("a"), member("b", "a"), member("c", "b")];
    const { rerender } = render(
      <ReviewStackNavigator
        stack={stack}
        selectedMemberId="a"
        onSelect={vi.fn()}
        comparison="parent"
        onComparisonChange={vi.fn()}
      />,
    );
    const depths = () =>
      within(list())
        .getAllByRole("listitem")
        .map((item) => item.style.getPropertyValue("--stack-depth"));
    expect(depths()).toEqual(["0", "0", "0"]);
    stack.members = [
      member("a"),
      member("b", "a"),
      member("c", "a"),
      member("d", "c"),
    ];
    rerender(
      <ReviewStackNavigator
        stack={{ ...stack }}
        selectedMemberId="a"
        onSelect={vi.fn()}
        comparison="parent"
        onComparisonChange={vi.fn()}
      />,
    );
    expect(depths()).toEqual(["0", "0", "1", "1"]);
  });

  it("collapses the list but keeps the current pull request in view", async () => {
    window.localStorage.removeItem("refact.review.stackListOpen");
    const stack = manifest();
    stack.members[1].title = "Report parser errors";
    const { user, unmount } = render(
      <ReviewStackNavigator
        stack={stack}
        selectedMemberId="b"
        onSelect={vi.fn()}
        comparison="parent"
        onComparisonChange={vi.fn()}
      />,
    );
    const hide = screen.getByRole("button", { name: "Hide pull requests" });
    expect(hide).toHaveAttribute("aria-controls", list().id);
    await user.click(hide);
    expect(
      screen.queryByRole("list", { name: "Stack pull requests" }),
    ).toBeNull();
    expect(screen.getByText("Report parser errors")).toBeInTheDocument();
    const show = screen.getByRole("button", { name: "Show pull requests" });
    expect(show).toHaveAttribute("aria-expanded", "false");
    expect(show).not.toHaveAttribute("aria-controls");
    unmount();
    render(
      <ReviewStackNavigator
        stack={stack}
        selectedMemberId="b"
        onSelect={vi.fn()}
        comparison="parent"
        onComparisonChange={vi.fn()}
      />,
    );
    expect(
      screen.queryByRole("list", { name: "Stack pull requests" }),
    ).toBeNull();
    window.localStorage.removeItem("refact.review.stackListOpen");
  });

  it("scrolls a long list, not the page, to keep the current pull request visible", () => {
    const stack = manifest();
    stack.members = Array.from({ length: 40 }, (_, index) =>
      member(`m${index}`, index ? `m${index - 1}` : null),
    );
    const box = (top: number, height: number) =>
      DOMRect.fromRect({ x: 0, y: top, width: 0, height });
    const rect = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect");
    const layout = rect.getMockImplementation();
    rect.mockImplementation(function (this: HTMLElement) {
      if (this.tagName === "OL") return box(100, 300);
      const ol = this.closest("ol");
      const li = this.closest("li");
      if (!ol || !li || this.getAttribute("aria-current") !== "true")
        return box(0, 0);
      const index = Array.from(ol.children).indexOf(li);
      return box(100 + index * 30 - ol.scrollTop, 30);
    });
    onTestFinished(() => {
      if (layout) rect.mockImplementation(layout);
    });
    const props = {
      stack,
      onSelect: vi.fn(),
      comparison: "parent" as const,
      onComparisonChange: vi.fn(),
    };
    const { rerender } = render(
      <ReviewStackNavigator {...props} selectedMemberId="m30" />,
    );
    expect(list().scrollTop).toBe(630);
    rerender(<ReviewStackNavigator {...props} selectedMemberId="m31" />);
    expect(list().scrollTop).toBe(660);
    rerender(<ReviewStackNavigator {...props} selectedMemberId="m2" />);
    expect(list().scrollTop).toBe(60);
    rerender(<ReviewStackNavigator {...props} selectedMemberId="m4" />);
    expect(list().scrollTop).toBe(60);
  });
});
