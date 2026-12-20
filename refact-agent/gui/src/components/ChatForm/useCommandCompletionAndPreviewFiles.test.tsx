import { configureStore } from "@reduxjs/toolkit";
import { act as testingAct, renderHook, waitFor } from "@testing-library/react";
import { StrictMode } from "react";
import type { act as ReactDOMAct } from "react-dom/test-utils";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import type { RootState } from "../../app/store";
import type { CurrentProjectInfo } from "../../features/Chat/currentProject";
import type { WorktreeMeta } from "../../services/refact/worktrees";
import { PaneSurfaceActivityProvider } from "../../features/Workspace/PaneHeaderContext";
import {
  commandsApi,
  type CommandCompletionResponse,
  type CommandPreviewRequest,
  type CommandPreviewResponse,
  type CompletionArgs,
} from "../../services/refact/commands";
import { useCommandCompletionAndPreviewFiles } from "./useCommandCompletionAndPreviewFiles";
import type { Checkboxes } from "./useCheckBoxes";

const act = testingAct as typeof ReactDOMAct;

const selectors = vi.hoisted(() => {
  vi.resetModules();
  return {
    chatId: "chat-id",
    hasCaps: true,
    worktree: null as WorktreeMeta | null,
    state: {} as RootState,
    dispatch: vi.fn(),
    images: vi.fn(),
  };
});
vi.mock("../../hooks/useAppDispatch", () => ({
  useAppDispatch: () => selectors.dispatch,
}));
vi.mock("../../hooks/useHasCaps", () => ({
  useHasCaps: () => selectors.hasCaps,
}));
vi.mock("../../hooks/useAppSelector", () => ({
  useAppSelector: (selector: (state: RootState) => unknown) =>
    selector(selectors.state),
}));
vi.mock("../../features/Chat/Thread", () => ({
  useThreadId: () => selectors.chatId,
  selectModelById: () => "test-model",
  selectThreadModeById: () => "test-mode",
  selectThreadImagesById: selectors.images,
  selectThreadWorktreeById: () => selectors.worktree,
}));

const checkboxes: Checkboxes = {
  selected_lines: {
    name: "selected_lines",
    label: "Selected lines",
    checked: false,
    disabled: false,
  },
};
const identity = (query: string) => query;
const initialProps = {
  draft: "",
  addFilesToInput: identity,
  checkboxes,
  enabled: true,
};

function mount(strict: boolean, props: Partial<typeof initialProps> = {}) {
  return renderHook(
    ({ draft, addFilesToInput, checkboxes, enabled }) =>
      useCommandCompletionAndPreviewFiles(
        draft,
        checkboxes,
        addFilesToInput,
        enabled,
      ),
    {
      initialProps: { ...initialProps, ...props },
      wrapper: strict
        ? ({ children }) => <StrictMode>{children}</StrictMode>
        : undefined,
    },
  );
}

function tick(ms: number) {
  act(() => {
    vi.advanceTimersByTime(ms);
  });
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((y, n) => {
    resolve = y;
    reject = n;
  });
  return { abort: vi.fn(), resolve, reject, unwrap: () => promise };
}

type PreviewResponse = CommandPreviewResponse & { files: string[] };
function completionResponse(name: string): CommandCompletionResponse {
  return { completions: [name], replace: [0, 1], is_cmd_executable: true };
}
function previewResponse(...files: string[]): PreviewResponse {
  return { files, messages: [], current_context: 10, number_context: 10 };
}

function setupRequests() {
  const completions: ReturnType<typeof deferred<CommandCompletionResponse>>[] =
    [];
  const previews: ReturnType<typeof deferred<PreviewResponse>>[] = [];
  const completion = vi.spyOn(
    commandsApi.endpoints.getCommandCompletion,
    "initiate",
  );
  const preview = vi.spyOn(commandsApi.endpoints.getCommandPreview, "initiate");
  // Each thunk is a unique token; mocked dispatch substitutes a deliberately
  // non-cooperative request to verify UI fencing even if abort loses the race.
  const byThunk = new Map<object, unknown>();
  completion.mockImplementation(() => {
    const thunk = vi.fn();
    const request = deferred<CommandCompletionResponse>();
    completions.push(request);
    byThunk.set(thunk, request);
    return thunk;
  });
  preview.mockImplementation(() => {
    const thunk = vi.fn();
    const request = deferred<PreviewResponse>();
    previews.push(request);
    byThunk.set(thunk, request);
    return thunk;
  });
  selectors.dispatch.mockImplementation((thunk: object) => byThunk.get(thunk));
  return { completion, preview, completions, previews };
}

function completionBody(args: CompletionArgs | undefined) {
  return args && { query: args.query, cursor: args.cursor };
}
function previewText(args: CommandPreviewRequest | undefined) {
  return args?.messages[0].content;
}

beforeEach(() => {
  selectors.chatId = "chat-id";
  selectors.hasCaps = true;
  selectors.worktree = null;
  selectors.images.mockReturnValue([]);
  const project: CurrentProjectInfo = {
    name: "project",
    projectRoot: "/first/project",
    workspaceRoots: ["/first/project"],
  };
  selectors.state = {
    config: { host: "vscode", lspPort: 8001 },
    current_project: project,
  } as RootState;
});

afterEach(() => {
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  selectors.dispatch.mockReset();
});

describe.each([false, true])("typing lifecycle (StrictMode: %s)", (strict) => {
  beforeEach(() => vi.useFakeTimers());

  test("completion retains its leading/trailing timing and cancels the used timer on unmount", () => {
    const { completion } = setupRequests();
    const { result, rerender, unmount } = mount(strict);
    tick(500);
    const type = (draft: string, cursor: number) => {
      rerender({ ...initialProps, draft });
      act(() => result.current.requestCompletion(draft, cursor));
    };
    const requested = () => completionBody(completion.mock.lastCall?.[0]);

    type("first", 1);
    expect(requested()).toEqual({ query: "first", cursor: 1 });
    type("trailing", 2);
    expect(requested()).toEqual({ query: "first", cursor: 1 });
    tick(499);
    expect(requested()).toEqual({ query: "first", cursor: 1 });
    tick(1);
    expect(requested()).toEqual({ query: "trailing", cursor: 2 });
    tick(500);
    expect(vi.getTimerCount()).toBe(0);

    type("next", 3);
    type("pending", 4);
    expect(requested()).toEqual({ query: "next", cursor: 3 });
    expect(vi.getTimerCount()).toBeGreaterThan(0);
    const requestCompletion = result.current.requestCompletion;
    rerender({ ...initialProps, draft: "pending" });
    expect(result.current.requestCompletion).toBe(requestCompletion);
    expect(vi.getTimerCount()).toBeGreaterThan(0);
    unmount();
    expect(vi.getTimerCount()).toBe(0);
    tick(1000);
    expect(vi.getTimerCount()).toBe(0);
    expect(requested()).toEqual({ query: "next", cursor: 3 });
  });

  test("preview retains its leading/trailing timing and cancels the used timer on unmount", () => {
    const { preview } = setupRequests();
    const { result, rerender, unmount } = mount(strict);
    tick(500);
    const attach = (value: string) =>
      rerender({ ...initialProps, addFilesToInput: () => value });
    const requested = () => previewText(preview.mock.lastCall?.[0]);

    attach("first");
    expect(requested()).toBe("first\n");
    attach("trailing");
    expect(result.current.previewStatus).toBe("pending");
    expect(requested()).toBe("first\n");
    tick(499);
    expect(requested()).toBe("first\n");
    tick(1);
    expect(requested()).toBe("trailing\n");
    expect(vi.getTimerCount()).toBe(0);

    attach("next");
    attach("pending");
    expect(requested()).toBe("next\n");
    expect(vi.getTimerCount()).toBeGreaterThan(0);
    attach("pending");
    expect(vi.getTimerCount()).toBeGreaterThan(0);
    unmount();
    expect(vi.getTimerCount()).toBe(0);
    tick(1000);
    expect(vi.getTimerCount()).toBe(0);
    expect(requested()).toBe("next\n");
  });

  test("a controlled draft edit hides completed output and ignores late output before the next request", async () => {
    const { completions, previews } = setupRequests();
    const { result, rerender } = mount(strict);
    tick(500);
    rerender({ ...initialProps, draft: "@fi" });
    act(() => result.current.requestCompletion("@fi", 3));
    expect(result.current.previewStatus).toBe("pending");
    await act(async () => {
      previews[0].resolve(previewResponse("old file"));
      await previews[0].unwrap();
    });
    expect(result.current.previewStatus).toBe("ready");
    expect(result.current.previewFiles).toEqual(["old file"]);

    rerender({ ...initialProps, draft: "@file other" });
    expect(result.current.previewStatus).toBe("pending");
    expect(result.current.previewFiles).toEqual([]);
    expect(completions[0].abort).toHaveBeenCalledOnce();
    await act(async () => {
      completions[0].resolve(completionResponse("stale"));
      await completions[0].unwrap();
    });
    expect(result.current.commands.completions).toEqual([]);
    act(() => result.current.requestCompletion("@file other", 11));
    expect(previews).toHaveLength(1);
    tick(500);
    await act(async () => {
      completions[1].resolve(completionResponse("current"));
      previews[1].reject(new Error("unavailable"));
      await Promise.allSettled([completions[1].unwrap(), previews[1].unwrap()]);
    });
    expect(result.current.commands.completions).toEqual(["current"]);
    expect(result.current.previewStatus).toBe("failed");

    rerender(initialProps);
    expect(result.current.commands.completions).toEqual([]);
    expect(result.current.previewFiles).toEqual([]);
    expect(result.current.previewStatus).toBe("idle");
  });
});

test.each([false, true])(
  "a restored draft observes the existing initial preview window (StrictMode: %s)",
  (strict) => {
    vi.useFakeTimers();
    const { completions, previews } = setupRequests();
    const { result } = mount(strict, { draft: "restored draft" });
    act(() => result.current.requestCompletion("restored draft", 0));
    expect(completions).toHaveLength(1);
    expect(result.current.previewStatus).toBe("pending");
    tick(499);
    expect(previews).toHaveLength(0);
    tick(1);
    expect(previews).toHaveLength(1);
  },
);

test.each(["thread", "same-named workspace", "worktree", "endpoint"])(
  "%s change cancels active and queued work; identical draft needs fresh output",
  async (change) => {
    vi.useFakeTimers();
    const { completion, preview, completions, previews } = setupRequests();
    const props = { ...initialProps, draft: "@file src" };
    const { result, rerender } = mount(false, props);
    act(() => result.current.requestCompletion(props.draft, 1));
    tick(500);
    act(() => result.current.requestCompletion(props.draft, 2));
    act(() => result.current.requestCompletion(props.draft, 3));
    expect(completions).toHaveLength(2);
    expect(previews).toHaveLength(1);
    if (change === "thread") selectors.chatId = "next-chat";
    if (change === "same-named workspace") {
      selectors.state.current_project = {
        name: "project",
        projectRoot: "/second/project",
        workspaceRoots: ["/second/project"],
      };
    }
    if (change === "worktree") {
      selectors.worktree = { id: "other", root: "/worktree" } as WorktreeMeta;
    }
    if (change === "endpoint") selectors.state.config.lspPort = 9001;
    rerender(props);
    expect(completions[1].abort).toHaveBeenCalledOnce();
    expect(previews[0].abort).toHaveBeenCalledOnce();
    expect(result.current.previewStatus).toBe("pending");
    tick(500);
    expect(completions).toHaveLength(2);
    expect(previews).toHaveLength(1);

    act(() => result.current.requestCompletion(props.draft, 1));
    expect(completions).toHaveLength(3);
    expect(previews).toHaveLength(2);
    expect(completion.mock.calls[0][0]).not.toEqual(
      completion.mock.calls[2][0],
    );
    expect(preview.mock.lastCall?.[0].meta.chat_id).toBe(selectors.chatId);
    await act(async () => {
      completions[2].resolve(completionResponse("new scope"));
      previews[1].resolve(previewResponse());
      await Promise.all([completions[2].unwrap(), previews[1].unwrap()]);
    });
    expect(result.current.commands.completions).toEqual(["new scope"]);
    expect(result.current.previewStatus).toBe("ready");
    expect(result.current.previewFiles).toEqual([]);
    await act(async () => {
      completions[1].resolve(completionResponse("old scope"));
      previews[0].reject(new Error("old scope failure"));
      await Promise.allSettled([completions[1].unwrap(), previews[0].unwrap()]);
    });
    expect(result.current.commands.completions).toEqual(["new scope"]);
    expect(result.current.previewStatus).toBe("ready");
  },
);

test("preview preserves selected context and images, while a clear or disable aborts only optional requests", () => {
  vi.useFakeTimers();
  const { completion, preview, completions, previews } = setupRequests();
  selectors.images.mockReturnValue([{ content: "data:image/png;base64,AA==" }]);
  const props = {
    ...initialProps,
    draft: "read this",
    addFilesToInput: (draft: string) => `@file src/file.ts\n${draft}`,
    checkboxes: {
      selected_lines: {
        ...checkboxes.selected_lines,
        checked: true,
        value: "explicit snippet",
      },
    },
  };
  const { result, rerender } = mount(false, props);
  act(() => result.current.requestCompletion(props.draft, 4));
  tick(500);
  expect(previewText(preview.mock.lastCall?.[0])).toEqual([
    { type: "image_url", image_url: { url: "data:image/png;base64,AA==" } },
    { type: "text", text: "explicit snippet\n@file src/file.ts\nread this\n" },
  ]);
  rerender(initialProps);
  expect(completions[0].abort).toHaveBeenCalledOnce();
  expect(previews[0].abort).toHaveBeenCalledOnce();
  expect(result.current.previewStatus).toBe("idle");
  act(() => result.current.requestCompletion("", 0));
  tick(500);
  expect(completion).toHaveBeenCalledOnce();
  expect(preview).toHaveBeenCalledOnce();

  rerender(props);
  act(() => result.current.requestCompletion(props.draft, 4));
  expect(previews).toHaveLength(2);
  rerender({ ...props, enabled: false });
  expect(previews[1].abort).toHaveBeenCalledOnce();
  expect(result.current.previewStatus).toBe("idle");
});

test("an image added in the text debounce window immediately refreshes an admitted preview", () => {
  vi.useFakeTimers();
  const { preview, previews } = setupRequests();
  const { result, rerender } = mount(false);
  tick(500);
  const props = { ...initialProps, draft: "read this" };
  rerender(props);
  act(() => result.current.requestCompletion(props.draft, 0));
  expect(previews).toHaveLength(1);
  tick(100);
  selectors.images.mockReturnValue([{ content: "data:image/png;base64,AA==" }]);
  rerender(props);
  expect(previews[0].abort).toHaveBeenCalledOnce();
  expect(previews).toHaveLength(2);
  expect(previewText(preview.mock.lastCall?.[0])).toEqual([
    { type: "image_url", image_url: { url: "data:image/png;base64,AA==" } },
    { type: "text", text: "read this\n" },
  ]);
});

test("hiding a retained pane aborts previews without changing its thread ID", () => {
  vi.useFakeTimers();
  const { previews } = setupRequests();
  let active = true;
  const { result, rerender } = renderHook(
    () =>
      useCommandCompletionAndPreviewFiles(
        "",
        checkboxes,
        () => "@file src",
        true,
      ),
    {
      wrapper: ({ children }) => (
        <PaneSurfaceActivityProvider active={active}>
          {children}
        </PaneSurfaceActivityProvider>
      ),
    },
  );
  expect(previews).toHaveLength(1);
  active = false;
  rerender();
  expect(previews[0].abort).toHaveBeenCalledOnce();
  expect(result.current.previewStatus).toBe("idle");
  active = true;
  rerender();
  expect(previews).toHaveLength(2);
  expect(result.current.previewStatus).toBe("pending");
});

function setupTransport() {
  const config = selectors.state.config;
  const store = configureStore({
    reducer: {
      config: () => config,
      [commandsApi.reducerPath]: commandsApi.reducer,
    },
    middleware: (getDefaultMiddleware) =>
      getDefaultMiddleware().concat(commandsApi.middleware),
  });
  selectors.dispatch.mockImplementation(store.dispatch);
  const requests: {
    request: Request;
    reply: ReturnType<typeof deferred<Response>>;
  }[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn((request: Request) => {
      const reply = deferred<Response>();
      requests.push({ request, reply });
      request.signal.addEventListener("abort", () =>
        reply.reject(new DOMException("Aborted", "AbortError")),
      );
      return reply.unwrap();
    }),
  );
  return { requests, store };
}

test("the existing RTK endpoints abort fetch and keep the ownership nonce out of the HTTP body", async () => {
  const { requests, store } = setupTransport();
  const props = { ...initialProps, draft: "/rev" };
  const { result, rerender, unmount } = mount(false);
  rerender(props);
  act(() => result.current.requestCompletion(props.draft, 4));
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(await requests[0].request.clone().json()).toEqual({
    query: "/rev",
    cursor: 4,
    top_n: 5,
    chat_id: "chat-id",
  });
  expect(await requests[1].request.clone().json()).toEqual({
    messages: [{ role: "user", content: "/rev\n" }],
    meta: { chat_id: "chat-id", chat_mode: "test-mode" },
    model: "test-model",
  });
  expect(requests.every(({ request }) => !request.signal.aborted)).toBe(true);
  rerender(initialProps);
  expect(requests.every(({ request }) => request.signal.aborted)).toBe(true);
  expect(result.current.previewStatus).toBe("idle");
  unmount();
  act(() => {
    store.dispatch(commandsApi.util.resetApiState());
  });
});

test("a local draft omits its chat ID on the wire but keeps it for cancellation and cache scope", async () => {
  selectors.chatId = "draft:first";
  const { requests, store } = setupTransport();
  const props = { ...initialProps, draft: "/rev" };
  const { result, rerender, unmount } = mount(false);
  rerender(props);
  act(() => result.current.requestCompletion(props.draft, 4));
  await waitFor(() => expect(requests).toHaveLength(2));
  expect(await requests[0].request.clone().json()).toEqual({
    query: "/rev",
    cursor: 4,
    top_n: 5,
  });
  expect(await requests[1].request.clone().json()).toEqual({
    messages: [{ role: "user", content: "/rev\n" }],
    meta: { chat_mode: "test-mode" },
    model: "test-model",
  });
  expect(
    Object.keys(store.getState()[commandsApi.reducerPath].queries),
  ).toEqual([
    expect.stringContaining('"draft:first"'),
    expect.stringContaining('"draft:first"'),
  ]);
  selectors.chatId = "draft:second";
  rerender(props);
  expect(requests.every(({ request }) => request.signal.aborted)).toBe(true);
  unmount();
  act(() => {
    store.dispatch(commandsApi.util.resetApiState());
  });
});

test("completion cache separates identical prefixes by chat and supports legacy callers", async () => {
  const { requests, store } = setupTransport();
  const endpoint = commandsApi.endpoints.getCommandCompletion;
  const args = { query: "/rev", cursor: 4 };
  const legacy = store.dispatch(endpoint.initiate(args, { subscribe: false }));
  const first = store.dispatch(
    endpoint.initiate({ ...args, chat_id: "chat-1" }, { subscribe: false }),
  );
  const second = store.dispatch(
    endpoint.initiate({ ...args, chat_id: "chat-2" }, { subscribe: false }),
  );
  try {
    await waitFor(() => expect(requests).toHaveLength(3));
    const bodies = await Promise.all(
      requests.map(async ({ request, reply }) => {
        const body = (await request.clone().json()) as CompletionArgs;
        reply.resolve(
          Response.json(completionResponse(body.chat_id ?? "legacy")),
        );
        return body;
      }),
    );
    expect(bodies).toEqual(
      expect.arrayContaining([
        { ...args, top_n: 5 },
        { ...args, top_n: 5, chat_id: "chat-1" },
        { ...args, top_n: 5, chat_id: "chat-2" },
      ]),
    );
    expect(await legacy.unwrap()).toEqual(completionResponse("legacy"));
    expect(await first.unwrap()).toEqual(completionResponse("chat-1"));
    expect(await second.unwrap()).toEqual(completionResponse("chat-2"));
  } finally {
    legacy.abort();
    first.abort();
    second.abort();
    store.dispatch(commandsApi.util.resetApiState());
  }
});

test("a global command-cache reset during a still-mounted request never reports ready without data", async () => {
  const { requests, store } = setupTransport();
  const { result, rerender, unmount } = mount(false);
  const props = { ...initialProps, draft: "@file src" };
  rerender(props);
  act(() => result.current.requestCompletion(props.draft, 9));
  await waitFor(() => expect(requests).toHaveLength(2));
  act(() => {
    store.dispatch(commandsApi.util.resetApiState());
    requests[0].reply.resolve(Response.json(completionResponse("discarded")));
    requests[1].reply.resolve(Response.json(previewResponse()));
  });
  await waitFor(() => {
    expect(result.current.completionStatus).toBe("failed");
    expect(result.current.previewStatus).toBe("failed");
  });
  expect(result.current.commands.completions).toEqual([]);
  expect(result.current.previewFiles).toEqual([]);
  rerender({ ...props, draft: "@file next" });
  act(() => result.current.requestCompletion("@file next", 10));
  await waitFor(() => expect(requests).toHaveLength(4));
  act(() => {
    requests[2].reply.resolve(Response.json(completionResponse("fresh")));
    requests[3].reply.resolve(Response.json(previewResponse()));
  });
  await waitFor(() => {
    expect(result.current.commands.completions).toEqual(["fresh"]);
    expect(result.current.previewStatus).toBe("ready");
  });
  unmount();
  act(() => {
    store.dispatch(commandsApi.util.resetApiState());
  });
});
