import React from "react";
import { Provider } from "react-redux";
import { renderHook, waitFor } from "@testing-library/react";
import { act } from "react-dom/test-utils";
import { describe, expect, it, onTestFinished } from "vitest";
import { setUpStore } from "../../../app/store";
import { topicKeyId } from "../../../services/refact/eventBus/protocol";
import type { OperatorStatus } from "../../../services/refact/buddyOperator";
import {
  isLegacyWorkControl,
  useBuddyLegacyControls,
} from "./useBuddyLegacyControls";
import type { BuddyControl } from "../types";
import {
  installBuddyBus,
  operatorFrame,
  startBuddyBus,
  stopBuddyBuses,
} from "../__tests__/buddyBusFixture";

const config = {
  config: {
    host: "web" as const,
    lspUrl: "http://127.0.0.1:18123",
    lspPort: 18123,
    themeProps: {},
  },
};
const project = { project_id: "project", canonical_root: "/scratch/project" };

function status(mode: OperatorStatus["mode"]): OperatorStatus {
  const enabled = mode === "enabled";
  return {
    schema_version: 1,
    mode,
    project: enabled ? project : null,
    worker: enabled
      ? { worker_id: "worker", engine_instance_id: "engine", epoch: 1 }
      : null,
    features: {
      storage: enabled,
      actions: enabled,
      supervision: enabled,
      improvement: enabled,
      editorial: enabled,
    },
  };
}

function renderGate(frame?: ReturnType<typeof operatorFrame>) {
  const store = setUpStore(config);
  const bus = installBuddyBus(frame ? [frame] : []);
  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <Provider store={store}>{children}</Provider>
  );
  const observeOperator = () => {
    const { eventBus } = store.getState();
    const projectId = eventBus.identity?.project_id;
    if (!projectId) return;
    return eventBus.byKey[
      topicKeyId({
        topic: "buddy.operator",
        scope: { kind: "project", project_id: projectId },
      })
    ];
  };
  const view = renderHook(() => useBuddyLegacyControls(), { wrapper });
  startBuddyBus(store);
  onTestFinished(() => {
    stopBuddyBuses();
    bus.close();
  });
  return { ...view, bus, observeOperator };
}

function control(action: string): BuddyControl {
  return { id: `${action}-control`, label: action, action, style: "secondary" };
}

const KNOWN_CONTROL_ACTIONS = [
  "accept_quest",
  "care_clean",
  "care_feed",
  "care_pet",
  "care_play",
  "care_sleep",
  "create_worktrees_pulse",
  "dismiss",
  "dismiss_runtime_event",
  "dismiss_speech",
  "dismiss_suggestion",
  "investigate_error",
  "open_buddy",
  "open_setup",
  "open_setup_agents_md",
  "open_setup_commands",
  "open_setup_mcp",
  "open_setup_mode",
  "open_setup_skills",
  "open_setup_subagents",
  "open_stats",
  "open_worktree_cleanup",
  "open_worktrees",
  "reroll_personality",
  "review_worktree_cleanup",
];
const GATED_CONTROL_ACTIONS = ["create_worktrees_pulse", "dismiss_suggestion"];

describe("useBuddyLegacyControls", () => {
  const modes: [OperatorStatus["mode"], boolean][] = [
    ["disabled", true],
    ["enabled", false],
    ["unavailable", false],
  ];
  it.each(modes)(
    "returns %s gate value for operator mode",
    async (mode, expected) => {
      const frame = operatorFrame(status(mode));
      const { result, observeOperator } = renderGate(frame);
      await waitFor(() =>
        expect(observeOperator()?.frame?.payload).toEqual(frame.payload),
      );
      expect(result.current).toBe(expected);
    },
  );

  it("keeps legacy controls hidden when operator authority cannot be read", async () => {
    const { result, bus, observeOperator } = renderGate({
      topic: "buddy.operator",
      type: "unavailable",
      payload: { code: "unavailable" },
    });
    await waitFor(() =>
      expect(observeOperator()?.error?.code).toBe("unavailable"),
    );
    expect(bus.requests).toHaveLength(1);
    expect(result.current).toBe(false);
  });

  it("keeps legacy controls hidden while operator authority is still loading", async () => {
    const { result, bus } = renderGate();
    await waitFor(() =>
      expect(
        bus.controls.some(
          (request) =>
            request.replace?.some(({ topic }) => topic === "buddy.operator"),
        ),
      ).toBe(true),
    );
    expect(result.current).toBe(false);
    act(() => bus.push(operatorFrame(status("disabled"))));
    await waitFor(() => expect(result.current).toBe(true));
  });
});

describe("isLegacyWorkControl", () => {
  it("gates exactly the migrated work-resolution control actions", () => {
    const gated = KNOWN_CONTROL_ACTIONS.filter((action) =>
      isLegacyWorkControl(control(action)),
    );
    expect([...gated].sort()).toEqual(GATED_CONTROL_ACTIONS);
    for (const action of GATED_CONTROL_ACTIONS) {
      expect(isLegacyWorkControl(control(action))).toBe(true);
    }
    expect(isLegacyWorkControl(control("resolve_future_work"))).toBe(false);
  });
});
