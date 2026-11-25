import { act } from "react-dom/test-utils";
import { screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore } from "../../../app/store";
import { addInputValue } from "../../../components/ChatForm/actions";
import { server } from "../../../utils/mockServer";
import { createDefaultChatState } from "../../../utils/test-utils";
import {
  openTab,
  selectBrowserViewOwners,
} from "../../Workspace/workspaceSlice";
import { ContextMenu, type ContextMenuProps } from "./ContextMenu";
import { renderWithShell } from "./testUtils";
import {
  createShellCommandBus,
  type ShellContextMenuRequest,
} from "./shellCommands";

import {
  CLIPBOARD_NOTICES,
  useClipboardBridge,
  useEditableActions,
  type BrowserInputScope,
} from "./useClipboardBridge";

const point = {
  x: 11,
  y: 12,
  clientX: 51,
  clientY: 52,
  viewer_id: "viewer-a",
  spatial_revision: "rev-a",
  modifiers: [],
  source: "pointer",
} satisfies ShellContextMenuRequest & { viewer_id: string };
const tab = {
  runtimeId: "runtime-a",
  tabId: "tab-a",
  run: async (perform: () => Promise<unknown>) => {
    await perform();
    return true;
  },
  onError: vi.fn(),
};
const page = {
  frame_url: "https://example.test/",
  can_go_back: true,
  can_go_forward: false,
};
const link = { url: "https://example.test/asset", text: "Asset" };
function mockHit(
  hit: object | null,
  prevented = false,
  timedOut = false,
  menuToken?: string,
) {
  const requests: unknown[] = [];
  server.use(
    http.post("*/v1/browser/project/context_menu", async ({ request }) => {
      requests.push(await request.json());
      return HttpResponse.json({
        prevented,
        timed_out: timedOut,
        hit,
        menu_token: menuToken,
      });
    }),
  );
  return requests;
}

function setup(
  extra: Partial<ContextMenuProps> = {},
  chat = createDefaultChatState(),
  store = setUpStore({ chat }),
) {
  const commands = createShellCommandBus();
  const handled = (request: ShellContextMenuRequest) => {
    let result = false;
    act(() => {
      result = commands.dispatch("contextMenu", request);
    });
    expect(result).toBe(true);
  };
  return {
    ...renderWithShell(<ContextMenu {...tab} {...extra} />, {
      commands,
      store,
    }),
    open: handled,
  };
}

const image = {
  src: "https://example.test/private-raster.png",
  alt: "Private raster",
};
const imageBody = {
  runtime_id: tab.runtimeId,
  tab_id: tab.tabId,
  menu_token: "token-1",
  spatial_revision: "rev-a",
};
const originalClipboard = Object.getOwnPropertyDescriptor(
  navigator,
  "clipboard",
);

afterEach(() => {
  if (originalClipboard)
    Object.defineProperty(navigator, "clipboard", originalClipboard);
  else Reflect.deleteProperty(navigator, "clipboard");
  vi.unstubAllGlobals();
});

class TestClipboardItem {
  constructor(readonly items: Record<string, Promise<Blob>>) {}
}

function mockImageClipboard() {
  const write = vi.fn(async ([item]: TestClipboardItem[]) => {
    await item.items["image/png"];
  });
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: { write },
  });
  vi.stubGlobal("ClipboardItem", TestClipboardItem);
  return write;
}

function setupPageClipboard() {
  const reports = vi.fn<(message: string) => void>();
  const readText = vi.fn(() => Promise.resolve("local paste"));
  const scope: BrowserInputScope = {
    fence: { runtime_id: tab.runtimeId, tab_id: tab.tabId },
    epoch: 1,
    owner: 1,
    document: "page-1",
    spatialRevision: "rev-a",
    endpoint: "engine",
    signal: new AbortController().signal,
  };
  let current = scope;
  function MenuWithClipboard() {
    const clipboard = useClipboardBridge({
      scopes: {
        capture: () => current,
        current: (captured) => captured === current,
        schedule: (captured, task) =>
          captured === current ? task() : Promise.resolve(undefined),
      },
      onError: reports,
      platform: "linux",
    });
    const editableActions = useEditableActions({
      fence: scope.fence,
      clipboard,
      platform: "linux",
      sendInput: () => undefined,
    });
    return <ContextMenu {...tab} editableActions={editableActions} />;
  }
  const rendered = renderWithShell(<MenuWithClipboard />);
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: { readText, writeText: vi.fn(() => Promise.resolve()) },
  });
  return {
    ...rendered,
    reports,
    readText,
    open: (request: ShellContextMenuRequest) =>
      act(() => {
        rendered.commands.dispatch("contextMenu", request);
      }),
    paintPage2: () => {
      current = { ...scope, document: "page-2", spatialRevision: "rev-b" };
    },
  };
}

describe("ContextMenu", () => {
  it.each([
    [
      "Paste",
      "clipboard/paste",
      { text: "local paste" },
      CLIPBOARD_NOTICES.pageChanged,
    ],
    [
      "Copy",
      "clipboard/copy",
      { action: "copy" },
      CLIPBOARD_NOTICES.copyPageChanged,
    ],
    [
      "Cut",
      "clipboard/copy",
      { action: "cut" },
      CLIPBOARD_NOTICES.copyPageChanged,
    ],
  ])(
    "sends the opened revision when page-2 paints before %s",
    async (label, path, payload, notice) => {
      mockHit({ ...page, editable: { kind: "textarea", is_password: false } });
      const bodies: unknown[] = [];
      server.use(
        http.post(`*/v1/browser/project/${path}`, async ({ request }) => {
          const body: unknown = await request.json();
          bodies.push(body);
          if (
            typeof body === "object" &&
            body &&
            "spatial_revision" in body &&
            body.spatial_revision === "rev-a"
          )
            return HttpResponse.json(
              { code: "stale_frame", detail: "stale frame" },
              { status: 409 },
            );
          return HttpResponse.json(
            path === "clipboard/paste"
              ? { mode: "paste_event" }
              : { text: "wrong page", html: null },
          );
        }),
      );
      const { open, paintPage2, user, reports } = setupPageClipboard();
      open(point);
      const item = await screen.findByRole("menuitem", {
        name: label,
      });
      paintPage2();
      await user.click(item);
      await waitFor(() =>
        expect(bodies).toEqual([
          {
            runtime_id: tab.runtimeId,
            tab_id: tab.tabId,
            spatial_revision: "rev-a",
            ...payload,
          },
        ]),
      );
      await waitFor(() => expect(reports.mock.calls).toEqual([[notice]]));
    },
  );

  it.each([
    ["Paste", CLIPBOARD_NOTICES.pageChanged],
    ["Copy", CLIPBOARD_NOTICES.copyPageChanged],
  ])(
    "does not read or send clipboard data when %s had no revision at opening",
    async (label, notice) => {
      mockHit({ ...page, editable: { kind: "textarea", is_password: false } });
      const route = vi.fn(() =>
        HttpResponse.json({ text: null, html: null, mode: "paste_event" }),
      );
      server.use(http.post("*/v1/browser/project/clipboard/:action", route));
      const { open, paintPage2, user, reports, readText } =
        setupPageClipboard();
      open({ ...point, spatial_revision: undefined });
      const item = await screen.findByRole("menuitem", {
        name: label,
      });
      paintPage2();
      await user.click(item);
      await waitFor(() => expect(reports.mock.calls).toEqual([[notice]]));
      expect(readText).not.toHaveBeenCalled();
      expect(route).not.toHaveBeenCalled();
    },
  );

  it("starts a promised PNG clipboard write before the image response and never dispatches the bytes", async () => {
    mockHit({ ...page, image }, false, false, imageBody.menu_token);
    const store = setUpStore();
    const dispatch = vi.spyOn(store, "dispatch");
    const { open, user } = setup({}, createDefaultChatState(), store);
    const write = mockImageClipboard();
    const received: unknown[] = [];
    const privateBytes = "private binary payload";
    const release: { resolve?: () => void } = {};
    const pending = new Promise<void>((resolve) => {
      release.resolve = resolve;
    });
    server.use(
      http.post(
        "*/v1/browser/project/clipboard/copy_image",
        async ({ request }) => {
          received.push(await request.json());
          await pending;
          return new HttpResponse(privateBytes, {
            headers: { "Content-Type": "image/png" },
          });
        },
      ),
    );
    open(point);
    const item = await screen.findByRole("menuitem", {
      name: "Copy image",
    });
    dispatch.mockClear();
    try {
      await user.click(item);
      expect(write).toHaveBeenCalledTimes(1);
      await waitFor(() => expect(received).toEqual([imageBody]));
    } finally {
      release.resolve?.();
    }
    const blob = await write.mock.calls[0][0][0].items["image/png"];
    expect(blob.type).toBe("image/png");
    expect(await blob.text()).toBe(privateBytes);
    expect(dispatch).not.toHaveBeenCalled();
    expect(JSON.stringify(store.getState())).not.toContain(privateBytes);
  });

  it("converts a JPEG to a PNG in the clipboard promise and releases its bitmap", async () => {
    mockHit({ ...page, image }, false, false, imageBody.menu_token);
    const bitmap = { width: 12, height: 7, close: vi.fn() };
    const drawImage = vi.fn();
    const png = new Blob(["converted"], { type: "image/png" });
    const convertToBlob = vi.fn(() => Promise.resolve(png));
    const createBitmap = vi.fn(() => Promise.resolve(bitmap));
    const canvas = vi.fn(function () {
      return { getContext: () => ({ drawImage }), convertToBlob };
    });
    vi.stubGlobal("createImageBitmap", createBitmap);
    vi.stubGlobal("OffscreenCanvas", canvas);
    server.use(
      http.post(
        "*/v1/browser/project/clipboard/copy_image",
        () =>
          new HttpResponse("jpeg", {
            headers: { "Content-Type": "image/jpeg" },
          }),
      ),
    );
    const { open, user } = setup();
    const write = mockImageClipboard();
    open(point);
    await user.click(
      await screen.findByRole("menuitem", { name: "Copy image" }),
    );
    expect(await write.mock.calls[0][0][0].items["image/png"]).toBe(png);
    expect(createBitmap).toHaveBeenCalledWith(
      expect.objectContaining({ type: "image/jpeg" }),
    );
    expect(canvas).toHaveBeenCalledWith(12, 7);
    expect(drawImage).toHaveBeenCalledWith(bitmap, 0, 0);
    expect(convertToBlob).toHaveBeenCalledWith({ type: "image/png" });
    expect(bitmap.close).toHaveBeenCalledTimes(1);
  });

  it.each([
    [
      409,
      "stale_frame",
      "The page changed before the image could be copied; open the menu again",
    ],
    [413, "image_too_large", "This image is too large to copy"],
    [415, "unsupported_image", "This image format cannot be copied"],
    [502, "image_fetch_failed", "Could not load the image to copy it"],
  ])(
    "reports a clear notice for Copy image HTTP %d",
    async (status, code, notice) => {
      mockHit({ ...page, image }, false, false, imageBody.menu_token);
      const onError = vi.fn();
      server.use(
        http.post("*/v1/browser/project/clipboard/copy_image", () =>
          HttpResponse.json({ code, detail: "raw route error" }, { status }),
        ),
      );
      const { open, user } = setup({ onError });
      const write = mockImageClipboard();
      open(point);
      await user.click(
        await screen.findByRole("menuitem", {
          name: "Copy image",
        }),
      );
      await waitFor(() => expect(onError.mock.calls).toEqual([[], [notice]]));
      await expect(
        write.mock.calls[0][0][0].items["image/png"],
      ).rejects.toThrow(notice);
    },
  );

  it("does not offer Copy image for an ordinary link", async () => {
    mockHit({ ...page, link });
    const { open } = setup();
    open(point);
    await screen.findByRole("menuitem", { name: "Copy link address" });
    expect(
      screen.queryByRole("menuitem", { name: "Copy image" }),
    ).not.toBeInTheDocument();
  });
  it("sends the coordinate fence but leaves a prevented pointer event to the page", async () => {
    const requests = mockHit({ ...page, link }, true);
    const { open } = setup();
    open(point);
    await waitFor(() =>
      expect(requests).toEqual([
        {
          x: 11,
          y: 12,
          viewer_id: "viewer-a",
          spatial_revision: "rev-a",
          modifiers: [],
          source: "pointer",
          runtime_id: tab.runtimeId,
          tab_id: tab.tabId,
        },
      ]),
    );
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });

  it("forces the menu on Shift+right-click, including as a fallback on timeout", async () => {
    const requests = mockHit(null, true, true);
    const { open } = setup();
    open({ ...point, modifiers: ["Shift"] });
    expect(
      await screen.findByRole("menuitem", { name: "Reload" }),
    ).toBeInTheDocument();
    expect(requests[0]).toMatchObject({
      source: "pointer",
      modifiers: ["Shift"],
    });
  });

  it("uses keyboard source, leaves forward disabled, and routes back through the bus", async () => {
    const requests = mockHit(page);
    const { open, commands, user } = setup();
    const back = vi.fn();
    commands.register("back", back);
    open({ ...point, source: "keyboard", modifiers: ["Shift"] });
    const item = await screen.findByRole("menuitem", { name: "Back" });
    expect(requests[0]).toMatchObject({ source: "keyboard" });
    expect(screen.getByRole("menuitem", { name: "Forward" })).toHaveAttribute(
      "aria-disabled",
      "true",
    );
    await user.click(item);
    expect(back).toHaveBeenCalledTimes(1);
  });

  it("saves links through the user downloads route and adds only a draft to chat", async () => {
    mockHit({ ...page, link });
    const saves: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/downloads/fetch", async ({ request }) => {
        saves.push(await request.json());
        return HttpResponse.json({ download: {} });
      }),
    );
    const { open, user } = setup({ chatId: "chat-a" });
    open(point);
    await user.click(
      await screen.findByRole("menuitem", { name: "Save link as" }),
    );
    await waitFor(() =>
      expect(saves).toEqual([
        { runtime_id: tab.runtimeId, tab_id: tab.tabId, url: link.url },
      ]),
    );
    const post = vi.spyOn(window, "postMessage");
    try {
      open(point);
      await user.click(
        await screen.findByRole("menuitem", { name: "Add link to chat" }),
      );
      expect(post).toHaveBeenCalledWith(
        addInputValue({
          chatId: "chat-a",
          value: `[Browser link]\n${link.url}\n\n`,
          send_immediately: false,
        }),
        "*",
      );
    } finally {
      post.mockRestore();
    }
  });

  it("opens a validated link as user navigation in a new workspace window", async () => {
    mockHit({ ...page, link });
    const opens: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        opens.push(await request.json());
        return HttpResponse.json({
          project_id: null,
          runtime_id: tab.runtimeId,
          connected: true,
          running: true,
          active_tab: "new-tab",
          new_tab_id: "new-tab",
          tabs: [],
        });
      }),
    );
    const openInNewWindow = vi.fn();
    const { open, user } = setup({ chatId: "chat-a", openInNewWindow });
    open(point);
    await user.click(
      await screen.findByRole("menuitem", { name: "Open link in new window" }),
    );
    await waitFor(() =>
      expect(openInNewWindow).toHaveBeenCalledWith("new-tab", "chat-a"),
    );
    expect(opens).toEqual([
      {
        op: "new",
        url: link.url,
        initiator: "user",
        chat_id: "chat-a",
        opener_tab_id: tab.tabId,
      },
    ]);
  });

  it("navigates to validated view-source through the surface runner", async () => {
    mockHit({ ...page, frame_url: "HTTPS://EXAMPLE.TEST:443/resource" });
    const run = vi.fn(tab.run);
    const requests: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/navigate", async ({ request }) => {
        requests.push(await request.json());
        return HttpResponse.json({
          project_id: null,
          runtime_id: tab.runtimeId,
          connected: true,
          running: true,
          active_tab: tab.tabId,
          new_tab_id: null,
          tabs: [],
        });
      }),
    );
    const { user, open } = setup({ run });
    open(point);
    await user.click(
      await screen.findByRole("menuitem", { name: "View source" }),
    );
    await waitFor(() =>
      expect(requests).toEqual([
        {
          tab_id: tab.tabId,
          url: "view-source:https://example.test/resource",
          transition: "link",
        },
      ]),
    );
    expect(run).toHaveBeenCalledOnce();
  });

  it("puts a newly opened link tab in the owning chat's workspace", async () => {
    mockHit({ ...page, link });
    const requests: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/tab", async ({ request }) => {
        requests.push(await request.json());
        return HttpResponse.json({
          project_id: null,
          runtime_id: tab.runtimeId,
          connected: true,
          running: true,
          active_tab: "linked-tab",
          new_tab_id: "linked-tab",
          tabs: [],
        });
      }),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const { user, open, store } = setup({ chatId }, chat);
    act(() => {
      store.dispatch(openTab(`chat:${chatId}`));
    });
    open(point);
    await user.click(
      await screen.findByRole("menuitem", { name: "Open link in new tab" }),
    );
    await waitFor(() =>
      expect(selectBrowserViewOwners(store.getState())["linked-tab"]).toBe(
        chatId,
      ),
    );
    expect(requests).toEqual([
      {
        op: "new",
        chat_id: chatId,
        opener_tab_id: tab.tabId,
        initiator: "user",
        url: link.url,
      },
    ]);
  });

  it("routes non-editable selection Copy through the shared clipboard adapter", async () => {
    mockHit({ ...page, selection: { text: "Selected text" } });
    const run = vi.fn();
    const { user, open } = setup({ editableActions: { run } });
    open(point);
    await user.click(await screen.findByRole("menuitem", { name: "Copy" }));
    expect(run.mock.calls).toEqual([["copy", { spatialRevision: "rev-a" }]]);
  });

  it("reports a failed probe without showing our menu", async () => {
    server.use(
      http.post("*/v1/browser/project/context_menu", () =>
        HttpResponse.json(
          { code: "tab_busy", holder: "agent", detail: "busy" },
          { status: 409 },
        ),
      ),
    );
    const onError = vi.fn();
    const { open } = setup({ onError });
    open(point);
    await waitFor(() =>
      expect(onError.mock.calls).toEqual([
        [],
        ["The agent is using this tab — retry"],
      ]),
    );
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });

  it("passes editor commands to the surface adapter", async () => {
    mockHit({ ...page, editable: { kind: "textarea", is_password: false } });
    const run = vi.fn();
    const { open, user } = setup({ editableActions: { run } });
    open(point);
    await user.click(
      await screen.findByRole("menuitem", { name: "Paste as plain text" }),
    );
    expect(run).toHaveBeenCalledWith("pastePlainText", {
      spatialRevision: "rev-a",
    });
  });

  it("routes editing only when the active surface supplies editable actions", async () => {
    mockHit({ ...page, editable: { kind: "input", is_password: false } });
    const { open } = setup();
    open(point);
    expect(
      await screen.findByRole("menuitem", { name: "Paste as plain text" }),
    ).toHaveAttribute("aria-disabled", "true");
  });
});
