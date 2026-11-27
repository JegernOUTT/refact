import { render, screen } from "@testing-library/react";
import { expect, it } from "vitest";
import { TurnProgressStatus } from "./index";

const turn = { version: 1, turn_id: 1 } as const;

it("leaves failed turns to the existing chat error displays", () => {
  render(<TurnProgressStatus progress={{ ...turn, stage: "failed" }} />);

  expect(screen.queryByRole("status")).not.toBeInTheDocument();
});

it.each([
  ["cancelled", "The request was cancelled."],
  ["blocked", "The request was blocked."],
] as const)("still announces a %s turn", (stage, label) => {
  render(<TurnProgressStatus progress={{ ...turn, stage }} />);

  expect(screen.getByRole("status")).toHaveTextContent(label);
});
