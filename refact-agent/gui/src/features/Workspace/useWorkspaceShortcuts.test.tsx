import type { ReactNode } from "react";
import { Provider } from "react-redux";
import { fireEvent, renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { setUpStore } from "../../app/store";
import { createChatWithId } from "../Chat/Thread";
import { updateConfig } from "../Config/configSlice";
import { setTerminalWorkbenchOpen } from "./TerminalPanel/terminalSlice";
import {
  openTab,
  setDockOpen,
  setDockSection,
  setPanelsForced,
} from "./workspaceSlice";
import { makeSurfaceKey } from "./surfaceKey";
import { useWorkspaceShortcuts } from "./useWorkspaceShortcuts";

function renderShortcuts() {
  const store = setUpStore();
  store.dispatch(createChatWithId({ id: "chat-a" }));
  store.dispatch(openTab(makeSurfaceKey("chat", "chat-a")));
  const wrapper = ({ children }: { children: ReactNode }) => (
    <Provider store={store}>{children}</Provider>
  );
  const view = renderHook(() => useWorkspaceShortcuts(), { wrapper });
  return { store, ...view };
}

describe("useWorkspaceShortcuts", () => {
  it("opens Python workspace with Ctrl+5", () => {
    const { store } = renderShortcuts();
    fireEvent.keyDown(window, { key: "5", ctrlKey: true });
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "python",
    });
  });
  it("toggles the current chat terminal without opening a closed dock", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(setTerminalWorkbenchOpen({ chatId: "chat-a", open: true }));
    store.dispatch(setDockOpen(false));
    rerender();

    fireEvent.keyDown(window, { key: "j", ctrlKey: true });
    expect(store.getState().terminal.workbenchOpenByChat["chat-a"]).toBe(false);
    expect(store.getState().workspace.dock?.open).toBe(false);

    fireEvent.keyDown(window, { key: "j", metaKey: true });
    expect(store.getState().terminal.workbenchOpenByChat["chat-a"]).toBe(true);
    expect(store.getState().workspace.dock?.open).toBe(false);
  });

  it("toggles the current chat terminal when the dock is already open", () => {
    const { store } = renderShortcuts();

    fireEvent.keyDown(window, { key: "j", ctrlKey: true });
    expect(store.getState().terminal.workbenchOpenByChat["chat-a"]).toBe(true);

    fireEvent.keyDown(window, { key: "j", metaKey: true });
    expect(store.getState().terminal.workbenchOpenByChat["chat-a"]).toBe(false);
    expect(store.getState().workspace.dock?.open).toBe(true);
  });

  it("maps digits 1-4 to files, git, agents, and active chats", () => {
    const { store } = renderShortcuts();

    fireEvent.keyDown(window, { key: "1", ctrlKey: true });
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "files",
    });

    fireEvent.keyDown(window, { key: "2", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("git");

    fireEvent.keyDown(window, { key: "3", metaKey: true });
    expect(store.getState().workspace.dock?.section).toBe("agents");

    fireEvent.keyDown(window, { key: "4", metaKey: true });
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "activity",
    });
  });

  it("reserves workspace shortcuts in the browser page sink but not ordinary textareas", () => {
    const { store } = renderShortcuts();
    const sink = document.createElement("textarea");
    document.body.appendChild(sink);
    try {
      fireEvent.keyDown(sink, { key: "b", ctrlKey: true });
      expect(store.getState().workspace.dock?.open).toBe(true);
      sink.dataset.browserPageInput = "";
      fireEvent.keyDown(sink, { key: "b", ctrlKey: true });
      expect(store.getState().workspace.dock?.open).toBe(false);
      expect(fireEvent.keyDown(sink, { key: "v", ctrlKey: true })).toBe(true);
    } finally {
      sink.remove();
    }
  });

  it("toggles the dock with the modifier B shortcut", () => {
    const { store } = renderShortcuts();

    fireEvent.keyDown(window, { key: "b", ctrlKey: true });
    expect(store.getState().workspace.dock?.open).toBe(false);

    fireEvent.keyDown(window, { key: "B", metaKey: true });
    expect(store.getState().workspace.dock?.open).toBe(true);
  });

  it("ignores the terminal shortcut when terminal capability is unavailable", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(
      updateConfig({
        capabilities: {
          filesPanel: true,
          gitPanel: true,
          terminalPanel: false,
        },
      }),
    );
    store.dispatch(setDockOpen(false));
    rerender();

    fireEvent.keyDown(window, { key: "j", ctrlKey: true });

    expect(
      store.getState().terminal.workbenchOpenByChat["chat-a"],
    ).toBeUndefined();
    expect(store.getState().workspace.dock?.open).toBe(false);
  });

  it("ignores section shortcuts whose capability is unavailable", () => {
    const store = setUpStore({
      config: {
        host: "web",
        lspPort: 8001,
        themeProps: { appearance: "dark" },
        capabilities: { filesPanel: false, gitPanel: true },
      },
    });
    const wrapper = ({ children }: { children: ReactNode }) => (
      <Provider store={store}>{children}</Provider>
    );
    store.dispatch(setDockSection("activity"));
    renderHook(() => useWorkspaceShortcuts(), { wrapper });

    fireEvent.keyDown(window, { key: "1", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("activity");
    fireEvent.keyDown(window, { key: "2", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("git");
  });

  it("keeps the agents section reachable without dock capabilities", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(
      updateConfig({
        capabilities: {
          filesPanel: false,
          gitPanel: false,
          terminalPanel: false,
        },
      }),
    );
    store.dispatch(setDockSection("files"));
    store.dispatch(setDockOpen(false));
    rerender();

    fireEvent.keyDown(window, { key: "1", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("files");
    fireEvent.keyDown(window, { key: "2", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("files");
    fireEvent.keyDown(window, { key: "4", ctrlKey: true });
    expect(store.getState().workspace.dock?.open).toBe(false);

    fireEvent.keyDown(window, { key: "3", ctrlKey: true });
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "agents",
    });
  });

  it("keeps terminal-only workspaces on the terminal-specific shortcut", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(
      updateConfig({
        capabilities: {
          filesPanel: false,
          gitPanel: false,
          terminalPanel: true,
        },
      }),
    );
    store.dispatch(setDockSection("files"));
    store.dispatch(setDockOpen(false));
    rerender();

    fireEvent.keyDown(window, { key: "j", metaKey: true });
    expect(store.getState().workspace.dock?.open).toBe(false);
    expect(store.getState().terminal.workbenchOpenByChat["chat-a"]).toBe(true);

    fireEvent.keyDown(window, { key: "4", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("files");
  });

  it("supports files, git, and task shortcuts when workspace panels are forced", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(
      updateConfig({
        capabilities: {
          filesPanel: false,
          gitPanel: false,
          terminalPanel: false,
        },
      }),
    );
    store.dispatch(setPanelsForced(true));
    store.dispatch(setDockOpen(false));
    rerender();

    fireEvent.keyDown(window, { key: "b", ctrlKey: true });
    expect(store.getState().workspace.dock?.open).toBe(true);

    fireEvent.keyDown(window, { key: "1", metaKey: true });
    expect(store.getState().workspace.dock?.section).toBe("files");
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    expect(store.getState().workspace.dock?.section).toBe("git");
    fireEvent.keyDown(window, { key: "4", metaKey: true });
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "activity",
    });
  });

  it("ignores task shortcuts when only task state exists without dock chrome", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(
      updateConfig({
        capabilities: {
          filesPanel: false,
          gitPanel: false,
          terminalPanel: false,
        },
      }),
    );
    store.dispatch(setDockSection("files"));
    store.dispatch(setDockOpen(false));
    rerender();

    fireEvent.keyDown(window, { key: "4", ctrlKey: true });

    expect(store.getState().workspace.dock).toMatchObject({
      open: false,
      section: "files",
    });
  });

  it("gates files-only workspace shortcuts by target", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(
      updateConfig({
        capabilities: {
          filesPanel: true,
          gitPanel: false,
          terminalPanel: false,
        },
      }),
    );
    store.dispatch(setDockSection("activity"));
    store.dispatch(setDockOpen(false));
    rerender();

    fireEvent.keyDown(window, { key: "b", ctrlKey: true });
    fireEvent.keyDown(window, { key: "1", ctrlKey: true });
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "files",
    });

    fireEvent.keyDown(window, { key: "4", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("activity");
    fireEvent.keyDown(window, { key: "1", ctrlKey: true });
    fireEvent.keyDown(window, { key: "2", ctrlKey: true });
    fireEvent.keyDown(window, { key: "j", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("files");
    expect(
      store.getState().terminal.workbenchOpenByChat["chat-a"],
    ).toBeUndefined();
  });

  it("gates git-only workspace shortcuts by target", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(
      updateConfig({
        capabilities: {
          filesPanel: false,
          gitPanel: true,
          terminalPanel: false,
        },
      }),
    );
    store.dispatch(setDockSection("activity"));
    store.dispatch(setDockOpen(false));
    rerender();

    fireEvent.keyDown(window, { key: "b", metaKey: true });
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "git",
    });

    fireEvent.keyDown(window, { key: "4", metaKey: true });
    expect(store.getState().workspace.dock?.section).toBe("activity");
    fireEvent.keyDown(window, { key: "2", metaKey: true });
    fireEvent.keyDown(window, { key: "1", metaKey: true });
    fireEvent.keyDown(window, { key: "j", metaKey: true });
    expect(store.getState().workspace.dock?.section).toBe("git");
    expect(
      store.getState().terminal.workbenchOpenByChat["chat-a"],
    ).toBeUndefined();
  });

  it("ignores panel shortcuts when no dock target is available", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(
      updateConfig({
        capabilities: {
          filesPanel: false,
          gitPanel: false,
          terminalPanel: false,
        },
      }),
    );
    store.dispatch(setDockSection("files"));
    store.dispatch(setDockOpen(false));
    rerender();

    for (const key of ["j", "1", "2", "4"]) {
      fireEvent.keyDown(window, { key, ctrlKey: true });
    }

    expect(store.getState().workspace.dock).toMatchObject({
      open: false,
      section: "files",
    });
    expect(
      store.getState().terminal.workbenchOpenByChat["chat-a"],
    ).toBeUndefined();
  });

  it("fires from non-typing input controls", () => {
    const { store } = renderShortcuts();
    const radio = document.body.appendChild(document.createElement("input"));
    radio.type = "radio";
    const checkbox = document.body.appendChild(document.createElement("input"));
    checkbox.type = "checkbox";

    fireEvent.keyDown(radio, { key: "2", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("git");
    fireEvent.keyDown(checkbox, { key: "4", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("activity");
    fireEvent.keyDown(radio, { key: "3", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("agents");
    fireEvent.keyDown(radio, { key: "1", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("files");
    fireEvent.keyDown(checkbox, { key: "j", ctrlKey: true });
    expect(store.getState().terminal.workbenchOpenByChat["chat-a"]).toBe(true);
    fireEvent.keyDown(radio, { key: "b", ctrlKey: true });
    expect(store.getState().workspace.dock?.open).toBe(false);

    radio.remove();
    checkbox.remove();
  });

  it("does not fire from typing controls, contenteditable regions, or xterm", () => {
    const { store } = renderShortcuts();
    const textInput = document.body.appendChild(
      document.createElement("input"),
    );
    textInput.type = "text";
    const bareInput = document.body.appendChild(
      document.createElement("input"),
    );
    const textarea = document.body.appendChild(
      document.createElement("textarea"),
    );
    const select = document.body.appendChild(document.createElement("select"));
    const editable = document.body.appendChild(document.createElement("div"));
    editable.contentEditable = "true";
    const terminal = document.body.appendChild(document.createElement("div"));
    terminal.className = "xterm";
    const terminalChild = terminal.appendChild(document.createElement("span"));

    fireEvent.keyDown(textInput, { key: "b", ctrlKey: true });
    fireEvent.keyDown(bareInput, { key: "1", ctrlKey: true });
    fireEvent.keyDown(textarea, { key: "2", ctrlKey: true });
    fireEvent.keyDown(select, { key: "3", ctrlKey: true });
    fireEvent.keyDown(editable, { key: "4", ctrlKey: true });
    fireEvent.keyDown(terminalChild, { key: "j", metaKey: true });

    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "files",
    });
    expect(
      store.getState().terminal.workbenchOpenByChat["chat-a"],
    ).toBeUndefined();

    textInput.remove();
    bareInput.remove();
    textarea.remove();
    select.remove();
    editable.remove();
    terminal.remove();
  });

  it("toggles the dock after a section shortcut moves focus to a rail button", () => {
    const { store } = renderShortcuts();
    const railButton = document.body.appendChild(
      document.createElement("button"),
    );
    railButton.ariaLabel = "Git";

    fireEvent.keyDown(window, { key: "2", ctrlKey: true });
    railButton.focus();
    expect(document.activeElement).toBe(railButton);
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "git",
    });

    fireEvent.keyDown(railButton, { key: "b", ctrlKey: true });
    expect(store.getState().workspace.dock?.open).toBe(false);

    railButton.remove();
  });

  it.each(["ide", "vscode", "jetbrains"] as const)(
    "keeps %s capability overrides from registering workspace shortcuts before opt-in",
    (host) => {
      const { store, rerender } = renderShortcuts();
      store.dispatch(
        updateConfig({
          host,
          capabilities: {
            filesPanel: true,
            gitPanel: true,
            terminalPanel: true,
          },
        }),
      );
      store.dispatch(setDockSection("activity"));
      store.dispatch(setDockOpen(false));
      rerender();

      for (const key of ["b", "j", "1", "2", "3", "4"]) {
        fireEvent.keyDown(window, { key, ctrlKey: true });
      }

      expect(store.getState().workspace.dock).toMatchObject({
        open: false,
        section: "activity",
      });
      expect(
        store.getState().terminal.workbenchOpenByChat["chat-a"],
      ).toBeUndefined();
    },
  );

  it("does not register workspace shortcuts for IDE hosts", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(updateConfig({ host: "vscode" }));
    rerender();

    fireEvent.keyDown(window, { key: "b", ctrlKey: true });
    fireEvent.keyDown(window, { key: "j", ctrlKey: true });
    fireEvent.keyDown(window, { key: "2", ctrlKey: true });
    fireEvent.keyDown(window, { key: "3", ctrlKey: true });

    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "files",
    });
    expect(
      store.getState().terminal.workbenchOpenByChat["chat-a"],
    ).toBeUndefined();
  });

  it("does not register forced panel shortcuts for IDE hosts", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(updateConfig({ host: "vscode" }));
    store.dispatch(setPanelsForced(true));
    store.dispatch(setDockSection("activity"));
    store.dispatch(setDockOpen(false));
    rerender();

    for (const key of ["b", "j", "1", "2", "3", "4"]) {
      fireEvent.keyDown(window, { key, ctrlKey: true });
    }

    expect(store.getState().workspace.dock).toMatchObject({
      open: false,
      section: "activity",
    });
    expect(
      store.getState().terminal.workbenchOpenByChat["chat-a"],
    ).toBeUndefined();
  });
});
