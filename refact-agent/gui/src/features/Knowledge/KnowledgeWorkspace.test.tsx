import { describe, it, expect, vi, beforeEach } from "vitest";
import { http, HttpResponse } from "msw";
import { server } from "../../utils/mockServer";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Provider } from "react-redux";
import { setUpStore } from "../../app/store";
import { provideSessionPermissions } from "../Auth/AuthGate/authPermissions";
import type { Config } from "../Config/configSlice";
import type { WhoamiSession } from "../../services/refact/authApi";
import { KnowledgeWorkspace } from "./KnowledgeWorkspace";
import type { MemoryGraph } from "../../services/refact/knowledgeGraphApi";

const admin = { id: "a1", username: "admin", role: "admin" } as const;
const adminSession: WhoamiSession = {
  mode: "on",
  caller: { kind: "account", account: admin },
};
const memberSession: WhoamiSession = {
  mode: "on",
  caller: { kind: "account", account: { ...admin, role: "user" } },
};

const mockGraphData: MemoryGraph = {
  nodes: [
    {
      id: "doc1",
      node_type: "doc_code",
      label: "Code Memory 1",
      title: "Code Memory 1",
      content: "Graph preview only",
      tags: ["rust", "backend"],
      created: "2024-01-10T10:00:00Z",
      file_path: "/path/to/memory1.md",
      kind: "code",
    },
    {
      id: "doc2",
      node_type: "doc_decision",
      label: "Decision Memory 2",
      title: "Decision Memory 2",

      tags: ["architecture"],
      created: "2024-01-09T10:00:00Z",
      file_path: "/path/to/memory2.md",
      kind: "decision",
    },
    {
      id: "doc3",
      node_type: "doc_preference",
      label: "Preference Memory 3",
      title: "Preference Memory 3",

      tags: ["style"],
      created: "2024-01-08T10:00:00Z",
      file_path: "/path/to/memory3.md",
      kind: "preference",
    },
    { id: "doc4", node_type: "doc_deprecated", label: "Deprecated Memory" },
    { id: "doc5", node_type: "doc_trajectory", label: "Trajectory Memory" },
    { id: "tag1", node_type: "tag", label: "Tag Node" },
  ],
  edges: [
    { source: "doc1", target: "doc2", edge_type: "relates_to" },
    { source: "doc2", target: "doc3", edge_type: "relates_to" },
    { source: "doc1", target: "tag1", edge_type: "tagged_with" },
  ],
  stats: {
    doc_count: 5,
    tag_count: 1,
    file_count: 0,
    entity_count: 0,
    edge_count: 3,
    active_docs: 3,
    deprecated_docs: 1,
    trajectory_count: 1,
  },
};

let mockGraphResponse: MemoryGraph | null = mockGraphData;
let mockIsLoading = false;
let mockError: { message: string } | null = null;
HTMLElement.prototype.hasPointerCapture = () => false;
HTMLElement.prototype.setPointerCapture = () => undefined;
HTMLElement.prototype.releasePointerCapture = () => undefined;

const graphQuery = vi.fn(() => ({
  data: mockGraphResponse,
  isLoading: mockIsLoading,
  error: mockError,
}));

vi.mock("../../services/refact/knowledgeGraphApi", async (importOriginal) => ({
  ...(await importOriginal<
    typeof import("../../services/refact/knowledgeGraphApi")
  >()),
  useGetKnowledgeGraphQuery: () => graphQuery(),
}));

interface MockNode {
  id: string;
  label: string;
}

interface MockEdge {
  source: string;
  target: string;
  edge_type: string;
}

interface MockGraphViewProps {
  nodes: MockNode[];
  edges: MockEdge[];
  onSelectId: (id: string) => void;
  isLoading: boolean;
  isActive: boolean;
}

vi.mock("./KnowledgeGraphView", () => ({
  KnowledgeGraphView: ({
    nodes,
    edges,
    onSelectId,
    isLoading,
    isActive,
  }: MockGraphViewProps) => (
    <div data-testid="graph-view">
      <div>Nodes: {nodes.length}</div>
      <div>Edges: {edges.length}</div>
      <div>Loading: {isLoading ? "yes" : "no"}</div>
      <div>Active: {isActive ? "yes" : "no"}</div>
      {nodes.map((node) => (
        <button key={node.id} onClick={() => onSelectId(node.id)}>
          {node.label}
        </button>
      ))}
    </div>
  ),
}));

function memoryListButtons() {
  return screen.queryAllByRole("button", { name: /Kind:/ });
}

async function filterByRust(user: ReturnType<typeof userEvent.setup>) {
  await user.click(screen.getByRole("button", { name: "Filter by tag" }));
  await user.click(await screen.findByRole("button", { name: "rust" }));
  await user.keyboard("{Escape}");
}

const readMemory = vi.fn(async ({ request }: { request: Request }) => {
  const { file_path } = (await request.json()) as { file_path: string };
  return HttpResponse.json({ content: `Document body for ${file_path}` });
});

function renderWorkspace(
  session?: WhoamiSession,
  host: Config["host"] = "web",
) {
  const store = setUpStore({
    config: { host, lspPort: 8001, themeProps: { appearance: "dark" } },
  });
  const workspace = (current?: WhoamiSession) => (
    <Provider store={store}>
      {current ? (
        provideSessionPermissions(current, <KnowledgeWorkspace />)
      ) : (
        <KnowledgeWorkspace />
      )}
    </Provider>
  );
  const view = render(workspace(session));
  return (current: WhoamiSession) => view.rerender(workspace(current));
}

describe("KnowledgeWorkspace", () => {
  beforeEach(() => {
    graphQuery.mockClear();
    readMemory.mockClear();
    server.use(http.post("*/v1/knowledge/read-memory", readMemory));
    mockGraphResponse = mockGraphData;
    mockIsLoading = false;
    mockError = null;
  });

  it("lets members filter and select memories in both tabs using only current graph details", async ({
    onTestFinished,
  }) => {
    const user = userEvent.setup();
    const requests = vi.spyOn(globalThis, "fetch");
    onTestFinished(() => {
      requests.mockRestore();
    });
    const rerender = renderWorkspace(memberSession);
    expect(
      screen.getByRole("combobox", { name: "Sort memories" }),
    ).toBeEnabled();
    await filterByRust(user);
    expect(memoryListButtons()).toHaveLength(1);
    const card = screen.getByRole("button", { name: /Code Memory 1/ });
    await user.click(card);
    expect(card).toHaveAttribute("aria-pressed", "true");
    const details = within(
      screen.getByRole("dialog", { name: "Code Memory 1" }),
    );
    expect(details.getByText("Graph preview only")).toBeInTheDocument();
    expect(details.getByText("Tags: rust, backend")).toBeInTheDocument();
    expect(details.getByText("Kind: code")).toBeInTheDocument();
    expect(details.getByText("File: /path/to/memory1.md")).toBeInTheDocument();
    expect(details.queryByRole("textbox")).not.toBeInTheDocument();
    expect(details.getAllByRole("button")).toHaveLength(1);
    mockGraphResponse = {
      ...mockGraphData,
      nodes: mockGraphData.nodes.map((node) =>
        node.id === "doc1" ? { ...node, content: undefined } : node,
      ),
    };
    rerender(memberSession);
    expect(details.queryByText("Graph preview only")).not.toBeInTheDocument();
    expect(
      details.getByText(/Full content is unavailable/),
    ).toBeInTheDocument();
    expect(
      details.queryByRole("button", { name: "Retry" }),
    ).not.toBeInTheDocument();
    await user.click(
      details.getByRole("button", { name: "Close memory details" }),
    );
    await user.click(screen.getByRole("button", { name: "Clear" }));
    await user.click(screen.getByRole("tab", { name: "Graph" }));
    expect(screen.getByText("3 linked memories")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Rebuild links" }),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Decision Memory 2" }));
    const fromGraph = within(
      screen.getByRole("dialog", { name: "Decision Memory 2" }),
    );
    expect(fromGraph.getByText("Tags: architecture")).toBeInTheDocument();
    expect(
      fromGraph.getByText(/Full content is unavailable/),
    ).toBeInTheDocument();
    expect(fromGraph.queryByRole("textbox")).not.toBeInTheDocument();
    expect(fromGraph.getAllByRole("button")).toHaveLength(1);
    await user.keyboard("{Escape}");
    await user.click(screen.getByRole("tab", { name: "Memories" }));
    expect(
      screen.getByRole("button", { name: /Decision Memory 2/, pressed: true }),
    ).toBeInTheDocument();
    expect(readMemory).not.toHaveBeenCalled();
    expect(requests).not.toHaveBeenCalled();
  });

  it("shows projected Superseded memories without offering restores or posting full reads", async ({
    onTestFinished,
  }) => {
    const user = userEvent.setup();
    const requests = vi.spyOn(globalThis, "fetch");
    onTestFinished(() => {
      requests.mockRestore();
    });
    mockGraphResponse = {
      ...mockGraphData,
      superseded: [
        {
          id: "old",
          node_type: "doc_deprecated",
          label: "Earlier policy",
          file_path: "/old.md",
          content: "Projected earlier rule",
          has_source: true,
        },
      ],
    };
    renderWorkspace(memberSession);
    expect(screen.queryByText("Earlier policy")).not.toBeInTheDocument();
    await user.click(screen.getByRole("tab", { name: "Superseded" }));
    expect(screen.queryByText(/restore it/i)).not.toBeInTheDocument();
    await user.click(screen.getByText("Evidence"));
    const sheet = within(
      screen.getByRole("dialog", { name: "Earlier policy" }),
    );
    expect(sheet.getByText("Projected earlier rule")).toBeVisible();
    expect(sheet.queryByRole("textbox")).not.toBeInTheDocument();
    expect(sheet.getAllByRole("button")).toHaveLength(1);
    expect(
      sheet.getByRole("button", { name: "Close memory details" }),
    ).toBeEnabled();
    expect(readMemory).not.toHaveBeenCalled();
    expect(requests).not.toHaveBeenCalled();
  });

  it("does not subscribe or show memories for an unauthenticated session", () => {
    renderWorkspace({ mode: "on", caller: { kind: "unauthenticated" } });
    expect(screen.getByRole("alert")).toHaveTextContent(/access to Knowledge/);
    expect(screen.queryByRole("tab")).not.toBeInTheDocument();
    expect(graphQuery).not.toHaveBeenCalled();
  });

  it.each([
    ["owner", { mode: "on", caller: { kind: "owner", account: admin } }, "web"],
    ["admin", adminSession, "web"],
    [
      "mode off",
      { mode: "off", caller: { kind: "owner", account: null } },
      "web",
    ],
    ["IDE", memberSession, "vscode"],
  ] as const)(
    "keeps full reads, editing and relinking for %s",
    async (_, session, host) => {
      const user = userEvent.setup();
      renderWorkspace(session, host);
      await user.click(screen.getByRole("button", { name: /Code Memory 1/ }));
      const body = await screen.findByDisplayValue(
        "Document body for /path/to/memory1.md",
      );
      expect(readMemory).toHaveBeenCalledOnce();
      await user.type(body, "!");
      expect(screen.getByRole("button", { name: "Save" })).toBeEnabled();
      expect(screen.getByRole("button", { name: "Delete" })).toBeEnabled();
      await user.click(
        screen.getByRole("button", { name: "Close memory details" }),
      );
      await user.click(screen.getByRole("tab", { name: "Graph" }));
      expect(
        screen.getByRole("button", { name: "Rebuild links" }),
      ).toBeEnabled();
    },
  );

  it("retires the editor and confirmation on demotion instead of projecting a private draft", async () => {
    const user = userEvent.setup();
    const rerender = renderWorkspace(adminSession);
    await user.click(screen.getByRole("button", { name: /Code Memory 1/ }));
    const body = await screen.findByDisplayValue(
      "Document body for /path/to/memory1.md",
    );
    await user.type(body, "private draft");
    await user.click(screen.getByRole("button", { name: "Delete" }));
    expect(screen.getByRole("button", { name: "Archive" })).toBeEnabled();
    rerender(memberSession);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(screen.queryByDisplayValue(/private draft/)).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /Code Memory 1/ }));
    expect(screen.getByText("Graph preview only")).toBeInTheDocument();
    expect(
      screen.queryByText(/private draft|Document body/),
    ).not.toBeInTheDocument();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(readMemory).toHaveBeenCalledOnce();
    rerender(adminSession);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("aborts a pending full read on demotion", async ({ onTestFinished }) => {
    const user = userEvent.setup();
    let release: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    onTestFinished(() => release());
    const read = vi.fn(async ({ request }: { request: Request }) => {
      await pending;
      return HttpResponse.json({ content: `Late body for ${request.url}` });
    });
    server.use(http.post("*/v1/knowledge/read-memory", read));
    const rerender = renderWorkspace(adminSession);
    await user.click(screen.getByRole("button", { name: /Decision Memory 2/ }));
    await waitFor(() => expect(read).toHaveBeenCalledOnce());
    expect(screen.getByText("Loading memory content...")).toBeInTheDocument();
    const signal = read.mock.calls[0][0].request.signal;
    expect(signal.aborted).toBe(false);
    rerender(memberSession);
    expect(signal.aborted).toBe(true);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: /Decision Memory 2/ }));
    expect(screen.getByText(/Full content is unavailable/)).toBeInTheDocument();
    expect(read).toHaveBeenCalledOnce();
  });

  it("renders memories in the Memories tab and graph in the Graph tab", async () => {
    const user = userEvent.setup();
    renderWorkspace();

    expect(screen.getByRole("tab", { name: "Memories" })).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: "Graph" })).toBeInTheDocument();
    expect(memoryListButtons()).toHaveLength(3);
    expect(
      screen.queryByPlaceholderText("Memory content..."),
    ).not.toBeInTheDocument();
    expect(screen.queryByTestId("graph-view")).not.toBeInTheDocument();

    await user.click(screen.getByRole("tab", { name: "Graph" }));

    expect(screen.getByTestId("graph-view")).toBeInTheDocument();
    expect(screen.getByText("Active: yes")).toBeInTheDocument();
    expect(memoryListButtons()).toHaveLength(0);
  });

  it("filters out deprecated and trajectory nodes", () => {
    renderWorkspace();

    expect(memoryListButtons()).toHaveLength(3);
    expect(screen.queryByText("Deprecated Memory")).not.toBeInTheDocument();
    expect(screen.queryByText("Trajectory Memory")).not.toBeInTheDocument();
  });

  it("computes linked IDs correctly", () => {
    renderWorkspace();

    expect(screen.getAllByLabelText("Linked in graph")).toHaveLength(3);
  });

  it("shows only linked nodes in graph", async () => {
    const user = userEvent.setup();
    renderWorkspace();

    await user.click(screen.getByRole("tab", { name: "Graph" }));

    const graphView = screen.getByTestId("graph-view");
    expect(graphView).toHaveTextContent("Nodes: 3");
    expect(graphView).toHaveTextContent("Edges: 2");
  });

  it("syncs selection between list and editor", async () => {
    const user = userEvent.setup();
    renderWorkspace();

    expect(readMemory).not.toHaveBeenCalled();
    const card = screen.getByRole("button", { name: /Code Memory 1/i });
    await user.click(card);

    expect(card).toHaveAttribute("aria-pressed", "true");
    expect(
      await screen.findByDisplayValue("Code Memory 1"),
    ).toBeInTheDocument();
    expect(
      screen.getByDisplayValue("Document body for /path/to/memory1.md"),
    ).toBeInTheDocument();
    expect(readMemory).toHaveBeenCalledTimes(1);
  });

  it("never opens an editor with a blank body after a failed explicit read", async () => {
    const user = userEvent.setup();
    server.use(
      http.post(
        "*/v1/knowledge/read-memory",
        () => new HttpResponse(null, { status: 404 }),
      ),
    );
    renderWorkspace();
    await user.click(screen.getByRole("button", { name: /Code Memory 1/i }));
    expect(
      await screen.findByText("Failed to load memory content"),
    ).toBeInTheDocument();
    expect(
      screen.queryByPlaceholderText("Memory content..."),
    ).not.toBeInTheDocument();
    server.use(http.post("*/v1/knowledge/read-memory", readMemory));
    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(
      await screen.findByDisplayValue("Document body for /path/to/memory1.md"),
    ).toBeInTheDocument();
  });

  it("updates editor when a different memory is opened", async () => {
    const user = userEvent.setup();
    renderWorkspace();

    await user.click(screen.getByRole("button", { name: /Code Memory 1/i }));
    expect(
      await screen.findByDisplayValue("Code Memory 1"),
    ).toBeInTheDocument();

    await user.click(
      screen.getByRole("button", { name: "Close memory details" }),
    );
    expect(
      screen.queryByPlaceholderText("Memory content..."),
    ).not.toBeInTheDocument();

    await user.click(
      screen.getByRole("button", { name: /Decision Memory 2/i }),
    );
    expect(
      await screen.findByDisplayValue("Decision Memory 2"),
    ).toBeInTheDocument();
  });

  it("closes the details sheet when a memory is deleted", async () => {
    const user = userEvent.setup();
    renderWorkspace();

    await user.click(screen.getByRole("button", { name: /Code Memory 1/i }));
    expect(
      await screen.findByDisplayValue("Code Memory 1"),
    ).toBeInTheDocument();

    const remove = vi.fn(() => HttpResponse.json({ success: true }));
    server.use(http.post("*/v1/knowledge/delete-memory", remove));
    await user.click(screen.getByRole("button", { name: "Delete" }));
    await user.click(
      screen.getByRole("button", { name: "Permanently Delete" }),
    );
    await waitFor(() => expect(remove).toHaveBeenCalledOnce());

    expect(
      screen.queryByPlaceholderText("Memory content..."),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { pressed: true }),
    ).not.toBeInTheDocument();
    expect(memoryListButtons()).toHaveLength(3);
  });

  it("sorts memories by tag count", async () => {
    const user = userEvent.setup();
    renderWorkspace();

    await user.click(screen.getByRole("combobox", { name: "Sort memories" }));
    await user.click(screen.getByRole("option", { name: "Tag count" }));

    expect(
      memoryListButtons().map(
        (button) => within(button).getByText(/Memory/).textContent,
      ),
    ).toEqual(["Code Memory 1", "Decision Memory 2", "Preference Memory 3"]);
  });

  it("sorts memories by title", async () => {
    const user = userEvent.setup();
    mockGraphResponse = {
      ...mockGraphData,
      nodes: [
        {
          id: "doc-z",
          node_type: "doc_code",
          label: "Zebra Memory",
          title: "Zebra Memory",

          tags: [],
          created: "2024-01-10T10:00:00Z",
          kind: "code",
        },
        {
          id: "doc-a",
          node_type: "doc_code",
          label: "Alpha Memory",
          title: "Alpha Memory",

          tags: [],
          created: "2024-01-09T10:00:00Z",
          kind: "code",
        },
      ],
      edges: [],
    };
    renderWorkspace();

    await user.click(screen.getByRole("combobox", { name: "Sort memories" }));
    await user.click(screen.getByRole("option", { name: "Title" }));

    expect(
      memoryListButtons().map(
        (button) => within(button).getByText(/Memory/).textContent,
      ),
    ).toEqual(["Alpha Memory", "Zebra Memory"]);
  });

  it("filters memories and graph by selected tags", async () => {
    const user = userEvent.setup();
    renderWorkspace();

    await filterByRust(user);

    expect(memoryListButtons()).toHaveLength(1);
    expect(
      screen.getByRole("button", { name: /Code Memory 1/i }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: /Decision Memory 2/i }),
    ).not.toBeInTheDocument();

    await user.click(screen.getByRole("tab", { name: "Graph" }));

    expect(screen.getByTestId("graph-view")).toHaveTextContent("Nodes: 0");
    expect(screen.getByTestId("graph-view")).toHaveTextContent("Edges: 0");
  });

  it("clears selected tag filters", async () => {
    const user = userEvent.setup();
    renderWorkspace();

    await filterByRust(user);
    expect(memoryListButtons()).toHaveLength(1);

    await user.click(screen.getByRole("button", { name: "Clear" }));

    expect(memoryListButtons()).toHaveLength(3);
  });

  it("shows error state when graph fails to load", () => {
    mockError = { message: "Failed to fetch" };
    renderWorkspace();

    expect(
      screen.getByText("Failed to load knowledge graph"),
    ).toBeInTheDocument();
  });

  it("handles empty graph data", async () => {
    const user = userEvent.setup();
    mockGraphResponse = {
      nodes: [],
      edges: [],
      stats: {
        doc_count: 0,
        tag_count: 0,
        file_count: 0,
        entity_count: 0,
        edge_count: 0,
        active_docs: 0,
        deprecated_docs: 0,
        trajectory_count: 0,
      },
    };
    renderWorkspace();

    expect(memoryListButtons()).toHaveLength(0);
    expect(screen.getByText("No memories to display")).toBeInTheDocument();

    await user.click(screen.getByRole("tab", { name: "Graph" }));

    expect(screen.getByText("Nodes: 0")).toBeInTheDocument();
    expect(screen.getByText("Edges: 0")).toBeInTheDocument();
  });

  it("converts graph nodes to memory records", () => {
    renderWorkspace();

    expect(screen.getAllByText("Code Memory 1").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Decision Memory 2").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Preference Memory 3").length).toBeGreaterThan(
      0,
    );
  });

  it('includes plain "doc" node type (without underscore)', () => {
    mockGraphResponse = {
      nodes: [
        {
          id: "doc1",
          node_type: "doc",
          label: "Plain Doc Memory",
          title: "Plain Doc Memory",

          tags: ["test"],
          created: "2024-01-10T10:00:00Z",
          file_path: "/path/to/plain.md",
          kind: "code",
        },
        {
          id: "doc2",
          node_type: "doc_code",
          label: "Code Memory",
          title: "Code Memory",

          tags: ["test"],
          created: "2024-01-10T10:00:00Z",
          file_path: "/path/to/code.md",
          kind: "code",
        },
      ],
      edges: [{ source: "doc1", target: "doc2", edge_type: "relates_to" }],
      stats: {
        doc_count: 2,
        tag_count: 0,
        file_count: 0,
        entity_count: 0,
        edge_count: 1,
        active_docs: 2,
        deprecated_docs: 0,
        trajectory_count: 0,
      },
    };

    renderWorkspace();

    expect(memoryListButtons()).toHaveLength(2);
    expect(screen.getAllByText("Plain Doc Memory").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Code Memory").length).toBeGreaterThan(0);
  });

  it("shows a loading state in the Memories tab while loading", () => {
    mockIsLoading = true;
    renderWorkspace();

    expect(screen.getByText("Loading memories...")).toBeInTheDocument();
    expect(memoryListButtons()).toHaveLength(0);
  });

  it("excludes isolated (unlinked) memories from the graph", async () => {
    const user = userEvent.setup();
    mockGraphResponse = {
      nodes: [
        {
          id: "docA",
          node_type: "doc_code",
          label: "Linked A",
          title: "Linked A",

          tags: [],
          created: "2024-01-10T10:00:00Z",
          kind: "code",
        },
        {
          id: "docB",
          node_type: "doc_code",
          label: "Linked B",
          title: "Linked B",

          tags: [],
          created: "2024-01-09T10:00:00Z",
          kind: "code",
        },
        {
          id: "docC",
          node_type: "doc_code",
          label: "Isolated C",
          title: "Isolated C",

          tags: [],
          created: "2024-01-08T10:00:00Z",
          kind: "code",
        },
      ],
      edges: [{ source: "docA", target: "docB", edge_type: "relates_to" }],
      stats: {
        doc_count: 3,
        tag_count: 0,
        file_count: 0,
        entity_count: 0,
        edge_count: 1,
        active_docs: 3,
        deprecated_docs: 0,
        trajectory_count: 0,
      },
    };
    renderWorkspace();

    expect(memoryListButtons()).toHaveLength(3);

    await user.click(screen.getByRole("tab", { name: "Graph" }));

    expect(screen.getByTestId("graph-view")).toHaveTextContent("Nodes: 2");
    expect(screen.getByTestId("graph-view")).toHaveTextContent("Edges: 1");
    expect(screen.queryByText("Isolated C")).not.toBeInTheDocument();
  });

  it("rebuilds memory links from the graph tab", async () => {
    server.use(
      http.post("*/v1/knowledge/relink-memories", () =>
        HttpResponse.json({ docs_scanned: 0, docs_updated: 0, links_added: 0 }),
      ),
    );
    const user = userEvent.setup();
    renderWorkspace();

    await user.click(screen.getByRole("tab", { name: "Graph" }));
    await user.click(screen.getByRole("button", { name: "Rebuild links" }));

    expect(
      await screen.findByText(/Linked 0 connections across 0 memories/i),
    ).toBeInTheDocument();
  });
});
