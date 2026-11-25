import { createElement, type ReactElement } from "react";
import { http, HttpResponse, type HttpHandler } from "msw";
import { beforeEach } from "vitest";
import type { AppStore, RootState } from "../../../app/store";
import type {
  ShellDownload,
  ShellEnvelope,
  ShellEvent,
  ShellTabState,
} from "../../../services/refact/browserShellEvents";
import { server } from "../../../utils/mockServer";
import { render } from "../../../utils/test-utils";
import { applyShellEvents, shellChannelOpened } from "./browserShellSlice";
import {
  createShellCommandBus,
  ShellCommandsContext,
  type ShellCommandBus,
} from "./shellCommands";

export const SHELL_EVENTS_ROUTE = "*/v1/browser/project/events/subscribe";

export const SHELL_ROUTES = [
  ["post", "tab"],
  ["post", "navigate"],
  ["post", "input"],
  ["post", "resize"],
  ["get", "favicon"],
  ["post", "dialog/respond"],
  ["post", "auth/respond"],
  ["post", "chooser/cancel"],
  ["post", "uploads/begin"],
  ["post", "uploads/chunk"],
  ["post", "uploads/commit"],
  ["post", "uploads/abort"],
  ["post", "downloads/list"],
  ["get", "downloads/content"],
  ["post", "downloads/cancel"],
  ["post", "downloads/remove"],
  ["post", "downloads/fetch"],
  ["post", "find"],
  ["post", "context_menu"],
  ["post", "clipboard/copy"],
  ["post", "clipboard/paste"],
  ["post", "history/suggest"],
  ["post", "history/list"],
  ["post", "history/delete"],
] as const;

export const notImplementedResponse = () =>
  HttpResponse.json(
    { detail: "Not implemented yet", code: "not_implemented" },
    { status: 501 },
  );

export function browserShellHandlers(): HttpHandler[] {
  return [
    ...SHELL_ROUTES.map(([method, path]) =>
      http[method](`*/v1/browser/project/${path}`, notImplementedResponse),
    ),
    http.post(SHELL_EVENTS_ROUTE, notImplementedResponse),
  ];
}

beforeEach(() => {
  server.use(...browserShellHandlers());
});

export function shellTab(
  tabId: string,
  overrides: Partial<ShellTabState> = {},
): ShellTabState {
  return {
    tab_id: tabId,
    url: `https://example.test/${tabId}`,
    title: `Page ${tabId}`,
    favicon_rev: null,
    loading: false,
    progress: 1,
    can_go_back: false,
    can_go_forward: false,
    security: {
      level: "secure",
      cert_checks: "on",
      mixed_content: false,
      source: "visible_state",
    },
    crashed: false,
    opener_tab_id: null,
    initiator: "user",
    owner: { name: null, opened_by_chat: null, last_chat: null },
    agent_access: "shared",
    zoom: 1,
    agent: null,
    dialog: null,
    chooser: null,
    auth: null,
    ...overrides,
  };
}

export function shellDownload(
  downloadId: string,
  overrides: Partial<ShellDownload> = {},
): ShellDownload {
  return {
    download_id: downloadId,
    tab_id: null,
    url: `https://example.test/files/${downloadId}`,
    origin: "https://example.test",
    filename: `${downloadId}.bin`,
    mime: "application/octet-stream",
    total_bytes: 100,
    received_bytes: 100,
    state: "completed",
    actor: "user",
    started_ms: 1_000,
    finished_ms: 2_000,
    error: null,
    available: true,
    ...overrides,
  };
}

/** Envelopes of one `(runtime_id, epoch)` history: a snapshot, then consecutive seqs. */
export function shellHistory(
  runtimeId: string | null = "runtime-a",
  epoch = 1,
) {
  let seq = 0;
  const header = (at: number) => ({
    v: 1 as const,
    runtime_id: runtimeId,
    epoch,
    seq: at,
  });
  return {
    get seq() {
      return seq;
    },
    snapshot: (
      tabs: ShellTabState[] = [],
      downloads: ShellDownload[] = [],
    ): ShellEnvelope => ({
      ...header(seq),
      type: "snapshot",
      tabs,
      downloads,
    }),
    next: (event: ShellEvent): ShellEnvelope => {
      seq += 1;
      return { ...header(seq), ...event };
    },
    at: (at: number, event: ShellEvent): ShellEnvelope => ({
      ...header(at),
      ...event,
    }),
  };
}

export function shellSse(...envelopes: ShellEnvelope[]): string {
  return envelopes
    .map(
      (envelope) =>
        `id: ${envelope.seq}\ndata: ${JSON.stringify(envelope)}\n\n`,
    )
    .join("");
}

export function applyShellFixture(store: AppStore, ...events: ShellEnvelope[]) {
  store.dispatch(shellChannelOpened());
  store.dispatch(applyShellEvents(events));
}

export type FakeShellEventStream = {
  handler: HttpHandler;
  requests: { url: string; body: unknown; signal: AbortSignal }[];
  send: (...envelopes: ShellEnvelope[]) => void;
  write: (text: string) => void;
  close: () => void;
};

/** Installs an `events/subscribe` handler whose streams the test feeds; each request opens a new one. */
export function fakeShellEventStream(): FakeShellEventStream {
  const requests: FakeShellEventStream["requests"] = [];
  const encoder = new TextEncoder();
  let current: ReadableStreamDefaultController<Uint8Array> | undefined;
  const write = (text: string) => {
    try {
      current?.enqueue(encoder.encode(text));
    } catch {
      current = undefined;
    }
  };
  const handler = http.post(SHELL_EVENTS_ROUTE, async ({ request }) => {
    requests.push({
      url: request.url,
      body: await request.json(),
      signal: request.signal,
    });
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        current = controller;
        request.signal.addEventListener("abort", () => {
          try {
            controller.close();
          } catch {
            return;
          }
        });
      },
    });
    return new HttpResponse(stream, {
      headers: { "Content-Type": "text/event-stream" },
    });
  });
  server.use(handler);
  return {
    handler,
    requests,
    send: (...envelopes) => write(shellSse(...envelopes)),
    write,
    close: () => {
      try {
        current?.close();
      } catch {
        return;
      } finally {
        current = undefined;
      }
    },
  };
}

export function renderWithShell(
  ui: ReactElement,
  options: {
    store?: AppStore;
    preloadedState?: Partial<RootState>;
    commands?: ShellCommandBus;
  } = {},
) {
  const commands = options.commands ?? createShellCommandBus();
  const result = render(
    createElement(ShellCommandsContext.Provider, { value: commands }, ui),
    { store: options.store, preloadedState: options.preloadedState },
  );
  return { ...result, commands };
}
