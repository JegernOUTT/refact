import { render, screen, within } from "@testing-library/react";
import { describe, expect, test } from "vitest";
import {
  SkillLoadDiagnosticsPanel,
  type SkillLoadDiagnostic,
} from "./SkillLoadDiagnosticsPanel";

const heading = "Why didn’t this skill load?";

describe("SkillLoadDiagnosticsPanel", () => {
  const cases: [SkillLoadDiagnostic["status"], string, RegExp][] = [
    ["found", "Found", /does not mean the skill was loaded/],
    ["not-found", "Not found", /no source was found/i],
    ["selected", "Activation requested", /may not have succeeded/],
    ["invalid", "Invalid", /did not contain a valid skill/],
    ["shadowed", "Shadowed", /another source.*takes precedence/i],
    [
      "missing-requirements",
      "Missing requirements",
      /requirements were not met/,
    ],
    ["blocked-by-policy", "Blocked by policy", /policy prevented.*loading/],
    [
      "manual-only",
      "Manual only",
      /selected manually; it won’t load automatically/,
    ],
    ["omitted-by-budget", "Omitted by budget", /left out.*available budget/],
    [
      "offered-not-selected",
      "Offered, not selected",
      /offered.*was not selected/,
    ],
    ["active", "Active", /is loaded and active/],
    ["unknown", "Unknown", /no load outcome is available/i],
  ];

  test.each(cases)("explains %s as %s", (status, label, explanation) => {
    render(
      <SkillLoadDiagnosticsPanel
        skillName="review"
        diagnostics={[{ status }]}
      />,
    );

    const region = within(
      screen.getByRole("region", { name: `${heading} review` }),
    );
    expect(region.getByRole("heading", { name: heading })).toBeTruthy();
    const row = within(within(region.getByRole("list")).getByRole("listitem"));
    expect(row.getByText(label)).toBeTruthy();
    expect(row.getByText(explanation)).toBeTruthy();
  });

  test("keeps shadowed sources separate from the active source and preserves row order", () => {
    render(
      <SkillLoadDiagnosticsPanel
        skillName="review"
        diagnostics={[
          {
            status: "active",
            source: "project",
            detail: "Selected for this chat",
          },
          { status: "shadowed", source: "user", detail: "Project source wins" },
          { status: "shadowed", source: "bundled" },
        ]}
      />,
    );

    const [winner, userCopy, bundledCopy] = screen.getAllByRole("listitem");
    expect(screen.getAllByRole("listitem")).toHaveLength(3);
    expect(within(winner).getByText("Active")).toBeTruthy();
    expect(within(winner).getByText("project")).toBeTruthy();
    expect(within(winner).getByText("Selected for this chat")).toBeTruthy();
    expect(within(userCopy).getByText("Shadowed")).toBeTruthy();
    expect(within(userCopy).getByText("user")).toBeTruthy();
    expect(within(userCopy).getByText("Project source wins")).toBeTruthy();
    expect(within(bundledCopy).getByText("Shadowed")).toBeTruthy();
    expect(within(bundledCopy).getByText("bundled")).toBeTruthy();
  });

  test("labels each panel by skill and changes the outcome when props change", () => {
    const { rerender } = render(
      <>
        <SkillLoadDiagnosticsPanel skillName="review" diagnostics={[]} />
        <SkillLoadDiagnosticsPanel
          skillName="release"
          diagnostics={[{ status: "active" }]}
        />
      </>,
    );
    const review = () =>
      within(screen.getByRole("region", { name: `${heading} review` }));
    const release = within(
      screen.getByRole("region", { name: `${heading} release` }),
    );
    expect(review().getByText("Unknown")).toBeTruthy();
    expect(
      review().getByText("No load outcome is available for this skill."),
    ).toBeTruthy();
    expect(release.getByText("Active")).toBeTruthy();

    rerender(
      <>
        <SkillLoadDiagnosticsPanel
          skillName="review"
          diagnostics={[
            { status: "missing-requirements", detail: "Tool required: git" },
          ]}
        />
        <SkillLoadDiagnosticsPanel
          skillName="release"
          diagnostics={[{ status: "active" }]}
        />
      </>,
    );
    expect(review().queryByText("Unknown")).toBeNull();
    expect(review().getByText("Missing requirements")).toBeTruthy();
    expect(review().getByText("Tool required: git")).toBeTruthy();
    expect(release.getByText("Active")).toBeTruthy();
  });

  test("distinguishes historical provider inclusion from current activation", () => {
    render(
      <SkillLoadDiagnosticsPanel
        skillName="review"
        diagnostics={[
          {
            status: "active",
            stage: "provider",
            detail: "Instructions were in the previous request.",
          },
        ]}
      />,
    );
    expect(screen.getByText("Included in request")).toBeTruthy();
    expect(screen.queryByText("This skill is loaded and active.")).toBeNull();
  });

  test("shows skill names, sources, and details literally, without HTML or Markdown rendering", () => {
    const skillName = '<img src="fixture" alt="injected">';
    const source = '<a href="https://example.com">source</a>';
    const detail =
      "<button>injected control</button>\n[details](https://example.com)";
    render(
      <SkillLoadDiagnosticsPanel
        skillName={skillName}
        diagnostics={[{ status: "invalid", source, detail }]}
      />,
    );

    const panel = screen.getByRole("region", {
      name: `${heading} ${skillName}`,
    });
    expect(within(panel).getByText(skillName)).toBeTruthy();
    expect(within(panel).getByText(source)).toBeTruthy();
    expect(panel.textContent).toContain(detail);
    expect(panel.querySelector("img, a, button")).toBeNull();
  });
});
