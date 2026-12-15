import type { FitAddon } from "@xterm/addon-fit";
import type { Terminal } from "@xterm/xterm";
import { act } from "react-dom/test-utils";
import { render, waitFor } from "../../../utils/test-utils";
import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import {
  execEventBus,
  execRow,
  execSnapshot,
} from "../../../__fixtures__/execEventBus";
import type { AppStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import type { Config } from "../../Config/configSlice";
import type { ExecStatus } from "../../../services/refact/exec";
import { server } from "../../../utils/mockServer";
import { useExecSession } from "./useExecSession";

const CONFIG: Config = {
  host: "web",
  lspPort: 8001,
  engineServed: true,
  apiKey: null,
  themeProps: {},
};

class FakeResizeObserver {
  static disconnect = vi.fn();
  static notify: () => void = () => undefined;
  private readonly callback: ResizeObserverCallback;

  constructor(callback: ResizeObserverCallback) {
    this.callback = callback;
  }

  observe(target: Element) {
    FakeResizeObserver.notify = () => this.callback([], this);
    void target;
  }
  unobserve(target: Element) {
    void target;
  }
  disconnect() {
    FakeResizeObserver.disconnect();
  }
}

type RuntimeFixture = {
  runtime: {
    terminal: Terminal;
    fitAddon: FitAddon;
    container: HTMLElement;
  };
  write: ReturnType<typeof vi.fn>;
  emitData: (value: string) => void;
  disposeInput: ReturnType<typeof vi.fn>;
  fit: ReturnType<typeof vi.fn>;
};

function makeRuntime(): RuntimeFixture {
  let dataHandler: ((value: string) => void) | null = null;
  const write = vi.fn();
  const disposeInput = vi.fn();
  const fit = vi.fn();
  const terminal = {
    rows: 40,
    cols: 120,
    write,
    onData: vi.fn((handler: (value: string) => void) => {
      dataHandler = handler;
      return { dispose: disposeInput };
    }),
  } as unknown as Terminal;

  return {
    runtime: {
      terminal,
      fitAddon: { fit } as unknown as FitAddon,
      container: document.createElement("div"),
    },
    write,
    emitData: (value) => dataHandler?.(value),
    disposeInput,
    fit,
  };
}

function Harness({
  runtime,
  onStatusChange,
  onResize,
  interactive,
}: {
  runtime: RuntimeFixture["runtime"];
  onStatusChange: (status: ExecStatus, exitCode?: number | null) => void;
  onResize?: (rows: number, cols: number) => void;
  interactive?: boolean;
}) {
  const state = useExecSession({
    processId: "proc-1",
    chatId: "chat-a",
    runtime,
    connection: CONFIG,
    apiKey: undefined,
    interactive,
    onStatusChange,
    onResize,
  });
  return (
    <div data-reconnecting={state.reconnecting} data-writable={state.writable}>
      {state.error}
    </div>
  );
}

const row = execRow("proc-1");
const header = `\u001b[2m$ /bin/zsh\u001b[22m\r\n`;
const raw = (text: string, seq = 0) => ({
  seq,
  offset: seq + new TextEncoder().encode(text).length,
  stream: "combined" as const,
  text,
});
const stores = new Set<AppStore>();
let bus: ReturnType<typeof execEventBus>;
function installBus(initial?: Parameters<typeof execEventBus>[0]) {
  bus = execEventBus(initial);
  server.use(...bus.handlers);
}
function setup(
  fixture = makeRuntime(),
  interactive = true,
  existingStore?: AppStore,
) {
  const onStatusChange = vi.fn();
  const onResize = vi.fn();
  const view = render(
    <Harness
      runtime={fixture.runtime}
      onStatusChange={onStatusChange}
      onResize={onResize}
      interactive={interactive}
    />,
    { preloadedState: { config: CONFIG }, store: existingStore },
  );
  if (!existingStore) {
    stores.add(view.store);
    view.store.dispatch(startEventBus());
  }
  return { ...view, ...fixture, onResize, onStatusChange };
}
function processKey() {
  const key = bus.keys().find(({ topic }) => topic === "exec.process");
  if (!key) throw new Error("Missing process interest");
  return key;
}

beforeEach(() => {
  FakeResizeObserver.disconnect.mockClear();
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
});
afterEach(() => {
  for (const store of stores) store.dispatch(stopEventBus());
  stores.clear();
  bus.close();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("useExecSession", () => {
  test("only a fresh process snapshot enables input and early keystrokes never replay", async () => {
    installBus();
    const stdin = vi.fn();
    server.use(
      http.post("*/v1/exec/proc-1/resize", () => HttpResponse.json({})),
      http.post("*/v1/exec/proc-1/stdin", async ({ request }) => {
        stdin(await request.json());
        return HttpResponse.json({});
      }),
    );
    const view = setup();
    const panel = view.container.querySelector("[data-reconnecting]");
    await waitFor(() => expect(processKey()).toBeDefined());
    expect(panel).toHaveAttribute("data-writable", "false");
    view.emitData("early");
    bus.publish(processKey(), {
      type: "snapshot",
      payload: execSnapshot(row, "raw"),
    });
    await waitFor(() => expect(panel).toHaveAttribute("data-writable", "true"));
    view.emitData("resumed");
    await waitFor(() =>
      expect(stdin).toHaveBeenCalledExactlyOnceWith({
        chars: "resumed",
        chat_id: "chat-a",
      }),
    );
    bus.fail(processKey(), "unauthorized");
    await view.findByText("Process output unavailable (unauthorized)");
    expect(panel).toHaveAttribute("data-writable", "false");
    await act(async () => {
      view.emitData("revoked");
      await Promise.resolve();
    });
    expect(stdin).toHaveBeenCalledOnce();
  });

  test("renders snapshot and status, batches stdin, and syncs the PTY size only on changes", async () => {
    const stdin = vi.fn();
    const resize = vi.fn();
    const history = raw("history");
    installBus(() => ({
      type: "snapshot",
      payload: execSnapshot(row, "raw", {
        chunks: [history],
        next: history.offset,
      }),
    }));
    server.use(
      http.post("*/v1/exec/proc-1/resize", async ({ request }) => {
        resize(await request.json());
        return HttpResponse.json({});
      }),
      http.post("*/v1/exec/proc-1/stdin", async ({ request }) => {
        stdin(await request.json());
        return HttpResponse.json({});
      }),
    );
    const view = setup();
    await waitFor(() =>
      expect(view.write.mock.calls).toEqual([[header], ["history"]]),
    );
    await waitFor(() =>
      expect(resize).toHaveBeenCalledExactlyOnceWith({
        rows: 40,
        cols: 120,
        chat_id: "chat-a",
      }),
    );
    expect(view.onResize).toHaveBeenCalledWith(40, 120);
    act(() => {
      view.emitData("h");
      view.emitData("i");
      FakeResizeObserver.notify();
    });
    await waitFor(() =>
      expect(stdin).toHaveBeenCalledExactlyOnceWith({
        chars: "hi",
        chat_id: "chat-a",
      }),
    );
    expect(resize).toHaveBeenCalledTimes(1);
    Object.assign(view.runtime.terminal, { rows: 45 });
    FakeResizeObserver.notify();
    await waitFor(() =>
      expect(resize).toHaveBeenLastCalledWith({
        rows: 45,
        cols: 120,
        chat_id: "chat-a",
      }),
    );
    bus.publish(processKey(), {
      type: "delta",
      payload: {
        type: "status",
        process: { ...row, status: "exited", exit_code: 2, ended_at_ms: 10 },
      },
    });
    await waitFor(() =>
      expect(view.onStatusChange).toHaveBeenLastCalledWith("exited", 2, 10),
    );
    expect(view.write).toHaveBeenLastCalledWith(
      "\r\n\u001b[2m[process exited with code 2]\u001b[22m\r\n",
    );
    act(() => view.emitData("ignored"));
    expect(view.container.querySelector("[data-reconnecting]")).toHaveAttribute(
      "data-writable",
      "false",
    );
    expect(stdin).toHaveBeenCalledTimes(1);
    view.unmount();
    expect(view.disposeInput).toHaveBeenCalledOnce();
    expect(FakeResizeObserver.disconnect).toHaveBeenCalledOnce();
  });

  test("deduplicates overlapping raw snapshots by UTF-8 byte offset and escapes command metadata", async () => {
    const initial = raw("πé");
    const command =
      "echo one\r\necho two\recho three\n\u001b[2J\u009d52;c;bad\u0007\t\b";
    installBus(() => ({
      type: "snapshot",
      payload: execSnapshot(
        row,
        "raw",
        { chunks: [initial], next: initial.offset },
        command,
      ),
    }));
    server.use(
      http.post("*/v1/exec/proc-1/resize", () => HttpResponse.json({})),
    );
    const view = setup();
    await waitFor(() => expect(view.write).toHaveBeenCalledTimes(2));
    const next = raw("é🙂\u001b[31m", 2);
    const snapshot = execSnapshot(
      row,
      "raw",
      { start: 2, chunks: [next], next: next.offset, truncated: true },
      command,
    );
    bus.publish(processKey(), { type: "snapshot", payload: snapshot });
    bus.publish(processKey(), { type: "snapshot", payload: snapshot });
    const live = raw("end", next.offset);
    bus.publish(processKey(), {
      type: "delta",
      payload: { type: "output", chunks: [live], next: live.offset },
    });
    await waitFor(() =>
      expect(view.write.mock.calls).toEqual([
        [
          "\u001b[2m$ echo one\r\necho two\r\necho three\r\n\\x1b[2J\\x9d52;c;bad\\x07\\x09\\x08\u001b[22m\r\n",
        ],
        ["πé"],
        ["🙂\u001b[31m"],
        ["end"],
      ]),
    );
  });

  test("a second live consumer checkpoints an idle process without new output", async () => {
    const first = { seq: 5, stream: "stdout" as const, text: "first" };
    const pipe = execRow("proc-1", { tty: false });
    installBus(() => ({
      type: "snapshot",
      payload: execSnapshot(pipe, "transcript", {
        start: 5,
        chunks: [first],
        next: 6,
        truncated: true,
      }),
    }));
    const a = setup(makeRuntime(), false);
    await waitFor(() => expect(a.write).toHaveBeenCalledWith("first"));
    const b = setup(makeRuntime(), false, a.store);
    expect(b.write).not.toHaveBeenCalled();
    await waitFor(() =>
      expect(b.write.mock.calls).toEqual([[header], ["first"]]),
    );
    expect(a.write.mock.calls).toEqual(b.write.mock.calls);
    expect(bus.controls.flatMap(({ reset }) => reset ?? [])).toEqual([
      processKey(),
    ]);
    expect(processKey().scope).toMatchObject({
      chat_id: "chat-a",
      resource_id: "proc-1",
      variant: "transcript",
    });
    expect(a.runtime.terminal.onData).not.toHaveBeenCalled();
    expect(a.container.querySelector("[data-reconnecting]")).toHaveAttribute(
      "data-writable",
      "false",
    );
  });

  test("a process topic denial does not invent an exit or allow queued input afterward", async () => {
    installBus();
    const stdin = vi.fn();
    server.use(
      http.post("*/v1/exec/proc-1/resize", () => HttpResponse.json({})),
      http.post("*/v1/exec/proc-1/stdin", () => {
        stdin();
        return HttpResponse.json({});
      }),
    );
    const view = setup();
    await waitFor(() => expect(processKey()).toBeDefined());
    bus.fail(processKey(), "unauthorized");
    expect(
      await view.findByText("Process output unavailable (unauthorized)"),
    ).toBeVisible();
    await act(async () => {
      view.emitData("blocked");
      await Promise.resolve();
    });
    expect(stdin).not.toHaveBeenCalled();
    expect(view.onStatusChange).not.toHaveBeenCalled();
    expect(view.write).not.toHaveBeenCalled();
    expect(bus.opens).toHaveLength(1);
  });

  test("five idle minutes after attachment generate no HTTP requests beyond the original bus and resize", async () => {
    const rowSnapshot = execSnapshot(row, "raw");
    installBus(() => ({ type: "snapshot", payload: rowSnapshot }));
    const requests = vi.fn();
    const listener = ({ request }: { request: Request }) => {
      requests(request.method, new URL(request.url).pathname);
    };
    server.events.on("request:start", listener);
    server.use(
      http.post("*/v1/exec/proc-1/resize", () => HttpResponse.json({})),
    );
    try {
      const view = setup();
      await waitFor(() => expect(view.write).toHaveBeenCalledWith(header));
      await waitFor(() =>
        expect(requests.mock.calls).toEqual(
          expect.arrayContaining([
            ["GET", "/v1/event-bus"],
            ["POST", "/v1/event-bus/control"],
            ["POST", "/v1/exec/proc-1/resize"],
          ]),
        ),
      );
      expect(
        requests.mock.calls.every(
          ([method, path]) =>
            (method === "GET" && path === "/v1/event-bus") ||
            (method === "POST" &&
              ["/v1/event-bus/control", "/v1/exec/proc-1/resize"].includes(
                String(path),
              )),
        ),
      ).toBe(true);
      const count = requests.mock.calls.length;
      vi.useFakeTimers();
      await act(async () => {
        for (let beat = 0; beat < 20; beat++) {
          bus.heartbeat();
          await vi.advanceTimersByTimeAsync(15_000);
        }
      });
      expect(requests).toHaveBeenCalledTimes(count);
      expect(bus.opens).toHaveLength(1);
    } finally {
      server.events.removeListener("request:start", listener);
    }
  });
});
