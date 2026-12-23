import { PropsWithChildren, ReactElement } from "react";
import { vi } from "vitest";
import "@testing-library/jest-dom/vitest";
import { render, RenderOptions } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Theme } from "@radix-ui/themes";
import { Provider } from "react-redux";
import { AppStore, RootState, setUpStore } from "../app/store";
import { AbortControllerProvider } from "../contexts/AbortControllers";
import { v4 as uuidv4 } from "uuid";
import type { ChatThreadRuntime } from "../features/Chat/Thread/types";

// Helper to create a default thread runtime for tests
const createTestThreadRuntime = (): ChatThreadRuntime => {
  return {
    thread: {
      id: uuidv4(),
      messages: [],
      title: "",
      model: "",
      last_user_message_id: "",
      tool_use: "explore",
      new_chat_suggested: { wasSuggested: false },
      boost_reasoning: false,

      increase_max_tokens: false,
      include_project_info: true,
      context_tokens_cap: undefined,
    },
    streaming: false,
    waiting_for_response: false,
    prevent_send: false,
    error: null,
    queued_items: [],
    send_immediately: false,
    attached_images: [],
    attached_text_files: [],
    background_agents: {},
    confirmation: {
      pause: false,
      pause_reasons: [],
      status: {
        wasInteracted: false,
        confirmationStatus: true,
      },
    },
    snapshot_received: true,
    task_widget_expanded: false,
    memory_enrichment_user_touched: false,
    manual_preview_items: [],
    manual_preview_ran: false,
  };
};

// Helper to create default chat state with a thread
export const createDefaultChatState = () => {
  const runtime = createTestThreadRuntime();
  return {
    current_thread_id: runtime.thread.id,
    open_thread_ids: [runtime.thread.id],
    threads: { [runtime.thread.id]: runtime },
    system_prompt: {},
    tool_use: "explore" as const,
    sse_refresh_requested: null,
    stream_version: 0,
  };
};

// This type interface extends the default options for render from RTL, as well
// as allows the user to specify other things such as initialState, store.
interface ExtendedRenderOptions
  extends Omit<RenderOptions, "queries" | "wrapper"> {
  preloadedState?: Partial<RootState>;
  store?: AppStore;
}

const customRender = (
  ui: ReactElement,
  options: ExtendedRenderOptions = {},
) => {
  const user = userEvent.setup();
  const {
    preloadedState,
    // Automatically create a store instance if no store was passed in
    store = setUpStore({
      // Provide default chat state with a thread for tests
      chat: createDefaultChatState(),
      ...preloadedState,
    }),
    ...renderOptions
  } = options;

  const Wrapper = ({ children }: PropsWithChildren) => (
    <Provider store={store}>
      <Theme>
        <AbortControllerProvider>{children}</AbortControllerProvider>
      </Theme>
    </Provider>
  );

  return {
    ...render(ui, {
      wrapper: Wrapper,
      ...renderOptions,
    }),
    store,
    user,
  };
};

// eslint-disable-next-line react-refresh/only-export-components
export * from "@testing-library/react";

export { customRender as render };

export function postMessage(data: unknown) {
  return window.dispatchEvent(
    new MessageEvent("message", {
      source: window,
      origin: window.location.origin,
      data,
    }),
  );
}

// export function setUpCapsForChat(chatId = "") {
//   postMessage({
//     type: EVENT_NAMES_TO_CHAT.RECEIVE_CAPS,
//     payload: {
//       id: chatId,
//       caps: STUB_CAPS_RESPONSE,
//     },
//   });
// }

// export function setUpSystemPromptsForChat(chatId = "") {
//   const systemPromptsMessage: ReceivePrompts = {
//     type: EVENT_NAMES_TO_CHAT.RECEIVE_PROMPTS,
//     payload: {
//       id: chatId,
//       prompts: SYSTEM_PROMPTS,
//     },
//   };
//   postMessage(systemPromptsMessage);
// }

export type SentUserMessage = {
  chatId: unknown;
  type?: unknown;
  content?: unknown;
  priority?: unknown;
  client_message_id?: unknown;
  app_context_ids?: unknown;
};

export function sentUserMessages(send: {
  mock: { calls: unknown[][] };
}): SentUserMessage[] {
  return send.mock.calls.map((call) => {
    const request = call[3];
    if (call[1] === undefined || call[1] === null)
      throw new Error("expected an engine connection for the user message");
    if (
      typeof request !== "object" ||
      request === null ||
      !("body" in request) ||
      typeof request.body !== "string"
    )
      throw new Error("expected a captured user message request");
    return {
      ...(JSON.parse(request.body) as Omit<SentUserMessage, "chatId">),
      chatId: call[0],
    };
  });
}

export function stubResizeObserver() {
  const ResizeObserverMock = vi.fn(() => ({
    observe: vi.fn(),
    unobserve: vi.fn(),
    disconnect: vi.fn(),
  }));

  // Stub the global ResizeObserver
  vi.stubGlobal("ResizeObserver", ResizeObserverMock);
}

/**
 * repeat use with describe.each or test.each to find flaky tests
 * @param n
 * @returns an array of n numbers
 *
 */
// happy-dom reports mutations from a real timer of its own window, and never
// again after a garbage collection. Browsers report them in a microtask.
export function reportMutationsPromptly() {
  vi.stubGlobal(
    "WeakRef",
    class<T> {
      constructor(private readonly value: T) {}
      deref() {
        return this.value;
      }
    },
  );
  const proto = MutationObserver.prototype as unknown as Record<symbol, Window>;
  const [view] = Object.getOwnPropertySymbols(proto).map((key) => proto[key]);
  vi.spyOn(view, "setTimeout").mockImplementation((report) => {
    queueMicrotask(report as () => void);
    return 0;
  });
}

export const repeat = (n: number) =>
  Array.from({ length: n }).map((_d, i) => i + 1);

export function stubIntersectionObserver() {
  const mockIntersectionObserver = vi.fn(() => ({
    observe: vi.fn(),
    unobserve: vi.fn(),
    disconnect: vi.fn(),
    takeRecords: vi.fn(() => []),
    root: null,
    rootMargin: "",
    thresholds: [],
  }));
  vi.stubGlobal("IntersectionObserver", mockIntersectionObserver);
}
