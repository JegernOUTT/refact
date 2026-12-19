import { describe, expect, it } from "vitest";
import { isInertReportDiagram } from "./BuddyArtifactBodyText";

const nodes = (prefix: string, count: number) =>
  Array.from({ length: count }, (_, index) => `${prefix}${index + 1}`);
const linkLines = (count: number) =>
  `flowchart TD\n${nodes("n", count)
    .map((node, index) => `  ${node} --> n${index + 2}`)
    .join("\n")}`;
const LINKS = [
  "-->",
  "---",
  "==>",
  "===",
  "-.->",
  "-.-",
  ".->",
  ".-",
  "--o",
  "o--o",
  "<-->",
  "~~~",
];

describe("isInertReportDiagram", () => {
  it("accepts the chart kinds reports ask for", () => {
    for (const source of [
      'pie title Runs\n"ok" : 3\n"failed" : 1',
      'xychart-beta\n  x-axis [Mon, Tue]\n  y-axis "Runs" 0 --> 9\n  bar [3, 5]',
      "xychart\n  bar [3, 5]",
      'flowchart LR\n  A["one<br>two"] --> B\n  subgraph s\n  C\n  end\n  B --> C',
      "graph TD\n  A --> B",
      "flowchart LR\n  A & B --> C & D",
      linkLines(100),
      linkLines(100).split("\n").join("\r\n"),
    ])
      expect(isInertReportDiagram(source), source).toBe(true);
  });

  it("refuses forms whose nodes and links outgrow the caps", () => {
    for (const source of [
      linkLines(101),
      ...LINKS.map(
        (link) => `flowchart LR\n${nodes("n", 300).join(` ${link} `)}`,
      ),
      `flowchart LR\n${nodes("a", 700).join(" & ")}`,
      `flowchart LR\n${nodes("s", 22).join(" & ")} --> ${nodes("t", 22).join(
        " & ",
      )}`,
      `flowchart LR\r${nodes("n", 300).join("\r")}`,
    ]) {
      expect(source.length).toBeLessThanOrEqual(5000);
      expect(isInertReportDiagram(source), source).toBe(false);
    }
  });

  it("refuses other kinds, styling, links, markup and oversized sources", () => {
    for (const source of [
      "gantt\nsection A\nTask :a1, 2024-01-01, 1d",
      "sequenceDiagram\nA->>B: hi",
      "flowchart LR\nA-->B\nclick A href",
      'flowchart LR\nA-->B; click A "#/x"',
      "flowchart LR\nsubgraph s\nA\nend style A fill:red",
      "flowchart LR\nsubgraph s\nA\nend class A x",
      "flowchart LR\nA-->B\naccDescr {\nnote\n} linkStyle 0 stroke:red",
      'flowchart LR\nA["<img src=x>"]-->B',
      'flowchart LR\nA["&lt;b&gt;"]-->B',
      'flowchart LR\nA["#lt;b#gt;"]-->B',
      "flowchart LR\nA[https://example.com]-->B",
      '%%{init: {}}%%\npie\n"a" : 1',
      `pie\n${'"a" : 1\n'.repeat(201)}`,
      `xychart-beta\n  bar [${Array.from({ length: 201 }, () => "1").join(
        ", ",
      )}]`,
      `pie\n${"x".repeat(5001)}`,
    ])
      expect(isInertReportDiagram(source), source).toBe(false);
  });
});
