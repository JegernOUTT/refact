import { describe, expect, it } from "vitest";
import {
  dropInvalidOptionals,
  isPythonWorkspace,
  parsePythonWorkspace,
} from "./pythonWorkspace";

import { workspaceExample } from "./pythonWorkspace.fixture";
describe("Python workspace guard", () => {
  it("accepts and caps oversized lists with truncation flags", () => {
    const oversized = {
      ...workspaceExample,
      session: {
        ...workspaceExample.session,
        variables: Array.from(
          { length: 501 },
          () => workspaceExample.session.variables[0],
        ),
      },
      artifacts: Array.from(
        { length: 501 },
        () => workspaceExample.artifacts[0],
      ),
      runs: Array.from({ length: 501 }, () => workspaceExample.runs[0]),
    };
    expect(isPythonWorkspace(oversized)).toBe(true);
    const result = parsePythonWorkspace(oversized, "chat-a");
    if (!result) throw new Error("Missing workspace projection");
    expect(result.session.variables).toHaveLength(500);
    expect(result.artifacts).toHaveLength(500);
    expect(result.runs).toHaveLength(500);
    expect(result.session.variables_truncated).toBe(true);
    expect(result.artifacts_truncated).toBe(true);
    expect(result.runs_truncated).toBe(true);
    expect(oversized.runs).toHaveLength(501);
  });
  it("accepts unfinished runs with null finish time", () =>
    expect(
      isPythonWorkspace({
        ...workspaceExample,
        runs: [{ ...workspaceExample.runs[0], finished_at_ms: null }],
      }),
    ).toBe(true));
  it("accepts the contract", () =>
    expect(isPythonWorkspace(workspaceExample)).toBe(true));
  it.each([
    null,
    {},
    { ...workspaceExample, schema: 2 },
    { ...workspaceExample, session: { ...workspaceExample.session, live: 1 } },
    { ...workspaceExample, artifacts: [{ path: "x" }] },
    { ...workspaceExample, disk: { workspace_bytes: -1, quota_bytes: 0 } },
  ])("rejects malformed responses", (value) =>
    expect(isPythonWorkspace(value)).toBe(false),
  );
  it("drops invalid optional fields instead of rejecting the workspace", () => {
    const value = dropInvalidOptionals({
      ...workspaceExample,
      session: {
        ...workspaceExample.session,
        variables_total: null,
        last_run_restored: "yes",
      },
      runs: [
        { ...workspaceExample.runs[0], description: null, code_preview: 3 },
      ],
    });
    expect(isPythonWorkspace(value)).toBe(true);
    const workspace = value as typeof workspaceExample & {
      runs: Record<string, unknown>[];
    };
    expect("description" in workspace.runs[0]).toBe(false);
    expect("variables_total" in workspace.session).toBe(false);
    expect(
      isPythonWorkspace(
        dropInvalidOptionals({
          ...workspaceExample,
          runs: [{ ...workspaceExample.runs[0], description: "ok" }],
        }),
      ),
    ).toBe(true);
  });
  it("strips display content and previews without discarding usable workspace metadata", () => {
    const value = parsePythonWorkspace(
      {
        ...workspaceExample,
        runs: [
          {
            ...workspaceExample.runs[0],
            code_preview: "private code",
            description: "A run description",
            displays_total: 3,
            llm_calls: -1,
            engine_changes: null,
          },
        ],
        displays: [{ kind: "markdown", text: "private output" }],
        displays_truncated: true,
      },
      "chat-a",
    );
    expect(value?.runs).toEqual([
      {
        ...workspaceExample.runs[0],
        description: "A run description",
        displays_total: 3,
      },
    ]);
    expect(value?.session.variables).toEqual([
      { name: "answer", type_name: "int" },
    ]);
    expect(value?.artifacts).toEqual(workspaceExample.artifacts);
    expect(value).not.toHaveProperty("displays");
    expect(value).not.toHaveProperty("displays_truncated");
  });
  it("keeps read_only and variables_unknown only as booleans", () => {
    const valid = {
      ...workspaceExample,
      session: { ...workspaceExample.session, variables_unknown: true },
      runs: [{ ...workspaceExample.runs[0], read_only: true }],
    };
    expect(isPythonWorkspace(dropInvalidOptionals(valid))).toBe(true);
    expect(
      parsePythonWorkspace(valid, "chat-a")?.session.variables_unknown,
    ).toBe(true);
    expect(parsePythonWorkspace(valid, "chat-a")?.runs[0].read_only).toBe(true);
    const invalid = dropInvalidOptionals({
      ...workspaceExample,
      session: { ...workspaceExample.session, variables_unknown: "yes" },
      runs: [{ ...workspaceExample.runs[0], read_only: 1 }],
    }) as typeof workspaceExample & {
      runs: Record<string, unknown>[];
      session: Record<string, unknown>;
    };
    expect(isPythonWorkspace(invalid)).toBe(true);
    expect("read_only" in invalid.runs[0]).toBe(false);
    expect("variables_unknown" in invalid.session).toBe(false);
    expect(
      isPythonWorkspace({
        ...workspaceExample,
        runs: [{ ...workspaceExample.runs[0], read_only: "yes" }],
      }),
    ).toBe(false);
  });
  it("does not expose a workspace for a different chat", () => {
    expect(parsePythonWorkspace(workspaceExample, "chat-b")).toBeUndefined();
  });
});
