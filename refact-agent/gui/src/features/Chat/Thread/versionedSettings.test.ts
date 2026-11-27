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
  confirmSettingsFromSend,
  rejectSettingsFromSend,
  reserveSettingsForSend,
  settingsForSend,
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

function reserve(f: ReturnType<typeof setup>) {
  const settings = settingsForSend(f.runtime(), undefined, {
    temperature: 0.6,
  });
  reserveSettingsForSend(f.store, chatId, settings);
  if (!settings.pending_patch)
    throw new Error("Expected pending settings patch");
  return settings.pending_patch;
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
  it("clears a conflict after a fresh snapshot and does not replay the edit on Send", async () => {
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
    expect(settingsForSend(f.runtime())).toEqual({ revision: R0 });
    f.snapshot(R1, "1");
    expect(f.runtime()?.settings_intent?.failure).toBeUndefined();
    expect(settingsForSend(f.runtime())).toEqual({ revision: R1 });
  });

  it("uses a known receipt revision to send a buffered patch before thread echo", () => {
    const f = setup();
    const mutation = reserve(f);
    stageOrdinarySettings(f.store, chatId, { mode: "explore" }, true);
    confirmSettingsFromSend(f.store, chatId, receipt(mutation.mutation_id));
    expect(f.runtime()?.settings_revision).toBe(R0);
    expect(settingsForSend(f.runtime())).toMatchObject({
      pending_patch: { expected_revision: R1, patch: { mode: "explore" } },
    });
  });

  it("keeps consecutive Send receipts ahead of intermediate thread echoes", () => {
    const f = setup();
    const first = reserve(f);
    confirmSettingsFromSend(f.store, chatId, receipt(first.mutation_id));
    const settings = settingsForSend(f.runtime(), undefined, {
      mode: "explore",
    });
    reserveSettingsForSend(f.store, chatId, settings);
    if (!settings.pending_patch)
      throw new Error("Expected pending settings patch");
    const revision = `${R1.slice(0, -1)}2`;
    confirmSettingsFromSend(f.store, chatId, {
      ...receipt(settings.pending_patch.mutation_id),
      result_revision: revision,
      current_revision: revision,
    });
    f.snapshot(R1, "1");
    expect(settingsForSend(f.runtime())).toEqual({ revision });
    expect(f.runtime()?.thread.mode).toBe("explore");
  });

  it.each([true, false])(
    "rejects an owned Send mutation (definite=%s) without accepting a stale response",
    (definite) => {
      const f = setup();
      const mutation = reserve(f);
      rejectSettingsFromSend(f.store, chatId, "other", definite);
      expect(f.runtime()?.settings_intent?.active?.id).toBe(
        mutation.mutation_id,
      );
      rejectSettingsFromSend(f.store, chatId, mutation.mutation_id, definite);
      expect(f.runtime()?.settings_intent?.active).toBeUndefined();
      expect(Boolean(f.runtime()?.settings_intent?.unresolved)).toBe(!definite);
      f.snapshot(R1, "1");
      confirmSettingsFromSend(f.store, chatId, receipt(mutation.mutation_id));
      expect(f.runtime()?.settings_intent).toBeUndefined();
      expect(settingsForSend(f.runtime())).toEqual({ revision: R1 });
    },
  );

  it("confirms a Send mutation via the real chat.settings subscription", async () => {
    vi.useFakeTimers();
    const bus = mockChatBus();
    const f = setup();
    const mutation = reserve(f);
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
