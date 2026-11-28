import { act } from "react-dom/test-utils";
import { describe, expect, it } from "vitest";
import { applyChatEvent } from "../../features/Chat/Thread";
import { useFirstSendAutoFlip } from "../../hooks/useFirstSendAutoFlip";
import {
  createDefaultChatState,
  render,
  screen,
  within,
} from "../../utils/test-utils";
import { useContextPressure } from "./useUsageCounter";
import { UsageCounter } from "./UsageCounter";

function setup() {
  const chat = createDefaultChatState();
  const id = chat.current_thread_id;
  const runtime = chat.threads[id];
  runtime.thread.currentMaximumContextTokens = 1000;
  runtime.thread.auto_enrichment_enabled = true;
  runtime.thread.messages = [
    {
      role: "assistant",
      message_id: "answer",
      content: "First",
      usage: { prompt_tokens: 700, completion_tokens: 20, total_tokens: 720 },
    },
  ];
  runtime.streaming = true;
  return { chat, id };
}

describe("usage and first-send subscriptions", () => {
  it("skips prose and sub-threshold updates, but reacts to cache tokens, tool flags, and the first user message", () => {
    const { chat, id } = setup();
    let renders = 0;
    function Probe() {
      renders++;
      const { isWarning, isContextFull } = useContextPressure();
      useFirstSendAutoFlip();
      return (
        <output aria-label="Pressure">
          {isContextFull ? "full" : isWarning ? "warning" : "normal"}
        </output>
      );
    }
    const { store } = render(<Probe />, { preloadedState: { chat } });
    let seq = 1;
    const dispatchDelta = (
      ops: Extract<
        Parameters<typeof applyChatEvent>[0],
        { type: "stream_delta" }
      >["ops"],
    ) =>
      act(() => {
        store.dispatch(
          applyChatEvent({
            type: "stream_delta",
            chat_id: id,
            seq: String(seq++),
            message_id: "answer",
            ops,
          }),
        );
      });
    const initial = renders;
    dispatchDelta([{ op: "append_content", text: " more" }]);
    expect(store.getState().chat.threads[id]?.thread.messages[0]?.content).toBe(
      "First more",
    );
    expect(renders).toBe(initial);
    const usage = (cache: number) => ({
      op: "set_usage" as const,
      usage: {
        prompt_tokens: 700,
        completion_tokens: 50,
        total_tokens: 750,
        cache_read_input_tokens: cache,
      },
    });
    dispatchDelta([usage(40)]);
    expect(renders).toBe(initial);
    dispatchDelta([usage(160)]);
    expect(screen.getByLabelText("Pressure")).toHaveTextContent("warning");
    dispatchDelta([usage(280)]);
    expect(screen.getByLabelText("Pressure")).toHaveTextContent("full");
    dispatchDelta([
      {
        op: "set_tool_calls",
        tool_calls: [
          {
            id: "srvtoolu_web",
            type: "function",
            function: { name: "web_search", arguments: "{}" },
          },
        ],
      },
    ]);
    expect(screen.getByLabelText("Pressure")).toHaveTextContent("normal");
    dispatchDelta([{ op: "set_tool_calls", tool_calls: [] }]);
    expect(screen.getByLabelText("Pressure")).toHaveTextContent("full");
    act(() => {
      store.dispatch(
        applyChatEvent({
          type: "message_added",
          chat_id: id,
          seq: String(seq++),
          index: 1,
          message: { role: "user", message_id: "u", content: "Question" },
        }),
      );
    });
    expect(
      store.getState().chat.threads[id]?.thread.auto_enrichment_enabled,
    ).toBe(false);
  });

  it("shows the latest usage when opened and keeps billing and breakdown live", async () => {
    const { chat, id } = setup();
    const { store, user } = render(<UsageCounter />, {
      preloadedState: { chat },
    });
    const usage = (seq: string, tokens: number, totalUsd: number) =>
      act(() => {
        store.dispatch(
          applyChatEvent({
            type: "stream_delta",
            chat_id: id,
            seq,
            message_id: "answer",
            ops: [
              {
                op: "set_usage",
                usage: {
                  prompt_tokens: tokens,
                  completion_tokens: 20,
                  total_tokens: tokens + 20,
                  metering_usd: {
                    prompt_usd: totalUsd,
                    generated_usd: 0,
                    total_usd: totalUsd,
                  },
                },
              },
            ],
          }),
        );
      });
    usage("1", 800, 0.12);
    expect(
      screen.getByRole("button", { name: "Context usage details" }),
    ).toHaveTextContent("800");
    expect(screen.queryByText("Cost")).not.toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "Context usage details" }),
    );
    expect(await screen.findByText("Cost")).toBeInTheDocument();
    expect(screen.getAllByText(/\$0\.12/).length).toBeGreaterThan(0);
    usage("2", 900, 0.23);
    expect(screen.getAllByText(/\$0\.23/).length).toBeGreaterThan(0);
    await user.click(screen.getByRole("tab", { name: "Breakdown" }));
    const panel = screen.getByRole("tabpanel", { name: "Breakdown" });
    expect(within(panel).getByText("Assistant messages")).toBeInTheDocument();
    usage("3", 950, 0.31);
    expect(
      screen.getByRole("button", { name: "Context usage details" }),
    ).toHaveTextContent("950");
    await user.click(screen.getByRole("tab", { name: "Summary" }));
    expect(screen.getAllByText(/\$0\.31/).length).toBeGreaterThan(0);
  });
});
