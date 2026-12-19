import { describe, expect, it } from "vitest";
import { workFixture } from "./workFixtures";
import {
  isWorkRow,
  parseWorkPage,
  parseWorkWaitInspection,
  runKeyText,
} from "./workTypes";

const row = workFixture.rows[0];
const run = (id: string) => ({
  work: { runtime: "trajectory", id },
  attempt: 2,
});
const edge = {
  from: run("a"),
  to: { run: run("b") },
  kind: "agent_wait",
  detail: "awaiting reply",
};
const inspection = (graph: unknown) => ({
  ...workFixture,
  selector: { kind: "wait_graph" },
  row: null,
  wait_graph: graph,
});
const graph = {
  nodes: [
    { run: run("a"), blocked: true, waiting_on_external: false, version: 4 },
  ],
  edges: [edge, { ...edge, to: "user", kind: "question", group: 1 }],
  withheld_nodes: 2,
};

describe("work row relationship fields", () => {
  it("accepts the engine's parent, root and activity fields, including nulls", () => {
    expect(
      isWorkRow({
        ...row,
        parent_chat_id: "parent",
        root_chat_id: "root",
        last_activity_at: 10,
        last_progress_at: null,
        root: { ...row.root, presence: "missing" },
      }),
    ).toBe(true);
  });

  it("rejects malformed relationship fields instead of guessing", () => {
    expect(isWorkRow({ ...row, parent_chat_id: 7 })).toBe(false);
    expect(isWorkRow({ ...row, last_activity_at: -1 })).toBe(false);
    expect(isWorkRow({ ...row, last_progress_at: "soon" })).toBe(false);
    expect(
      isWorkRow({ ...row, root: { ...row.root, presence: "maybe" } }),
    ).toBe(false);
  });

  it("carries degraded sources and rejects a malformed list", () => {
    expect(
      parseWorkPage({
        ...workFixture,
        degraded: ["historical index unavailable"],
      })?.degraded,
    ).toEqual(["historical index unavailable"]);
    expect(parseWorkPage({ ...workFixture, degraded: [1] })).toBeNull();
  });
});

describe("parseWorkWaitInspection", () => {
  it("decodes the wait graph with its page of named rows", () => {
    const parsed = parseWorkWaitInspection(inspection(graph));
    expect(parsed?.graph.edges).toHaveLength(2);
    expect(parsed?.graph.withheld_nodes).toBe(2);
    expect(parsed?.page.rows).toHaveLength(1);
    expect(runKeyText(run("a"))).toBe("trajectory:a#2");
  });

  it("decodes a deadlock report and an incompleteness reason", () => {
    const parsed = parseWorkWaitInspection(
      inspection({
        ...graph,
        incomplete: "graph too large",
        deadlock: {
          participants: [run("a"), run("b")],
          cycle: [edge],
          closing_edge: edge,
          attempts: 3,
        },
      }),
    );
    expect(parsed?.graph.deadlock?.participants).toHaveLength(2);
    expect(parsed?.graph.incomplete).toBe("graph too large");
  });

  it("refuses answers that would read as nobody waiting", () => {
    expect(parseWorkWaitInspection(inspection(undefined))).toBeNull();
    expect(
      parseWorkWaitInspection({
        ...inspection(graph),
        selector: { kind: "work", work_id: "x" },
      }),
    ).toBeNull();
    expect(
      parseWorkWaitInspection(
        inspection({ ...graph, edges: [{ ...edge, kind: "telepathy" }] }),
      ),
    ).toBeNull();
    expect(
      parseWorkWaitInspection(
        inspection({ ...graph, edges: [{ ...edge, to: { run: 1, user: 2 } }] }),
      ),
    ).toBeNull();
    expect(
      parseWorkWaitInspection({ ...inspection(graph), returned: 9 }),
    ).toBeNull();
  });
});
