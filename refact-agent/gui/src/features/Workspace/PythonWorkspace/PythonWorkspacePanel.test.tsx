import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { coreBusFixture } from "../../../__tests__/coreBusFixture";
import type { AppStore } from "../../../app/store";
import {
  startEventBus,
  stopEventBus,
} from "../../../services/refact/eventBus/store";
import { activityTestConfig } from "../activitySse.fixture";
import {
  cleanup,
  render as renderWithStore,
  screen,
  waitFor,
  within,
} from "../../../utils/test-utils";
import { act } from "react-dom/test-utils";
import { server } from "../../../utils/mockServer";
import { workspaceExample } from "../../../services/refact/pythonWorkspace.fixture";
import { PythonWorkspacePanel } from "./PythonWorkspacePanel";
import * as openFileHook from "../../../hooks/useOpenFileInApp";
import { READ_ONLY_NOTE } from "../../../components/ChatContent/ToolCard/ReadOnlyChip";

const SECTIONS_KEY = "refact.pythonWorkspace.sections";

const projection = (payload: unknown) => ({
  topic: "python.workspace" as const,
  chat_id: "chat-a",
  payload,
});
let frames: NonNullable<Parameters<typeof coreBusFixture>[0]>;
let bus: ReturnType<typeof coreBusFixture>;
const stores = new Set<AppStore>();

function serve(patch: Record<string, unknown> = {}) {
  frames.splice(0, 1, projection({ ...workspaceExample, ...patch }));
}

function render(element: Parameters<typeof renderWithStore>[0]) {
  const view = renderWithStore(element, {
    preloadedState: { config: activityTestConfig },
  });
  stores.add(view.store);
  void act(() => view.store.dispatch(startEventBus()));
  return view;
}

function variables(count: number) {
  return Array.from({ length: count }, (_, index) => ({
    name: `var_${String(index).padStart(3, "0")}`,
    type_name: "int",
    preview: String(index),
  }));
}

const runsSection = () => screen.findByRole("region", { name: "Recent runs" });

beforeEach(() => {
  window.localStorage.removeItem(SECTIONS_KEY);
  frames = [];
  serve();
  bus = coreBusFixture(frames);
  server.use(...bus.handlers);
});
afterEach(() => {
  cleanup();
  for (const store of stores) store.dispatch(stopEventBus());
  stores.clear();
  bus.close();
  vi.restoreAllMocks();
  document.body.querySelectorAll("[data-python-run-id]").forEach((node) => {
    node.remove();
  });
});

describe("PythonWorkspacePanel", () => {
  it("orders sections Session, Recent runs, Artifacts, Variables and shows storage", async () => {
    render(<PythonWorkspacePanel chatId="chat-a" />);
    await runsSection();
    const names = screen
      .getAllByRole("region")
      .map((node) => node.getAttribute("aria-label"))
      .filter((name) => name !== "Python workspace");
    expect(names).toEqual(["Session", "Recent runs", "Artifacts", "Variables"]);
    expect(
      screen.getByRole("button", { name: "Recent runs · 1" }),
    ).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("Storage · 2 KB of 4 KB")).toBeInTheDocument();
    expect(
      screen.getByRole("progressbar", { name: "Workspace storage usage" }),
    ).toHaveAttribute("value", "2048");
  });
  it.each([
    ["completed", "Completed"],
    ["failed", "Failed"],
    ["cancelled", "Stopped"],
    ["finished", "Completed"],
  ])(
    "keeps terminal %s status without a finish timestamp",
    async (status, label) => {
      serve({
        runs: [{ ...workspaceExample.runs[0], status, finished_at_ms: null }],
      });
      render(<PythonWorkspacePanel chatId="chat-a" />);
      const section = await runsSection();
      expect(section).toHaveTextContent(
        new RegExp(
          `${label} · duration unavailable · .+ · 2 calls · background`,
        ),
      );
      expect(section).not.toHaveTextContent("Running");
    },
  );
  it("shows a live run as Background and offers it from the session", async () => {
    serve({
      session: { ...workspaceExample.session, status: "background" },
      runs: [
        {
          ...workspaceExample.runs[0],
          status: "background",
          finished_at_ms: null,
          description: "Wait for a slow job",
        },
      ],
    });
    render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await runsSection();
    expect(section).toHaveTextContent(/Background · .+ · 2 calls/);
    expect(section).not.toHaveTextContent("· background");
    const session = screen.getByRole("region", { name: "Session" });
    expect(session).toHaveTextContent("Wait for a slow job");
    expect(
      within(session).getByRole("button", { name: "Show in chat" }),
    ).toBeInTheDocument();
  });
  it("titles runs by description or ID without exposing source previews", async () => {
    serve({
      runs: [
        {
          ...workspaceExample.runs[0],
          run_id: "a",
          started_at_ms: 3,
          description: "Count TODOs",
        },
        {
          ...workspaceExample.runs[0],
          run_id: "b",
          started_at_ms: 2,
          code_preview: "x = 1",
        },
        { ...workspaceExample.runs[0], run_id: "c", started_at_ms: 1 },
      ],
    });
    render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await runsSection();
    const rows = within(section).getAllByRole("listitem");
    expect(
      rows.map((row) => row.firstElementChild?.firstChild?.textContent),
    ).toEqual(["Count TODOs", "Run b", "Run c"]);
  });
  it("shows five runs newest first with Show all", async () => {
    serve({
      runs: Array.from({ length: 7 }, (_, index) => ({
        ...workspaceExample.runs[0],
        run_id: `run-${index}`,
        started_at_ms: 1700000000000 + index,
      })),
    });
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await runsSection();
    expect(within(section).getAllByRole("listitem")).toHaveLength(5);
    expect(within(section).getAllByRole("listitem")[0]).toHaveTextContent(
      "Run run-6",
    );
    await view.user.click(
      within(section).getByRole("button", { name: "Show all 7 runs" }),
    );
    expect(within(section).getAllByRole("listitem")).toHaveLength(7);
  });
  it("makes the run row Show in chat only when its card is rendered", async () => {
    const scroll = vi.fn();
    const cardNode = document.createElement("section");
    cardNode.setAttribute("data-python-run-id", "run-one");
    cardNode.scrollIntoView = scroll;
    document.body.appendChild(cardNode);
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await runsSection();
    const row = within(section).getByTitle("Show in chat");
    expect(row).not.toHaveAttribute("aria-disabled");
    await view.user.click(row);
    expect(scroll).toHaveBeenCalled();
    cardNode.remove();
  });
  it("offers only usable run actions in the menu", async () => {
    const openFile = vi.fn();
    vi.spyOn(openFileHook, "useOpenFileInApp").mockReturnValue({
      openFile,
      canOpen: true,
    });
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await runsSection();
    expect(
      within(section).getByTitle("This run's card is not loaded in the chat"),
    ).toHaveAttribute("aria-disabled", "true");
    await view.user.click(
      within(section).getByRole("button", { name: /^Actions for/ }),
    );
    await view.user.click(
      await screen.findByRole("menuitem", { name: "Open code" }),
    );
    expect(openFile).toHaveBeenCalledWith({
      path: "/python/runs/run-one/code.py",
    });
  });
  it("hides open actions when the host cannot open files", async () => {
    vi.spyOn(openFileHook, "useOpenFileInApp").mockReturnValue({
      openFile: vi.fn(),
      canOpen: false,
    });
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await runsSection();
    await view.user.click(
      within(section).getByRole("button", { name: /^Actions for/ }),
    );
    expect(
      await screen.findByRole("menuitem", { name: "Copy run ID" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("menuitem", { name: "Open code" })).toBeNull();
    expect(screen.queryByRole("menuitem", { name: "Open output" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Open chart.png" })).toBeNull();
  });
  it("shows artifacts basename first and opens them", async () => {
    const openFile = vi.fn();
    vi.spyOn(openFileHook, "useOpenFileInApp").mockReturnValue({
      openFile,
      canOpen: true,
    });
    serve({
      artifacts: [
        {
          ...workspaceExample.artifacts[0],
          path: "/python/artifacts/charts/chart.png",
          rel_path: "charts/chart.png",
        },
      ],
    });
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    const artifacts = await screen.findByRole("region", { name: "Artifacts" });
    expect(artifacts).toHaveTextContent("chart.pngcharts1 KB");
    await view.user.click(
      within(artifacts).getByRole("button", { name: "Open chart.png" }),
    );
    expect(openFile).toHaveBeenCalledWith({
      path: "/python/artifacts/charts/chart.png",
    });
  });
  it("shows variable names and types without exposing preview values", async () => {
    serve({
      session: {
        ...workspaceExample.session,
        variables: [
          { name: "answer", type_name: "int", preview: "private value" },
        ],
      },
    });
    render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await screen.findByRole("region", { name: "Variables" });
    expect(within(section).getByRole("listitem")).toHaveTextContent(
      "answerint",
    );
    expect(section).not.toHaveTextContent("private value");
    expect(
      within(section).queryByRole("button", { name: /answer/ }),
    ).toBeNull();
  });
  it("collapses many variables, filters loaded ones and explains the cap", async () => {
    serve({
      session: {
        ...workspaceExample.session,
        variables: variables(200),
        variables_truncated: true,
        variables_total: 230,
      },
    });
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    const toggle = await screen.findByRole("button", {
      name: "Variables · 230",
    });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    await view.user.click(toggle);
    const section = screen.getByRole("region", { name: "Variables" });
    expect(section).toHaveTextContent(
      "200 of 230 variables loaded. Filtering searches loaded variables only.",
    );
    expect(section.querySelectorAll("li")).toHaveLength(12);
    await view.user.type(
      within(section).getByRole("searchbox", { name: "Filter variables" }),
      "var_1",
    );
    expect(section.querySelectorAll("li")).toHaveLength(12);
    await view.user.click(
      within(section).getByRole("button", {
        name: "Show all 100 loaded variables",
      }),
    );
    expect(section.querySelectorAll("li")).toHaveLength(100);
  });
  it("remembers section state", async () => {
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    await view.user.click(
      await screen.findByRole("button", { name: "Artifacts · 1" }),
    );
    view.unmount();
    render(<PythonWorkspacePanel chatId="chat-a" />);
    expect(
      await screen.findByRole("button", { name: "Artifacts · 1" }),
    ).toHaveAttribute("aria-expanded", "false");
  });
  it("labels the session from what the engine reports", async () => {
    const cases: [Record<string, unknown>, string][] = [
      [{ live: true }, "Live session"],
      [{ live: true, last_run_restored: true }, "Restored from disk"],
      [{ live: false, state_persisted: true }, "Saved on disk, not loaded"],
      [{ live: false, state_persisted: false }, "No saved state"],
    ];
    for (const [session, label] of cases) {
      serve({ session: { ...workspaceExample.session, ...session } });
      const view = render(<PythonWorkspacePanel chatId="chat-a" />);
      expect(await screen.findByText(label)).toBeInTheDocument();
      view.unmount();
    }
  });
  it("resnapshots only on explicit Refresh, not on window focus", async () => {
    const resetKeys = () =>
      bus.controls.flatMap((control) => control.reset ?? []);
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    await runsSection();
    expect(bus.requests).toHaveLength(1);
    expect(resetKeys()).toHaveLength(0);
    void act(() => window.dispatchEvent(new Event("focus")));
    await view.user.click(screen.getByRole("button", { name: "Refresh" }));
    await waitFor(() =>
      expect(resetKeys()).toEqual([
        {
          topic: "python.workspace",
          scope: {
            kind: "project",
            project_id: "project-test",
            chat_id: "chat-a",
          },
        },
      ]),
    );
    expect(bus.requests).toHaveLength(1);
  });
  it("ticks relative times once a minute without requesting a new projection", async () => {
    let now = 1700000000000 + 60_000;
    const clock = vi.spyOn(Date, "now").mockImplementation(() => now);
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    try {
      render(<PythonWorkspacePanel chatId="chat-a" />);
      const section = await runsSection();
      const time = section.querySelector("time");
      expect(time).toHaveTextContent("1m ago");
      expect(time?.getAttribute("title")).toMatch(/2023/);
      now += 2 * 60_000;
      act(() => {
        vi.advanceTimersByTime(60_000);
      });
      expect(section.querySelector("time")).toHaveTextContent("3m ago");
      expect(bus.requests).toHaveLength(1);
      expect(
        bus.controls.flatMap((control) => control.reset ?? []),
      ).toHaveLength(0);
    } finally {
      vi.useRealTimers();
      clock.mockRestore();
    }
  });
  it("shows the empty state", async () => {
    serve({ exists: false });
    render(<PythonWorkspacePanel chatId="chat-a" />);
    expect(await screen.findByText("No script runs yet")).toBeInTheDocument();
    expect(
      screen.getByText(
        "This chat's session, runs and artifacts will appear here.",
      ),
    ).toBeInTheDocument();
  });
  it("shows no focused chat", () => {
    render(<PythonWorkspacePanel chatId={null} />);
    expect(
      screen.getByText("Focus a chat to see its script workspace"),
    ).toBeInTheDocument();
  });
  it("shows errors with Try again", async () => {
    frames.splice(0, 1, {
      ...projection({ code: "unavailable" }),
      type: "unavailable",
    });
    render(<PythonWorkspacePanel chatId="chat-a" />);
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Couldn't load workspace");
    expect(
      within(alert).getByRole("button", { name: "Try again" }),
    ).toBeInTheDocument();
  });
  it("keeps the filter while it has text after the list shrinks", async () => {
    serve({
      session: { ...workspaceExample.session, variables: variables(20) },
    });
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    await view.user.click(
      await screen.findByRole("button", { name: "Variables · 20" }),
    );
    const section = screen.getByRole("region", { name: "Variables" });
    await view.user.type(
      within(section).getByRole("searchbox", { name: "Filter variables" }),
      "var_01",
    );
    act(() =>
      bus.push({
        ...projection({
          ...workspaceExample,
          session: { ...workspaceExample.session, variables: variables(5) },
        }),
        type: "delta",
      }),
    );
    await waitFor(() =>
      expect(
        screen.getByRole("button", { name: "Variables · 5" }),
      ).toBeInTheDocument(),
    );
    const field = within(
      screen.getByRole("region", { name: "Variables" }),
    ).getByRole("searchbox", { name: "Filter variables" });
    await view.user.clear(field);
    expect(
      within(screen.getByRole("region", { name: "Variables" })).queryByRole(
        "searchbox",
      ),
    ).toBeNull();
    expect(
      screen.getByRole("region", { name: "Variables" }).querySelectorAll("li"),
    ).toHaveLength(5);
  });
  it("enables Show in chat for a card that appears after the panel mounted", async () => {
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await runsSection();
    const row = within(section).getByTitle(
      "This run's card is not loaded in the chat",
    );
    expect(row).toHaveAttribute("aria-disabled", "true");
    const cardNode = document.createElement("section");
    cardNode.setAttribute("data-python-run-id", "run-one");
    const scroll = vi.fn();
    cardNode.scrollIntoView = scroll;
    document.body.appendChild(cardNode);
    await view.user.hover(row);
    expect(row).not.toHaveAttribute("aria-disabled");
    await view.user.click(row);
    expect(scroll).toHaveBeenCalled();
  });
  it("hides open actions for a run ID that is not a plain name", async () => {
    vi.spyOn(openFileHook, "useOpenFileInApp").mockReturnValue({
      openFile: vi.fn(),
      canOpen: true,
    });
    serve({ runs: [{ ...workspaceExample.runs[0], run_id: "../../x" }] });
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await runsSection();
    await view.user.click(
      within(section).getByRole("button", { name: /^Actions for/ }),
    );
    expect(
      await screen.findByRole("menuitem", { name: "Copy run ID" }),
    ).toBeInTheDocument();
    expect(screen.queryByRole("menuitem", { name: "Open code" })).toBeNull();
  });
  it("marks read-only runs with the card's chip and its tooltip", async () => {
    serve({
      runs: [
        {
          ...workspaceExample.runs[0],
          run_id: "a",
          started_at_ms: 2,
          read_only: true,
        },
        { ...workspaceExample.runs[0], run_id: "b", started_at_ms: 1 },
      ],
    });
    const view = render(<PythonWorkspacePanel chatId="chat-a" />);
    const section = await runsSection();
    const [readOnly, writable] = within(section).getAllByRole("listitem");
    const chip = within(readOnly).getByText("Read-only").closest("[tabindex]");
    if (!(chip instanceof HTMLElement)) throw new Error("no focusable chip");
    expect(chip).toHaveAttribute("tabindex", "0");
    expect(within(writable).queryByText("Read-only")).toBeNull();
    expect(
      within(readOnly).getByRole("button", { name: /^Run a/ }),
    ).not.toContainElement(chip);
    await view.user.hover(chip);
    expect(await screen.findByRole("tooltip")).toHaveTextContent(
      READ_ONLY_NOTE,
    );
  });
  it("says the variables could not be listed instead of an empty list", async () => {
    serve({
      session: {
        ...workspaceExample.session,
        variables: [],
        variables_unknown: true,
      },
    });
    render(<PythonWorkspacePanel chatId="chat-a" />);
    const toggle = await screen.findByRole("button", { name: "Variables" });
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    const section = screen.getByRole("region", { name: "Variables" });
    expect(section).toHaveTextContent("Variables could not be listed");
    expect(section).not.toHaveTextContent("No variables");
    expect(section).not.toHaveTextContent("0");
  });
  it("keeps the loaded variables under the note when the list is not known to be whole", async () => {
    serve({
      session: { ...workspaceExample.session, variables_unknown: true },
    });
    render(<PythonWorkspacePanel chatId="chat-a" />);
    await screen.findByRole("button", { name: "Variables" });
    const section = screen.getByRole("region", { name: "Variables" });
    expect(section).toHaveTextContent("Some variables could not be listed");
    expect(within(section).getByRole("listitem")).toHaveTextContent(
      "answerint",
    );
  });
  it("does not expose display content in the workspace panel", async () => {
    serve({ displays: [{ kind: "markdown", text: "private output" }] });
    render(<PythonWorkspacePanel chatId="chat-a" />);
    await runsSection();
    expect(screen.queryByRole("region", { name: "Displays" })).toBeNull();
    expect(screen.queryByText("private output")).toBeNull();
  });
  it("adds model calls and displays to the run meta", async () => {
    serve({
      runs: [
        {
          ...workspaceExample.runs[0],
          status: "completed",
          calls_total: 14,
          llm_calls: 12,
          displays_total: 3,
          engine_changes: 2,
        },
      ],
    });
    const section = await (async () => {
      render(<PythonWorkspacePanel chatId="chat-a" />);
      return runsSection();
    })();
    expect(section).toHaveTextContent(
      /2 calls · 12 model calls · 3 displays · 2 engine changes · background/,
    );
  });
});
