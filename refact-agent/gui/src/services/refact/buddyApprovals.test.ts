import { waitFor } from "@testing-library/react";
import { updateConfig } from "../../features/Config/configSlice";
import { useBuddyNativeApprovals } from "../../features/Buddy/bus/native";
import {
  act,
  installNativeBuddyBus,
  nativeBuddySnapshot,
  renderNativeBuddyHook,
} from "../../features/Buddy/__tests__/nativeBuddyBusFixture";
import { setUpStore } from "../../app/store";
import { afterEach, describe, expect, it, vi } from "vitest";
import { buddyApi } from "./buddy";
import { buddyApprovalsApi, parseNativeApprovals } from "./buddyApprovals";

const session = {
  chat_id: "chat",
  source_version: "a".repeat(64),
  tools: [],
  browser_request_id: null,
  warnings: [],
};
const snapshot = {
  schema_version: 1,
  project_root: "/repo",
  engine_identity: "engine",
  coverage: "loaded_native_sessions",
  truncated: false,
  warnings: [],
  sessions: [session],
};
afterEach(() => vi.unstubAllGlobals());

describe("native approval transport", () => {
  it("rejects unsupported schemas, source versions, coverage, duplicate IDs and unknown permission types", () => {
    expect(parseNativeApprovals(snapshot).sessions).toHaveLength(1);
    for (const change of [
      { schema_version: 2 },
      { coverage: "all_sessions" },
      { project_root: "" },
      { sessions: [session, session] },
      { sessions: [{ ...session, source_version: "stale" }] },
      {
        sessions: [
          {
            ...session,
            tools: [
              {
                type: "ide_callback",
                tool_call_id: "tool",
                tool_name: "ide",
                command: "",
                rule: "",
              },
            ],
          },
        ],
      },
      {
        sessions: Array.from({ length: 201 }, (_, i) => ({
          ...session,
          chat_id: String(i),
        })),
      },
    ])
      expect(() => parseNativeApprovals({ ...snapshot, ...change })).toThrow();
  });

  it("does not send an approval response for a stale endpoint", async () => {
    const fetch = vi.fn();
    vi.stubGlobal("fetch", fetch);
    const store = setUpStore();
    const mutation = await store.dispatch(
      buddyApprovalsApi.endpoints.respondBuddyNativeApproval.initiate({
        endpoint_identity: "stale",
        chat_id: "chat",
        project_root: "/repo",
        engine_identity: "engine",
        source_version: "a".repeat(64),
        client_request_id: "request",
        response: { kind: "tool", tool_call_id: "tool", accepted: false },
      }),
    );
    expect(mutation.error).toMatchObject({ status: "CUSTOM_ERROR" });
    expect(fetch).not.toHaveBeenCalled();
    store.dispatch(buddyApi.util.resetApiState());
  });

  it("clears the old approval projection when the endpoint changes", async () => {
    const bus = installNativeBuddyBus([
      nativeBuddySnapshot("buddy.approvals", snapshot),
    ]);
    const { result, store } = renderNativeBuddyHook(useBuddyNativeApprovals);
    await waitFor(() =>
      expect(result.current.currentData?.body.project_root).toBe("/repo"),
    );
    bus.setSnapshot(
      nativeBuddySnapshot("buddy.approvals", {
        ...snapshot,
        project_root: "/other",
        engine_identity: "new-engine",
        sessions: [],
      }),
    );
    act(() => {
      store.dispatch(updateConfig({ lspUrl: "http://127.0.0.1:8124" }));
    });
    expect(result.current.currentData).toBeUndefined();
    await waitFor(() =>
      expect(result.current.currentData?.body).toMatchObject({
        project_root: "/other",
        engine_identity: "new-engine",
        sessions: [],
      }),
    );
    expect(bus.requests.map(({ url }) => new URL(url).port)).toEqual([
      "8001",
      "8124",
    ]);
    expect(bus.controls.at(-1)?.replace?.[0].cursor).toBeUndefined();
    expect(bus.buddyRequests).toEqual([]);
  });
});
