import type { ReactNode } from "react";
import { Provider } from "react-redux";
import { fireEvent, renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { push } from "../Pages/pagesSlice";
import {
  createWorkspace,
  selectActiveWorkspaceId,
  selectWorkspaceZoom,
} from "./namedWorkspaces";
import { setUpStore } from "../../app/store";
import { createChatWithId } from "../Chat/Thread";
import { updateConfig } from "../Config/configSlice";
import { setTerminalWorkbenchOpen } from "./TerminalPanel/terminalSlice";
import {
  openTab,
  selectVisibleSurfaceKeys,
  setDockOpen,
  setDockSection,
  setPanelsForced,
} from "./workspaceSlice";
import { makeSurfaceKey } from "./surfaceKey";
import {
  dispatchWorkspaceShortcut,
  useWorkspaceShortcuts,
  type WorkspaceShortcutKey,
} from "./useWorkspaceShortcuts";

function renderShortcuts() {
  const store = setUpStore();
  store.dispatch(setDockOpen(true));
  store.dispatch(createChatWithId({ id: "chat-a" }));
  store.dispatch(openTab(makeSurfaceKey("chat", "chat-a")));
  const wrapper = ({ children }: { children: ReactNode }) => (
    <Provider store={store}>{children}</Provider>
  );
  const view = renderHook(() => useWorkspaceShortcuts(), { wrapper });
  return { store, ...view };
}

describe("useWorkspaceShortcuts", () => {
  it("switches layouts, returns to the previous workspace and zooms without taking text undo", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(push({ name: "chat" }));
    const second = createWorkspace({ name: "QA", copy: true });
    store.dispatch(second);
    rerender();
    fireEvent.keyDown(window, { key: "1", altKey: true });
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
    fireEvent.keyDown(window, { key: "0", altKey: true });
    expect(selectActiveWorkspaceId(store.getState())).toBe(second.payload.id);
    const input = document.createElement("textarea");
    document.body.appendChild(input);
    try {
      fireEvent.keyDown(input, { key: "z", altKey: true });
      fireEvent.keyDown(window, { key: "z", ctrlKey: true });
      expect(selectWorkspaceZoom(store.getState())).toBeNull();
    } finally {
      input.remove();
    }
    fireEvent.keyDown(window, { key: "Ω", code: "KeyZ", altKey: true });
    expect(selectWorkspaceZoom(store.getState())).toBe("chat:chat-a");
    fireEvent.keyDown(window, { key: "Escape" });
    expect(selectWorkspaceZoom(store.getState())).toBeNull();
  });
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

  it("leaves workspace shortcuts pressed in the browser page to the page", () => {
    const { store } = renderShortcuts();
    const sink = document.body.appendChild(document.createElement("textarea"));
    sink.dataset.browserPageInput = "";
    const before = {
      dock: store.getState().workspace.dock,
      activeTabId: store.getState().workspace.activeTabId,
    };
    try {
      for (const key of ["b", "j", "1", "2", "3", "4", "5"]) {
        expect(fireEvent.keyDown(sink, { key, ctrlKey: true })).toBe(true);
        expect(fireEvent.keyDown(sink, { key, metaKey: true })).toBe(true);
      }
      expect(
        fireEvent.keyDown(sink, { key: "9", code: "Digit9", altKey: true }),
      ).toBe(true);
      expect(store.getState().workspace.dock).toEqual(before.dock);
      expect(store.getState().workspace.activeTabId).toBe(before.activeTabId);
      expect(selectVisibleSurfaceKeys(store.getState())).not.toContain(
        "git:main",
      );
      expect(
        store.getState().terminal.workbenchOpenByChat["chat-a"],
      ).toBeUndefined();
    } finally {
      sink.remove();
    }
  });

  it("matches shortcuts of non-Latin layouts by their physical key, also when replayed", () => {
    const { store } = renderShortcuts();
    fireEvent.keyDown(window, { key: "и", code: "KeyB", ctrlKey: true });
    expect(store.getState().workspace.dock?.open).toBe(false);
    expect(
      dispatchWorkspaceShortcut({
        key: "и",
        code: "KeyB",
        altKey: false,
        ctrlKey: true,
        metaKey: false,
        shiftKey: false,
      }),
    ).toBe(true);
    expect(store.getState().workspace.dock?.open).toBe(true);
    fireEvent.keyDown(window, { key: "ч", code: "Digit2", ctrlKey: true });
    expect(store.getState().workspace.dock?.section).toBe("git");
  });

  it("never toggles on a replayed auto-repeat", () => {
    const { store } = renderShortcuts();
    expect(
      dispatchWorkspaceShortcut({
        key: "b",
        code: "KeyB",
        altKey: false,
        ctrlKey: true,
        metaKey: false,
        shiftKey: false,
        repeat: true,
      }),
    ).toBe(false);
    expect(store.getState().workspace.dock?.open).toBe(true);
  });

  it("runs a workspace shortcut the browser page did not prevent", () => {
    const { store } = renderShortcuts();
    const key = (name: string, modifiers: Partial<WorkspaceShortcutKey>) => ({
      key: name,
      code: "",
      altKey: false,
      ctrlKey: false,
      metaKey: false,
      shiftKey: false,
      ...modifiers,
    });
    expect(dispatchWorkspaceShortcut(key("b", { ctrlKey: true }))).toBe(true);
    expect(store.getState().workspace.dock?.open).toBe(false);
    expect(dispatchWorkspaceShortcut(key("2", { metaKey: true }))).toBe(true);
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "git",
    });
    expect(dispatchWorkspaceShortcut(key("j", { ctrlKey: true }))).toBe(true);
    expect(store.getState().terminal.workbenchOpenByChat["chat-a"]).toBe(true);
    expect(selectVisibleSurfaceKeys(store.getState())).not.toContain(
      "git:main",
    );
    expect(
      dispatchWorkspaceShortcut(key("9", { code: "Digit9", altKey: true })),
    ).toBe(true);
    expect(selectVisibleSurfaceKeys(store.getState())).toContain("git:main");

    expect(dispatchWorkspaceShortcut(key("k", { ctrlKey: true }))).toBe(false);
    expect(
      dispatchWorkspaceShortcut(key("b", { ctrlKey: true, shiftKey: true })),
    ).toBe(false);
    expect(store.getState().workspace.dock).toMatchObject({
      open: true,
      section: "git",
    });
  });

  it("reports a declined shortcut as unhandled where workspace shortcuts are off", () => {
    const { store, rerender } = renderShortcuts();
    store.dispatch(updateConfig({ host: "vscode" }));
    rerender();
    expect(
      dispatchWorkspaceShortcut({
        key: "b",
        code: "KeyB",
        altKey: false,
        ctrlKey: true,
        metaKey: false,
        shiftKey: false,
      }),
    ).toBe(false);
    expect(store.getState().workspace.dock?.open).toBe(true);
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
