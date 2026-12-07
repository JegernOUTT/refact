import { createElement, type ReactElement, type ReactNode } from "react";
import { act as rtlAct, renderHook } from "@testing-library/react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  mockChatBus,
  PROJECT,
  chatSnapshot,
} from "../../../__tests__/chatBusFixture";
import { setUpStore, type AppStore } from "../../../app/store";
import { useSubmissionReceiptSubscriptions } from "../PendingSubmission/usePendingSubmissions";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { applyChatEvent, createChatWithId } from "./actions";
import { selectRuntimeById } from "./selectors";
import {
  ordinarySettingsPatch,
  stageOrdinarySettings,
} from "./versionedSettings";

const act = rtlAct as unknown as (
  callback: () => Promise<void>,
) => Promise<void>;
const chatId = "settings-chat";
const R0 = "12345678123442348223123456789abc.0000000000000000";
const R1 = "12345678123442348223123456789abc.0000000000000001";
const ReduxProvider = Provider as unknown as (props: {
  store: AppStore;
  children?: ReactNode;
}) => ReactElement | null;

function setup() {
  const store = setUpStore({
    config: {
      apiKey: "test",
      host: "web",
      lspPort: 0,
      lspUrl: "http://fixture.test",
      themeProps: {},
    },
  });
  store.dispatch(createChatWithId({ id: chatId }));
  const snapshot = (revision: string, seq = "0") =>
    store.dispatch(
      applyChatEvent({
        ...chatSnapshot(chatId, seq),
        settings_revision: revision,
      }),
    );
  snapshot(R0);
  const runtime = () => selectRuntimeById(store.getState(), chatId);
  return { store, snapshot, runtime };
}

function receipt(mutation_id: string) {
  return {
    status: "applied" as const,
    mutation_id,
    result_revision: R1,
    current_revision: R1,
  };
}

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("versioned settings", () => {
  it("does not copy legacy Code Mode values into an ordinary settings patch", () => {
    expect(
      ordinarySettingsPatch({ code_mode_enabled: false, temperature: 0.6 }),
    ).toEqual({ temperature: 0.6 });
  });

  it("clears a conflict after a fresh snapshot without replaying the edit", async () => {
    const f = setup();
    vi.stubGlobal(
      "fetch",
      vi
        .fn<typeof fetch>()
        .mockResolvedValue(
          Response.json({ code: "settings_conflict" }, { status: 409 }),
        ),
    );
    stageOrdinarySettings(f.store, chatId, { temperature: 0.6 });
    await vi.waitFor(() =>
      expect(f.runtime()?.settings_intent?.failure).toBeDefined(),
    );
    expect(f.runtime()?.settings_intent?.failure?.detail).toMatch(
      /settings changed/i,
    );
    f.snapshot(R1, "1");
    expect(f.runtime()?.settings_intent?.failure).toBeUndefined();
  });

  it("confirms a settings mutation via the real chat.settings subscription", async () => {
    vi.useFakeTimers();
    const bus = mockChatBus();
    const f = setup();
    const busFetch = bus.fetchMock.getMockImplementation();
    if (!busFetch) throw new Error("Missing bus fetch implementation");
    bus.fetchMock.mockImplementation((input, init) =>
      String(input).endsWith("/commands")
        ? new Promise<Response>(() => undefined)
        : busFetch(input, init),
    );
    stageOrdinarySettings(f.store, chatId, { temperature: 0.6 });
    const operation = f.runtime()?.settings_intent?.active;
    if (operation?.kind !== "ordinary")
      throw new Error("Missing settings operation");
    const mutation = operation.mutation;
    f.store.dispatch(startEventBus());
    const hook = renderHook(() => useSubmissionReceiptSubscriptions(), {
      wrapper: ({ children }) =>
        createElement(ReduxProvider, { store: f.store }, children),
    });
    try {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      const key = {
        topic: "chat.settings",
        scope: { kind: "project", project_id: PROJECT, chat_id: chatId },
      } as const;
      expect(bus.controls.at(-1)?.replace).toContainEqual(key);
      bus.emit({
        v: 1,
        ...key,
        epoch: "settings-epoch",
        seq: "0",
        subscription_revision: bus.streams[0].revision,
        type: "snapshot",
        payload: { chat_id: chatId },
      });
      bus.emit({
        v: 1,
        ...key,
        epoch: "settings-epoch",
        seq: "1",
        subscription_revision: bus.streams[0].revision,
        type: "delta",
        payload: {
          chat_id: chatId,
          event: { kind: "settings_applied", ...receipt(mutation.mutation_id) },
        },
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(f.runtime()?.settings_intent?.active).toBeUndefined();
      expect(f.runtime()?.settings_intent?.receipt?.revision).toBe(R1);
    } finally {
      hook.unmount();
      f.store.dispatch(stopEventBus());
    }
  });
});
