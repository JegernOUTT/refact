import { describe, expect, it } from "vitest";
import type { Element as HastElement } from "hast";

import {
  ANCHOR_LIMITS,
  appAnchor,
  appPickerScript,
  closestMermaidNode,
  contentHash,
  decodeSelection,
  describeAnchor,
  encodeSelection,
  lineAnchor,
  mermaidNodeIdOf,
  messagePartResource,
  messageTableTarget,
  nodeAnchor,
  parseMermaidOutline,
  parseResource,
  passageAnchor,
  placeAnchor,
  readAppPick,
  regionAnchor,
  rowAnchor,
  tableAnchor,
  tableBodyRowCount,
  tableFromHast,
  tableSignature,
  WHOLE_TABLE,
  type AnchorTarget,
} from "./AnchorsModel";

const CODE: AnchorTarget = {
  kind: "code",
  resource: "artifact:chat-1/train.py",
  revision: "rev-1",
};

describe("selection encoding", () => {
  it("round-trips fields and is deterministic", () => {
    const encoded = encodeSelection([
      ["lines", "3-5"],
      ["t", "a;b=c ✓"],
    ]);
    expect(encoded).toBe(
      encodeSelection([
        ["lines", "3-5"],
        ["t", "a;b=c ✓"],
      ]),
    );
    const fields = decodeSelection(encoded);
    expect(fields.get("lines")).toBe("3-5");
    expect(fields.get("t")).toBe("a;b=c ✓");
  });

  it("shortens only the trailing excerpt to stay within the limit", () => {
    const encoded = encodeSelection([
      ["el", "#chart"],
      ["t", "é".repeat(400)],
    ]);
    expect(encoded.length).toBeLessThanOrEqual(ANCHOR_LIMITS.selection);
    expect(decodeSelection(encoded).get("el")).toBe("#chart");
    expect(decodeSelection(encoded).get("t")).toMatch(/…$/u);
  });

  it("ignores malformed and unexpected keys", () => {
    const fields = decodeSelection(
      "lines=1;__proto__=x;constructor=y;t=%E0%A4%A",
    );
    expect(fields.get("lines")).toBe("1");
    expect(fields.has("__proto__")).toBe(false);
    expect(fields.get("constructor")).toBe("y");
    expect(fields.has("t")).toBe(false);
  });

  it("hashes content into stable 16 hex chars", () => {
    expect(contentHash("abc")).toMatch(/^[0-9a-f]{16}$/u);
    expect(contentHash("abc")).toBe(contentHash("abc"));
    expect(contentHash("abc")).not.toBe(contentHash("abd"));
  });

  it("parses message and artifact resources", () => {
    expect(parseResource("message:m/1/code:0123456789abcdef")).toEqual({
      type: "message",
      messageId: "m/1",
      part: "code",
      hash: "0123456789abcdef",
    });
    expect(parseResource("artifact:chat-1/a/b.csv")).toEqual({
      type: "artifact",
      chatId: "chat-1",
      relPath: "a/b.csv",
    });
    expect(parseResource("file:/etc/passwd")).toBeNull();
  });
});

describe("remapping anchors across revisions", () => {
  const v1 = ["import os", "def train():", "    lr = 0.1", "    return lr"];

  it("keeps an anchor on its own revision", () => {
    const anchor = lineAnchor(CODE, v1, 2, 3);
    if (!anchor) throw new Error("expected an anchor");
    expect(describeAnchor(anchor)).toMatchObject({
      kindLabel: "Code",
      label: "Lines 2–3",
      excerpt: "def train(): lr = 0.1",
    });
    expect(placeAnchor(anchor, "rev-1", { type: "lines", lines: v1 })).toEqual({
      status: "current",
      anchor,
    });
  });

  it("moves a uniquely found selection to the new revision", () => {
    const anchor = lineAnchor(CODE, v1, 2, 3);
    if (!anchor) throw new Error("expected an anchor");
    const v2 = ["import os", "import sys", "", ...v1.slice(1)];
    const placed = placeAnchor(anchor, "rev-2", { type: "lines", lines: v2 });
    expect(placed).toEqual({
      status: "moved",
      anchor: lineAnchor({ ...CODE, revision: "rev-2" }, v2, 4, 5),
    });
    if (placed.status !== "moved") throw new Error("expected moved");
    expect(describeAnchor(placed.anchor).label).toBe("Lines 4–5");
  });

  it("refuses to guess when lines changed or repeat", () => {
    const anchor = lineAnchor(CODE, v1, 3, 3);
    if (!anchor) throw new Error("expected an anchor");
    expect(
      placeAnchor(anchor, "rev-2", {
        type: "lines",
        lines: ["def train():", "    lr = 0.2"],
      }),
    ).toEqual({
      status: "unmapped",
      reason: "The selected lines changed in this version.",
    });
    expect(
      placeAnchor(anchor, "rev-2", {
        type: "lines",
        lines: ["    lr = 0.1", "x", "    lr = 0.1"],
      }),
    ).toMatchObject({ status: "unmapped" });
  });

  it("caps line ranges", () => {
    const lines = Array.from({ length: 500 }, (_, i) => `l${String(i)}`);
    expect(lineAnchor(CODE, lines, 1, 401)).toBeNull();
    expect(lineAnchor(CODE, lines, 0, 1)).toBeNull();
    expect(lineAnchor(CODE, lines, 5, 600)).toBeNull();
  });

  it("remaps rows and paragraphs by content", () => {
    const table: AnchorTarget = { ...CODE, kind: "table" };
    const rows = [
      ["a", "1"],
      ["b", "2"],
    ];
    const row = rowAnchor(table, rows, 2);
    if (!row) throw new Error("expected a row anchor");
    expect(describeAnchor(row).label).toBe("Row 2");
    expect(
      placeAnchor(row, "rev-2", {
        type: "rows",
        rows: [
          ["b", "2"],
          ["c", "3"],
        ],
      }),
    ).toMatchObject({ status: "moved", anchor: { revision: "rev-2" } });
    expect(
      placeAnchor(row, "rev-2", { type: "rows", rows: [["b", "20"]] }),
    ).toMatchObject({ status: "unmapped" });

    const text: AnchorTarget = { ...CODE, kind: "passage" };
    const passage = passageAnchor(text, ["One.", "Two."], 1);
    if (!passage) throw new Error("expected a passage anchor");
    const moved = placeAnchor(passage, "rev-2", {
      type: "paragraphs",
      paragraphs: ["Zero.", "One."],
    });
    if (moved.status !== "moved") throw new Error("expected moved");
    expect(describeAnchor(moved.anchor).label).toBe("Paragraph 2");
  });

  it("keeps diagram nodes by id and never remaps regions", () => {
    const diagram: AnchorTarget = { ...CODE, kind: "diagram" };
    const anchor = nodeAnchor(diagram, { id: "B", label: "Train" });
    if (!anchor) throw new Error("expected a node anchor");
    expect(
      placeAnchor(anchor, "rev-2", {
        type: "nodes",
        nodes: [{ id: "B", label: "Train v2" }],
      }),
    ).toMatchObject({ status: "moved" });
    expect(placeAnchor(anchor, "rev-2", { type: "nodes", nodes: [] })).toEqual({
      status: "unmapped",
      reason: "Node B is not in this version.",
    });

    const image: AnchorTarget = { ...CODE, kind: "image" };
    const region = regionAnchor(image, { x: 0.5, y: 0.5, w: -0.25, h: 0.25 });
    if (!region) throw new Error("expected a region anchor");
    expect(decodeSelection(region.selection).get("rect")).toBe(
      "0.2500,0.5000,0.2500,0.2500",
    );
    expect(describeAnchor(region).label).toBe("Region 25%, 50% · 25% × 25%");
    expect(placeAnchor(region, "rev-1", { type: "opaque" }).status).toBe(
      "current",
    );
    expect(placeAnchor(region, "rev-2", { type: "opaque" }).status).toBe(
      "unmapped",
    );
    expect(
      regionAnchor(image, { x: 0.1, y: 0.1, w: 0.001, h: 0.5 }),
    ).toBeNull();
  });
});

describe("whole-table anchors", () => {
  const table: AnchorTarget = { ...CODE, kind: "table" };
  const rows = [
    ["a", "1"],
    ["b", "2"],
  ];

  it("selects the whole table with a reserved selection disjoint from rows", () => {
    const whole = tableAnchor(table);
    if (!whole) throw new Error("expected a table anchor");
    expect(whole).toEqual({ ...table, selection: "row=*" });
    expect(decodeSelection(whole.selection).get("row")).toBe(WHOLE_TABLE);
    const rowSelections = rows.map(
      (_, position) => rowAnchor(table, rows, position + 1)?.selection,
    );
    expect(rowSelections).not.toContain(whole.selection);
    // Another table is another resource, so another discussion.
    expect(
      tableAnchor({ ...table, resource: "artifact:chat-1/other.csv" }),
    ).not.toEqual(whole);
    // Always typed as a table, whatever kind the target carried.
    expect(tableAnchor(CODE)?.kind).toBe("table");
    expect(describeAnchor(whole)).toEqual({
      kindLabel: "Table",
      label: "Whole table",
      excerpt: null,
    });
  });

  it("stays current on its revision and moves as a whole on a new one", () => {
    const whole = tableAnchor(table);
    if (!whole) throw new Error("expected a table anchor");
    expect(placeAnchor(whole, "rev-1", { type: "rows", rows })).toEqual({
      status: "current",
      anchor: whole,
    });
    expect(placeAnchor(whole, "rev-2", { type: "rows", rows: [] })).toEqual({
      status: "moved",
      anchor: tableAnchor({ ...table, revision: "rev-2" }),
    });
    for (const content of [
      { type: "lines", lines: ["a | 1"] },
      { type: "paragraphs", paragraphs: ["a 1"] },
      { type: "nodes", nodes: [{ id: "a", label: "a" }] },
    ] as const)
      expect(placeAnchor(whole, "rev-2", content)).toEqual({
        status: "unmapped",
        reason: "This content can no longer be shown the same way.",
      });
    // A row stays a row; an unreadable row selection is never guessed.
    const row = rowAnchor(table, rows, 1);
    const reordered = [["x"], ["a", "1"]];
    if (!row) throw new Error("expected a row anchor");
    expect(
      placeAnchor(row, "rev-2", { type: "rows", rows: reordered }),
    ).toEqual({
      status: "moved",
      anchor: rowAnchor({ ...table, revision: "rev-2" }, reordered, 2),
    });
    expect(
      placeAnchor({ ...whole, selection: "row=all" }, "rev-1", {
        type: "rows",
        rows,
      }),
    ).toEqual({
      status: "unmapped",
      reason: "The original selection cannot be read.",
    });
  });
});

describe("Mermaid outline", () => {
  it("reads flowchart nodes, labels and subgraphs", () => {
    const outline = parseMermaidOutline(
      [
        "flowchart TD",
        "  %% comment",
        '  A["Load data"] -->|clean| B(Train model)',
        "  B -- evaluate --> C{Good?}",
        "  C -->|yes| D([Ship]) & E[[Report]]",
        "  subgraph ops [Operations]",
        "    D --> F[(Store)]",
        "  end",
        "  classDef hot fill:#f00",
        "  click A callback",
      ].join("\n"),
    );
    expect(outline.type).toBe("flowchart");
    expect(outline.nodes).toEqual([
      { id: "A", label: "Load data" },
      { id: "B", label: "Train model" },
      { id: "C", label: "Good?" },
      { id: "D", label: "Ship" },
      { id: "E", label: "Report" },
      { id: "ops", label: "Operations" },
      { id: "F", label: "Store" },
    ]);
  });

  it("reads sequence, class, state and ER diagrams", () => {
    expect(
      parseMermaidOutline(
        "sequenceDiagram\nparticipant U as User\nU->>API: GET /runs\nAPI-->>U: 200\nNote over U: done",
      ).nodes,
    ).toEqual([
      { id: "U", label: "User" },
      { id: "API", label: "API" },
    ]);
    expect(
      parseMermaidOutline(
        "classDiagram\nAnimal <|-- Duck\nDuck : +swim()",
      ).nodes.map((node) => node.id),
    ).toEqual(["Animal", "Duck"]);
    expect(
      parseMermaidOutline(
        'stateDiagram-v2\n[*] --> Idle\nstate "Running job" as Run\nIdle --> Run',
      ).nodes,
    ).toEqual([
      { id: "Idle", label: "Idle" },
      { id: "Run", label: "Running job" },
    ]);
    expect(
      parseMermaidOutline(
        "erDiagram\nCUSTOMER ||--o{ ORDER : places",
      ).nodes.map((node) => node.id),
    ).toEqual(["CUSTOMER", "ORDER"]);
    expect(parseMermaidOutline('pie\n"a" : 1').nodes).toEqual([]);
  });

  it("maps rendered node elements without matching edges", () => {
    const nodes = [
      { id: "A", label: "A" },
      { id: "B-A", label: "B-A" },
      { id: "B", label: "B" },
    ];
    document.body.innerHTML = `<svg id="root"><g class="node default" id="mermaid_r1-flowchart-A-0"><rect></rect></g>
      <g class="node default" id="flowchart-B-A-3"><rect></rect></g>
      <g class="edgePaths"><path id="L-A-B-0" class="flowchart-link"></path></g>
      <g class="node" data-id="B"><text>B</text></g></svg>`;
    const root = document.getElementById("root");
    if (!root) throw new Error("missing svg");
    const groups = root.querySelectorAll("g");
    expect(mermaidNodeIdOf(groups[0], nodes)).toBe("A");
    expect(mermaidNodeIdOf(groups[1], nodes)).toBe("B-A");
    expect(mermaidNodeIdOf(groups[2], nodes)).toBeNull();
    const path = root.querySelector("path");
    if (!path) throw new Error("missing path");
    expect(closestMermaidNode(path, root, nodes)).toBeNull();
    const rect = groups[0].querySelector("rect");
    if (!rect) throw new Error("missing rect");
    expect(closestMermaidNode(rect, root, nodes)).toBe("A");
    expect(mermaidNodeIdOf(groups[3], nodes)).toBe("B");
  });
});

describe("app selections", () => {
  const channel = "anchor_0123456789abcdef";
  const target = {
    resource: "message:m1/html:0123456789abcdef",
    revision: "r",
  };

  it("accepts only well-formed picks on the expected channel", () => {
    const pick = readAppPick(
      {
        type: "refact-anchor-pick",
        channel,
        selection: {
          kind: "chart",
          el: "#loss",
          label: "epoch 12",
          pt: [0.25, 0.75],
          series: "loss",
          index: 12,
        },
      },
      channel,
    );
    expect(pick).toEqual({
      kind: "chart",
      el: "#loss",
      label: "epoch 12",
      pt: [0.25, 0.75],
      series: "loss",
      index: 12,
    });
    if (!pick) throw new Error("expected a pick");
    const anchor = appAnchor(target, pick);
    expect(anchor?.kind).toBe("chart");
    if (!anchor) throw new Error("expected an anchor");
    expect(describeAnchor(anchor)).toMatchObject({
      label: "Point 12 of loss",
      excerpt: "epoch 12",
    });
  });

  it.each([
    ["wrong channel", { channel: "anchor_other_channel" }],
    ["wrong type", { type: "refact-artifact-resize" }],
    ["unknown kind", { selection: { kind: "approve", el: "#x" } }],
    ["control chars", { selection: { kind: "app", el: "#x\u0000" } }],
    ["long selector", { selection: { kind: "app", el: "x".repeat(301) } }],
    ["point outside", { selection: { kind: "chart", el: "svg", pt: [2, 0] } }],
    ["app with point", { selection: { kind: "app", el: "div", pt: [0, 0] } }],
    [
      "half a chart point",
      { selection: { kind: "chart", el: "svg", series: "loss" } },
    ],
  ])("rejects %s", (_name, override) => {
    expect(
      readAppPick(
        {
          type: "refact-anchor-pick",
          channel,
          selection: { kind: "app", el: "#ok" },
          ...override,
        },
        channel,
      ),
    ).toBeNull();
  });

  it("builds a picker script only for a safe channel", () => {
    expect(appPickerScript(channel)).toContain(JSON.stringify(channel));
    expect(() => appPickerScript('x"; alert(1); "')).toThrow();
  });
});

describe("tables from rendered hast", () => {
  it("reads header, rows, math source and line breaks", () => {
    const cell = (tagName: string, ...children: HastElement["children"]) =>
      ({ type: "element", tagName, properties: {}, children }) as HastElement;
    const text = (value: string) => ({ type: "text" as const, value });
    const katex = {
      type: "element",
      tagName: "span",
      properties: { className: ["katex"] },
      children: [
        cell("annotation", text("x^2")),
        cell("span", text("x2 rendered")),
      ],
    } as HastElement;
    const table = cell(
      "table",
      cell(
        "thead",
        cell("tr", cell("th", text("Metric")), cell("th", text("Value"))),
      ),
      cell(
        "tbody",
        cell("tr", cell("td", text("loss")), cell("td", katex)),
        cell(
          "tr",
          cell("td", text("a"), cell("br"), text("b")),
          cell("td", text("2")),
        ),
      ),
    );
    const data = tableFromHast(table);
    expect(data).toEqual({
      header: ["Metric", "Value"],
      rows: [
        ["loss", "x^2"],
        ["a b", "2"],
      ],
    });
    expect(tableSignature(data)).toContain("loss\u241Fx^2");
    expect(tableBodyRowCount(table)).toBe(2);
    const signature = tableSignature(data);
    expect(messageTableTarget("m1", data)).toEqual({
      kind: "table",
      resource: messagePartResource("m1", "table", signature),
      revision: contentHash(signature),
    });
    expect(messageTableTarget("m1", { ...data, rows: [] }).resource).not.toBe(
      messageTableTarget("m1", data).resource,
    );
  });
});
