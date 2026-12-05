import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { cleanup, renderHook, waitFor } from "@testing-library/react";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { afterEach, describe, expect, it } from "vitest";
import { catalogEventBus } from "../__fixtures__/catalogEventBus";
import { setUpStore, type AppStore } from "../app/store";
import { startEventBus, stopEventBus } from "../services/refact/eventBus/store";
import { useSkillsStatus } from "./useSkillsStatus";

const act = rtlAct as typeof DomAct;

const stores: AppStore[] = [];
function createWrapper() {
  const store = setUpStore({
    config: {
      host: "web",
      lspUrl: "https://catalog.example/refact/v1/ping?obsolete=1",
      lspPort: 0,
      themeProps: {},
    },
  });
  stores.push(store);
  const wrapper = ({ children }: PropsWithChildren) => (
    <Provider store={store}>{children}</Provider>
  );
  return {
    store,
    wrapper,
    start: () =>
      act(() => {
        store.dispatch(startEventBus());
      }),
  };
}

afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
  cleanup();
});

describe("useSkillsStatus", () => {
  it("distinguishes pending from a known empty skill set and updates from chat-scoped frames", async () => {
    const bus = catalogEventBus({
      "chat.skills": {
        skills_available: 0,
        skills_included: [],
        skills_enabled: true,
        active_skill: null,
      },
    });
    const { wrapper, start } = createWrapper();
    const { result, rerender } = renderHook(
      (id: string) => useSkillsStatus(id),
      { wrapper, initialProps: "chat-first" },
    );
    expect(result.current.status).toBe("pending");
    start();
    await waitFor(() =>
      expect(result.current).toMatchObject({
        status: "ready",
        skillsAvailable: 0,
        skillsEnabled: true,
        activeSkills: [],
      }),
    );
    expect(bus.controls[0].replace?.[0].scope).toMatchObject({
      chat_id: "chat-first",
    });
    await act(async () => {
      await Promise.resolve();
      bus.update("chat.skills", {
        skills_available: 2,
        skills_included: ["review"],
        skills_enabled: true,
        active_skill: "review",
      });
    });
    await waitFor(() =>
      expect(result.current).toMatchObject({
        activeSkill: "review",
        activeSkills: [{ id: "review", revision: "", origin: "" }],
        skillsIncluded: ["review"],
      }),
    );
    rerender("chat-second");
    expect(result.current.status).toBe("pending");
    expect(result.current.activeSkill).toBeNull();
    expect(result.current.activeSkills).toEqual([]);
    await waitFor(() =>
      expect(result.current).toMatchObject({
        status: "ready",
        skillsAvailable: 0,
      }),
    );
    expect(bus.opens).toHaveLength(1);
    expect(bus.controls).toHaveLength(2);
    expect(bus.controls[1].replace?.[0].scope).toMatchObject({
      chat_id: "chat-second",
    });
    await act(async () => {
      await Promise.resolve();
      bus.update("chat.skills", { code: "unavailable" }, "unavailable");
    });
    await waitFor(() => expect(result.current.status).toBe("unavailable"));
  });
});
