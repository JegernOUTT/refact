import { act } from "react-dom/test-utils";
import { screen } from "@testing-library/react";
import { expect, it } from "vitest";
import { LoadingBar } from "./LoadingBar";
import {
  applyShellFixture,
  renderWithShell,
  shellHistory,
  shellTab,
} from "./testUtils";

it("keeps progress monotonic until idle and resets for the next navigation", () => {
  const tabId = "tab-a";
  const runtimeId = "runtime-a";
  const { store } = renderWithShell(
    <LoadingBar runtimeId={runtimeId} tabId={tabId} />,
  );
  const events = shellHistory(runtimeId);
  const snapshot = events.snapshot([
    shellTab(tabId, { loading: true, progress: 0.6 }),
  ]);
  act(() => applyShellFixture(store, snapshot));
  const update = (loading: boolean, progress: number) =>
    act(() =>
      applyShellFixture(
        store,
        events.next({
          type: "tab_updated",
          tab_id: tabId,
          patch: { loading, progress },
        }),
      ),
    );
  expect(screen.getByRole("progressbar")).toHaveAttribute("value", "0.6");
  update(true, 0.3);
  expect(screen.getByRole("progressbar")).toHaveAttribute("value", "0.6");
  update(true, 0.8);
  expect(screen.getByRole("progressbar")).toHaveAttribute("value", "0.8");
  update(true, 0.1);
  expect(screen.getByRole("progressbar")).toHaveAttribute("value", "0.1");
  update(false, 1);
  expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();
  update(true, 0.1);
  expect(screen.getByRole("progressbar")).toHaveAttribute("value", "0.1");
});
