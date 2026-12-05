import { fireEvent, render, screen, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import {
  StagedSkillReviewPanel,
  type StagedSkillReviewSnapshot,
} from "./StagedSkillReviewPanel";

const snapshot: StagedSkillReviewSnapshot = {
  name: "Project checks",
  provenance: {
    source: "https://example.test/project-checks",
    revision: "revision-1",
  },
  digest: `sha256:${"0123456789abcdef".repeat(4)}`,
  prerequisites: [
    { name: "Runtime ≥ 20", status: "missing", detail: "Version 18 found" },
    { name: "Build tools", status: "unknown" },
    { name: "Git", status: "met" },
  ],
  inventory: {
    scripts: [{ path: "scripts/check.sh", preview: { text: "echo hello\n" } }],
    hooks: [{ path: "hooks/pre-check.sh" }],
    manifests: [{ path: "tools.yaml", preview: { text: "tools: []\n" } }],
  },
  change: {
    kind: "update",
    destructive: true,
    removedFiles: ["scripts/old.sh", "obsolete.yaml"],
    changedFiles: ["scripts/check.sh"],
    addedFiles: ["scripts/new.sh"],
  },
  audit: { label: "Reviewed", issuer: "Example Audit Group" },
};

describe("StagedSkillReviewPanel", () => {
  it("shows changed files and declared entrypoints without suggesting a grant", () => {
    render(
      <StagedSkillReviewPanel
        snapshot={{
          ...snapshot,
          inventory: {
            ...snapshot.inventory,
            tools: [
              {
                id: "fixture/check@v1",
                entrypoint: "missing.py",
                entrypoint_present: false,
              },
            ],
          },
          inlineHooks: ["PreToolUse"],
        }}
      />,
    );
    const changes = screen.getByRole("list", {
      name: "Files that will change",
    });
    expect(within(changes).getByText("scripts/check.sh")).toBeTruthy();
    const additions = screen.getByRole("list", {
      name: "Files that will be added",
    });
    expect(within(additions).getByText("scripts/new.sh")).toBeTruthy();
    const tools = screen.getByRole("list", {
      name: "Declared tool entrypoints",
    });
    expect(within(tools).getByText("fixture/check@v1")).toBeTruthy();
    expect(within(tools).getByText(/Missing from snapshot/)).toBeTruthy();
    expect(screen.getByText("PreToolUse")).toBeTruthy();
  });
  it("identifies the snapshot and separately labels prerequisite states and file types", () => {
    render(<StagedSkillReviewPanel snapshot={snapshot} />);

    const panel = within(
      screen.getByRole("region", {
        name: "Staged skill review: Project checks",
      }),
    );
    expect(
      panel.getByRole("heading", { name: "Provenance", level: 3 }),
    ).toBeTruthy();
    expect(panel.getByText(snapshot.provenance.source)).toBeTruthy();
    expect(panel.getByText("revision-1")).toBeTruthy();
    expect(panel.getByText(snapshot.digest)).toBeTruthy();

    const prerequisites = panel.getByRole("list", { name: "Prerequisites" });
    expect(
      within(prerequisites)
        .getAllByRole("listitem")
        .map((row) => row.textContent),
    ).toEqual([
      "Runtime ≥ 20 — Missing: Version 18 found",
      "Build tools — Unknown (not verified)",
      "Git — Met",
    ]);
    expect(
      within(panel.getByRole("list", { name: "Scripts" })).getByText(
        "scripts/check.sh",
      ),
    ).toBeTruthy();
    expect(
      within(panel.getByRole("list", { name: "Manifests" })).getByText(
        "tools.yaml",
      ),
    ).toBeTruthy();
    expect(
      within(panel.getByRole("list", { name: "Hooks" })).getByRole("listitem")
        .textContent,
    ).toBe("hooks/pre-check.sh — Preview unavailable");
  });

  it("warns about removal and treats the audit badge only as an attributed claim", () => {
    render(<StagedSkillReviewPanel snapshot={snapshot} />);

    expect(screen.getByText("Proposed update")).toBeTruthy();
    expect(screen.getByText("Destructive update.")).toBeTruthy();
    const removals = screen.getByRole("list", {
      name: "Files that will be removed",
    });
    expect(
      within(removals)
        .getAllByRole("listitem")
        .map((row) => row.textContent),
    ).toEqual(["scripts/old.sh", "obsolete.yaml"]);
    const attribution = screen.getByText(
      "Reported by Example Audit Group. This audit claim does not grant permission or replace approval.",
    );
    expect(within(attribution).getByText("Reviewed")).toBeTruthy();
    expect(
      screen.queryByRole("button", { name: /install|approve|run|update/i }),
    ).toBeNull();
    expect(screen.queryAllByRole("link")).toEqual([]);
  });

  it("warns about destructive overwrites even when no files are removed", () => {
    const { rerender } = render(
      <StagedSkillReviewPanel
        snapshot={{
          ...snapshot,
          change: { kind: "update", destructive: true, removedFiles: [] },
        }}
      />,
    );

    expect(screen.getByText("Destructive update.")).toBeTruthy();
    expect(screen.getByText("No files are listed for removal.")).toBeTruthy();

    rerender(
      <StagedSkillReviewPanel
        snapshot={{
          ...snapshot,
          change: { kind: "update", destructive: false, removedFiles: [] },
        }}
      />,
    );
    expect(screen.queryByText("Destructive update.")).toBeNull();
  });

  it("shows honest empty states for an install with no audit or listed files", () => {
    render(
      <StagedSkillReviewPanel
        headingLevel={3}
        snapshot={{
          name: "Local skill",
          provenance: { source: "Local folder" },
          digest: "sha256:local",
          prerequisites: [],
          inventory: { scripts: [], hooks: [], manifests: [] },
          change: { kind: "install" },
        }}
      />,
    );

    expect(
      screen.getByRole("heading", { name: /Local skill/, level: 3 }),
    ).toBeTruthy();
    expect(
      screen.getByRole("heading", { name: "File inventory", level: 4 }),
    ).toBeTruthy();
    expect(screen.getByText("Proposed install")).toBeTruthy();
    expect(screen.getByText("No prerequisites listed.")).toBeTruthy();
    expect(screen.getAllByText("None listed.")).toHaveLength(3);
    expect(screen.queryByText("Revision")).toBeNull();
    expect(screen.queryByText("Update impact")).toBeNull();
    expect(screen.queryByText(/audit claim/)).toBeNull();
  });

  it("exposes a native disclosure and replaces stale content when the digest changes", () => {
    const { rerender } = render(<StagedSkillReviewPanel snapshot={snapshot} />);
    const summary = within(screen.getByRole("list", { name: "Scripts" }))
      .getByText("scripts/check.sh")
      .closest("summary");
    if (!summary) throw new Error("Expected a native preview disclosure");
    expect(summary.parentElement?.hasAttribute("open")).toBe(false);
    fireEvent.click(summary);
    expect(summary.parentElement?.hasAttribute("open")).toBe(true);

    rerender(
      <StagedSkillReviewPanel
        snapshot={{
          ...snapshot,
          digest: "sha256:new-digest",
          inventory: {
            ...snapshot.inventory,
            scripts: [
              { path: "scripts/check.sh", preview: { text: "echo changed" } },
            ],
          },
        }}
      />,
    );
    expect(screen.queryByText(snapshot.digest)).toBeNull();
    expect(screen.getByText("sha256:new-digest")).toBeTruthy();
    expect(screen.queryByText("echo hello")).toBeNull();
    expect(
      screen.getByText("echo changed").closest("details")?.hasAttribute("open"),
    ).toBe(false);
  });

  it("renders inert plain text and signals both caller and display truncation", () => {
    const markup =
      '<img src="https://example.test/image"> [run](javascript:noop())';
    const longLine = "x".repeat(4095) + "🔍 omitted";
    const crlfLines = Array.from({ length: 81 }, (_, i) => `Line ${i + 1}`);
    const { container } = render(
      <StagedSkillReviewPanel
        snapshot={{
          ...snapshot,
          inventory: {
            scripts: [
              { path: "script.sh", preview: { text: markup, truncated: true } },
            ],
            hooks: [{ path: "hook.sh", preview: { text: longLine } }],
            manifests: [
              { path: "tools.yaml", preview: { text: crlfLines.join("\r\n") } },
            ],
          },
        }}
      />,
    );

    const previews = container.querySelectorAll("pre > code");
    expect(Array.from(previews, (preview) => preview.textContent)).toEqual([
      markup,
      "x".repeat(4095),
      crlfLines.slice(0, 80).join("\r\n"),
    ]);
    expect(container.querySelector("img, a, script")).toBeNull();
    expect(
      screen.getAllByText("Preview truncated. The full file is not shown."),
    ).toHaveLength(3);
  });
});
