import { afterEach, describe, expect, it } from "vitest";
import { ChatContent } from "./ChatContent";
import {
  createDefaultChatState,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import type { ChatMessages, ToolCall } from "../../services/refact";
import { TRANSCRIPT_PRESENTATION_STORAGE_KEY } from "./transcriptPresentation";

function call(id: string, name: string, args: Record<string, unknown> = {}) {
  const toolCall: ToolCall = {
    id,
    index: 0,
    type: "function",
    function: { name, arguments: JSON.stringify(args) },
  };
  return toolCall;
}

const MESSAGES: ChatMessages = [
  { role: "user", content: "Look around", message_id: "u1" },
  {
    role: "assistant",
    content: "",
    message_id: "a1",
    tool_calls: [
      call("c-cat", "cat", { paths: "a.ts" }),
      call("c-glob", "glob", { pattern: "*.ts" }),
    ],
  },
  { role: "tool", tool_call_id: "c-cat", content: "a.ts" },
  { role: "tool", tool_call_id: "c-glob", content: "b.ts" },
  { role: "assistant", content: "Read both files.", message_id: "a2" },
  { role: "user", content: "Now ask me", message_id: "u2" },
  {
    role: "assistant",
    content: "",
    message_id: "a3",
    tool_calls: [
      call("c-ls", "tree", {}),
      call("c-ask", "ask_questions", {
        questions: [{ id: "q1", type: "yes_no", text: "Ship it?" }],
      }),
    ],
  },
  { role: "tool", tool_call_id: "c-ls", content: "src/" },
];

function renderChat() {
  const chat = createDefaultChatState();
  const runtime = chat.threads[chat.current_thread_id];
  runtime.thread.messages = MESSAGES;
  runtime.snapshot_received = true;
  return render(<ChatContent onStopStreaming={() => undefined} />, {
    preloadedState: { chat },
  });
}

async function choose(
  user: ReturnType<typeof renderChat>["user"],
  mode: "focus" | "standard" | "detailed",
) {
  await user.click(screen.getByTestId("chat-presentation-toggle"));
  await user.click(await screen.findByTestId(`chat-presentation-${mode}`));
  await waitFor(() =>
    expect(screen.getByTestId("chat-presentation-toggle")).toHaveAttribute(
      "data-presentation",
      mode,
    ),
  );
}

afterEach(() => {
  localStorage.clear();
});

describe("ChatContent presentation modes", () => {
  it("switches Focus, Standard and Detailed from the chat bar", async () => {
    const { user, container } = renderChat();
    const root = () =>
      container.querySelector<HTMLElement>('[data-element="ChatContent"]');
    expect(root()).toHaveAttribute("data-presentation", "standard");
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "false",
    );

    await choose(user, "detailed");
    expect(root()).toHaveAttribute("data-presentation", "detailed");
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "true",
    );

    await choose(user, "focus");
    expect(root()).toHaveAttribute("data-presentation", "focus");
    expect(screen.queryByTestId("tool-run-toggle")).toBeNull();
    expect(screen.getByTestId("tool-run-hidden")).toBeInTheDocument();
    // The conversation and the live question stay in Focus.
    expect(screen.getByText("Read both files.")).toBeInTheDocument();
    expect(screen.getByTestId("ask-questions-tool")).toBeInTheDocument();

    await choose(user, "standard");
    expect(root()).toHaveAttribute("data-presentation", "standard");
    expect(screen.getByTestId("tool-run-toggle")).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    expect(localStorage.getItem(TRANSCRIPT_PRESENTATION_STORAGE_KEY)).toBe(
      "standard",
    );
  });

  it("marks the selected display in the menu", async () => {
    const { user } = renderChat();
    await choose(user, "focus");
    await user.click(screen.getByTestId("chat-presentation-toggle"));
    const menu = await screen.findByRole("menu");
    expect(
      within(menu).getByRole("menuitemradio", { name: /Focus/ }),
    ).toHaveAttribute("aria-checked", "true");
    expect(
      within(menu).getByRole("menuitemradio", { name: /Standard/ }),
    ).toHaveAttribute("aria-checked", "false");
  });
});
