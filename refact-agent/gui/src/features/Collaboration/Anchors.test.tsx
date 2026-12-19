import { readFileSync } from "node:fs";
import { beforeEach, describe, expect, it, vi } from "vitest";

const mermaidMock = vi.hoisted(() => ({
  render: vi.fn(() =>
    Promise.resolve({
      svg: [
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 80" width="200" height="80">',
        '<g class="node default" id="flowchart-A-0"><rect width="40" height="20"></rect><text>Load</text></g>',
        '<g class="node default" id="flowchart-B-1"><rect width="40" height="20"></rect><text>Train</text></g>',
        '<g class="edgePaths"><path id="L-A-B-0" class="flowchart-link" d="M0,0L1,1"></path></g>',
        "</svg>",
      ].join(""),
    }),
  ),
  initialize: vi.fn(),
  registerLayoutLoaders: vi.fn(),
  detectType: vi.fn(() => "flowchart-v2"),
}));
vi.mock("mermaid", () => ({ default: mermaidMock }));
vi.mock("@mermaid-js/layout-elk", () => ({ default: { layouts: [] } }));

import {
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../utils/test-utils";
import { http, HttpResponse } from "msw";
import { server } from "../../utils/mockServer";
import { Markdown } from "../../components/Markdown";
import type { ChatMessage } from "../../services/refact/types";
import { AnchorScope, Anchors, AnchorSummary } from "./Anchors";
import {
  artifactResource,
  decodeSelection,
  lineAnchor,
  rowAnchor,
} from "./AnchorsModel";
import { extractMessageParts, type AnchorPart } from "./AnchorsParts";
import type { CollaborationSend } from "./shared";
import type { Actor, Anchor, Snapshot, Thread } from "./types";

const CHAT = "chat-1";
const ME: Actor = { id: "u-ada", name: "Ada", kind: "user" };

function snapshot(overrides: Partial<Snapshot> = {}): Snapshot {
  return {
    chat_id: CHAT,
    revision: 4,
    me: ME,
    members: [ME],
    agents: [],
    threads: [],
    reactions: [],
    decisions: [],
    questions: [],
    assignments: [],
    presence: [],
    runs: [],
    ...overrides,
  };
}

function thread(id: string, messageId: string, anchor: Anchor): Thread {
  return {
    id,
    message_id: messageId,
    anchor,
    replies: [
      {
        id: `${id}-r1`,
        author: { id: "u-bo", name: "Bo", kind: "user" },
        body: "Why this value?",
        created_at_ms: 1,
        mentions: [],
      },
    ],
    following: true,
    unread: 0,
  };
}

function chatState(messages: ChatMessage[], streaming = false) {
  const base = createDefaultChatState();
  const runtime = base.threads[base.current_thread_id];
  return {
    ...base,
    current_thread_id: CHAT,
    open_thread_ids: [CHAT],
    threads: {
      [CHAT]: {
        ...runtime,
        streaming,
        thread: { ...runtime.thread, id: CHAT, messages },
      },
    },
  };
}

type OpenThread = (messageId: string, anchor?: Anchor) => void;

function openThreadMock() {
  return vi.fn<OpenThread>();
}

function lastOpened(openThread: ReturnType<typeof openThreadMock>) {
  const call = openThread.mock.calls.at(-1);
  const anchor = call?.[1];
  if (!call || !anchor) throw new Error("expected an anchored openThread call");
  return { messageId: call[0], anchor };
}

function partOfType<T extends AnchorPart["type"]>(
  markdown: string,
  type: T,
): Extract<AnchorPart, { type: T }> {
  const { parts } = extractMessageParts(
    [assistant("m1", markdown)],
    "m1",
    CHAT,
  );
  const part = parts.find(
    (candidate): candidate is Extract<AnchorPart, { type: T }> =>
      candidate.type === type,
  );
  if (!part) throw new Error(`expected a ${type} part`);
  return part;
}

const TABLE_MD = [
  "| Metric | Value |",
  "| --- | --- |",
  "| loss | $x^2$ |",
  "| acc | **0.9** |",
].join("\n");
const MERMAID_SOURCE = "flowchart TD\nA[Load] --> B[Train]";
const MERMAID_MD = "```mermaid\n" + MERMAID_SOURCE + "\n```";

function assistant(id: string, content: string): ChatMessage {
  return { role: "assistant", message_id: id, content };
}

describe("inline anchors in chat Markdown", () => {
  beforeEach(() => {
    mermaidMock.render.mockClear();
  });

  it("leaves tables and diagrams untouched outside an active scope", async () => {
    const openThread = openThreadMock();
    const { rerender } = render(<Markdown>{TABLE_MD}</Markdown>);
    expect(screen.getByRole("region", { name: "Table" })).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Discuss a table row" }),
    ).not.toBeInTheDocument();

    rerender(
      <AnchorScope
        messageId="m1"
        snapshot={snapshot()}
        openThread={openThread}
        active={false}
      >
        <Markdown>{`${TABLE_MD}\n\n${MERMAID_MD}`}</Markdown>
      </AnchorScope>,
    );
    await screen.findByTestId("mermaid-canvas");
    expect(document.querySelector("[data-anchor-host]")).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Discuss a table row" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Discuss a diagram node" }),
    ).not.toBeInTheDocument();

    rerender(
      <AnchorScope
        messageId="m1"
        snapshot={snapshot({ revision: -1 })}
        openThread={openThread}
      >
        <Markdown>{TABLE_MD}</Markdown>
      </AnchorScope>,
    );
    expect(
      screen.queryByRole("button", { name: "Discuss a table row" }),
    ).not.toBeInTheDocument();
  });

  it("opens a row discussion whose anchor matches the artifacts view", async () => {
    const openThread = openThreadMock();
    const { user } = render(
      <AnchorScope messageId="m1" snapshot={snapshot()} openThread={openThread}>
        <Markdown>{TABLE_MD}</Markdown>
      </AnchorScope>,
    );
    await user.click(
      screen.getByRole("button", { name: "Discuss a table row" }),
    );
    const picker = screen.getByRole("group", { name: "Table row discussion" });
    const rows = screen
      .getByRole("region", { name: "Table" })
      .querySelectorAll("tbody tr");
    fireEvent.click(rows[1].querySelector("td") ?? rows[1]);
    expect(
      within(picker).getByRole("combobox", { name: "Table row" }),
    ).toHaveValue("2");
    expect(rows[1]).toHaveAttribute("data-anchor-row", "selected");
    await user.click(
      within(picker).getByRole("button", { name: "Discuss row" }),
    );

    expect(openThread).toHaveBeenCalledTimes(1);
    const { messageId, anchor } = lastOpened(openThread);
    expect(messageId).toBe("m1");
    expect(anchor.kind).toBe("table");
    expect(decodeSelection(anchor.selection).get("row")).toBe("2");
    expect(decodeSelection(anchor.selection).get("t")).toBe("acc | 0.9");

    expect(partOfType(TABLE_MD, "table").target).toEqual({
      kind: "table",
      resource: anchor.resource,
      revision: anchor.revision,
    });
  });

  it("picks a rendered Mermaid node and opens its discussion", async () => {
    const openThread = openThreadMock();
    const source = MERMAID_SOURCE;
    const diagram = partOfType(MERMAID_MD, "diagram");
    expect(diagram.source).toBe(source);
    const existing = thread("t-a", "m1", {
      ...diagram.target,
      selection: "node=A;t=Load",
    });
    const { user } = render(
      <AnchorScope
        messageId="m1"
        snapshot={snapshot({ threads: [existing] })}
        openThread={openThread}
      >
        <Markdown>{MERMAID_MD}</Markdown>
      </AnchorScope>,
    );
    const canvas = await screen.findByTestId("mermaid-canvas");
    const toggle = screen.getByRole("button", {
      name: "Discuss a diagram node",
    });
    // Regression (live E2E): the toggle must not live in the MarkdownBlock
    // action rail, whose pointer events are off until hover; it sits with
    // the diagram inside the anchoring host and shows the discussion count.
    const host = canvas.closest('[data-anchor-host="diagram"]');
    expect(host).toContainElement(toggle);
    expect(toggle).toHaveAttribute("aria-pressed", "false");
    expect(toggle).toHaveTextContent("Discuss node· 1");
    expect(toggle.parentElement).toHaveAttribute("data-open", "true");
    await user.click(toggle);
    expect(toggle).toHaveAttribute("aria-pressed", "true");
    const picker = screen.getByRole("group", {
      name: "Diagram node discussion",
    });
    const nodeA = canvas.querySelector('[id="flowchart-A-0"]');
    const nodeB = canvas.querySelector('[id="flowchart-B-1"]');
    expect(nodeA).toHaveAttribute("data-anchor-node", "discussed");

    const edge = canvas.querySelector("path");
    if (!edge || !nodeB) throw new Error("missing svg parts");
    fireEvent.click(edge);
    expect(within(picker).getByRole("status")).toHaveTextContent(
      "That element is not a node. Choose one from the list.",
    );
    fireEvent.click(nodeB.querySelector("rect") ?? nodeB);
    expect(
      within(picker).getByRole("combobox", { name: "Diagram node" }),
    ).toHaveValue("B");
    expect(nodeB).toHaveAttribute("data-anchor-node", "selected");
    await user.click(
      within(picker).getByRole("button", { name: "Discuss node" }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m1", {
      ...diagram.target,
      selection: "node=B;t=Train",
    });

    await user.click(
      within(picker).getByRole("button", { name: "Open discussion on Node A" }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m1", existing.anchor);

    await user.click(
      within(picker).getByRole("button", { name: "Close node picker" }),
    );
    expect(
      screen.queryByRole("group", { name: "Diagram node discussion" }),
    ).not.toBeInTheDocument();
    expect(nodeA).not.toHaveAttribute("data-anchor-node");
  });

  it("keeps anchor toggles hit-testable in every pointer mode", () => {
    // Opacity may de-emphasise idle toggles; pointer events must stay on.
    const anchorCss = readFileSync(
      "src/features/Collaboration/Anchors.module.css",
      "utf8",
    );
    const rules = anchorCss
      .replace(/\/\*[\s\S]*?\*\//gu, "")
      .split("}")
      .filter((rule) =>
        /blockTools|tableHost|diagramHost/u.test(
          rule.slice(0, rule.lastIndexOf("{")),
        ),
      );
    expect(rules.length).toBeGreaterThan(2);
    for (const rule of rules)
      expect(rule).not.toMatch(/pointer-events\s*:\s*none/u);
  });

  it("summarises an anchor for the thread header", () => {
    const anchor = lineAnchor(
      {
        kind: "code",
        resource: "message:m1/code:0123456789abcdef",
        revision: "abcdef0123456789",
      },
      ["a", "b", "c"],
      2,
      3,
    );
    if (!anchor) throw new Error("expected an anchor");
    render(<AnchorSummary anchor={anchor} />);
    const note = screen.getByRole("note", {
      name: "Anchored to Code · Lines 2–3",
    });
    expect(note).toHaveTextContent("b c");
    expect(note).toHaveTextContent("rev abcdef01");
  });
});

const VIEW_MD = [
  "Training plan for the run.",
  "",
  "```ts",
  "const lr = 0.1;",
  "train(lr);",
  "evaluate();",
  "```",
  "",
  "| Metric | Value |",
  "| --- | --- |",
  "| loss | 0.3 |",
  "",
  "See [report](refact://artifact/chat-1/report.csv) and [other](refact://artifact/chat-2/secret.csv).",
  "",
  "```html",
  '<button id="go">Go</button>',
  "```",
  "",
  "![plot](data:image/png;base64,iVBORw0KGgo=)",
].join("\n");

const REPORT = artifactResource(CHAT, "report.csv");

// Local fixture for the chat-scoped artifact route used by both
// useResolveArtifactQuery and useReadArtifactQuery (`preview=true`).
const artifactFiles = new Map<string, { content: string; digest: string }>();
const resolveRequests: string[] = [];

function artifactRoute() {
  return http.get("*/v1/artifacts/resolve", ({ request }) => {
    const url = new URL(request.url);
    const chatId = url.searchParams.get("chat_id") ?? "";
    const relPath = url.searchParams.get("path") ?? "";
    resolveRequests.push(`${chatId}:${relPath}`);
    const file = artifactFiles.get(`${chatId}:${relPath}`);
    const dir = `/home/u/.refact/chats/${chatId}/artifacts`;
    const resolution = {
      chat_id: chatId,
      rel_path: relPath,
      path: `${dir}/${relPath}`,
      artifacts_dir: dir,
      exists: file !== undefined,
      bytes: file ? file.content.length : null,
      modified_at_ms: file ? 2 : null,
    };
    if (!file || url.searchParams.get("preview") !== "true")
      return HttpResponse.json(resolution);
    return HttpResponse.json({
      ...resolution,
      preview: {
        content: file.content,
        language: null,
        size: file.content.length,
        truncated: false,
        line_start: null,
        line_end: null,
        mtime_ms: 2,
        digest: file.digest,
        binary: false,
        image_mime: null,
        image_data: null,
      },
    });
  });
}

function setReport(content: string, digest: string) {
  artifactFiles.set(`${CHAT}:report.csv`, { content, digest });
}

type ViewOptions = {
  threads?: Thread[];
  messageId?: string;
  streaming?: boolean;
  send?: CollaborationSend;
};

function renderView(options: ViewOptions = {}) {
  const openThread = openThreadMock();
  const send = vi.fn<CollaborationSend>(
    options.send ?? (() => Promise.resolve()),
  );
  const props = {
    snapshot: snapshot({ threads: options.threads ?? [] }),
    send,
    openThread,
    quote: vi.fn(),
    messageId: options.messageId ?? "m1",
    close: vi.fn(),
  };
  const view = render(<Anchors {...props} />, {
    preloadedState: {
      chat: chatState([assistant("m1", VIEW_MD)], options.streaming),
    },
  });
  return { ...view, props, openThread, send };
}

describe("Anchors view", () => {
  beforeEach(() => {
    artifactFiles.clear();
    resolveRequests.length = 0;
    server.use(artifactRoute());
    setReport("metric,value\nacc,0.9\nloss,0.3\n", "digest-2");
  });

  it("anchors a line range and reopens the same discussion", async () => {
    const { user, openThread, rerender, props } = renderView();
    expect(
      screen.getByRole("region", { name: "Artifact discussions" }),
    ).toBeInTheDocument();
    const code = screen.getByRole("group", { name: "Code block 1 (ts)" });
    await user.click(within(code).getByRole("button", { name: "Line 2" }));
    fireEvent.click(within(code).getByRole("button", { name: "Line 3" }), {
      shiftKey: true,
    });
    const bar = screen.getByRole("region", { name: "Current selection" });
    expect(bar).toHaveTextContent("Code · Lines 2–3");
    expect(bar).toHaveTextContent("train(lr); evaluate();");
    expect(
      within(code).getByRole("button", { name: "Line 3" }),
    ).toHaveAttribute("aria-pressed", "true");
    await user.click(
      within(bar).getByRole("button", { name: "Discuss selection" }),
    );
    const { messageId, anchor } = lastOpened(openThread);
    expect(messageId).toBe("m1");
    expect(anchor.kind).toBe("code");
    expect(decodeSelection(anchor.selection).get("lines")).toBe("2-3");

    rerender(
      <Anchors
        {...props}
        snapshot={snapshot({ threads: [thread("t1", "m1", anchor)] })}
      />,
    );
    expect(
      within(bar).getByRole("button", { name: "Open discussion" }),
    ).toBeInTheDocument();
    const list = screen.getByRole("list", { name: "Anchored discussions" });
    expect(within(list).getByText("Current version")).toBeInTheDocument();
    // The discussed line shows its discussion count.
    expect(
      within(within(code).getByRole("button", { name: "Line 2" })).getByText(
        "1",
      ),
    ).toBeInTheDocument();
  });

  it("moves an earlier-revision artifact discussion only after confirmation", async () => {
    const old = rowAnchor(
      { kind: "table", resource: REPORT, revision: "digest-1" },
      [
        ["loss", "0.3"],
        ["acc", "0.8"],
      ],
      1,
    );
    if (!old) throw new Error("expected an anchor");
    const { user, send, openThread } = renderView({
      threads: [thread("t-old", "m1", old)],
    });
    const list = await screen.findByRole("list", {
      name: "Anchored discussions",
    });
    await within(list).findByText("Earlier version · moved to Row 2");
    expect(send).not.toHaveBeenCalled();
    await user.click(
      within(list).getByRole("button", { name: "Continue on current version" }),
    );
    const moved = rowAnchor(
      { kind: "table", resource: REPORT, revision: "digest-2" },
      [
        ["acc", "0.9"],
        ["loss", "0.3"],
      ],
      2,
    );
    expect(send).toHaveBeenCalledWith({
      type: "reply",
      message_id: "m1",
      body: "Reattached from an earlier version (Row 1: “loss | 0.3”, revision digest-1).",
      anchor: moved,
    });
    await waitFor(() =>
      expect(openThread).toHaveBeenLastCalledWith("m1", moved),
    );
    expect(resolveRequests).toContain("chat-1:report.csv");
    expect(resolveRequests).not.toContain("chat-2:secret.csv");
    expect(
      screen.queryByRole("group", { name: "Artifact secret.csv" }),
    ).not.toBeInTheDocument();
  });

  it("never guesses an unmapped selection and lets a member reattach it", async () => {
    const old = rowAnchor(
      { kind: "table", resource: REPORT, revision: "digest-1" },
      [["f1", "0.5"]],
      1,
    );
    if (!old) throw new Error("expected an anchor");
    const { user, send, openThread } = renderView({
      threads: [thread("t-gone", "m1", old)],
    });
    const list = screen.getByRole("list", { name: "Anchored discussions" });
    await within(list).findByText("Earlier version · could not map");
    expect(
      within(list).getByText(/The selected row changed in this version\./u),
    ).toBeInTheDocument();
    expect(within(list).getByText("f1 | 0.5")).toBeInTheDocument();
    const report = screen.getByRole("group", { name: "Artifact report.csv" });
    expect(
      within(report).getByRole("button", { name: "Row 1" }),
    ).toHaveAttribute("aria-pressed", "false");

    await user.click(
      within(list).getByRole("button", { name: "Open discussion on Row 1" }),
    );
    expect(openThread).toHaveBeenLastCalledWith("m1", old);

    await user.click(
      within(list).getByRole("button", { name: "Reattach discussion" }),
    );
    const bar = screen.getByRole("region", { name: "Current selection" });
    expect(bar).toHaveTextContent(
      "Select where “Row 1” continues in the current version.",
    );
    await user.click(within(report).getByRole("button", { name: "Row 1" }));
    await user.click(
      within(bar).getByRole("button", { name: "Reattach discussion here" }),
    );
    const target = rowAnchor(
      { kind: "table", resource: REPORT, revision: "digest-2" },
      [
        ["acc", "0.9"],
        ["loss", "0.3"],
      ],
      1,
    );
    expect(send).toHaveBeenCalledWith(
      expect.objectContaining({ type: "reply", anchor: target }),
    );
    await waitFor(() =>
      expect(openThread).toHaveBeenLastCalledWith("m1", target),
    );
  });

  it("shows a send failure without losing the reattach target", async () => {
    const old = rowAnchor(
      { kind: "table", resource: REPORT, revision: "digest-1" },
      [["acc", "0.9"]],
      1,
    );
    if (!old) throw new Error("expected an anchor");
    const send: CollaborationSend = () =>
      Promise.reject(new Error("Message is locked"));
    const { user, openThread } = renderView({
      threads: [thread("t-x", "m1", old)],
      send,
    });
    const list = screen.getByRole("list", { name: "Anchored discussions" });
    await user.click(
      await within(list).findByRole("button", {
        name: "Continue on current version",
      }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Message is locked",
    );
    expect(openThread).not.toHaveBeenCalled();
  });

  it("accepts app selections only from its sandboxed preview while picking", async () => {
    const { user, openThread } = renderView();
    const app = screen.getByRole("group", { name: "HTML app 1" });
    const frame = within(app).getByTitle("Interactive preview of HTML app 1");
    if (!(frame instanceof HTMLIFrameElement)) throw new Error("no iframe");
    expect(frame).toHaveAttribute("sandbox", "allow-scripts");
    const srcDoc = frame.getAttribute("srcdoc") ?? "";
    expect(srcDoc).toContain("Content-Security-Policy");
    expect(srcDoc).toContain('<button id="go">Go</button>');
    const channel = /var CH = "(anchor_[0-9a-f]+)";/u.exec(srcDoc)?.[1];
    if (!channel) throw new Error("missing picker channel");
    const pick = (source: Window | null, data: unknown) =>
      fireEvent(window, new MessageEvent("message", { data, source }));
    const valid = {
      type: "refact-anchor-pick",
      channel,
      selection: { kind: "app", el: "#go", label: "Go" },
    };
    const bar = screen.getByRole("region", { name: "Current selection" });

    pick(frame.contentWindow, valid);
    expect(bar).toHaveTextContent("Nothing selected yet.");

    await user.click(
      within(app).getByRole("button", { name: "Pick an element" }),
    );
    expect(
      within(app).getByRole("button", { name: "Pick an element" }),
    ).toHaveAttribute("aria-pressed", "true");
    pick(window, valid);
    pick(frame.contentWindow, { ...valid, channel: "anchor_forged_channel" });
    pick(frame.contentWindow, {
      ...valid,
      selection: { kind: "app", el: "<img src=x onerror=alert(1)>\u0007" },
    });
    expect(bar).toHaveTextContent("Nothing selected yet.");
    expect(openThread).not.toHaveBeenCalled();

    pick(frame.contentWindow, valid);
    expect(bar).toHaveTextContent("App · Element");
    expect(openThread).not.toHaveBeenCalled();
    await user.click(
      within(bar).getByRole("button", { name: "Discuss selection" }),
    );
    const { anchor } = lastOpened(openThread);
    expect(anchor).toMatchObject({ kind: "app", selection: "el=%23go;t=Go" });
    expect(anchor.resource).toMatch(/^message:m1\/html:[0-9a-f]{16}$/u);
  });

  it("selects image regions by coordinates and rejects tiny ones", async () => {
    const { user } = renderView();
    const image = screen.getByRole("group", { name: "Image 1" });
    const set = async (name: string, value: string) => {
      const input = within(image).getByRole("spinbutton", { name });
      await user.clear(input);
      await user.type(input, value);
    };
    await set("Region left %", "10");
    await set("Region top %", "20");
    await set("Region width %", "30");
    await set("Region height %", "25");
    await user.click(within(image).getByRole("button", { name: "Use region" }));
    const bar = screen.getByRole("region", { name: "Current selection" });
    expect(bar).toHaveTextContent("Image · Region 10%, 20% · 30% × 25%");
    expect(screen.getByTestId("anchor-selected-region")).toHaveStyle({
      left: "10%",
      width: "30%",
    });
    await set("Region width %", "0.5");
    await user.click(within(image).getByRole("button", { name: "Use region" }));
    expect(within(bar).getByRole("status")).toHaveTextContent(
      "Select a larger region",
    );
  });

  it("clears local selection when the viewing account changes", async () => {
    const { user, rerender, props } = renderView();
    const text = screen.getByRole("group", { name: "Text" });
    await user.click(within(text).getByRole("button", { name: "Paragraph 1" }));
    const bar = () => screen.getByRole("region", { name: "Current selection" });
    expect(bar()).toHaveTextContent("Text · Paragraph 1");
    rerender(
      <Anchors
        {...props}
        snapshot={snapshot({
          me: { id: "u-bo", name: "Bo", kind: "user" },
        })}
      />,
    );
    expect(bar()).toHaveTextContent("Nothing selected yet.");
  });

  it("explains unavailable and still-streaming messages and lists other anchors", async () => {
    const elsewhere = lineAnchor(
      {
        kind: "code",
        resource: "message:m0/code:0123456789abcdef",
        revision: "0123456789abcdef",
      },
      ["x = 1"],
      1,
      1,
    );
    if (!elsewhere) throw new Error("expected an anchor");
    const { user, openThread, unmount } = renderView({
      messageId: "missing",
      threads: [thread("t-0", "m0", elsewhere)],
    });
    expect(
      screen.getByText(/This message is not loaded in this view\./u),
    ).toBeInTheDocument();
    const others = screen.getByRole("list", {
      name: "Anchored discussions elsewhere in this chat",
    });
    await user.click(
      within(others).getByRole("button", { name: "Open discussion on Line 1" }),
    );
    expect(openThread).toHaveBeenCalledWith("m0", elsewhere);
    unmount();

    renderView({ streaming: true });
    expect(
      screen.getByText(/This message is still being written\./u),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("group", { name: "Code block 1 (ts)" }),
    ).not.toBeInTheDocument();
  });
});
