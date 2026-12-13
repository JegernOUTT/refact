import { describe, it, expect, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import type { ChatMessages } from "../../services/refact/types";
import { describeActivity } from "./describeActivity";
import { LogoAnimation } from "../LogoAnimation/LogoAnimation";
import { TrajectoryActivity } from "./TrajectoryActivity";

const tools: ChatMessages = [
  {
    role: "assistant",
    content: null,
    tool_calls: [
      {
        id: "tool",
        index: 0,
        function: {
          name: "python",
          arguments: JSON.stringify({
            description: "Check attachment consent",
            code: "do_not_show()",
          }),
        },
      },
    ],
  },
];
describe("Live activity", () => {
  it("keeps one compact style through deltas and changes it on the next episode", () => {
    const live = <LogoAnimation compact isStreaming isWaiting={false} />;
    const { rerender } = render(live);
    const variant = () => screen.getByTestId("logo-animation").dataset.variant;
    const first = variant();
    expect(first).toBeTruthy();
    rerender(<LogoAnimation compact isStreaming isWaiting={false} />);
    expect(variant()).toBe(first);
    rerender(<LogoAnimation compact isStreaming={false} isWaiting />);
    expect(variant()).toBeUndefined();
    rerender(live);
    expect(variant()).not.toBe(first);
  });
  it("uses only an unresolved operation description, never raw code or a previous request", () => {
    expect(describeActivity(tools, "running_tools").label).toBe(
      "Check attachment consent",
    );
    expect(
      describeActivity(
        [...tools, { role: "tool", tool_call_id: "tool", content: "ok" }],
        "running_tools",
      ).label,
    ).toBe("Running tools");
    expect(
      describeActivity(
        [
          { role: "assistant", content: "Past reply" },
          { role: "user", content: "Next request" },
        ],
        "working",
      ).phase,
    ).toBeUndefined();
    expect(
      describeActivity(
        [{ role: "assistant", content: "Done", finish_reason: "stop" }],
        "working",
      ).phase,
    ).toBeUndefined();
  });
  it("does not show running motion for approvals or completed chats", () => {
    const onFollow = vi.fn();
    const { rerender } = render(
      <TrajectoryActivity
        activity="needs_approval"
        description="Needs approval"
        onFollow={onFollow}
      />,
    );
    expect(screen.getByText("Needs approval")).toBeVisible();
    expect(screen.queryByTestId("logo-animation")).toBeNull();
    screen.getByRole("button", { name: "Jump to latest" }).click();
    expect(onFollow).toHaveBeenCalledOnce();
    rerender(
      <TrajectoryActivity activity="completed" description="Completed" />,
    );
    expect(screen.queryByTestId("trajectory-tail")).toBeNull();
  });
});
