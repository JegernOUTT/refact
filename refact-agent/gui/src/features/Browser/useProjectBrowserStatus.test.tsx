import { renderHook } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { act } from "react-dom/test-utils";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { describe, expect, it } from "vitest";
import {
  browserEventBus,
  browserStatusKey,
  browserTestProjectId,
} from "../../__fixtures__/browserEventBus";
import { setUpStore } from "../../app/store";
import { server } from "../../utils/mockServer";
import { waitFor } from "../../utils/test-utils";
import {
  applyShellEvents,
  shellChannelClosed,
  shellChannelConnecting,
  shellChannelOpened,
} from "./shell/browserShellSlice";
import { shellHistory } from "./shell/testUtils";
import { useProjectBrowserStatus } from "./useProjectBrowserStatus";

const status = (runtimeId: string) => ({
  project_id: browserTestProjectId,
  running: true,
  connected: true,
  runtime_id: runtimeId,
  active_tab: null,
  tabs: [],
});

function renderStatus(consumers = 1) {
  const store = setUpStore();
  const bus = browserEventBus(status("runtime-a"));
  let statusRequests = 0;
  server.use(
    http.post("*/v1/browser/project/status", () => {
      statusRequests += 1;
      return HttpResponse.json(status("polled"));
    }),
  );
  const wrapper = ({ children }: PropsWithChildren) => (
    <Provider store={store}>{children}</Provider>
  );
  const hook = renderHook(
    () =>
      Array.from({ length: consumers }, () => useProjectBrowserStatus()).at(-1),
    { wrapper },
  );
  bus.start(store);
  return { store, bus, hook, statusRequests: () => statusRequests };
}

describe("project browser status from the event bus", () => {
  it("shows each pushed status whatever state the shell event channel is in, and never polls", async () => {
    const { store, bus, hook, statusRequests } = renderStatus();
    expect(hook.result.current?.loading).toBe(true);
    await waitFor(() =>
      expect(hook.result.current?.status?.runtime_id).toBe("runtime-a"),
    );
    expect(hook.result.current?.loading).toBe(false);
    act(() => {
      store.dispatch(shellChannelConnecting());
      store.dispatch(shellChannelOpened());
      store.dispatch(applyShellEvents([shellHistory().snapshot()]));
    });
    act(() => bus.status(status("runtime-b")));
    await waitFor(() =>
      expect(hook.result.current?.status?.runtime_id).toBe("runtime-b"),
    );
    act(() => {
      store.dispatch(
        shellChannelClosed({ error: "The browser event stream ended" }),
      );
    });
    act(() => bus.status(status("runtime-c")));
    await waitFor(() =>
      expect(hook.result.current?.status?.runtime_id).toBe("runtime-c"),
    );
    act(() => {
      store.dispatch(shellChannelConnecting());
      store.dispatch(shellChannelOpened({ snapshotRequired: true }));
    });
    act(() => bus.status(status("runtime-d")));
    await waitFor(() =>
      expect(hook.result.current?.status?.runtime_id).toBe("runtime-d"),
    );
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(statusRequests()).toBe(0);
  });

  it("shares one bus subscription between consumers and ends it when the last one unmounts", async () => {
    const { bus, hook } = renderStatus(2);
    await waitFor(() =>
      expect(hook.result.current?.status?.runtime_id).toBe("runtime-a"),
    );
    expect(bus.has(browserStatusKey)).toBe(true);
    const interests = bus.controls
      .at(-1)
      ?.replace?.filter(({ topic }) => topic === "browser.status");
    expect(interests).toHaveLength(1);
    hook.unmount();
    await waitFor(() => expect(bus.has(browserStatusKey)).toBe(false));
  });
});
