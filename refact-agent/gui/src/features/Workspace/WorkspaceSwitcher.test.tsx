import { afterEach, describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "../../utils/test-utils";
import { setUpStore } from "../../app/store";
import { createChatWithId } from "../Chat/Thread";
import { updateConfig } from "../Config/configSlice";
import { WorkspaceSwitcher } from "./WorkspaceSwitcher";
import {
  createWorkspace,
  selectActiveWorkspaceId,
  selectNamedWorkspaces,
} from "./namedWorkspaces";
import { workspaceSyncChanged } from "./sharedWorkspaceStatus";

const button = (name: string | RegExp) => screen.getByRole("button", { name });
const workspaceName = () =>
  screen.getByRole("textbox", { name: "Workspace name" });

afterEach(() => {
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

describe("WorkspaceSwitcher", () => {
  it("offers one icon-only copy control per saved named rail row and copies the project URL without credentials", async () => {
    window.history.replaceState(
      null,
      "",
      "/p/project-a/?token=secret&apiKey=private#/chat/current",
    );
    const store = setUpStore();
    const review = createWorkspace({ name: "Review" });
    store.dispatch(review);
    store.dispatch(createWorkspace({ name: "Local only" }));
    store.dispatch(
      workspaceSyncChanged({
        enabled: true,
        savedIds: ["default", review.payload.id],
      }),
    );
    const { user } = render(<WorkspaceSwitcher placement="rail" />, { store });
    const writeText = vi.spyOn(navigator.clipboard, "writeText");
    await user.click(button("Workspaces"));
    expect(
      screen.getAllByRole("button", { name: /^Copy workspace link for / }),
    ).toHaveLength(1);
    expect(
      screen.queryByRole("button", {
        name: "Copy workspace link for Local only",
      }),
    ).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Copy workspace link for Default" }),
    ).toBeNull();
    const copyReview = button("Copy workspace link for Review");
    expect(copyReview).toHaveTextContent(/^$/u);
    await user.click(copyReview);
    expect(await screen.findByText("Workspace link copied.")).toHaveAttribute(
      "role",
      "status",
    );
    expect(writeText).toHaveBeenCalledExactlyOnceWith(
      `${window.location.origin}/p/project-a/#/workspace/${review.payload.id}`,
    );
    expect(selectActiveWorkspaceId(store.getState())).not.toBe("default");
    expect(window.location.hash).toBe("#/chat/current");
  });

  it("provides a selectable clean URL when copying is denied", async () => {
    const store = setUpStore();
    const review = createWorkspace({ name: "Review" });
    store.dispatch(review);
    store.dispatch(
      workspaceSyncChanged({
        enabled: true,
        savedIds: ["default", review.payload.id],
      }),
    );
    const { user } = render(<WorkspaceSwitcher placement="rail" />, { store });
    vi.spyOn(navigator.clipboard, "writeText").mockRejectedValue(
      new Error("Clipboard unavailable"),
    );
    await user.click(button("Workspaces"));
    await user.click(button("Copy workspace link for Review"));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Clipboard unavailable. Copy the link manually.",
    );
    expect(screen.getByRole("textbox", { name: "Workspace link" })).toHaveValue(
      `${window.location.origin}/#/workspace/${review.payload.id}`,
    );
  });

  it("never offers workspace link copy on Home or on IDE hosts", async () => {
    const store = setUpStore();
    const review = createWorkspace({ name: "Review" });
    store.dispatch(review);
    store.dispatch(
      workspaceSyncChanged({
        enabled: true,
        savedIds: ["default", review.payload.id],
      }),
    );
    const home = render(<WorkspaceSwitcher placement="home" />, { store });
    expect(
      screen.queryByRole("button", { name: /^Copy workspace link/ }),
    ).toBeNull();
    expect(screen.getAllByRole("button").at(-1)).toBe(button("New workspace"));
    home.unmount();
    store.dispatch(updateConfig({ host: "vscode" }));
    const { user } = render(<WorkspaceSwitcher placement="rail" />, { store });
    await user.click(button("Workspaces"));
    expect(
      screen.queryByRole("button", { name: /^Copy workspace link/ }),
    ).toBeNull();
  });

  it("opens a fresh local chat when Default has never been used", async () => {
    const { store, user } = render(<WorkspaceSwitcher placement="home" />, {
      store: setUpStore({ pages: [{ name: "history" }] }),
    });
    expect(store.getState().chat.open_thread_ids).toEqual([]);
    const add = button("New workspace");
    expect(add).not.toHaveTextContent("New workspace");
    expect(screen.getAllByRole("button").at(-1)).toBe(add);
    await user.click(button("Default, 0 chats"));
    const state = store.getState();
    expect(state.pages.at(-1)?.name).toBe("chat");
    expect(state.workspace.activeTabId).toMatch(/^chat:draft:/);
    expect(state.chat.open_thread_ids).toEqual([state.chat.current_thread_id]);
  });
  it("counts distinct chats across the group without app and browser tabs", () => {
    const seeded = setUpStore();
    seeded.dispatch(createChatWithId({ id: "one" }));
    seeded.dispatch(createChatWithId({ id: "two" }));
    const { store } = render(<WorkspaceSwitcher placement="home" />, {
      preloadedState: {
        chat: seeded.getState().chat,
        workspace: {
          tabs: ["chat:one"],
          activeTabId: "chat:one",
          groups: {
            "chat:one": {
              focusedLeafId: "one",
              root: {
                kind: "split",
                id: "split",
                dir: "row",
                sizes: [0.5, 0.5],
                children: [
                  {
                    kind: "leaf",
                    id: "one",
                    tabIds: ["chat:one", "chat:two"],
                    activeTabId: "chat:one",
                  },
                  {
                    kind: "leaf",
                    id: "app",
                    tabIds: ["app:app", "browser:browser"],
                    activeTabId: "app:app",
                  },
                ],
              },
            },
          },
        },
      },
    });
    expect(store.getState().workspace.groups["chat:one"]?.root.kind).toBe(
      "split",
    );
    expect(button("Default, 2 chats")).toHaveAttribute("aria-current", "true");
  });

  it("validates names, creates from Home, then switches back to Default", async () => {
    const { store, user } = render(<WorkspaceSwitcher placement="home" />);
    await user.click(button("New workspace"));
    await user.type(workspaceName(), "  ");
    expect(button("Create")).toBeDisabled();
    await user.type(workspaceName(), "dEfAuLt ");
    expect(button("Create")).toBeDisabled();
    await user.clear(workspaceName());
    await user.type(workspaceName(), " Planning ");
    await user.click(button("Create"));
    expect(store.getState().pages.at(-1)).toEqual({ name: "chat" });
    expect(button(/^Planning,/)).toHaveAttribute("aria-current", "true");
    expect(
      selectNamedWorkspaces(store.getState()).map(({ name }) => name),
    ).toEqual(["Default", "Planning"]);
    await user.click(button(/^Default,/));
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
  });

  it("saves a copy, protects Default, and requires confirmation to remove", async () => {
    const { store, user } = render(<WorkspaceSwitcher placement="rail" />, {
      preloadedState: { pages: [{ name: "history" }, { name: "chat" }] },
    });
    const open = () => user.click(button("Workspaces"));
    await open();
    expect(
      screen.queryByRole("button", { name: /^(Rename|Remove) Default/ }),
    ).toBeNull();
    await user.click(button(/Save layout as/));
    await user.type(workspaceName(), "Review");
    await user.click(button("Save"));
    await open();
    await user.click(button("Rename Review"));
    await user.clear(workspaceName());
    await user.type(workspaceName(), "Later");
    await user.click(button("Save"));
    await open();
    await user.click(button(/^Default,/));
    expect(selectActiveWorkspaceId(store.getState())).toBe("default");
    expect(store.getState().pages).toEqual([
      { name: "history" },
      { name: "chat" },
    ]);
    await open();
    await user.click(button("Remove Later"));
    await user.click(button("Cancel"));
    await waitFor(() => expect(button("Workspaces")).toHaveFocus());
    expect(selectNamedWorkspaces(store.getState())).toHaveLength(2);
    await open();
    await user.click(button("Remove Later"));
    await user.click(button("Remove"));
    expect(selectNamedWorkspaces(store.getState())).toHaveLength(1);
  });
});
