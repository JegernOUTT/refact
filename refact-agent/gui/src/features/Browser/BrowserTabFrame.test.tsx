import { fireEvent, screen } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { WORKSPACE_SHORTCUT_EVENT } from "../Workspace/useWorkspaceShortcuts";
import { BrowserTabFrame } from "./BrowserTabFrame";
import type {
  BrowserInput,
  BrowserInputOutcome,
  PointerSample,
} from "./projectBrowserFrame";
import {
  createShellCommandBus,
  ShellCommandsContext,
  type ShellCommand,
  type ShellContextMenuRequest,
} from "./shell/shellCommands";
import { renderWithShell } from "./shell/testUtils";
import type { BrowserClipboardBridge } from "./shell/useClipboardBridge";
import type { DisplayedBrowserFrame } from "./useBrowserFrameStream";

type Outcome = BrowserInputOutcome | Promise<BrowserInputOutcome> | undefined;

function recordingClipboard() {
  return {
    copy: vi.fn<BrowserClipboardBridge["copy"]>(),
    paste: vi.fn<BrowserClipboardBridge["paste"]>(() => Promise.resolve()),
    pasteFromClipboard: vi.fn<BrowserClipboardBridge["pasteFromClipboard"]>(),
  };
}

function makeFrame(
  overrides: Partial<DisplayedBrowserFrame> = {},
): DisplayedBrowserFrame {
  const image = new Image();
  vi.spyOn(image, "getBoundingClientRect").mockReturnValue(
    new DOMRect(0, 0, 800, 400),
  );
  return {
    mime: "image/jpeg",
    image,
    runtime_id: "runtime",
    tab_id: "tab",
    width: 800,
    height: 400,
    viewport: { width: 800, height: 400, device_scale_factor: 1 },
    url: "about:blank",
    title: "",
    spatial_input: true,
    spatial_revision: "rev-1",
    ...overrides,
  };
}

function setup({
  frame = makeFrame(),
  outcome = () => ({ status: "sent" }),
  clipboard = recordingClipboard(),
  commands = createShellCommandBus(),
  keepInputFocus = false,
  onContextMenu,
  onClaim,
}: {
  frame?: DisplayedBrowserFrame;
  outcome?: (request: BrowserInput) => Outcome;
  clipboard?: BrowserClipboardBridge;
  commands?: ReturnType<typeof createShellCommandBus>;
  keepInputFocus?: boolean;
  onContextMenu?: (request: ShellContextMenuRequest) => boolean;
  onClaim?: () => void;
} = {}) {
  const requests: BrowserInput[] = [];
  const onInput = (request: BrowserInput) => {
    requests.push(request);
    const result = outcome(request);
    return result === undefined ? undefined : Promise.resolve(result);
  };
  const ui = (shown: DisplayedBrowserFrame, disabled = false) => (
    <div data-browser-shell="">
      <BrowserTabFrame
        frame={shown}
        disabled={disabled}
        keepInputFocus={keepInputFocus}
        readSpatialEpoch={() => 0}
        onInput={onInput}
        onContextMenu={onContextMenu}
        onClaim={onClaim}
        clipboard={clipboard}
      />
    </div>
  );
  const view = renderWithShell(ui(frame), { commands });
  const sink = screen.getByRole("textbox", { name: "Browser page input" });
  const image = screen.getByRole("img", { name: "Browser page" });
  return {
    ...view,
    requests,
    sink,
    image,
    frame,
    show: (shown: DisplayedBrowserFrame, disabled = false) =>
      view.rerender(
        <ShellCommandsContext.Provider value={commands}>
          {ui(shown, disabled)}
        </ShellCommandsContext.Provider>,
      ),
  };
}

const samples = (requests: BrowserInput[]) =>
  requests.flatMap((request) =>
    request.kind === "pointer_samples" ? [request.samples] : [],
  );
const nextFrame = () =>
  act(async () => {
    vi.advanceTimersToNextFrame();
    await Promise.resolve();
  });
const settle = () => act(() => Promise.resolve());

function wheelOn(
  target: Element,
  init: { deltaY: number; deltaMode?: number; ctrlKey?: boolean },
  at = { clientX: 40, clientY: 20 },
) {
  const event = new WheelEvent("wheel", {
    deltaY: init.deltaY,
    deltaMode: init.deltaMode ?? 0,
    bubbles: true,
    cancelable: true,
  });
  Object.defineProperty(event, "ctrlKey", { value: init.ctrlKey === true });
  Object.defineProperty(event, "clientX", { value: at.clientX });
  Object.defineProperty(event, "clientY", { value: at.clientY });
  fireEvent(target, event);
  return event.defaultPrevented;
}

describe("BrowserTabFrame text and paste", () => {
  it("hands a long paste to the clipboard bridge whole, never to the page input", () => {
    const clipboard = recordingClipboard();
    const { requests, sink } = setup({ clipboard });
    const text = '漢🙂"\\\n\u0001'.repeat(4000);
    fireEvent.paste(sink, {
      clipboardData: {
        getData: (type: string) => (type === "text/plain" ? text : ""),
      },
    });
    expect(clipboard.paste).toHaveBeenCalledTimes(1);
    const [[pasted]] = clipboard.paste.mock.calls;
    expect(Object.keys(pasted)).toEqual(["text"]);
    expect(pasted.text === text).toBe(true);
    expect(requests).toEqual([]);
  });

  it("marks the page input sink for the address bar's Escape", () => {
    const { sink, container } = setup();
    expect(
      container.querySelector(
        "[data-browser-shell] [data-browser-page-input]:not(:disabled)",
      ),
    ).toBe(sink);
  });

  it("pastes formatted-only clipboard content through the bridge", () => {
    const clipboard = {
      copy: vi.fn<BrowserClipboardBridge["copy"]>(),
      paste: vi.fn<BrowserClipboardBridge["paste"]>(() => Promise.resolve()),
      pasteFromClipboard: vi.fn<BrowserClipboardBridge["pasteFromClipboard"]>(),
    };
    const { sink } = setup({ clipboard });
    fireEvent.paste(sink, {
      clipboardData: {
        getData: (type: string) => (type === "text/html" ? "<b>x</b>" : ""),
      },
    });
    expect(clipboard.paste.mock.calls).toEqual([
      [{ text: "", html: "<b>x</b>" }],
    ]);
  });
});

describe("BrowserTabFrame pointer input v2", () => {
  beforeEach(() => {
    vi.useFakeTimers({
      toFake: ["requestAnimationFrame", "cancelAnimationFrame"],
    });
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it("coalesces hover moves to the latest position of each animation frame", async () => {
    const { requests, image } = setup();
    for (const x of [10, 20, 30])
      fireEvent.mouseMove(image, { clientX: x, clientY: 40 });
    expect(requests).toEqual([]);
    await nextFrame();
    fireEvent.mouseMove(image, { clientX: 50, clientY: 60 });
    await nextFrame();
    expect(requests).toEqual([
      {
        runtime_id: "runtime",
        tab_id: "tab",
        spatial_revision: "rev-1",
        kind: "pointer_samples",
        modifiers: [],
        samples: [
          {
            phase: "move",
            x: 30,
            y: 40,
            button: "none",
            buttons: 0,
            click_count: 0,
            t: expect.any(Number) as number,
            modifiers: [],
          },
        ],
      },
      expect.objectContaining({
        samples: [expect.objectContaining({ phase: "move", x: 50, y: 60 })],
      }),
    ]);
  });

  it("keeps the dragged path decimated to 2 px and gives the press and its release one id", async () => {
    const { requests, image, sink } = setup();
    fireEvent.mouseDown(image, {
      clientX: 100,
      clientY: 100,
      button: 0,
      buttons: 1,
      detail: 1,
    });
    expect(sink).toHaveFocus();
    for (const x of [101, 102, 103, 104, 105, 130])
      fireEvent.mouseMove(window, { clientX: x, clientY: 100, buttons: 1 });
    fireEvent.mouseMove(window, { clientX: 900, clientY: 100, buttons: 1 });
    fireEvent.mouseUp(window, {
      clientX: 900,
      clientY: 100,
      button: 0,
      buttons: 0,
      detail: 1,
    });
    await nextFrame();
    const sent = samples(requests).flat();
    expect(
      sent.map(({ phase, x, button, buttons }) => [phase, x, button, buttons]),
    ).toEqual([
      ["down", 100, "left", 1],
      ["move", 102, "left", 1],
      ["move", 104, "left", 1],
      ["move", 130, "left", 1],
      ["move", expect.closeTo(800, 2), "left", 1],
      ["up", expect.closeTo(800, 2), "left", 0],
    ]);
    expect(sent[0].press).toEqual(expect.any(Number));
    expect(sent.at(-1)?.press).toBe(sent[0].press);
    fireEvent.mouseMove(window, { clientX: 140, clientY: 100, buttons: 0 });
    await nextFrame();
    expect(samples(requests).flat()).toHaveLength(6);
  });

  it("sends at most 16 events per batch", async () => {
    const { requests, image } = setup();
    fireEvent.mouseDown(image, {
      clientX: 0,
      clientY: 10,
      button: 0,
      buttons: 1,
    });
    for (let step = 1; step <= 40; step += 1)
      fireEvent.mouseMove(window, {
        clientX: step * 3,
        clientY: 10,
        buttons: 1,
      });
    await nextFrame();
    expect(samples(requests).map((batch) => batch.length)).toEqual([16, 16, 9]);
  });

  it("reports double and triple clicks from the event detail, each a new press", async () => {
    const { requests, image } = setup();
    for (const detail of [1, 2, 3]) {
      fireEvent.mouseDown(image, {
        clientX: 50,
        clientY: 50,
        button: 0,
        buttons: 1,
        detail,
      });
      fireEvent.mouseUp(window, {
        clientX: 50,
        clientY: 50,
        button: 0,
        buttons: 0,
        detail,
      });
    }
    await nextFrame();
    const sent = samples(requests).flat();
    expect(sent.map(({ phase, click_count }) => [phase, click_count])).toEqual([
      ["down", 1],
      ["up", 1],
      ["down", 2],
      ["up", 2],
      ["down", 3],
      ["up", 3],
    ]);
    expect(new Set(sent.map((sample) => sample.press)).size).toBe(3);
  });

  it.each(["blur", "hidden"] as const)(
    "lets go of every button through the release path on %s",
    async (cause) => {
      const original = Object.getOwnPropertyDescriptor(
        document,
        "visibilityState",
      );
      const { requests, image } = setup();
      try {
        fireEvent.mouseDown(image, {
          clientX: 20,
          clientY: 30,
          button: 0,
          buttons: 1,
          shiftKey: true,
        });
        if (cause === "blur") fireEvent.blur(window);
        else {
          Object.defineProperty(document, "visibilityState", {
            configurable: true,
            value: "hidden",
          });
          fireEvent(document, new Event("visibilitychange"));
        }
        await settle();
        expect(requests.map((request) => request.kind)).toEqual([
          "pointer_samples",
          "pointer_release",
        ]);
        expect(requests[1]).toEqual({
          runtime_id: "runtime",
          tab_id: "tab",
          kind: "pointer_release",
        });
        fireEvent.mouseUp(window, { button: 0, buttons: 0 });
        await nextFrame();
        expect(requests).toHaveLength(2);
      } finally {
        if (original)
          Object.defineProperty(document, "visibilityState", original);
        else Reflect.deleteProperty(document, "visibilityState");
      }
    },
  );

  it("keeps a press across a same-geometry frame change and sends it with the new revision", async () => {
    const { requests, image, frame, show } = setup();
    fireEvent.mouseDown(image, {
      clientX: 5,
      clientY: 5,
      button: 0,
      buttons: 1,
    });
    show({ ...frame, spatial_revision: "rev-2" });
    fireEvent.mouseMove(window, { clientX: 50, clientY: 5, buttons: 1 });
    fireEvent.mouseUp(window, {
      clientX: 50,
      clientY: 5,
      button: 0,
      buttons: 0,
    });
    await nextFrame();
    expect(
      samples(requests)
        .flat()
        .map(({ phase, x }) => [phase, x]),
    ).toEqual([
      ["down", 5],
      ["move", 50],
      ["up", 50],
    ]);
    expect(requests[0]).toMatchObject({ spatial_revision: "rev-2" });
  });

  it("drops a press seen on a frame whose geometry changed before it was sent, but keeps its release", async () => {
    const { requests, image, frame, show } = setup();
    fireEvent.mouseDown(image, {
      clientX: 5,
      clientY: 5,
      button: 0,
      buttons: 1,
    });
    show({
      ...frame,
      spatial_revision: "rev-2",
      viewport: { ...frame.viewport, width: frame.viewport.width / 2 },
    });
    fireEvent.mouseMove(window, { clientX: 50, clientY: 5, buttons: 1 });
    fireEvent.mouseUp(window, {
      clientX: 50,
      clientY: 5,
      button: 0,
      buttons: 0,
    });
    await nextFrame();
    expect(
      samples(requests)
        .flat()
        .map(({ phase }) => phase),
    ).toEqual(["move", "up"]);
    expect(requests[0]).toMatchObject({ spatial_revision: "rev-2" });
  });

  it("turns Ctrl+wheel and pinch into zoom commands instead of zooming the GUI", () => {
    const commands = createShellCommandBus();
    const zoomed: ShellCommand[] = [];
    commands.register("zoomIn", () => zoomed.push("zoomIn"));
    commands.register("zoomOut", () => zoomed.push("zoomOut"));
    const { requests, image } = setup({ commands });
    expect(wheelOn(image, { deltaY: -40, ctrlKey: true })).toBe(true);
    expect(zoomed).toEqual([]);
    expect(wheelOn(image, { deltaY: -70, ctrlKey: true })).toBe(true);
    expect(zoomed).toEqual(["zoomIn"]);
    expect(wheelOn(image, { deltaY: 3, deltaMode: 1, ctrlKey: true })).toBe(
      true,
    );
    expect(zoomed).toEqual(["zoomIn", "zoomOut"]);
    expect(requests).toEqual([]);
  });

  it("only claims a display-only pane on its first Ctrl+wheel", () => {
    const commands = createShellCommandBus();
    const zoomed: ShellCommand[] = [];
    commands.register("zoomIn", () => zoomed.push("zoomIn"));
    const onClaim = vi.fn();
    const { image } = setup({
      commands,
      onClaim,
      frame: makeFrame({ display: "other_view", spatial_input: false }),
    });
    expect(wheelOn(image, { deltaY: -200, ctrlKey: true })).toBe(true);
    expect(onClaim).toHaveBeenCalledTimes(1);
    expect(zoomed).toEqual([]);
  });

  it("does not zoom while spatial input is blocked or off the painted page", () => {
    const commands = createShellCommandBus();
    const zoomed: ShellCommand[] = [];
    commands.register("zoomIn", () => zoomed.push("zoomIn"));
    const { image, frame, show } = setup({
      commands,
      frame: makeFrame({ spatial_input: false }),
    });
    expect(wheelOn(image, { deltaY: -200, ctrlKey: true })).toBe(true);
    show({ ...frame, spatial_input: true, height: 200 });
    expect(
      wheelOn(
        image,
        { deltaY: -200, ctrlKey: true },
        { clientX: 400, clientY: 10 },
      ),
    ).toBe(true);
    expect(zoomed).toEqual([]);
    expect(
      wheelOn(
        image,
        { deltaY: -200, ctrlKey: true },
        { clientX: 400, clientY: 200 },
      ),
    ).toBe(true);
    expect(zoomed).toEqual(["zoomIn"]);
  });

  it("sends wheel input with every modifier but Ctrl", () => {
    const { requests, image } = setup();
    const event = new WheelEvent("wheel", {
      deltaY: 100,
      bubbles: true,
      cancelable: true,
    });
    Object.defineProperty(event, "metaKey", { value: true });
    Object.defineProperty(event, "shiftKey", { value: true });
    Object.defineProperty(event, "clientX", { value: 40 });
    Object.defineProperty(event, "clientY", { value: 20 });
    fireEvent(image, event);
    expect(requests).toEqual([
      expect.objectContaining({
        kind: "wheel",
        x: 40,
        y: 20,
        dy: 100,
        modifiers: ["Meta", "Shift"],
      }),
    ]);
  });

  it("opens the shell context menu on a right click and falls back to a page right click", async () => {
    const menus: ShellContextMenuRequest[] = [];
    let handled = true;
    const { requests, image } = setup({
      onContextMenu: (request) => {
        menus.push(request);
        return handled;
      },
    });
    fireEvent.contextMenu(image, { clientX: 100, clientY: 50, button: 2 });
    await nextFrame();
    expect(menus).toEqual([
      {
        x: 100,
        y: 50,
        clientX: 100,
        clientY: 50,
        modifiers: [],
        source: "pointer",
        spatial_revision: "rev-1",
      },
    ]);
    expect(requests).toEqual([]);
    handled = false;
    fireEvent.contextMenu(image, { clientX: 100, clientY: 50, button: 2 });
    await nextFrame();
    const sent: PointerSample[] = samples(requests).flat();
    expect(
      sent.map(({ phase, button, buttons }) => [phase, button, buttons]),
    ).toEqual([
      ["down", "right", 2],
      ["up", "right", 0],
    ]);
    expect(sent[1].press).toBe(sent[0].press);
  });
});

describe("BrowserTabFrame keys", () => {
  it("captures Tab for the page and lets Escape then Tab leave it", () => {
    const { requests, sink } = setup();
    expect(fireEvent.keyDown(sink, { key: "Tab", code: "Tab" })).toBe(false);
    expect(
      fireEvent.keyDown(sink, { key: "Tab", code: "Tab", shiftKey: true }),
    ).toBe(false);
    expect(fireEvent.keyDown(sink, { key: "Escape", code: "Escape" })).toBe(
      false,
    );
    expect(fireEvent.keyDown(sink, { key: "Tab", code: "Tab" })).toBe(true);
    expect(requests).toEqual([
      {
        runtime_id: "runtime",
        tab_id: "tab",
        kind: "key",
        key: "Tab",
        code: "Tab",
        modifiers: [],
      },
      expect.objectContaining({ key: "Tab", modifiers: ["Shift"] }),
      expect.objectContaining({ key: "Escape", code: "Escape" }),
    ]);
  });

  it("lets an open overlay take Escape before the page", () => {
    const commands = createShellCommandBus();
    let open = true;
    commands.register("escape", () => {
      if (!open) return false;
      open = false;
      return true;
    });
    const { requests, sink } = setup({ commands });
    fireEvent.keyDown(sink, { key: "Escape", code: "Escape" });
    expect(requests).toEqual([]);
    fireEvent.keyDown(sink, { key: "Escape", code: "Escape" });
    expect(requests).toEqual([
      expect.objectContaining({ kind: "key", key: "Escape" }),
    ]);
  });

  it("swallows reserved shell keys without sending them to the page", () => {
    const { requests, sink } = setup();
    expect(fireEvent.keyDown(sink, { key: "F12", code: "F12" })).toBe(false);
    expect(
      fireEvent.keyDown(sink, {
        key: "B",
        code: "KeyB",
        ctrlKey: true,
        shiftKey: true,
      }),
    ).toBe(false);
    expect(requests).toEqual([]);
  });

  it("sends chords, auto-repeat, location and editing commands", () => {
    const clipboard = recordingClipboard();
    const { requests, sink } = setup({ clipboard });
    fireEvent.keyDown(sink, { key: "k", code: "KeyK", ctrlKey: true });
    fireEvent.keyDown(sink, {
      key: "ArrowDown",
      code: "ArrowDown",
      repeat: true,
    });
    fireEvent.keyDown(sink, { key: "Enter", code: "NumpadEnter", location: 3 });
    fireEvent.keyDown(sink, { key: "a", code: "KeyA", ctrlKey: true });
    fireEvent.keyDown(sink, { key: "с", code: "KeyC", ctrlKey: true });
    expect(requests).toEqual([
      expect.objectContaining({ key: "k", code: "KeyK", modifiers: ["Ctrl"] }),
      expect.objectContaining({ key: "ArrowDown", auto_repeat: true }),
      expect.objectContaining({ key: "Enter", location: 3 }),
      expect.objectContaining({
        key: "a",
        modifiers: ["Ctrl"],
        commands: ["selectAll"],
      }),
    ]);
    expect(clipboard.copy.mock.calls).toEqual([["copy"]]);
  });

  it("leaves printable characters to the input event", () => {
    const { requests, sink } = setup();
    expect(fireEvent.keyDown(sink, { key: "x", code: "KeyX" })).toBe(true);
    fireEvent.input(sink, { target: { value: "x" }, inputType: "insertText" });
    expect(requests).toEqual([
      { runtime_id: "runtime", tab_id: "tab", kind: "text", text: "x" },
    ]);
  });

  it("runs shell-first keys without the page and forwards unhandled ones", () => {
    const commands = createShellCommandBus();
    const ran: string[] = [];
    const unregister = commands.register("focusAddress", () =>
      ran.push("focusAddress"),
    );
    const { requests, sink } = setup({ commands });
    expect(
      fireEvent.keyDown(sink, { key: "l", code: "KeyL", ctrlKey: true }),
    ).toBe(false);
    expect(ran).toEqual(["focusAddress"]);
    expect(requests).toEqual([]);
    unregister();
    fireEvent.keyDown(sink, { key: "l", code: "KeyL", ctrlKey: true });
    expect(requests).toEqual([
      expect.objectContaining({ kind: "key", key: "l", modifiers: ["Ctrl"] }),
    ]);
  });

  it.each([
    [
      "the page declined it",
      { status: "sent", defaultPrevented: false },
      ["find"],
    ],
    [
      "the page did not answer in time",
      { status: "sent", defaultPrevented: null },
      ["find"],
    ],
    ["the page prevented it", { status: "sent", defaultPrevented: true }, []],
    ["the engine refused it", { status: "refused" }, ["find"]],
    ["it was never sent", { status: "dropped" }, ["find"]],
    ["it may have been applied", { status: "failed" }, []],
  ] as const)(
    "asks the page first and finds when %s",
    async (_, result, expected) => {
      const commands = createShellCommandBus();
      const ran: string[] = [];
      commands.register("find", () => ran.push("find"));
      const { requests, sink } = setup({
        commands,
        outcome: () => result,
      });
      act(() => sink.focus());
      expect(
        fireEvent.keyDown(sink, { key: "f", code: "KeyF", ctrlKey: true }),
      ).toBe(false);
      expect(ran).toEqual([]);
      await settle();
      expect(requests).toEqual([
        expect.objectContaining({
          kind: "key",
          key: "f",
          modifiers: ["Ctrl"],
          report_default_prevented: true,
        }),
      ]);
      expect(ran).toEqual(expected);
    },
  );

  it.each(["focus", "document"] as const)(
    "does not act on a declined page-first key after the page lost its %s",
    async (change) => {
      const commands = createShellCommandBus();
      const ran: string[] = [];
      commands.register("find", () => ran.push("find"));
      let answer: (outcome: BrowserInputOutcome) => void = () => undefined;
      const { sink, frame, show } = setup({
        commands,
        outcome: () =>
          new Promise<BrowserInputOutcome>((resolve) => {
            answer = resolve;
          }),
      });
      act(() => sink.focus());
      fireEvent.keyDown(sink, { key: "f", code: "KeyF", ctrlKey: true });
      if (change === "focus") act(() => sink.blur());
      else show({ ...frame, url: "https://example.test/next" });
      answer({ status: "sent", defaultPrevented: false });
      await settle();
      expect(ran).toEqual([]);
    },
  );

  it("does not act on a declined page-first key after the page lost its focus and got it back", async () => {
    const commands = createShellCommandBus();
    const ran: string[] = [];
    commands.register("find", () => ran.push("find"));
    let answer: (outcome: BrowserInputOutcome) => void = () => undefined;
    const { sink } = setup({
      commands,
      outcome: () =>
        new Promise<BrowserInputOutcome>((resolve) => {
          answer = resolve;
        }),
    });
    act(() => sink.focus());
    fireEvent.keyDown(sink, { key: "f", code: "KeyF", ctrlKey: true });
    act(() => sink.blur());
    act(() => sink.focus());
    expect(sink).toHaveFocus();
    answer({ status: "sent", defaultPrevented: false });
    await settle();
    expect(ran).toEqual([]);
  });

  it("does not act on a declined page-first key from before a focused frame pause", async () => {
    const commands = createShellCommandBus();
    const find = vi.fn();
    commands.register("find", find);
    let answer: (outcome: BrowserInputOutcome) => void = () => undefined;
    const { sink, frame, show } = setup({
      commands,
      keepInputFocus: true,
      outcome: () =>
        new Promise<BrowserInputOutcome>((resolve) => {
          answer = resolve;
        }),
    });
    act(() => sink.focus());
    fireEvent.keyDown(sink, { key: "f", code: "KeyF", ctrlKey: true });
    show(frame, true);
    expect(sink).toHaveFocus();
    show(frame);
    answer({ status: "sent", defaultPrevented: false });
    await settle();
    expect(sink).toHaveFocus();
    expect(find).not.toHaveBeenCalled();
  });

  it("hands Workspace shortcuts the page did not prevent back to the workspace, with their metadata", async () => {
    const declined: unknown[] = [];
    const listener = (event: Event) =>
      declined.push((event as CustomEvent).detail);
    window.addEventListener(WORKSPACE_SHORTCUT_EVENT, listener);
    try {
      const { requests, sink } = setup({
        outcome: (request) => ({
          status: "sent",
          defaultPrevented: request.kind === "key" && request.key === "j",
        }),
      });
      act(() => sink.focus());
      expect(
        fireEvent.keyDown(sink, { key: "b", code: "KeyB", ctrlKey: true }),
      ).toBe(false);
      fireEvent.keyDown(sink, { key: "j", code: "KeyJ", ctrlKey: true });
      await settle();
      expect(requests).toEqual([
        expect.objectContaining({ key: "b", report_default_prevented: true }),
        expect.objectContaining({ key: "j", report_default_prevented: true }),
      ]);
      expect(declined).toEqual([
        {
          key: "b",
          code: "KeyB",
          altKey: false,
          ctrlKey: true,
          metaKey: false,
          shiftKey: false,
          repeat: false,
        },
      ]);
    } finally {
      window.removeEventListener(WORKSPACE_SHORTCUT_EVENT, listener);
    }
  });

  it("never replays an auto-repeated Workspace shortcut", async () => {
    const declined: unknown[] = [];
    const listener = (event: Event) =>
      declined.push((event as CustomEvent).detail);
    window.addEventListener(WORKSPACE_SHORTCUT_EVENT, listener);
    try {
      const { requests, sink } = setup({
        outcome: () => ({ status: "sent", defaultPrevented: false }),
      });
      act(() => sink.focus());
      for (let held = 0; held < 3; held += 1)
        fireEvent.keyDown(sink, {
          key: "b",
          code: "KeyB",
          ctrlKey: true,
          repeat: true,
        });
      await settle();
      expect(requests).toHaveLength(3);
      expect(declined).toEqual([]);
    } finally {
      window.removeEventListener(WORKSPACE_SHORTCUT_EVENT, listener);
    }
  });

  it("copies, cuts and pastes through the clipboard bridge", () => {
    const clipboard = {
      copy: vi.fn<BrowserClipboardBridge["copy"]>(),
      paste: vi.fn<BrowserClipboardBridge["paste"]>(() => Promise.resolve()),
      pasteFromClipboard: vi.fn<BrowserClipboardBridge["pasteFromClipboard"]>(),
    };
    const { requests, sink } = setup({ clipboard });
    expect(
      fireEvent.keyDown(sink, { key: "c", code: "KeyC", ctrlKey: true }),
    ).toBe(false);
    fireEvent.keyDown(sink, { key: "x", code: "KeyX", ctrlKey: true });
    expect(clipboard.copy.mock.calls).toEqual([["copy"], ["cut"]]);
    const data = {
      getData: (type: string) =>
        type === "text/plain" ? "hello" : "<b>hello</b>",
    };
    expect(
      fireEvent.keyDown(sink, { key: "v", code: "KeyV", ctrlKey: true }),
    ).toBe(true);
    fireEvent.paste(sink, { clipboardData: data });
    fireEvent.keyDown(sink, {
      key: "V",
      code: "KeyV",
      ctrlKey: true,
      shiftKey: true,
    });
    fireEvent.paste(sink, { clipboardData: data });
    expect(clipboard.paste.mock.calls).toEqual([
      [{ text: "hello", html: "<b>hello</b>" }],
      [{ text: "hello" }],
    ]);
    expect(requests).toEqual([]);
  });
});
