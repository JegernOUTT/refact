import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import {
  isTerminalToolJob,
  parseToolJobReceipt,
  parseToolJobSnapshot,
} from "../../../services/refact/toolJobs";

const mocks = vi.hoisted(() => ({
  status: "running",
  endpoint: "one",
  cancel: vi.fn(),
  refresh: vi.fn(),
  interest: vi.fn(),
  mismatched: false,
  refreshing: false,
  failed: false,
}));
vi.mock("../../../hooks/useAppSelector", () => ({
  useAppSelector: (selector: (state: unknown) => unknown) =>
    selector({ config: { lspUrl: `http://${mocks.endpoint}`, apiKey: "key" } }),
}));
vi.mock("../../../services/refact/toolJobs", async (importOriginal) => ({
  ...(await importOriginal<
    typeof import("../../../services/refact/toolJobs")
  >()),
  useCancelToolJobMutation: () => [mocks.cancel, { isLoading: false }],
}));
vi.mock("../../../services/refact/eventBus/store", async (original) => ({
  ...(await original<
    typeof import("../../../services/refact/eventBus/store")
  >()),
  useBusProjection: (interest: unknown) => {
    mocks.interest(interest);
    return {
      data: interest
        ? {
            ...identity,
            chat_id: mocks.mismatched ? "other-chat" : identity.chat_id,
            status: mocks.status,
            revision: 2,
          }
        : undefined,
      isError: mocks.failed,
      isFetching: mocks.refreshing,
      refetch: mocks.refresh,
    };
  },
}));
const identity = {
  job_id: "job",
  chat_id: "chat",
  tool_call_id: "call",
  tool_name: "code_health",
  model: "model",
  turn_id: "turn",
};
const receipt = {
  ...identity,
  status: "accepted" as const,
  result_url: "/result",
  cancel_url: "/cancel",
};
const toolCall = {
  index: 0,
  id: "call",
  type: "function" as const,
  function: { name: "code_health", arguments: "{}" },
};

describe("job transport", () => {
  it("uses POST only and withholds an in-flight cancellation response after the endpoint changes", async () => {
    vi.resetModules();
    vi.doUnmock("../../../services/refact/toolJobs");
    const { configureStore, createSlice } = await import("@reduxjs/toolkit");
    const { toolJobsApi } = await import("../../../services/refact/toolJobs");
    const config = createSlice({
      name: "config",
      initialState: { host: "ide" as const, lspPort: 8123, apiKey: "key" },
      reducers: {
        change: (state) => {
          state.lspPort = 8124;
        },
      },
    });
    const store = configureStore({
      reducer: {
        config: config.reducer,
        [toolJobsApi.reducerPath]: toolJobsApi.reducer,
      },
      middleware: (getDefault) => getDefault().concat(toolJobsApi.middleware),
    });
    let resolve!: (response: Response) => void;
    const fetchMock = vi.fn(
      (_request: Request) =>
        new Promise<Response>((done) => {
          resolve = done;
        }),
    );
    vi.stubGlobal("fetch", fetchMock);
    const query = {
      chatId: "chat",
      jobId: "job",
      endpoint: "http://127.0.0.1:8123",
    };
    const pending = store.dispatch(
      toolJobsApi.endpoints.cancelToolJob.initiate(query),
    );
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
    const request = fetchMock.mock.calls[0][0];
    expect(request.method).toBe("POST");
    expect(request.url).toContain("/v1/chats/chat/tool-jobs/job/cancel");
    expect(Object.keys(toolJobsApi.endpoints)).not.toContain("getToolJob");
    store.dispatch(config.actions.change());
    resolve(
      new Response(
        JSON.stringify({ job_id: "job", status: "cancel_requested" }),
        { headers: { "content-type": "application/json" } },
      ),
    );
    expect((await pending).data).toBeUndefined();
    pending.reset();
    vi.unstubAllGlobals();
    store.dispatch(toolJobsApi.util.resetApiState());
    vi.doMock("../../../services/refact/toolJobs", async (importOriginal) => ({
      ...(await importOriginal<
        typeof import("../../../services/refact/toolJobs")
      >()),
      useCancelToolJobMutation: () => [mocks.cancel, { isLoading: false }],
    }));
  });
});

describe("background tool job wire validation", () => {
  it("accepts receipts without URLs and validates flat status snapshots without retaining output", () => {
    expect(parseToolJobReceipt(receipt)).toEqual(receipt);
    const status = { ...identity, status: "running", revision: 2 };
    expect(parseToolJobReceipt(status)).toEqual(status);
    expect(
      parseToolJobSnapshot(
        { ...status, result: { secret: "not retained" } },
        receipt,
      ),
    ).toEqual(status);
  });
  it("rejects malformed, stale, or mismatched status projections", () => {
    const snapshot = { ...identity, status: "running", revision: 2 };
    expect(parseToolJobReceipt({ ...receipt, job_id: "" })).toBeNull();
    for (const patch of [
      { revision: -1 },
      { status: "fake" },
      { chat_id: "other" },
      { job_id: "other" },
      { tool_call_id: "other" },
      { tool_name: "other" },
      { turn_id: "other" },
      { model: "other" },
    ]) {
      expect(
        parseToolJobSnapshot({ ...snapshot, ...patch }, receipt),
      ).toBeNull();
    }
    expect(
      parseToolJobSnapshot(snapshot, { ...receipt, revision: 3 }),
    ).toBeNull();
  });
  it("treats failures, cancelled, and unknown as terminal without guessing success", () => {
    for (const state of [
      "failed",
      "cancelled",
      "unknown",
      "succeeded",
    ] as const)
      expect(isTerminalToolJob(state)).toBe(true);
    for (const state of ["accepted", "running", "cancel_requested"] as const)
      expect(isTerminalToolJob(state)).toBe(false);
  });
  it("updates status without stealing focus or losing a draft", async () => {
    vi.resetModules();
    const { ToolJobCard } = await import("./ToolJobCard");
    mocks.status = "running";
    mocks.endpoint = "one";
    mocks.failed = false;
    const { rerender } = render(
      <>
        <input aria-label="draft" defaultValue="my draft" />
        <ToolJobCard receipt={receipt} toolCall={toolCall} />
      </>,
    );
    const draft = screen.getByLabelText("draft");
    draft.focus();
    const pill = screen.getByTestId("transcript-status-pill");
    expect(mocks.interest).toHaveBeenLastCalledWith({
      topic: "jobs.status",
      chat_id: "chat",
      resource_id: "job",
    });
    expect(pill).toHaveTextContent("Running in background");
    expect(pill).toHaveAttribute("data-tone", "running");
    mocks.status = "succeeded";
    rerender(
      <>
        <input aria-label="draft" defaultValue="my draft" />
        <ToolJobCard receipt={receipt} toolCall={toolCall} />
      </>,
    );
    expect(draft).toHaveFocus();
    expect(draft).toHaveValue("my draft");
    expect(screen.getByText("Completed")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /cancel/i }),
    ).not.toBeInTheDocument();
  });
  it("requests cancellation once and displays the confirmed request", async () => {
    vi.resetModules();
    const { ToolJobCard } = await import("./ToolJobCard");
    mocks.status = "running";
    mocks.endpoint = "one";
    mocks.failed = false;
    mocks.cancel.mockReset();
    mocks.refresh.mockReset();
    mocks.cancel.mockReturnValue({
      unwrap: () =>
        Promise.resolve({ job_id: "job", status: "cancel_requested" }),
    });
    render(<ToolJobCard receipt={receipt} toolCall={toolCall} />);
    const toggle = screen.getByTestId("transcript-toggle");
    const cancel = screen.getByRole("button", {
      name: "Cancel code_health background job",
    });
    expect(toggle).not.toContainElement(cancel);
    fireEvent.click(cancel);
    expect(
      await screen.findByText("Cancellation requested"),
    ).toBeInTheDocument();
    expect(cancel).toBeDisabled();
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(mocks.cancel).toHaveBeenCalledTimes(1);
    expect(mocks.refresh).not.toHaveBeenCalled();
  });
  it("renders terminal completion without subscribing or triggering cancellation", async () => {
    vi.resetModules();
    const { ToolJobCompletionCard } = await import("./ToolJobCard");
    mocks.cancel.mockClear();
    mocks.interest.mockClear();
    render(
      <ToolJobCompletionCard receipt={{ ...receipt, status: "unknown" }} />,
    );
    expect(screen.getByText("Outcome unknown")).toBeInTheDocument();
    expect(mocks.cancel).not.toHaveBeenCalled();
    expect(mocks.interest).not.toHaveBeenCalled();
  });
  it("does not allow cancellation after an endpoint change", async () => {
    vi.resetModules();
    const { ToolJobCard } = await import("./ToolJobCard");
    mocks.status = "running";
    mocks.endpoint = "one";
    mocks.failed = false;
    const { rerender } = render(
      <ToolJobCard receipt={receipt} toolCall={toolCall} />,
    );
    const button = screen.getByRole("button", { name: /cancel/i });
    expect(button).toBeEnabled();
    mocks.endpoint = "two";
    rerender(<ToolJobCard receipt={receipt} toolCall={toolCall} />);
    expect(button).toBeDisabled();
    expect(mocks.interest).toHaveBeenLastCalledWith(undefined);
    fireEvent.click(button);
    expect(mocks.cancel).not.toHaveBeenCalled();
    expect(screen.getByText("Status unavailable")).toBeInTheDocument();
  });
  it("fails closed on a mismatched projection", async () => {
    const { ToolJobCard } = await import("./ToolJobCard");
    mocks.endpoint = "one";
    mocks.mismatched = true;
    try {
      render(<ToolJobCard receipt={receipt} toolCall={toolCall} />);
      expect(screen.getByText("Status unavailable")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: /cancel/i })).toBeDisabled();
    } finally {
      mocks.mismatched = false;
    }
  });
  it("cannot cancel from a retained projection while recovering a stream gap", async () => {
    const { ToolJobCard } = await import("./ToolJobCard");
    mocks.status = "running";
    mocks.cancel.mockClear();
    const view = render(<ToolJobCard receipt={receipt} toolCall={toolCall} />);
    const button = screen.getByRole("button", { name: /cancel/i });
    expect(button).toBeEnabled();
    mocks.refreshing = true;
    try {
      view.rerender(<ToolJobCard receipt={receipt} toolCall={toolCall} />);
      expect(button).toBeDisabled();
      fireEvent.click(button);
      expect(mocks.cancel).not.toHaveBeenCalled();
    } finally {
      mocks.refreshing = false;
    }
  });
});
