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
  tableAnchor,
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
// A table nested in a quote and a long one with long cells in a list item.
const NESTED_MD = [
  "> Quarterly results",
  ">",
  "> | Run | Score |",
  "> | --- | --- |",
  "> | alpha | 1 |",
  "",
  "- Settings",
  "",
  "  | Key | Value |",
  "  | --- | --- |",
  ...Array.from(
    { length: 30 },
    (_, index) =>
      `  | key-${String(index + 1)} | value ${String(
        index + 1,
      )} ${"long ".repeat(12)}|`,
  ),
].join("\n");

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
    const plain = screen.getByRole("region", { name: "Table" }).outerHTML;
    expect(screen.queryAllByRole("button")).toHaveLength(0);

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
    // Streaming or uncommitted rows render exactly the plain table.
    expect(screen.getByRole("region", { name: "Table" }).outerHTML).toBe(plain);
    expect(
      screen.queryByRole("button", { name: /^Discuss (table|row)/u }),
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
    expect(screen.getByRole("region", { name: "Table" }).outerHTML).toBe(plain);
    expect(screen.queryAllByRole("button")).toHaveLength(0);
  });

  it("discusses a row or the whole table straight from icon buttons", async () => {
    const openThread = openThreadMock();
    const { user } = render(
      <AnchorScope messageId="m1" snapshot={snapshot()} openThread={openThread}>
        <Markdown>{TABLE_MD}</Markdown>
      </AnchorScope>,
    );
    const region = screen.getByRole("region", { name: "Table" });
    expect(region).toHaveAttribute("data-anchor-host", "table");
    // Regression: no toggle, picker step, count badge or visible text.
    expect(
      screen.queryByRole("button", { name: "Discuss a table row" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("group", { name: "Table row discussion" }),
    ).not.toBeInTheDocument();
    expect(screen.queryByRole("combobox")).not.toBeInTheDocument();
    expect(region.parentElement).not.toHaveTextContent(/Discuss/u);
    const buttons = within(region).getAllByRole("button");
    expect(buttons.map((button) => button.getAttribute("aria-label"))).toEqual([
      "Discuss table",
      "Discuss row 1",
      "Discuss row 2",
    ]);
    for (const button of buttons) expect(button).toHaveTextContent(/^$/u);
    // Each row button belongs to its own row; header names stay intact.
    const rows = Array.from(region.querySelectorAll<HTMLElement>("tbody > tr"));
    rows.forEach((row, position) => {
      expect(row).toHaveAttribute("data-anchor-row", String(position + 1));
      expect(within(row).getByRole("button")).toHaveAccessibleName(
        `Discuss row ${String(position + 1)}`,
      );
    });
    expect(
      screen.getByRole("columnheader", { name: "Metric" }),
    ).toBeInTheDocument();

    await user.click(within(rows[1]).getByRole("button"));
    expect(openThread).toHaveBeenCalledTimes(1);
    const row = lastOpened(openThread);
    expect(row.messageId).toBe("m1");
    expect(row.anchor.kind).toBe("table");
    expect(decodeSelection(row.anchor.selection).get("row")).toBe("2");
    expect(decodeSelection(row.anchor.selection).get("t")).toBe("acc | 0.9");
    // The exact anchor the artifacts view builds for that row.
    const part = partOfType(TABLE_MD, "table");
    expect(row.anchor).toEqual(rowAnchor(part.target, part.rows, 2));

    await user.click(screen.getByRole("button", { name: "Discuss table" }));
    expect(openThread).toHaveBeenCalledTimes(2);
    const whole = lastOpened(openThread);
    expect(whole.messageId).toBe("m1");
    expect(whole.anchor).toEqual({ ...part.target, selection: "row=*" });
    expect(whole.anchor).toEqual(tableAnchor(part.target));
    expect(whole.anchor.selection).not.toBe(row.anchor.selection);
  });

  it("reaches the buttons by keyboard in reading order and reveals rows on touch", async () => {
    const openThread = openThreadMock();
    const { user } = render(
      <AnchorScope messageId="m1" snapshot={snapshot()} openThread={openThread}>
        <Markdown>{TABLE_MD}</Markdown>
      </AnchorScope>,
    );
    const region = screen.getByRole("region", { name: "Table" });
    await user.tab();
    expect(region).toHaveFocus();
    await user.tab();
    expect(screen.getByRole("button", { name: "Discuss table" })).toHaveFocus();
    await user.tab();
    const first = screen.getByRole("button", { name: "Discuss row 1" });
    expect(first).toHaveFocus();
    await user.keyboard("{Enter}");
    expect(
      decodeSelection(lastOpened(openThread).anchor.selection).get("row"),
    ).toBe("1");
    await user.tab();
    expect(screen.getByRole("button", { name: "Discuss row 2" })).toHaveFocus();

    // Touch has no hover: a tap marks only that row so its button shows.
    const [rowOne, rowTwo] = Array.from(
      region.querySelectorAll<HTMLElement>("tbody > tr"),
    );
    fireEvent.pointerDown(within(rowTwo).getByText("acc"), {
      pointerType: "touch",
    });
    expect(rowTwo).toHaveAttribute("data-anchor-touched");
    expect(rowOne).not.toHaveAttribute("data-anchor-touched");
    fireEvent.pointerDown(within(rowOne).getByText("loss"), {
      pointerType: "pen",
    });
    expect(rowOne).toHaveAttribute("data-anchor-touched");
    expect(rowTwo).not.toHaveAttribute("data-anchor-touched");
    fireEvent.pointerDown(within(rowTwo).getByText("acc"), {
      pointerType: "mouse",
    });
    expect(rowOne).toHaveAttribute("data-anchor-touched");
    // A tap in a cell never opens a discussion by itself.
    expect(openThread).toHaveBeenCalledTimes(1);
  });

  it("numbers rows of nested, long and repeated tables exactly", async () => {
    const openThread = openThreadMock();
    const { user } = render(
      <AnchorScope messageId="m1" snapshot={snapshot()} openThread={openThread}>
        <Markdown>{NESTED_MD}</Markdown>
      </AnchorScope>,
    );
    const regions = screen.getAllByRole("region", { name: "Table" });
    expect(regions).toHaveLength(2);
    const tables = extractMessageParts(
      [assistant("m1", NESTED_MD)],
      "m1",
      CHAT,
    ).parts.filter(
      (part): part is Extract<AnchorPart, { type: "table" }> =>
        part.type === "table",
    );
    expect(tables.map((table) => table.rows.length)).toEqual([1, 30]);
    const rowButtons = (region: HTMLElement) =>
      within(region).getAllByRole("button", { name: /^Discuss row \d+$/u });
    expect(rowButtons(regions[0])).toHaveLength(1);
    expect(rowButtons(regions[1])).toHaveLength(30);

    // Clicking cells (or their text) never opens anything: no row capture.
    await user.click(within(regions[1]).getByText("key-3"));
    expect(openThread).not.toHaveBeenCalled();

    await user.click(
      within(regions[1]).getByRole("button", { name: "Discuss row 30" }),
    );
    expect(lastOpened(openThread).anchor).toEqual(
      rowAnchor(tables[1].target, tables[1].rows, 30),
    );
    await user.click(
      within(regions[0]).getByRole("button", { name: "Discuss table" }),
    );
    const first = lastOpened(openThread).anchor;
    await user.click(
      within(regions[1]).getByRole("button", { name: "Discuss table" }),
    );
    const second = lastOpened(openThread).anchor;
    expect(first).toEqual(tableAnchor(tables[0].target));
    expect(second).toEqual(tableAnchor(tables[1].target));
    expect(second.resource).not.toBe(first.resource);
  });

  it("uses the latest scope after snapshot updates without rebuilding rows", async () => {
    const first = openThreadMock();
    const latest = openThreadMock();
    const view = render(
      <AnchorScope messageId="m1" snapshot={snapshot()} openThread={first}>
        <Markdown>{TABLE_MD}</Markdown>
      </AnchorScope>,
    );
    const button = screen.getByRole("button", { name: "Discuss row 1" });
    view.rerender(
      <AnchorScope
        messageId="m1"
        snapshot={snapshot({ revision: 5 })}
        openThread={latest}
      >
        <Markdown>{TABLE_MD}</Markdown>
      </AnchorScope>,
    );
    // Same row button element; its stable handler reads the newest scope.
    expect(screen.getByRole("button", { name: "Discuss row 1" })).toBe(button);
    await view.user.click(button);
    expect(first).not.toHaveBeenCalled();
    expect(latest).toHaveBeenCalledTimes(1);
    const part = partOfType(TABLE_MD, "table");
    expect(lastOpened(latest).anchor).toEqual(
      rowAnchor(part.target, part.rows, 1),
    );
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

  it("keeps anchor controls hit-testable and reveals table buttons by opacity", () => {
    // Opacity may hide or de-emphasise controls; pointer events stay on, and
    // table buttons sit absolutely in a reserved gutter so nothing moves.
    const anchorCss = readFileSync(
      "src/features/Collaboration/Anchors.module.css",
      "utf8",
    ).replace(/\/\*[\s\S]*?\*\//gu, "");
    const rules = anchorCss.split("}").map((rule) => {
      const open = rule.lastIndexOf("{");
      return { selector: rule.slice(0, open), body: rule.slice(open + 1) };
    });
    const controls = rules.filter(({ selector }) =>
      /blockTools|diagramHost|tableRegion|gutter(?:Head|Cell)|tableDiscuss|rowDiscuss/u.test(
        selector,
      ),
    );
    expect(controls.length).toBeGreaterThan(6);
    for (const { body } of controls)
      expect(body).not.toMatch(/pointer-events\s*:\s*none/u);
    const base = controls.find(({ selector }) =>
      /^\s*\.tableDiscuss,\s*\.rowDiscuss\s*$/u.test(selector),
    );
    expect(base?.body).toMatch(/position:\s*absolute;/u);
    expect(base?.body).toMatch(
      /opacity:\s*var\(--rf-motion-opacity-hidden\);/u,
    );
    const reveal = controls.find(
      ({ selector }) =>
        selector.includes(".rowDiscuss") &&
        selector.includes("[data-anchor-touched]"),
    );
    const revealSelector = reveal?.selector.replace(/\s+/gu, " ") ?? "";
    expect(revealSelector).toContain(
      ".tableRegion:is(:hover, :focus-within) > .tableDiscuss",
    );
    expect(revealSelector).toContain(
      "tr:is(:hover, :focus-within, [data-anchor-touched]) > .gutterCell > .rowDiscuss",
    );
    expect(reveal?.body.replace(/\s+/gu, "")).toBe(
      "opacity:var(--rf-motion-opacity-visible);",
    );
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
    const { unmount } = render(<AnchorSummary anchor={anchor} />);
    const note = screen.getByRole("note", {
      name: "Anchored to Code · Lines 2–3",
    });
    expect(note).toHaveTextContent("b c");
    expect(note).toHaveTextContent("rev abcdef01");
    unmount();

    const whole = tableAnchor({
      kind: "table",
      resource: "message:m1/table:0123456789abcdef",
      revision: "0123456789abcdef",
    });
    if (!whole) throw new Error("expected an anchor");
    render(<AnchorSummary anchor={whole} />);
    expect(
      screen.getByRole("note", { name: "Anchored to Table · Whole table" }),
    ).toHaveTextContent("rev 01234567");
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

  it("offers whole tables and moves a whole-table discussion only on request", async () => {
    const old = tableAnchor({
      kind: "table",
      resource: REPORT,
      revision: "digest-1",
    });
    if (!old) throw new Error("expected an anchor");
    const { user, send, openThread } = renderView({
      threads: [thread("t-whole", "m1", old)],
    });
    const list = screen.getByRole("list", { name: "Anchored discussions" });
    await within(list).findByText("Earlier version · moved to Whole table");
    expect(within(list).getByText("Whole table")).toBeInTheDocument();
    expect(send).not.toHaveBeenCalled();
    const report = screen.getByRole("group", { name: "Artifact report.csv" });
    const wholeReport = within(report).getByRole("button", {
      name: "Whole table",
    });
    expect(wholeReport).toHaveAttribute("aria-pressed", "false");
    expect(wholeReport).toHaveTextContent("Whole table1");

    await user.click(
      within(list).getByRole("button", { name: "Continue on current version" }),
    );
    const moved = tableAnchor({
      kind: "table",
      resource: REPORT,
      revision: "digest-2",
    });
    expect(send).toHaveBeenCalledWith({
      type: "reply",
      message_id: "m1",
      body: "Reattached from an earlier version (Whole table, revision digest-1).",
      anchor: moved,
    });
    await waitFor(() =>
      expect(openThread).toHaveBeenLastCalledWith("m1", moved),
    );

    // The message's own table: same typed anchor as its inline button.
    const own = screen.getByRole("group", { name: "Table 1" });
    await user.click(within(own).getByRole("button", { name: "Whole table" }));
    const bar = screen.getByRole("region", { name: "Current selection" });
    expect(bar).toHaveTextContent("Table · Whole table");
    expect(
      within(own).getByRole("button", { name: "Whole table" }),
    ).toHaveAttribute("aria-pressed", "true");
    await user.click(
      within(bar).getByRole("button", { name: "Discuss selection" }),
    );
    expect(openThread).toHaveBeenLastCalledWith(
      "m1",
      tableAnchor(partOfType(VIEW_MD, "table").target),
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
