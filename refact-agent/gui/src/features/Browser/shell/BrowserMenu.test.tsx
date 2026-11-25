import { act } from "react-dom/test-utils";
import { screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import {
  openTab,
  selectBrowserWindows,
  showBrowserTabForChat,
} from "../../Workspace/workspaceSlice";
import { createDefaultChatState } from "../../../utils/test-utils";
import { BrowserMenu } from "./BrowserMenu";
import { createShellCommandBus } from "./shellCommands";
import {
  applyShellFixture,
  renderWithShell,
  shellDownload,
  shellHistory,
} from "./testUtils";

it("dispatches collapsed actions over the command bus and opens Browser settings", async () => {
  const commands = createShellCommandBus();
  const openDownloads = vi.fn();
  commands.register("openDownloads", openDownloads);
  const { user, store } = renderWithShell(
    <BrowserMenu runtimeId="runtime-a" tabId="tab-a" disabled={false} />,
    { commands },
  );
  act(() =>
    applyShellFixture(
      store,
      shellHistory().snapshot([], [shellDownload("download-a")]),
    ),
  );
  const trigger = screen.getByRole("button", { name: "Browser menu" });
  await user.click(trigger);
  await user.click(screen.getByRole("menuitem", { name: "Downloads" }));
  expect(openDownloads).toHaveBeenCalledOnce();
  await user.click(trigger);
  await user.click(screen.getByRole("menuitem", { name: "Settings" }));
  expect(store.getState().pages.at(-1)).toEqual({ name: "browser settings" });
});

it("uses the command bus for Forward and site security and shows the actual follow setting", async () => {
  const commands = createShellCommandBus();
  const forward = vi.fn();
  const openSecurity = vi.fn();
  commands.register("forward", forward);
  commands.register("openSecurity", openSecurity);
  const chat = createDefaultChatState();
  const chatId = chat.current_thread_id;
  const { user, store } = renderWithShell(
    <div role="toolbar">
      <BrowserMenu runtimeId="runtime-a" tabId="tab-a" disabled={false} />
    </div>,
    { commands, preloadedState: { chat } },
  );
  act(() => {
    store.dispatch(openTab(`chat:${chatId}`));
    store.dispatch(showBrowserTabForChat({ chatId, tabId: "tab-a" }));
  });
  expect(selectBrowserWindows(store.getState())[0]?.tabIds).toContain("tab-a");
  const toolbar = screen.getByRole("toolbar");
  toolbar.style.setProperty("--rf-browser-forward-overflow", "1");
  toolbar.style.setProperty("--rf-browser-security-overflow", "1");
  const trigger = screen.getByRole("button", { name: "Browser menu" });
  await user.click(trigger);
  await user.click(screen.getByRole("menuitem", { name: "Forward" }));
  expect(forward).toHaveBeenCalledOnce();
  await user.click(trigger);
  await user.click(screen.getByRole("menuitem", { name: /^Site security:/ }));
  expect(openSecurity).toHaveBeenCalledOnce();
  await user.click(trigger);
  const follow = screen.getByRole("menuitemcheckbox", { name: "Follow agent" });
  expect(follow).not.toBeChecked();
  await user.click(follow);
  await user.click(trigger);
  expect(
    screen.getByRole("menuitemcheckbox", { name: "Follow agent" }),
  ).toBeChecked();
  expect(
    screen
      .getByRole("menuitemcheckbox", { name: "Follow agent" })
      .querySelector("svg"),
  ).toBeVisible();
});
