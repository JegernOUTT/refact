import { afterEach, describe, expect, it } from "vitest";
import { act } from "react-dom/test-utils";
import { fireEvent, screen, waitFor, within } from "../../../utils/test-utils";
import { causalPageFixture } from "../../../services/refact/causalFixtures";
import { encodeVariant } from "../../../services/refact/eventBus/variant";
import { workFixture } from "../../../services/refact/workFixtures";
import type { WorkPage, WorkRow } from "../../../services/refact/workTypes";
import {
  coordinationBusFixture,
  renderOnBus,
} from "./coordinationBusTestFixture";
import {
  peekSupervisionRequest,
  resetSupervisionRequests,
} from "./supervisionNavigation";
import { workWaitVariant } from "./useWorkWaitGraph";
import { WorkPanel } from "./WorkPanel";

afterEach(() => resetSupervisionRequests());

const base = workFixture.rows[0];
const worktree = (id: string, branch: string) => ({
  id,
  kind: "worktree" as const,
  project: "project",
  path: `/wt/${id}`,
  branch,
});
const row = (id: string, patch: Partial<WorkRow> = {}): WorkRow => ({
  ...base,
  key: { runtime: "trajectory", id },
  title: `Work ${id}`,
  chat_id: id,
  ...patch,
});
const page = (rows: WorkRow[], patch: Partial<WorkPage> = {}): WorkPage => ({
  ...workFixture,
  rows,
  total: rows.length,
  returned: rows.length,
  generated_at_ms: 10 * 60_000,
  ...patch,
});

type Bus = ReturnType<typeof coordinationBusFixture>;
const subscribed = (bus: Bus) =>
  bus.controls.flatMap((control) => control.replace ?? []);
const subscribedTopics = (bus: Bus) =>
  subscribed(bus).map((key) =>
    [key.topic, key.scope.kind === "project" ? key.scope.variant : undefined]
      .filter(Boolean)
      .join(" "),
  );

const parser = row("parser", {
  title: "Refactor parser",
  state: "failed",
  attention: true,
  root: worktree("one", "feature/parser"),
  observed_files: ["/wt/one/src/shared.ts"],
  updated_at_ms: 8 * 60_000,
});
const docs = row("docs", {
  title: "Update docs",
  state: "running",
  root: worktree("two", "docs"),
  declared_files: ["src/shared.ts"],
  observed_files: ["/wt/two/src/shared.ts"],
  observed_reads: ["/wt/two/README.md"],
  updated_at_ms: 9 * 60_000,
});

const list = () => screen.getByRole("region", { name: "Project work" });

describe("Project work investigation", () => {
  it("searches and filters the loaded page without claiming other pages", async () => {
    coordinationBusFixture([
      { topic: "work.overview", payload: page([parser, docs], { total: 5 }) },
    ]);
    renderOnBus(<WorkPanel />);
    expect(await screen.findByText("Refactor parser")).toBeInTheDocument();
    expect(screen.getByText("Ended with a failure")).toBeInTheDocument();
    expect(screen.getByText("In progress")).toBeInTheDocument();

    fireEvent.change(
      screen.getByRole("searchbox", { name: "Search loaded work" }),
      {
        target: { value: "feature/parser" },
      },
    );
    expect(screen.queryByText("Update docs")).not.toBeInTheDocument();
    expect(screen.getByText(/Showing 1 of 2 loaded rows/)).toHaveTextContent(
      "Search and filters cover this page only.",
    );

    fireEvent.change(screen.getByRole("searchbox"), {
      target: { value: "nothing-like-this" },
    });
    expect(screen.getByText("No loaded work matches")).toBeInTheDocument();
    expect(screen.queryByText("No observed work")).not.toBeInTheDocument();

    fireEvent.change(screen.getByRole("searchbox"), { target: { value: "" } });
    const filters = screen.getByRole("group", { name: "Filter by outcome" });
    const active = within(filters).getByRole("button", { name: "Active 1" });
    fireEvent.click(active);
    expect(active).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByText("Update docs")).toBeInTheDocument();
    expect(screen.queryByText("Refactor parser")).not.toBeInTheDocument();
    fireEvent.click(
      within(filters).getByRole("button", { name: "Attention 1" }),
    );
    expect(screen.getByText("Refactor parser")).toBeInTheDocument();
    expect(screen.queryByText("Update docs")).not.toBeInTheDocument();
  });

  it("shows cross-worktree file sharing as a merge candidate, not a git conflict", async () => {
    coordinationBusFixture([
      { topic: "work.overview", payload: page([parser, docs]) },
    ]);
    renderOnBus(<WorkPanel />);
    const overlaps = await screen.findAllByLabelText("File overlap");
    expect(overlaps.map((node) => node.textContent)).toEqual([
      "Shares 1 file with other work",
      "Shares 1 file with other work",
    ]);
    fireEvent.click(
      screen.getAllByRole("button", { name: "Show shared files" })[0],
    );
    expect(screen.getByRole("radio", { name: "Files" })).toBeChecked();
    const matrix = screen.getByRole("region", { name: "File activity matrix" });
    const shared = within(matrix)
      .getByText("src/shared.ts")
      .closest("li") as HTMLElement;
    expect(within(shared).getByText("2 checkouts")).toBeInTheDocument();
    expect(shared).toHaveTextContent(
      "a merge-time conflict candidate, not a lock and not a detected git conflict",
    );
    expect(
      within(shared).queryByText(/same checkout/i),
    ).not.toBeInTheDocument();
    const touchers = within(shared).getByRole("list", {
      name: "Work touching src/shared.ts",
    });
    expect(within(touchers).getByText("Update docs")).toBeInTheDocument();
    expect(within(touchers).getAllByText("Wrote")).toHaveLength(2);
    expect(within(touchers).getByText("Intends")).toBeInTheDocument();
    expect(within(matrix).queryByText("README.md")).not.toBeInTheDocument();
    fireEvent.click(
      within(matrix).getByRole("button", { name: "Show files of all work" }),
    );
    expect(within(matrix).getByText("README.md")).toBeInTheDocument();
  });

  it("keeps withheld rows out of the matrix and investigation", async () => {
    coordinationBusFixture([
      {
        topic: "work.overview",
        payload: page([
          row("hidden", { title: undefined, disclosure: "withheld" }),
          docs,
        ]),
      },
    ]);
    renderOnBus(<WorkPanel />);
    await screen.findByText("Work withheld by privacy policy");
    expect(screen.getAllByRole("button", { name: "Investigate" })).toHaveLength(
      1,
    );
    fireEvent.click(screen.getByRole("radio", { name: "Files" }));
    expect(
      screen.getByText("1 withheld row is not included."),
    ).toBeInTheDocument();
  });

  it("closes an open investigation when disclosure changes, even for the same work key", async () => {
    const bus = coordinationBusFixture([
      { topic: "work.overview", payload: page([parser]) },
    ]);
    renderOnBus(<WorkPanel onNavigate={() => undefined} />);
    fireEvent.click(await screen.findByRole("button", { name: "Investigate" }));
    const evidence = () =>
      screen.queryByRole("list", { name: "Evidence ladder" });
    expect(evidence()).toBeInTheDocument();
    const open = () =>
      screen.queryByRole("button", { name: "Open trajectory" });
    expect(open()).toBeEnabled();
    const updated = {
      ...parser,
      title: "Parser update",
      disclosure: "full" as const,
    };
    act(() =>
      bus.push({
        topic: "work.overview",
        payload: page([updated], { seq: 2 }),
      }),
    );
    await screen.findByText("Parser update");
    expect(evidence()).toBeInTheDocument();
    const hidden = row("parser", { title: undefined, disclosure: "withheld" });
    act(() =>
      bus.push({ topic: "work.overview", payload: page([hidden], { seq: 3 }) }),
    );
    await screen.findByText("Work withheld by privacy policy");
    expect(evidence()).not.toBeInTheDocument();
    expect(open()).not.toBeInTheDocument();
    act(() =>
      bus.push({ topic: "work.overview", payload: page([parser], { seq: 4 }) }),
    );
    expect(
      await screen.findByRole("button", { name: "Investigate" }),
    ).toHaveAttribute("aria-expanded", "false");
    expect(evidence()).not.toBeInTheDocument();
    expect(open()).toBeEnabled();
  });

  it("only links disclosed trajectories in the spawn tree", async () => {
    const child = row("child", {
      parent_chat_id: "parser",
      disclosure: "withheld",
      title: undefined,
    });
    coordinationBusFixture([
      { topic: "work.overview", payload: page([parser, child]) },
    ]);
    renderOnBus(<WorkPanel onNavigate={() => undefined} />);
    fireEvent.click(await screen.findByRole("radio", { name: "Relations" }));
    const spawn = within(
      screen.getByRole("region", { name: "Spawn relationships" }),
    );
    expect(
      spawn.getByText("Work withheld by privacy policy"),
    ).toBeInTheDocument();
    expect(
      spawn.getByRole("button", { name: "Open trajectory of Refactor parser" }),
    ).toBeEnabled();
    expect(
      spawn.queryByRole("button", { name: /Open trajectory of Work withheld/ }),
    ).not.toBeInTheDocument();
  });

  it("loads the wait graph only on request and names both ends of each wait", async () => {
    const run = (id: string) => ({
      work: { runtime: "trajectory", id },
      attempt: 1,
    });
    const child = row("child", {
      title: "Child work",
      parent_chat_id: "parser",
    });
    const bus = coordinationBusFixture([
      { topic: "work.overview", payload: page([parser, docs, child]) },
      {
        topic: "work.overview",
        variant: workWaitVariant,
        payload: {
          ...page([]),
          selector: { kind: "wait_graph" },
          row: null,
          wait_graph: {
            nodes: [
              {
                run: run("parser"),
                blocked: true,
                waiting_on_external: false,
                version: 1,
              },
              {
                run: run("docs"),
                blocked: true,
                waiting_on_external: false,
                version: 1,
              },
            ],
            edges: [
              {
                from: run("parser"),
                to: { run: run("docs") },
                kind: "agent_wait",
                detail: "await reply",
              },
              {
                from: run("docs"),
                to: { run: run("parser") },
                kind: "child",
                detail: "",
              },
            ],
            withheld_nodes: 1,
            deadlock: {
              participants: [run("parser"), run("docs")],
              cycle: [],
              closing_edge: {
                from: run("docs"),
                to: { run: run("parser") },
                kind: "child",
                detail: "",
              },
              attempts: 2,
            },
          },
        },
      },
    ]);
    renderOnBus(<WorkPanel />);
    await screen.findByText("Refactor parser");
    fireEvent.click(screen.getByRole("radio", { name: "Relations" }));
    const spawn = screen.getByRole("region", { name: "Spawn relationships" });
    const parentNode = within(spawn)
      .getByText("Refactor parser")
      .closest("li") as HTMLElement;
    expect(within(parentNode).getByText("Child work")).toBeInTheDocument();
    expect(subscribedTopics(bus)).toEqual(["work.overview"]);

    fireEvent.click(screen.getByRole("button", { name: "Load wait graph" }));
    const graph = await screen.findByRole("region", { name: "Wait graph" });
    expect(subscribedTopics(bus)).toContain(`work.overview ${workWaitVariant}`);
    expect(
      within(graph).getByText(/Deadlock detected among 2 runs/),
    ).toHaveTextContent("Refactor parser, Update docs");
    expect(
      within(graph).getByText(/1 run is withheld by your privacy policy/),
    ).toBeInTheDocument();
    const waits = within(graph).getAllByRole("listitem");
    expect(waits[0]).toHaveTextContent(
      "Refactor parser waits for a reply from Update docs",
    );
    expect(waits[0]).toHaveAttribute("data-deadlock", "true");
    expect(waits[0]).toHaveTextContent("await reply");

    fireEvent.click(screen.getByRole("radio", { name: "Timeline" }));
    const inFlight = screen.getByRole("list", { name: "Current waits" });
    expect(within(inFlight).getAllByRole("listitem")).toHaveLength(2);
    const timeline = screen.getByRole("region", { name: "Activity timeline" });
    const events = within(timeline).getAllByRole("listitem");
    expect(events[0]).toHaveTextContent("1 min before snapshot");
    expect(events[0]).toHaveTextContent("Update docs");
  });

  it("reports an unreadable wait graph instead of an empty one", async () => {
    coordinationBusFixture([
      { topic: "work.overview", payload: page([parser]) },
      {
        topic: "work.overview",
        variant: workWaitVariant,
        payload: { ...page([]), selector: { kind: "wait_graph" } },
      },
    ]);
    renderOnBus(<WorkPanel />);
    await screen.findByText("Refactor parser");
    fireEvent.click(screen.getByRole("radio", { name: "Relations" }));
    fireEvent.click(screen.getByRole("button", { name: "Load wait graph" }));
    expect(
      await screen.findByText(/The wait graph is unavailable/),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/No visible run is waiting/),
    ).not.toBeInTheDocument();
  });

  it("builds the evidence ladder from the row, then from the board on request", async () => {
    const boardRow = row("agent", {
      title: "Implement API",
      kind: "board_agent",
      state: "completed",
      task_id: "task-1",
      card_id: "card-2",
      declared_files: ["src/api.ts"],
      root: worktree("three", "agent/api"),
    });
    const card = {
      title: "",
      column: "done",
      priority: "P1",
      depends_on: [] as string[],
      instructions: "",
      assignee: null,
      agent_chat_id: null,
      status_updates: [],
      final_report: null,
      created_at: "",
      started_at: null,
      completed_at: null,
      target_files: [],
    };
    const bus = coordinationBusFixture([
      { topic: "work.overview", payload: page([boardRow]) },
      {
        topic: "task.board",
        resource_id: "task-1",
        payload: {
          schema_version: 1,
          rev: 4,
          columns: [],
          cards: [
            { ...card, id: "card-1", title: "Design schema" },
            {
              ...card,
              id: "card-2",
              title: "Implement API",
              depends_on: ["card-1"],
              final_report_structured: { success: true },
              verifier_report: {
                passed: false,
                classification: "verification_failed",
              },
            },
          ],
        },
      },
      {
        topic: "workspace.worktrees",
        payload: {
          list: {
            project_hash: "p",
            source_workspace_root: "/p",
            worktrees: [],
          },
          summary: {
            worktrees: [
              {
                id: "three",
                branch_merged: false,
                status: {
                  path_exists: true,
                  is_git_worktree: true,
                  dirty: false,
                  staged_count: 0,
                  unstaged_count: 0,
                  untracked_count: 0,
                },
                conflicted: false,
                changed_files: 3,
              },
            ],
          },
        },
      },
    ]);
    const view = renderOnBus(<WorkPanel />);
    await screen.findByText("Implement API");
    fireEvent.click(screen.getByRole("button", { name: "Investigate" }));
    const ladder = screen.getByRole("list", { name: "Evidence ladder" });
    const step = (id: string) => ladder.querySelector(`[data-step="${id}"]`);
    expect(step("intent")).toHaveAttribute("data-status", "recorded");
    expect(step("run")).toHaveTextContent("Finishing is not verification.");
    expect(step("verifier")).toHaveTextContent("Board evidence not loaded.");
    expect(step("merge")).toHaveTextContent("Merge state not loaded.");
    expect(subscribedTopics(bus)).toEqual(["work.overview"]);

    fireEvent.click(
      screen.getByRole("button", { name: "Load board evidence" }),
    );
    await waitFor(() =>
      expect(step("verifier")).toHaveAttribute("data-status", "failed"),
    );
    expect(step("report")).toHaveTextContent("not independent verification");
    expect(step("finalized")).toHaveTextContent("Not finalized");
    expect(
      within(
        screen.getByRole("group", { name: "Board dependencies" }),
      ).getByText("Design schema · Done"),
    ).toBeInTheDocument();
    expect(
      subscribed(bus).some(
        (key) =>
          key.topic === "task.board" &&
          key.scope.kind === "project" &&
          key.scope.resource_id === "task-1",
      ),
    ).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: "Check merge state" }));
    await waitFor(() =>
      expect(step("merge")).toHaveAttribute("data-status", "pending"),
    );
    expect(step("merge")).toHaveTextContent(
      "Branch ancestry in the base was not confirmed; 3 changed files.",
    );

    fireEvent.click(screen.getByRole("button", { name: "Open task board" }));
    expect(
      view.store.getState().tasksUI.openTasks.map((task) => task.id),
    ).toContain("task-1");
  });

  it("offers Causality only for events the recorded trace returned", async () => {
    const child = row("child", {
      title: "Spawned helper",
      parent_chat_id: "parent",
    });
    const bus = coordinationBusFixture([
      { topic: "work.overview", payload: page([child]) },
      {
        topic: "work.causal",
        variant: encodeVariant("work-trace", { root: "spawn:child" }),
        payload: {
          ...causalPageFixture,
          root: "spawn:child",
          events: [
            {
              event_id: "spawn:child",
              seq: 5,
              kind: "spawn",
              scope: "child",
              work: { runtime: "trajectory", id: "child" },
              causes: [{ event: "delivery:m" }],
              recorded_at_ms: 2_000,
            },
            {
              event_id: "delivery:m",
              seq: 4,
              kind: "delivery",
              scope: "parent",
              work: { runtime: "trajectory", id: "parent" },
              causes: ["unknown"],
              recorded_at_ms: 1_000,
            },
          ],
          total: 2,
          returned: 2,
          replay: { ...causalPageFixture.replay, root: "spawn:child" },
        },
      },
    ]);
    renderOnBus(<WorkPanel />);
    await screen.findByText("Spawned helper");
    fireEvent.click(screen.getByRole("button", { name: "Investigate" }));
    expect(subscribedTopics(bus)).toEqual(["work.overview"]);
    fireEvent.click(
      screen.getByRole("button", { name: "Look up recorded causes" }),
    );
    const chain = await screen.findByRole("region", {
      name: "Recorded spawn chain",
    });
    expect(chain).toHaveTextContent(
      "This chain is incomplete: 1 cause could not be resolved",
    );
    const steps = within(chain).getAllByRole("listitem");
    expect(steps[0]).toHaveTextContent("Delivery");
    expect(steps[0]).toHaveTextContent("Trajectory not on this page");
    expect(steps[1]).toHaveTextContent("Spawned helper");
    act(() => {
      fireEvent.click(
        within(steps[0]).getByRole("button", { name: "Open in Causality" }),
      );
    });
    expect(peekSupervisionRequest()).toMatchObject({
      view: "causal",
      eventId: "delivery:m",
    });
  });

  it("says so when no spawn event was recorded instead of linking a guess", async () => {
    coordinationBusFixture([
      {
        topic: "work.overview",
        payload: page([row("child", { parent_chat_id: "parent" })]),
      },
      {
        topic: "work.causal",
        variant: encodeVariant("work-trace", { root: "spawn:child" }),
        payload: {
          ...causalPageFixture,
          root: "spawn:child",
          events: [],
          total: 0,
          returned: 0,
          complete: false,
          gaps: ["spawn:child"],
          gap_count: 1,
        },
      },
    ]);
    renderOnBus(<WorkPanel />);
    await screen.findByText("Work child");
    fireEvent.click(screen.getByRole("button", { name: "Investigate" }));
    fireEvent.click(
      screen.getByRole("button", { name: "Look up recorded causes" }),
    );
    expect(
      await screen.findByText(/No spawn event is recorded for this work/),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Open in Causality" }),
    ).not.toBeInTheDocument();
    expect(peekSupervisionRequest()).toBeNull();
  });

  it("routes attention rows to the Attention queue and reports coverage gaps", async () => {
    coordinationBusFixture([
      {
        topic: "work.overview",
        payload: page([parser], {
          degraded: ["historical index unavailable"],
          provenance_truncated: true,
          omitted_provenance_records: 4,
        }),
      },
    ]);
    renderOnBus(<WorkPanel />);
    expect(await screen.findByLabelText("Coverage gaps")).toHaveTextContent(
      "Some sources could not be read: historical index unavailable. File provenance was truncated; 4 records were omitted.",
    );
    fireEvent.click(
      screen.getByRole("button", { name: "Open Attention queue" }),
    );
    expect(peekSupervisionRequest()).toMatchObject({ view: "attention" });
    expect(list()).toBeInTheDocument();
  });
});
