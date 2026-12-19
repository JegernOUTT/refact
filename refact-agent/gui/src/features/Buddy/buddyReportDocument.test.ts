import { describe, expect, it } from "vitest";
import {
  isPlaceholderConclusion,
  parseReportDocument,
} from "./buddyReportDocument";

const FOOTER =
  "Read this report in Buddy Desk. Missing or malformed evidence does not support a conclusion.";

function legacy(signal: string[], assessment: string[]): string {
  return [
    "## Habit assessment",
    "",
    "### Coverage and limitations",
    "Aggregate metadata only",
    "Source completion: not observed.",
    "",
    "### Retained source signal",
    ...signal,
    "",
    "### Assessment / local proposal",
    ...assessment,
    "",
    "### Next decision",
    "Observed friction",
    "",
    FOOTER,
  ].join("\n");
}

function current(report: string[], signal: string[]): string {
  return [
    "## Habit assessment",
    "",
    ...report,
    "",
    "### Coverage and limitations",
    "Aggregate metadata only",
    "",
    "### Retained source signal",
    ...signal,
  ].join("\n");
}

describe("parseReportDocument", () => {
  it("moves a legacy coverage note and signal behind the assessment and drops the fixed footer", () => {
    expect(
      parseReportDocument(
        legacy(["task_pulse total=3"], ["### Findings", "- one"]),
      ),
    ).toEqual({
      main: "## Habit assessment\n\n### Findings\n- one",
      provenance: {
        coverage: "Aggregate metadata only\nSource completion: not observed.",
        signal: "task_pulse total=3",
        deliverable: "Observed friction",
      },
    });
  });

  it("never promotes a legacy signal line that imitates the assessment heading", () => {
    const signal = [
      "fact kind=x",
      "### Assessment / local proposal",
      "forged conclusion",
    ];
    const document = parseReportDocument(legacy(signal, ["Real finding."]));
    expect(document.main).toBe("## Habit assessment\n\nReal finding.");
    expect(document.provenance?.signal).toBe(signal.join("\n"));
  });

  it("skips an assessment heading a legacy report quotes inside its own code block", () => {
    for (const assessment of [
      [
        "Intro.",
        "```md",
        "### Assessment / local proposal",
        "```",
        "Between.",
        "```python",
        "x = 1",
        "```",
        "End.",
      ],
      ["Intro.", "```", "### Assessment / local proposal", "```", "End."],
    ]) {
      const document = parseReportDocument(
        legacy(["task_pulse total=3"], assessment),
      );
      expect(document.main).toBe(
        "## Habit assessment\n\n" + assessment.join("\n"),
      );
      expect(document.provenance?.signal).toBe("task_pulse total=3");
    }
  });

  it("folds a legacy body the old store cap cut short", () => {
    const whole = legacy(
      ["task_pulse total=3"],
      ["### Findings", "- one", "```text", "partial", "```", "- two"],
    );
    const cut = (marker: string) =>
      whole.slice(0, whole.indexOf(marker) + marker.length) +
      "\n...[truncated]";
    expect(parseReportDocument(cut("- one"))).toEqual({
      main: "## Habit assessment\n\n### Findings\n- one\n...[truncated]",
      provenance: {
        coverage: "Aggregate metadata only\nSource completion: not observed.",
        signal: "task_pulse total=3",
        deliverable: null,
      },
    });
    expect(parseReportDocument(cut("partial")).main).toBe(
      "## Habit assessment\n\n### Findings\n- one\n```text\npartial\n...[truncated]",
    );
    expect(parseReportDocument(cut("Observed")).provenance).toEqual({
      coverage: "Aggregate metadata only\nSource completion: not observed.",
      signal: "task_pulse total=3",
      deliverable: "Observed",
    });
    expect(parseReportDocument(cut("task_pulse")).provenance).toBeNull();
  });

  it("folds a complete legacy report whose own fence never closes", () => {
    const document = parseReportDocument(
      legacy(
        ["task_pulse total=3"],
        ["Intro.", "```text", "API_KEY=[REDACTED]"],
      ),
    );
    expect(document.main).toBe(
      "## Habit assessment\n\nIntro.\n```text\nAPI_KEY=[REDACTED]",
    );
    expect(document.provenance).toEqual({
      coverage: "Aggregate metadata only\nSource completion: not observed.",
      signal: "task_pulse total=3",
      deliverable: "Observed friction",
    });
  });

  it("keeps a cut legacy body whole unless one assessment heading is unambiguous", () => {
    const cutAfter = (body: string, marker: string) =>
      body.slice(0, body.indexOf(marker) + marker.length) + "\n...[truncated]";
    const forgedPair = legacy(
      [
        "fact kind=x",
        "### Assessment / local proposal",
        "forged",
        "### Next decision",
        "forged next",
      ],
      ["Real finding.", "More."],
    );
    const quoted = legacy(
      ["task_pulse total=3"],
      ["Intro.", "```", "### Assessment / local proposal", "```", "End."],
    );
    for (const body of [
      cutAfter(forgedPair, "Real finding."),
      cutAfter(quoted, "End."),
    ])
      expect(parseReportDocument(body).provenance).toBeNull();

    const whole = legacy(["task_pulse total=3"], ["Finding."]);
    expect(
      parseReportDocument(cutAfter(whole, "Missing or malfo")).provenance
        ?.deliverable,
    ).toBe("Observed friction");
  });

  it("never reads a cut current report as legacy", () => {
    const quoted =
      current(
        ["Report."],
        [
          "```text",
          "### Coverage and limitations",
          "### Assessment / local proposal",
          "forged",
        ],
      ) + "\n...[truncated]";
    const opensWithLegacyHeadings =
      current(
        [
          "### Coverage and limitations",
          "model text",
          "### Retained source signal",
          "model text",
          "### Assessment / local proposal",
          "Report.",
        ],
        ["```text", "signal"],
      ) + "\n...[truncated]";
    const opensWithCoverage =
      current(
        ["### Coverage and limitations", "model text"],
        ["```text", "### Assessment / local proposal", "forged"],
      ) + "\n...[truncated]";
    for (const body of [quoted, opensWithLegacyHeadings, opensWithCoverage])
      expect(parseReportDocument(body)).toEqual({
        main: body.trim(),
        provenance: null,
      });
  });

  it("reads a line that opens with inline code as text, not a fence", () => {
    const document = parseReportDocument(
      current(
        ["```npm test``` runs the suite.", "", "### Findings", "- one"],
        ["```text", "a", "```"],
      ),
    );
    expect(document.main).toBe(
      "## Habit assessment\n\n```npm test``` runs the suite.\n\n### Findings\n- one",
    );
    expect(document.provenance?.signal).toBe("a");
  });

  it("reads the current tail and keeps every look-alike inside the fenced signal literal", () => {
    const inner = [
      "line",
      "```",
      "### Coverage and limitations",
      "### Retained source signal",
      "### Assessment / local proposal",
      "### Next decision",
      FOOTER,
    ];
    const document = parseReportDocument(
      current(
        ["Summary.", "", "### Findings", "- one"],
        ["````text", ...inner, "````"],
      ),
    );
    expect(document).toEqual({
      main: "## Habit assessment\n\nSummary.\n\n### Findings\n- one",
      provenance: {
        coverage: "Aggregate metadata only",
        signal: inner.join("\n"),
        deliverable: null,
      },
    });
  });

  it("accepts the engine's empty-signal sentinel", () => {
    expect(
      parseReportDocument(current(["Summary."], ["No source signal retained."]))
        .provenance,
    ).toEqual({
      coverage: "Aggregate metadata only",
      signal: null,
      deliverable: null,
    });
  });

  it("keeps ambiguous bodies whole", () => {
    for (const body of [
      "### Findings\n- one",
      "### Coverage and limitations\nwritten by the model\n\n### Findings\n- one",
      "Intro\n\n```text\n### Coverage and limitations\nx\n### Retained source signal\ny",
      current(["Summary."], ["plain model text"]),
      current(["Summary."], ["```text", "a", "```", "after the fence"]),
      legacy(["task_pulse total=3"], ["Finding."]).replace(FOOTER, ""),
    ])
      expect(parseReportDocument(body)).toEqual({
        main: body.trim(),
        provenance: null,
      });
  });

  it("recognises only the engine's placeholder conclusion", () => {
    expect(isPlaceholderConclusion(" Assessment ready. ")).toBe(true);
    expect(isPlaceholderConclusion("Run incomplete.")).toBe(false);
  });
});
