import { beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";
const mermaidMock = vi.hoisted(() => ({
  render: vi.fn(() =>
    Promise.resolve({
      svg: '<svg viewBox="0 0 10 10" width="10" height="10"></svg>',
    }),
  ),
  initialize: vi.fn(),
  registerLayoutLoaders: vi.fn(),
  detectType: vi.fn(() => "flowchart-v2"),
}));
const elkLayoutsMock = vi.hoisted(() => ({ layouts: [] }));

vi.mock("mermaid", () => ({
  default: mermaidMock,
}));

vi.mock("@mermaid-js/layout-elk", () => ({
  default: elkLayoutsMock,
}));

vi.mock("../../features/Buddy/reportBuddyFrontendError", async () => {
  const actual = await vi.importActual<
    typeof import("../../features/Buddy/reportBuddyFrontendError")
  >("../../features/Buddy/reportBuddyFrontendError");
  return {
    ...actual,
    reportBuddyFrontendError: vi.fn(),
  };
});

import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import * as collaborationModule from "../../features/Collaboration/Collaboration";
import type { MessageCollaboration } from "../../features/Collaboration/Collaboration";
import { AssistantInput } from "./AssistantInput";
import { clearBlockSizes } from "../Markdown/blockSizes";
import { clearMermaidRenders } from "../Markdown/mermaidRender";
import type {
  DiffChunk,
  ThinkingBlock,
  ToolCall,
} from "../../services/refact/types";

/** Collaboration actions for the rendered message, restored after the test. */
function withCollaboration(): MessageCollaboration {
  const value: MessageCollaboration = {
    ready: true,
    locked: false,
    openThread: vi.fn(),
    ask: vi.fn(),
    react: vi.fn(() => Promise.resolve()),
    mine: new Set<string>(),
  };
  const spy = vi
    .spyOn(collaborationModule, "useMessageCollaboration")
    .mockReturnValue(value);
  onTestFinished(() => spy.mockRestore());
  return value;
}

const LANE = ["Reply in thread", "Add reaction", "Message actions"];

function laneOf(footer: HTMLElement) {
  return within(footer)
    .getAllByRole("button")
    .map((button) => button.getAttribute("aria-label"));
}

function follows(first: Node, second: Node) {
  return Boolean(
    first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING,
  );
}

function expandReasoning() {
  fireEvent.click(screen.getByRole("button", { name: /Thought/i }));
  return within(screen.getByTestId("transcript-panel"));
}

type MermaidInitializeConfig = {
  themeVariables?: Record<string, string>;
  flowchart?: {
    curve?: string;
    defaultRenderer?: string;
    htmlLabels?: boolean;
    nodeSpacing?: number;
    rankSpacing?: number;
    wrappingWidth?: number;
  };
};

describe("AssistantInput", () => {
  beforeEach(() => {
    clearMermaidRenders();
    clearBlockSizes();
    mermaidMock.render.mockClear();
    mermaidMock.initialize.mockClear();
    mermaidMock.registerLayoutLoaders.mockClear();
    mermaidMock.detectType.mockReset();
    mermaidMock.detectType.mockReturnValue("flowchart-v2");
  });

  test("copies the latest committed text without replacing the footer", async () => {
    const view = render(
      <AssistantInput message="Initial response" isStreaming />,
    );
    const writeText = vi
      .spyOn(navigator.clipboard, "writeText")
      .mockResolvedValue(undefined);
    try {
      await view.user.click(
        screen.getByRole("button", { name: "Message actions" }),
      );
      const copy = screen.getByRole("button", { name: "Copy message" });
      view.rerender(
        <AssistantInput
          message="Initial response with the latest delta"
          isStreaming
        />,
      );
      expect(screen.getByRole("button", { name: "Copy message" })).toBe(copy);
      await view.user.click(copy);
      expect(writeText).toHaveBeenCalledExactlyOnceWith(
        "Initial response with the latest delta",
      );
      view.rerender(
        <AssistantInput
          message="Initial response with the latest delta"
          usage={{
            prompt_tokens: 321,
            completion_tokens: 2,
            total_tokens: 323,
          }}
        />,
      );
      await view.user.click(
        screen.getByRole("button", { name: "Message actions" }),
      );
      expect(screen.getByText("321")).toBeVisible();
    } finally {
      writeText.mockRestore();
    }
  });

  test("keeps the lead alias and trusted clock with the prose, not with the reasoning", () => {
    const view = render(
      <AssistantInput
        message="one"
        reasoningContent="Think"
        atMs={1234}
        agentName="fern-27"
      />,
    );
    const alias = screen.getByText("fern-27");
    expect(
      view.container.querySelectorAll("[data-message-author]"),
    ).toHaveLength(1);
    expect(view.container.querySelector("time")).toHaveAttribute(
      "datetime",
      new Date(1234).toISOString(),
    );
    expect(screen.getByTestId("reasoning-content")).not.toContainElement(alias);
    view.rerender(
      <AssistantInput message="two" atMs={Number.MAX_SAFE_INTEGER} />,
    );
    expect(screen.getByText("Assistant")).toBeVisible();
    expect(view.container.querySelector("time")).toBeNull();
    view.rerender(
      <AssistantInput
        message={null}
        reasoningContent="Thinking"
        agentName="fern-27"
      />,
    );
    expect(view.container.querySelector("[data-message-author]")).toBeNull();
  });

  test("renders streaming message content as markdown immediately", () => {
    const { rerender } = render(
      <AssistantInput message="## Streaming title" isStreaming />,
    );

    expect(
      screen.getByRole("heading", { name: "Streaming title" }),
    ).toBeInTheDocument();

    rerender(<AssistantInput message="## Streaming title" />);

    expect(
      screen.getByRole("heading", { name: "Streaming title" }),
    ).toBeInTheDocument();
  });

  test.each([null, "", " \n\t "])(
    "does not reserve a message body or footer lane for empty tool output %j",
    (message) => {
      const toolCall: ToolCall = {
        id: "empty-body-read",
        index: 0,
        function: {
          name: "cat",
          arguments: JSON.stringify({ paths: "src/main.rs" }),
        },
      };
      const view = render(
        <AssistantInput
          message={message}
          toolCalls={[toolCall]}
          messageId="m1"
          onBranch={vi.fn()}
        />,
      );
      const footer = screen.getByTestId("message-footer");
      expect(footer).toHaveAttribute("data-overlay", "true");
      const wrapper = footer.parentElement;
      expect(wrapper).toHaveAttribute("data-overlaid");
      expect(wrapper?.firstElementChild).toHaveAttribute(
        "data-transcript-item",
        "true",
      );
      expect(
        screen.queryByRole("button", { name: "Copy message" }),
      ).not.toBeInTheDocument();

      view.rerender(
        <AssistantInput
          message={message}
          messageId="m1"
          onBranch={vi.fn()}
          view={{
            reasoning: false,
            prose: false,
            sources: false,
            footer: false,
            serverTools: false,
            toolCalls: [toolCall],
            activeTools: false,
          }}
        />,
      );
      expect(screen.queryByTestId("message-footer")).not.toBeInTheDocument();
      expect(wrapper).not.toHaveAttribute("data-overlaid");

      view.rerender(
        <AssistantInput
          message={" \nActual answer\n "}
          toolCalls={[toolCall]}
        />,
      );
      expect(screen.getByText("Actual answer")).toBeVisible();
      expect(screen.getByTestId("message-footer")).toHaveAttribute(
        "data-overlay",
        "false",
      );
      expect(wrapper).not.toHaveAttribute("data-overlaid");
      fireEvent.click(screen.getByRole("button", { name: "Message actions" }));
      expect(
        screen.getByRole("button", { name: "Copy message" }),
      ).toBeDefined();
    },
  );

  test("puts Reply and React in the assistant action lane after the clock", async () => {
    const collaboration = withCollaboration();
    const view = render(
      <AssistantInput message="Answer" atMs={1234} messageId="m1" />,
    );
    const footer = screen.getByTestId("message-footer");
    const time = view.container.querySelector("time");
    if (!time) throw new Error("Missing message timestamp");
    expect(footer).toHaveAttribute("data-overlay", "false");
    expect(footer.parentElement).toBe(time.parentElement);
    expect(follows(time, footer)).toBe(true);
    expect(laneOf(footer)).toEqual(LANE);
    const reply = within(footer).getByRole("button", {
      name: "Reply in thread",
    });
    expect(reply.textContent).toBe("");
    expect(reply.querySelector("svg")).toBeInTheDocument();
    await view.user.click(reply);
    expect(collaboration.openThread).toHaveBeenCalledExactlyOnceWith();
  });

  test("keeps the tool-row overlay lane icon-only", () => {
    withCollaboration();
    const toolCall: ToolCall = {
      id: "overlay-read",
      index: 0,
      function: {
        name: "cat",
        arguments: JSON.stringify({ paths: "src/main.rs" }),
      },
    };
    render(
      <AssistantInput message={null} toolCalls={[toolCall]} messageId="m1" />,
    );
    const footer = screen.getByTestId("message-footer");
    expect(footer).toHaveAttribute("data-overlay", "true");
    expect(footer).toHaveAttribute("data-collab-direct");
    expect(laneOf(footer)).toEqual(LANE);
    expect(
      within(footer).getByRole("button", { name: "Reply in thread" }),
    ).toHaveTextContent("");
  });

  test("keeps the agent-result controls next to the inert article, after its clock", () => {
    withCollaboration();
    render(
      <AssistantInput
        message="Review finished"
        atMs={1234}
        messageId="m1"
        resultDialog={{
          variant: "bubble",
          ariaLabel: "Result from otter-41",
          direction: "incoming",
          sender: { id: "chat-2", name: "otter-41", kind: "agent" },
          label: "Result",
          body: "Review finished",
        }}
      />,
    );
    const article = screen.getByRole("article", {
      name: "Result from otter-41",
    });
    const footer = screen.getByTestId("message-footer");
    const time = article.querySelector("time");
    if (!time) throw new Error("Missing message timestamp");
    expect(article.querySelector("button, a, img")).toBeNull();
    expect(article.nextElementSibling).toBe(footer);
    expect(follows(time, footer)).toBe(true);
    expect(laneOf(footer)).toEqual(LANE);
  });

  test("keeps incomplete streaming mermaid fence as raw code until the fence closes", async () => {
    const { rerender } = render(
      <AssistantInput
        message={"```mermaid\nflowchart LR\nA --> B"}
        isStreaming
      />,
    );

    expect(screen.getByText(/flowchart LR/)).toBeInTheDocument();
    expect(mermaidMock.render).not.toHaveBeenCalled();
    expect(screen.queryByText("Rendering…")).not.toBeInTheDocument();

    rerender(
      <AssistantInput
        message={"```mermaid\nflowchart LR\nA --> B\n```"}
        isStreaming
      />,
    );

    expect(screen.getByText(/flowchart LR/)).toBeInTheDocument();
    expect(mermaidMock.render).not.toHaveBeenCalled();

    rerender(
      <AssistantInput message={"```mermaid\nflowchart LR\nA --> B\n```"} />,
    );

    await waitFor(() => expect(mermaidMock.render).toHaveBeenCalledTimes(1));
    expect(mermaidMock.initialize).toHaveBeenCalled();

    const initializeConfig = mermaidMock.initialize.mock.calls.at(-1)?.[0] as
      | MermaidInitializeConfig
      | undefined;
    const themeVariables = initializeConfig?.themeVariables;

    expect(themeVariables).toBeDefined();
    expect(JSON.stringify(themeVariables)).not.toContain("var(");
    expect(initializeConfig?.flowchart).toMatchObject({
      defaultRenderer: "elk",
      htmlLabels: false,
    });
    expect(mermaidMock.registerLayoutLoaders).toHaveBeenCalledWith(
      elkLayoutsMock,
    );
    expect(screen.getByText("100%")).toBeInTheDocument();

    const canvas = screen.getByTestId("mermaid-canvas");

    const wheelEvent = new WheelEvent("wheel", {
      cancelable: true,
      deltaY: 100,
    });
    canvas.dispatchEvent(wheelEvent);
    expect(wheelEvent.defaultPrevented).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "Zoom in" }));
    expect(screen.getByText("140%")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Reset zoom to 100%" }));
    expect(screen.getByText("100%")).toBeInTheDocument();
  });

  test("falls back to Dagre when ELK cannot lay out a flowchart", async () => {
    mermaidMock.render
      .mockRejectedValueOnce(new Error("ELK layout failed"))
      .mockResolvedValueOnce({
        svg: '<svg viewBox="0 0 10 10" width="10" height="10"></svg>',
      });

    render(
      <AssistantInput message={"```mermaid\nflowchart LR\nA --> B\n```"} />,
    );

    await waitFor(() => expect(mermaidMock.render).toHaveBeenCalledTimes(2));

    const lastInitializeConfig = mermaidMock.initialize.mock.calls.at(
      -1,
    )?.[0] as MermaidInitializeConfig | undefined;
    expect(lastInitializeConfig?.flowchart?.defaultRenderer).toBe(
      "dagre-wrapper",
    );
  });

  test("preserves an authored ELK layout when its render fails", async () => {
    mermaidMock.detectType.mockReturnValue("flowchart-elk");
    mermaidMock.render.mockRejectedValueOnce(new Error("ELK layout failed"));

    render(
      <AssistantInput message={"```mermaid\nflowchart-elk LR\nA --> B\n```"} />,
    );

    await waitFor(() => expect(mermaidMock.render).toHaveBeenCalledTimes(1));
  });

  test("does not load ELK for a non-flowchart Mermaid diagram", async () => {
    mermaidMock.detectType.mockReturnValue("sequence");

    render(
      <AssistantInput
        message={
          "```mermaid\nsequenceDiagram\nAlice->>Bob: flowchart update\n```"
        }
      />,
    );

    await waitFor(() => expect(mermaidMock.render).toHaveBeenCalledTimes(1));
    expect(mermaidMock.registerLayoutLoaders).not.toHaveBeenCalled();
  });

  test("keeps incomplete streaming html fence as raw code until the fence closes", () => {
    const { rerender } = render(
      <AssistantInput message={"```html\n<div>hello"} isStreaming />,
    );

    expect(screen.getByText(/<div>hello/)).toBeInTheDocument();
    expect(screen.queryByTitle("HTML Preview")).not.toBeInTheDocument();

    rerender(
      <AssistantInput message={"```html\n<div>hello</div>\n```"} isStreaming />,
    );

    expect(screen.getByText(/<div>hello<\/div>/)).toBeInTheDocument();
    expect(screen.queryByTitle("HTML Preview")).not.toBeInTheDocument();

    rerender(<AssistantInput message={"```html\n<div>hello</div>\n```"} />);

    expect(screen.getByTitle("HTML Preview")).toBeInTheDocument();
  });

  test("keeps HTML source inert while streaming, then mounts a title-free preview", () => {
    const { rerender } = render(
      <AssistantInput message={"```html\n<div>hello</div>\n```"} isStreaming />,
    );

    expect(screen.queryByRole("button", { name: "Re-run preview" })).toBeNull();
    expect(screen.queryByText("HTML Preview")).not.toBeInTheDocument();
    expect(screen.getByText(/<div>hello<\/div>/)).toBeInTheDocument();

    rerender(<AssistantInput message={"```html\n<div>hello</div>\n```"} />);

    expect(screen.queryByText("HTML Preview")).not.toBeInTheDocument();
    expect(screen.getByTitle("HTML Preview")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Re-run preview" }),
    ).toBeEnabled();
  });

  test("dispatches uppercase fence languages to the special renderers", async () => {
    render(
      <AssistantInput message={"```MERMAID\nflowchart LR\nA --> B\n```"} />,
    );

    await waitFor(() => expect(mermaidMock.render).toHaveBeenCalledTimes(1));
  });

  test("renders Claude Code augmented tool aliases as their specialized tool cards", () => {
    const aliasCalls: ToolCall[] = [
      {
        id: "alias-read",
        index: 0,
        function: {
          name: "t_cat",
          arguments: JSON.stringify({ paths: "src/main.rs" }),
        },
      },
      {
        id: "alias-grep",
        index: 1,
        function: {
          name: "t_regex_search",
          arguments: JSON.stringify({ pattern: "TODO", scope: "workspace" }),
        },
      },
      {
        id: "alias-web-search",
        index: 2,
        function: {
          name: "WebSearch",
          arguments: JSON.stringify({ query: "refact" }),
        },
      },
    ];

    render(<AssistantInput message="" serverExecutedTools={aliasCalls} />);

    expect(
      screen.getAllByTestId("transcript-verb").map((node) => node.textContent),
    ).toEqual(["Read", "Search", "Web"]);
    expect(screen.getByText("TODO")).toBeInTheDocument();
    expect(screen.getByText("refact")).toBeInTheDocument();
  });

  test("passes diffsByToolId through to serverExecutedTools so diff blocks are not repeated outside the tool card", () => {
    const toolCall: ToolCall = {
      id: "call-1",
      index: 0,
      function: {
        name: "apply_patch",
        arguments: "{}",
      },
    };

    const diffChunk: DiffChunk = {
      file_name: "debug_codex_models.py",
      file_action: "edit",
      line1: 10,
      line2: 11,
      lines_remove: "old line",
      lines_add: "new line",
    };

    render(
      <AssistantInput
        message="I'll update the debug script."
        serverExecutedTools={[toolCall]}
        diffsByToolId={{ "call-1": [diffChunk] }}
      />,
    );

    const card = screen.getByTestId("edit-tool");
    const mentions = screen.getAllByText(/debug_codex_models\.py/i);
    expect(mentions.length).toBeGreaterThan(0);
    for (const node of mentions) expect(card).toContainElement(node);
    expect(screen.queryByText(/Tasks 0\/3/i)).not.toBeInTheDocument();
  });

  test("renders the Responses reasoning summary as a fallback when reasoningContent is missing", () => {
    const thinkingBlocks: ThinkingBlock[] = [
      {
        type: "reasoning",
        summary: [
          null,
          {
            type: "summary_text",
            text: "Responses summary is visible",
          },
        ],
        encrypted_content: "SECRET_ENCRYPTED_PAYLOAD",
        content: [{ type: "reasoning_text", text: "RAW_HIDDEN_COT" }],
      },
    ];

    render(
      <AssistantInput
        message="Answer body"
        thinkingBlocks={thinkingBlocks}
        messageId="msg-summary-fallback"
      />,
    );

    const panel = expandReasoning();

    expect(panel.getByText("Responses summary is visible")).toBeInTheDocument();
  });

  test("never renders encrypted content or raw reasoning content from Responses reasoning blocks", () => {
    const thinkingBlocks: ThinkingBlock[] = [
      {
        type: "reasoning",
        summary: [
          {
            type: "summary_text",
            text: "Safe summary text",
          },
          {
            type: "reasoning_text",
            text: "UNTYPED_RAW_COT_SHOULD_NOT_APPEAR",
          },
        ],
        encrypted_content: "ENCRYPTED_SHOULD_NOT_APPEAR",
        content: [
          { type: "reasoning_text", text: "RAW_COT_SHOULD_NOT_APPEAR" },
        ],
      },
    ];

    render(
      <AssistantInput
        message="Answer body"
        thinkingBlocks={thinkingBlocks}
        messageId="msg-no-leak"
      />,
    );

    const panel = expandReasoning();

    expect(panel.getByText("Safe summary text")).toBeInTheDocument();
    expect(
      screen.queryByText(/ENCRYPTED_SHOULD_NOT_APPEAR/),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(/RAW_COT_SHOULD_NOT_APPEAR/),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByText(/UNTYPED_RAW_COT_SHOULD_NOT_APPEAR/),
    ).not.toBeInTheDocument();
  });

  test("keeps explicit reasoningContent authoritative and does not duplicate a matching Responses summary", () => {
    const reasoning = "Explicit reasoning content";
    const thinkingBlocks: ThinkingBlock[] = [
      {
        type: "reasoning",
        summary: [
          {
            type: "summary_text",
            text: reasoning,
          },
        ],
        encrypted_content: "ENCRYPTED",
      },
    ];

    render(
      <AssistantInput
        message="Answer body"
        reasoningContent={reasoning}
        thinkingBlocks={thinkingBlocks}
        messageId="msg-authoritative"
      />,
    );

    const panel = expandReasoning();

    expect(panel.getAllByText(reasoning)).toHaveLength(1);
  });

  test("collapses repeated identical Responses summary entries into a single rendering", () => {
    const thinkingBlocks: ThinkingBlock[] = [
      {
        type: "reasoning",
        summary: [
          { type: "summary_text", text: "Repeated summary entry" },
          { type: "summary_text", text: "Repeated summary entry" },
        ],
      },
    ];

    render(
      <AssistantInput
        message="Answer body"
        thinkingBlocks={thinkingBlocks}
        messageId="msg-dedupe"
      />,
    );

    const panel = expandReasoning();

    expect(panel.getAllByText("Repeated summary entry")).toHaveLength(1);
  });
});
