import { waitFor } from "@testing-library/react";
import { updateConfig } from "../../features/Config/configSlice";
import { setCurrentProjectInfo } from "../../features/Chat/currentProject";
import { setUpStore } from "../../app/store";
import { useBuddyNativeDecisions } from "../../features/Buddy/bus/native";
import {
  act,
  installNativeBuddyBus,
  nativeBuddySnapshot,
  renderNativeBuddyHook,
} from "../../features/Buddy/__tests__/nativeBuddyBusFixture";
import { afterEach, describe, expect, test, vi } from "vitest";

import { buddyApi } from "./buddy";
import {
  buddyDecisionsApi,
  parseNativeDecisionSnapshot,
} from "./buddyDecisions";
import { buddyOperatorIdentity } from "./buddyOperator";

type FetchLike = (
  input: RequestInfo | URL,
  init?: RequestInit,
) => Promise<Response>;

function response(data: unknown, status = 200): Response {
  return new Response(JSON.stringify(data), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

const question = {
  tool_call_id: "ask-1",
  asked_at_ms: 1,
  status: "pending",
  questions: [{ id: "continue", type: "yes_no", text: "Continue?" }],
};
const row = { project_root: "/repo", chat_id: "chat-a", question };
const snapshot = {
  schema_version: 1,
  project_root: "/repo",
  coverage: "loaded_native_sessions",
  truncated: false,
  questions: [row],
};

afterEach(() => vi.unstubAllGlobals());

describe("Buddy native decisions API", () => {
  const answerRequest = {
    chat_id: "chat-a",
    tool_call_id: "ask-1",
    project_root: "/repo",
    asked_at_ms: 1,
    client_request_id: "request-1",
    answers: [{ id: "continue", answer: true }],
  };

  test("does not send an answer for a stale endpoint", async () => {
    const fetch = vi.fn<FetchLike>();
    vi.stubGlobal("fetch", fetch);
    const store = setUpStore();
    const staleAnswer = await store.dispatch(
      buddyDecisionsApi.endpoints.answerBuddyNativeQuestion.initiate({
        ...answerRequest,
        endpoint_identity: "old-project",
      }),
    );
    expect(staleAnswer.error).toMatchObject({ status: "CUSTOM_ERROR" });
    expect(fetch).not.toHaveBeenCalled();
    store.dispatch(buddyApi.util.resetApiState());
  });

  test("rejects an in-flight answer when the project changes mid-request", async () => {
    const fetch = vi.fn<FetchLike>();
    vi.stubGlobal("fetch", fetch);
    const store = setUpStore({
      config: {
        host: "web",
        lspPort: 8123,
        lspUrl: "http://127.0.0.1:8123",
        themeProps: {},
      },
    });
    store.dispatch(
      setCurrentProjectInfo({ name: "project-a", workspaceRoots: ["/repo"] }),
    );
    const identity = buddyOperatorIdentity(store.getState());
    fetch.mockImplementationOnce(() => {
      store.dispatch(
        setCurrentProjectInfo({
          name: "project-b",
          workspaceRoots: ["/other"],
        }),
      );
      return Promise.resolve(response({ status: "queued" }));
    });
    const answer = await store.dispatch(
      buddyDecisionsApi.endpoints.answerBuddyNativeQuestion.initiate({
        ...answerRequest,
        endpoint_identity: identity,
      }),
    );
    expect(answer.error).toMatchObject({ status: "CUSTOM_ERROR" });
    expect(answer.data).toBeUndefined();
    expect(fetch).toHaveBeenCalledTimes(1);
    store.dispatch(buddyApi.util.resetApiState());
  });

  test("rejects invalid recent decision rows without treating the topic as empty", async () => {
    const valid = {
      project_root: row.project_root,
      chat_id: row.chat_id,
      tool_call_id: question.tool_call_id,
      asked_at_ms: question.asked_at_ms,
      durable: true,
      status: "answered",
    };
    const bus = installNativeBuddyBus([
      nativeBuddySnapshot("buddy.decisions", snapshot),
    ]);
    const { result } = renderNativeBuddyHook(useBuddyNativeDecisions);
    await waitFor(() =>
      expect(result.current.currentData?.body.questions).toHaveLength(1),
    );
    let revision = 1;
    for (const changed of [
      { project_root: "/other" },
      { chat_id: "" },
      { tool_call_id: "" },
      { asked_at_ms: -1 },
      { durable: false },
      { status: null },
    ]) {
      await bus.push(
        nativeBuddySnapshot(
          "buddy.decisions",
          {
            ...snapshot,
            recent: [{ ...valid, ...changed }],
          },
          ++revision,
        ),
      );
      expect(result.current.error).toMatchObject({
        message: "Invalid native question resolution",
      });
      expect(result.current.currentData).toBeUndefined();
    }
    const undurable = {
      ...valid,
      chat_id: "chat-b",
      durable: false,
      status: null,
    };
    await bus.push(
      nativeBuddySnapshot(
        "buddy.decisions",
        {
          ...snapshot,
          recent: [valid, undurable],
        },
        ++revision,
      ),
    );
    expect(result.current.error).toBeUndefined();
    expect(result.current.currentData?.body.recent).toEqual([valid, undurable]);
  });

  test("does not carry a decision projection or cursor across endpoints", async () => {
    const bus = installNativeBuddyBus([
      nativeBuddySnapshot("buddy.decisions", snapshot),
    ]);
    const { result, store } = renderNativeBuddyHook(useBuddyNativeDecisions);
    await waitFor(() =>
      expect(result.current.currentData?.body.questions).toHaveLength(1),
    );
    bus.setSnapshot(
      nativeBuddySnapshot("buddy.decisions", {
        ...snapshot,
        project_root: "/other",
        questions: [{ ...row, project_root: "/other", chat_id: "chat-b" }],
      }),
    );
    act(() => {
      store.dispatch(updateConfig({ lspUrl: "http://127.0.0.1:8124" }));
    });
    expect(result.current.currentData).toBeUndefined();
    await waitFor(() =>
      expect(result.current.currentData?.body).toMatchObject({
        project_root: "/other",
        questions: [expect.objectContaining({ chat_id: "chat-b" })],
      }),
    );
    expect(bus.controls.at(-1)?.replace?.[0]).toMatchObject({
      topic: "buddy.decisions",
    });
    expect(bus.controls.at(-1)?.replace?.[0].cursor).toBeUndefined();
    expect(bus.buddyRequests).toEqual([]);
  });

  test("rejects snapshots with mismatched project roots or duplicate question identities", () => {
    expect(() =>
      parseNativeDecisionSnapshot({
        ...snapshot,
        questions: [{ ...row, project_root: "/elsewhere" }],
      }),
    ).toThrow();
    expect(() =>
      parseNativeDecisionSnapshot({ ...snapshot, questions: [row, row] }),
    ).toThrow();
    expect(
      parseNativeDecisionSnapshot({
        ...snapshot,
        questions: [
          row,
          { ...row, question: { ...question, tool_call_id: "ask-2" } },
        ],
      }).questions,
    ).toHaveLength(2);
  });

  test("preserves topic unavailability instead of reporting native questions as empty", async () => {
    const bus = installNativeBuddyBus([
      nativeBuddySnapshot("buddy.decisions", snapshot),
    ]);
    const { result } = renderNativeBuddyHook(useBuddyNativeDecisions);
    await waitFor(() =>
      expect(result.current.currentData?.body.questions).toHaveLength(1),
    );
    await bus.push({
      topic: "buddy.decisions",
      type: "unavailable",
      payload: { code: "unavailable" },
    });
    expect(result.current.error).toMatchObject({ code: "unavailable" });
    expect(result.current.currentData).toBeUndefined();
    expect(bus.buddyRequests).toEqual([]);
  });
});
