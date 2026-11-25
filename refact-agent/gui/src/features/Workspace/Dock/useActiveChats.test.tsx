import { http } from "msw";
import { act } from "react-dom/test-utils";
import { afterEach, expect, it, vi } from "vitest";

import { server } from "../../../utils/mockServer";
import { render, screen } from "../../../utils/test-utils";
import { setBrowserOnline } from "../../Connection/connectionSlice";
import type { ChatActivity } from "../../../services/refact/trajectories";
import { activityTestConfig } from "../activitySse.fixture";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import type { AppStore } from "../../../app/store";
import { updateConfig } from "../../Config/configSlice";
import { ACTIVE_CHAT_ATTENTION_MAX_AGE_MS } from "./activeChatsModel";
import { useActiveChats } from "./useActiveChats";

const renderOptions = { preloadedState: { config: activityTestConfig } };

function Counts({ name = "Activity count" }: { name?: string }) {
  const { entries, staleReason, refetch } = useActiveChats();
  return (
    <>
      <output aria-label={name}>{entries.length}</output>
      <span>{staleReason}</span>
      <button type="button" onClick={refetch}>
        Reconnect
      </button>
    </>
  );
}

function chat(fields: Partial<ChatActivity> = {}): ChatActivity {
  return {
    id: "job",
    title: "Active conversation",
    updated_at_ms: Date.now(),
    session_state: "generating",
    recovery_state: null,
    schedule_count: 0,
    paused_schedule_count: 0,
    ...fields,
  };
}

let store: AppStore | undefined;
const makeBus = () => {
  const bus = coreBusFixture();
  server.use(...bus.handlers);
  const legacy = vi.fn();
  server.use(
    http.get("*/v1/chats/activity", () => {
      legacy();
      return new Response("", { status: 500 });
    }),
  );
  return {
    ...bus,
    legacy,
    activity: (chats: ChatActivity[]) =>
      bus.push({ topic: "chat.activity", payload: { chats } }),
  };
};
const mount = (view: React.ReactElement = <Counts />) => {
  const result = render(view, renderOptions);
  store = result.store;
  act(() => {
    result.store.dispatch(startEventBus());
  });
  return result;
};
const waitForTopic = (bus: ReturnType<typeof makeBus>) =>
  vi.waitFor(() =>
    expect(
      bus.controls
        .flatMap((control) => control.replace ?? [])
        .filter((key) => key.topic === "chat.activity"),
    ).toHaveLength(1),
  );
afterEach(() => {
  if (store)
    act(() => {
      store?.dispatch(stopEventBus());
    });
  store = undefined;
  vi.useRealTimers();
  vi.restoreAllMocks();
});

it("shares one bus interest for rail and dock, and replaces rows without a legacy request", async () => {
  const bus = makeBus();
  mount(
    <>
      <Counts />
      <Counts name="Rail count" />
    </>,
  );
  await waitForTopic(bus);
  expect(bus.requests).toHaveLength(1);
  expect(bus.requests[0].headers.get("accept")).toBe("text/event-stream");
  bus.activity([chat()]);
  await vi.waitFor(() => {
    expect(screen.getByLabelText("Activity count")).toHaveTextContent("1");
    expect(screen.getByLabelText("Rail count")).toHaveTextContent("1");
  });
  bus.activity([]);
  await vi.waitFor(() => {
    expect(screen.getByLabelText("Activity count")).toHaveTextContent("0");
    expect(screen.getByLabelText("Rail count")).toHaveTextContent("0");
  });
  expect(bus.legacy).not.toHaveBeenCalled();
});

it("retains last known activity while offline, but clears it when authorization changes", async () => {
  const bus = makeBus();
  const view = mount();
  await waitForTopic(bus);
  bus.activity([chat()]);
  await screen.findByText("1");
  act(() => {
    view.store.dispatch(setBrowserOnline(false));
  });
  expect(screen.getByText("offline")).toBeInTheDocument();
  expect(screen.getByLabelText("Activity count")).toHaveTextContent("1");
  act(() => {
    view.store.dispatch(updateConfig({ apiKey: "new-key" }));
  });
  await screen.findByText("0");
});

it("uses an in-place topic reset for manual refresh", async () => {
  const bus = makeBus();
  const view = mount();
  await waitForTopic(bus);
  await view.user.click(screen.getByRole("button", { name: "Reconnect" }));
  await vi.waitFor(() =>
    expect(
      bus.controls.some(
        (control) =>
          control.reset?.some((key) => key.topic === "chat.activity"),
      ),
    ).toBe(true),
  );
  expect(bus.requests).toHaveLength(1);
});

it("expires unchanged cached attention at a local deadline, with no network poll", async () => {
  const now = 1_800_000_000_000;
  vi.spyOn(Date, "now").mockReturnValue(now);
  vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  const timer = vi.spyOn(globalThis, "setTimeout");
  const bus = makeBus();
  mount();
  await waitForTopic(bus);
  bus.activity([
    chat({
      updated_at_ms: now - ACTIVE_CHAT_ATTENTION_MAX_AGE_MS + 299,
      session_state: null,
      recovery_state: "needs_action",
    }),
  ]);
  await screen.findByText("1");
  const tick = timer.mock.calls.find(([, delay]) => delay === 300)?.[0];
  expect(tick).toBeTypeOf("function");
  vi.mocked(Date.now).mockReturnValue(now + 300);
  act(() => {
    if (typeof tick === "function") tick();
  });
  expect(screen.getByLabelText("Activity count")).toHaveTextContent("0");
  expect(bus.requests).toHaveLength(1);
});
