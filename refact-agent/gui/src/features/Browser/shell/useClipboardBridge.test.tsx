import type { ReactNode } from "react";
import { Provider } from "react-redux";
import { renderHook } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { listenerMiddleware } from "../../../app/middleware";
import { setUpStore } from "../../../app/store";
import type {
  ProjectBrowserInputFence,
  ProjectBrowserKeyInput,
} from "../../../services/refact/browser";
import { CLIPBOARD_REQUEST_DEADLINE_MS } from "../../../services/refact/browserShell/clipboard";
import { server } from "../../../utils/mockServer";
import type { BrowserKeyPlatform } from "./keyRouting";
import "./testUtils";
import {
  CLIPBOARD_NOTICES,
  pasteShortcutHint,
  useClipboardBridge,
  useEditableActions,
  type BrowserClipboardBridge,
  type BrowserInputScope,
  type BrowserInputScopes,
} from "./useClipboardBridge";

const fence = { runtime_id: "runtime-a", tab_id: "tab-a" };
const target = { ...fence, spatial_revision: "rev-1" };
const UNSUPPORTED = "Pasting isn't supported by this engine version";
const COPY_PAGE_CHANGED = "The page changed before the copy; copy again";
const PAGE_CHANGED = "The page changed before the paste; paste again";
const CHROME_UA =
  "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const SAFARI_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_4) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Safari/605.1.15";

class FakeClipboardItem {
  constructor(readonly items: Record<string, Blob | Promise<Blob>>) {}
}

function installClipboard(userAgent = CHROME_UA) {
  const clipboard = {
    write: vi.fn((_items: FakeClipboardItem[]) => Promise.resolve()),
    writeText: vi.fn((_text: string) => Promise.resolve()),
    read: vi.fn(() => Promise.resolve<unknown[]>([])),
    readText: vi.fn(() => Promise.resolve("")),
  };
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: clipboard,
  });
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue(userAgent);
  vi.stubGlobal("ClipboardItem", FakeClipboardItem);
  return clipboard;
}

async function blobText(value: Blob | Promise<Blob>) {
  return (await value).text();
}

function renderBridge(
  platform: BrowserKeyPlatform = "linux",
  revision: string | null = "rev-1",
) {
  const errors: string[] = [];
  const actions: unknown[] = [];
  const controller = new AbortController();
  let valid = true;
  const scope: BrowserInputScope = {
    fence,
    epoch: 1,
    owner: 1,
    endpoint: "engine",
    document: "page",
    spatialRevision: revision ?? undefined,
    signal: controller.signal,
  };
  let scheduled = 0;
  const scopes: BrowserInputScopes = {
    capture: () => scope,
    current: (captured) => valid && captured === scope,
    schedule: (captured, task) => {
      scheduled += 1;
      return captured === scope ? task() : Promise.resolve(undefined);
    },
  };
  const store = setUpStore();
  const dispatch = store.dispatch;
  store.dispatch = ((action: unknown) => {
    actions.push(action);
    return dispatch(action as Parameters<typeof dispatch>[0]);
  }) as typeof store.dispatch;
  const wrapper = ({ children }: { children: ReactNode }) => (
    <Provider store={store}>{children}</Provider>
  );
  const { result } = renderHook(
    () =>
      useClipboardBridge({
        scopes,
        platform,
        onError: (message) => errors.push(message),
      }),
    { wrapper },
  );
  return {
    bridge: () => result.current,
    errors,
    actions,
    state: () => store.getState(),
    scheduled: () => scheduled,
    invalidate: () => {
      valid = false;
      controller.abort();
    },
  };
}

function routeBodies(path: string, answer: () => Response | Promise<Response>) {
  const bodies: unknown[] = [];
  server.use(
    http.post(`*/v1/browser/project/${path}`, async ({ request }) => {
      bodies.push(await request.json());
      return answer();
    }),
  );
  return bodies;
}

const originalClipboard = Object.getOwnPropertyDescriptor(
  navigator,
  "clipboard",
);

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  if (originalClipboard)
    Object.defineProperty(navigator, "clipboard", originalClipboard);
  else Reflect.deleteProperty(navigator, "clipboard");
});

describe("clipboard bridge: copy and cut", () => {
  beforeEach(() => {
    installClipboard();
  });

  it.each(["copy", "cut"] as const)(
    "asks the page to %s and writes text and html to the user's clipboard",
    async (action) => {
      const clipboard = installClipboard();
      const bodies = routeBodies("clipboard/copy", () =>
        HttpResponse.json({ text: "page text", html: "<b>page</b>" }),
      );
      const { bridge, errors } = renderBridge();
      act(() => bridge().copy(action));
      await vi.waitFor(() => expect(clipboard.write).toHaveBeenCalledTimes(1));
      expect(bodies).toEqual([{ ...target, action }]);
      const [item] = clipboard.write.mock.calls[0][0];
      expect(Object.keys(item.items)).toEqual(["text/plain", "text/html"]);
      expect(await blobText(item.items["text/plain"])).toBe("page text");
      expect(await blobText(item.items["text/html"])).toBe("<b>page</b>");
      expect(clipboard.writeText).not.toHaveBeenCalled();
      expect(errors).toEqual([]);
    },
  );

  it("writes plain text when the page put no html and nothing when it copied nothing", async () => {
    const clipboard = installClipboard();
    let answer: { text: string | null; html: string | null } = {
      text: "only text",
      html: null,
    };
    routeBodies("clipboard/copy", () => HttpResponse.json(answer));
    const { bridge } = renderBridge();
    act(() => bridge().copy("copy"));
    await vi.waitFor(() =>
      expect(clipboard.writeText).toHaveBeenCalledWith("only text"),
    );
    answer = { text: null, html: null };
    act(() => bridge().copy("copy"));
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    expect(clipboard.writeText).toHaveBeenCalledTimes(1);
    expect(clipboard.write).not.toHaveBeenCalled();
  });

  it("starts the clipboard write inside the gesture on Safari and says when formatting was left out", async () => {
    const clipboard = installClipboard(SAFARI_UA);
    let respond: () => void = () => undefined;
    const answered = new Promise<void>((resolve) => {
      respond = resolve;
    });
    routeBodies("clipboard/copy", async () => {
      await answered;
      return HttpResponse.json({ text: "late text", html: "<i>x</i>" });
    });
    const { bridge, errors } = renderBridge("mac");
    act(() => bridge().copy("copy"));
    expect(clipboard.write).toHaveBeenCalledTimes(1);
    const [item] = clipboard.write.mock.calls[0][0];
    expect(Object.keys(item.items)).toEqual(["text/plain"]);
    respond();
    expect(await blobText(item.items["text/plain"])).toBe("late text");
    await vi.waitFor(() =>
      expect(errors).toEqual([CLIPBOARD_NOTICES.copiedPlain]),
    );
  });

  it("shows a rejected Safari clipboard write, naming a lost cut", async () => {
    const clipboard = installClipboard(SAFARI_UA);
    clipboard.write.mockImplementation(async (items) => {
      await items[0].items["text/plain"];
      throw new Error("NotAllowedError");
    });
    routeBodies("clipboard/copy", () =>
      HttpResponse.json({ text: "cut text", html: null }),
    );
    const { bridge, errors } = renderBridge("mac");
    act(() => bridge().copy("cut"));
    await vi.waitFor(() =>
      expect(errors).toEqual([CLIPBOARD_NOTICES.cutFailed]),
    );
  });

  it("reports a failed copy without touching the clipboard", async () => {
    const clipboard = installClipboard();
    routeBodies("clipboard/copy", () =>
      HttpResponse.json(
        { detail: "busy", code: "tab_busy", holder: "agent" },
        { status: 409 },
      ),
    );
    const { bridge, errors } = renderBridge();
    act(() => bridge().copy("copy"));
    await vi.waitFor(() =>
      expect(errors).toEqual(["The agent is using this tab — retry"]),
    );
    expect(clipboard.write).not.toHaveBeenCalled();
    expect(clipboard.writeText).not.toHaveBeenCalled();
  });

  it("tells the user the page changed when the engine refuses the copy's revision, and copies nothing", async () => {
    const clipboard = installClipboard();
    const bodies = routeBodies("clipboard/copy", () =>
      HttpResponse.json(
        { detail: "stale browser frame", code: "stale_frame" },
        { status: 409 },
      ),
    );
    const { bridge, errors } = renderBridge();
    act(() => bridge().copy("cut"));
    await vi.waitFor(() => expect(errors).toEqual([COPY_PAGE_CHANGED]));
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    expect(bodies).toEqual([{ ...target, action: "cut" }]);
    expect(clipboard.write).not.toHaveBeenCalled();
    expect(clipboard.writeText).not.toHaveBeenCalled();
  });

  it("copies nothing from a page shown without a revision", async () => {
    const clipboard = installClipboard();
    const bodies = routeBodies("clipboard/copy", () =>
      HttpResponse.json({ text: "page text", html: null }),
    );
    const { bridge, errors, scheduled } = renderBridge("linux", null);
    act(() => bridge().copy("copy"));
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    expect(bodies).toEqual([]);
    expect(scheduled()).toBe(0);
    expect(errors).toEqual([COPY_PAGE_CHANGED]);
    expect(clipboard.writeText).not.toHaveBeenCalled();
  });

  it("keeps copied and pasted contents out of the store's actions", async () => {
    installClipboard();
    routeBodies("clipboard/copy", () =>
      HttpResponse.json({
        text: "copied secret",
        html: "<b>copied secret</b>",
      }),
    );
    routeBodies("clipboard/paste", () =>
      HttpResponse.json({ mode: "paste_event" }),
    );
    const { bridge, actions } = renderBridge();
    act(() => bridge().copy("copy"));
    await act(() =>
      bridge().paste({ text: "pasted secret", html: "<i>x</i>" }),
    );
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    const recorded = JSON.stringify(actions);
    expect(recorded).not.toContain("copied secret");
    expect(recorded).not.toContain("pasted secret");
  });
});

describe("clipboard bridge: paste", () => {
  beforeEach(() => {
    installClipboard();
  });

  it("sends the user's pasted text and html to clipboard/paste", async () => {
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json({ mode: "paste_event" }),
    );
    const { bridge, errors, scheduled } = renderBridge();
    await act(() => bridge().paste({ text: "hello", html: "<b>hello</b>" }));
    expect(bodies).toEqual([
      { ...target, text: "hello", html: "<b>hello</b>" },
    ]);
    expect(scheduled()).toBe(1);
    expect(errors).toEqual([]);
  });

  it("pastes formatted-only content as html", async () => {
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json({ mode: "paste_event" }),
    );
    const { bridge, errors } = renderBridge();
    await act(() => bridge().paste({ text: "", html: "<u>formatted</u>" }));
    expect(bodies).toEqual([{ ...target, text: "", html: "<u>formatted</u>" }]);
    expect(errors).toEqual([]);
  });

  it("drops html over the engine's cap and says only part was pasted", async () => {
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json({ mode: "paste_event" }),
    );
    const { bridge, errors } = renderBridge();
    await act(() =>
      bridge().paste({ text: "plain", html: "a".repeat(60_001) }),
    );
    expect(bodies).toEqual([{ ...target, text: "plain" }]);
    expect(errors).toEqual([CLIPBOARD_NOTICES.pasteReduced]);
  });

  it.each([
    [
      "a 501 not_implemented answer",
      501,
      { detail: "Not implemented yet", code: "not_implemented" },
      { text: "hello" },
    ],
    ["a 404 answer", 404, { detail: "Not Found" }, { text: "hello" }],
    [
      "formatted-only content answered 404",
      404,
      { detail: "Not Found" },
      { text: "", html: "<b>x</b>" },
    ],
  ] as const)(
    "says pasting isn't supported for %s and sends nothing else",
    async (_, status, body, data) => {
      const bodies = routeBodies("clipboard/paste", () =>
        HttpResponse.json(body, { status }),
      );
      const { bridge, errors, scheduled } = renderBridge();
      await act(() => bridge().paste(data));
      await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
      expect(bodies).toEqual([{ ...target, ...data }]);
      expect(scheduled()).toBe(1);
      expect(errors).toEqual([UNSUPPORTED]);
    },
  );

  it("shows the engine's reason when it refuses the paste as invalid, and sends nothing else", async () => {
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json(
        { detail: "text is too long", code: "invalid_request" },
        { status: 422 },
      ),
    );
    const { bridge, errors, scheduled } = renderBridge();
    await act(() => bridge().paste({ text: "hello" }));
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    expect(bodies).toHaveLength(1);
    expect(scheduled()).toBe(1);
    expect(errors).toEqual(["text is too long"]);
  });

  it("tells the user the page changed when the engine refuses the paste's revision, without retrying", async () => {
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json(
        { detail: "stale browser frame", code: "stale_frame" },
        { status: 409 },
      ),
    );
    const { bridge, errors, scheduled } = renderBridge();
    await act(() => bridge().paste({ text: "hello" }));
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    expect(bodies).toEqual([{ ...target, text: "hello" }]);
    expect(scheduled()).toBe(1);
    expect(errors).toEqual([PAGE_CHANGED]);
  });

  it("pastes nothing into a page shown without a revision, and does not read the clipboard for it", async () => {
    const clipboard = installClipboard();
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json({ mode: "paste_event" }),
    );
    const { bridge, errors, scheduled } = renderBridge("linux", null);
    await act(() => bridge().paste({ text: "hello" }));
    await act(() => bridge().pasteFromClipboard(false));
    expect(bodies).toEqual([]);
    expect(scheduled()).toBe(0);
    expect(clipboard.read).not.toHaveBeenCalled();
    expect(errors).toEqual([PAGE_CHANGED, PAGE_CHANGED]);
  });

  it.each([
    [409, { detail: "busy", code: "tab_busy", holder: "agent" }],
    [500, { detail: "renderer crashed" }],
  ] as const)(
    "does not insert the text again when the paste may have run (%s)",
    async (status, body) => {
      const bodies = routeBodies("clipboard/paste", () =>
        HttpResponse.json(body, { status }),
      );
      const { bridge, errors } = renderBridge();
      await act(() => bridge().paste({ text: "hello" }));
      await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
      expect(bodies).toHaveLength(1);
      expect(errors).toHaveLength(1);
    },
  );

  it("passes a closed tab on to the input queue", async () => {
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json({ detail: "gone", code: "tab_gone" }, { status: 410 }),
    );
    const { bridge, errors } = renderBridge();
    await expect(bridge().paste({ text: "hello" })).rejects.toMatchObject({
      status: 410,
    });
    expect(bodies).toHaveLength(1);
    expect(errors).toEqual([]);
  });

  it("gives an unanswered paste up after its deadline, never sending it again", async () => {
    const bodies = routeBodies(
      "clipboard/paste",
      () => new Promise<Response>(() => undefined),
    );
    const { bridge, errors } = renderBridge();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    let finished = false;
    const pasting = bridge()
      .paste({ text: "slow" })
      .then(() => {
        finished = true;
      });
    await vi.advanceTimersByTimeAsync(CLIPBOARD_REQUEST_DEADLINE_MS - 1);
    expect(finished).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    await pasting;
    expect(bodies).toHaveLength(1);
    expect(errors).toEqual([CLIPBOARD_NOTICES.pasteTimeout]);
  });

  it("keeps an unanswered paste out of every store action and state", async () => {
    const secret = "secret slow text";
    const recorded: unknown[] = [];
    const stopRecording = listenerMiddleware.startListening({
      predicate: () => true,
      effect: (action) => {
        recorded.push(action);
      },
    });
    try {
      routeBodies(
        "clipboard/paste",
        () => new Promise<Response>(() => undefined),
      );
      const { bridge, errors, state } = renderBridge();
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
      const pasting = bridge().paste({ text: secret });
      await vi.advanceTimersByTimeAsync(CLIPBOARD_REQUEST_DEADLINE_MS);
      await pasting;
      expect(errors).toEqual([CLIPBOARD_NOTICES.pasteTimeout]);
      expect(JSON.stringify(recorded)).not.toContain(secret);
      expect(JSON.stringify(state())).not.toContain(secret);
    } finally {
      stopRecording();
    }
  });

  it("drops an in-flight paste quietly when its page goes stale", async () => {
    let arrived: () => void = () => undefined;
    const reached = new Promise<void>((resolve) => {
      arrived = resolve;
    });
    routeBodies("clipboard/paste", () => {
      arrived();
      return new Promise<Response>(() => undefined);
    });
    const { bridge, errors, invalidate } = renderBridge();
    const pasting = bridge().paste({ text: "hello" });
    await reached;
    invalidate();
    await pasting;
    expect(errors).toEqual([]);
  });

  it("reads the user's clipboard only for an explicit paste command", async () => {
    const clipboard = installClipboard();
    clipboard.read.mockResolvedValue([
      {
        types: ["text/plain", "text/html"],
        getType: (type: string) =>
          Promise.resolve(
            new Blob([type === "text/plain" ? "copied" : "<u>copied</u>"]),
          ),
      },
    ]);
    clipboard.readText.mockResolvedValue("plain copied");
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json({ mode: "paste_event" }),
    );
    const { bridge } = renderBridge();
    expect(clipboard.read).not.toHaveBeenCalled();
    await act(() => bridge().pasteFromClipboard(false));
    await act(() => bridge().pasteFromClipboard(true));
    expect(bodies).toEqual([
      { ...target, text: "copied", html: "<u>copied</u>" },
      { ...target, text: "plain copied" },
    ]);
    expect(clipboard.read).toHaveBeenCalledTimes(1);
    expect(clipboard.readText).toHaveBeenCalledTimes(1);
  });

  it("sends nothing when the page changes while the clipboard is being read", async () => {
    const clipboard = installClipboard();
    let resolveRead: (value: string) => void = () => undefined;
    clipboard.readText.mockReturnValue(
      new Promise<string>((resolve) => {
        resolveRead = resolve;
      }),
    );
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json({ mode: "paste_event" }),
    );
    const { bridge, errors, invalidate, scheduled } = renderBridge();
    const pasting = bridge().pasteFromClipboard(true);
    expect(clipboard.readText).toHaveBeenCalledTimes(1);
    invalidate();
    resolveRead("for the old page");
    await pasting;
    expect(bodies).toEqual([]);
    expect(scheduled()).toBe(0);
    expect(errors).toEqual([CLIPBOARD_NOTICES.pageChanged]);
  });

  it("asks for the paste shortcut when the clipboard cannot be read", async () => {
    const clipboard = installClipboard();
    clipboard.read.mockRejectedValue(new Error("denied"));
    const bodies = routeBodies("clipboard/paste", () =>
      HttpResponse.json({ mode: "paste_event" }),
    );
    const { bridge, errors } = renderBridge("mac");
    await act(() => bridge().pasteFromClipboard(false));
    expect(errors).toEqual([pasteShortcutHint("mac")]);
    expect(errors[0]).toContain("⌘V");
    expect(bodies).toEqual([]);
  });
});

describe("editable actions for the page context menu", () => {
  function renderActions(platform: BrowserKeyPlatform) {
    const sent: (ProjectBrowserKeyInput & ProjectBrowserInputFence)[] = [];
    const clipboard = {
      copy: vi.fn<BrowserClipboardBridge["copy"]>(),
      paste: vi.fn<BrowserClipboardBridge["paste"]>(),
      pasteFromClipboard: vi.fn<BrowserClipboardBridge["pasteFromClipboard"]>(
        () => Promise.resolve(),
      ),
    };
    const { result } = renderHook(() =>
      useEditableActions({
        fence,
        clipboard,
        platform,
        sendInput: (request) => sent.push(request),
      }),
    );
    return { actions: () => result.current, sent, clipboard };
  }

  it.each([
    ["linux", "Ctrl"],
    ["mac", "Meta"],
  ] as const)(
    "sends undo, redo and select all as keys with explicit commands (%s)",
    async (platform, modifier) => {
      const { actions, sent } = renderActions(platform);
      for (const action of ["undo", "redo", "selectAll"] as const)
        await actions().run(action);
      expect(sent).toEqual([
        {
          ...fence,
          kind: "key",
          key: "z",
          code: "KeyZ",
          modifiers: [modifier],
          commands: ["undo"],
        },
        {
          ...fence,
          kind: "key",
          key: "Z",
          code: "KeyZ",
          modifiers: [modifier, "Shift"],
          commands: ["redo"],
        },
        {
          ...fence,
          kind: "key",
          key: "a",
          code: "KeyA",
          modifiers: [modifier],
          commands: ["selectAll"],
        },
      ]);
    },
  );

  it("routes cut, copy and the two pastes through the clipboard bridge", async () => {
    const { actions, sent, clipboard } = renderActions("linux");
    await actions().run("cut");
    await actions().run("copy");
    await actions().run("paste");
    await actions().run("pastePlainText");
    expect(clipboard.copy.mock.calls).toEqual([["cut"], ["copy"]]);
    expect(clipboard.pasteFromClipboard.mock.calls).toEqual([[false], [true]]);
    expect(sent).toEqual([]);
  });
});
