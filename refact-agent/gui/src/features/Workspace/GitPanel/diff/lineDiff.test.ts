import { describe, expect, it } from "vitest";
import { Change, Chunk } from "@codemirror/merge";
import { Text } from "@codemirror/state";

import { lineDiff, lineDiffConfig } from "./lineDiff";

function applyChanges(a: string, b: string, changes: readonly Change[]) {
  let posA = 0;
  let posB = 0;
  let out = "";
  for (const change of changes) {
    expect(change.fromA).toBeGreaterThanOrEqual(posA);
    expect(change.fromB).toBeGreaterThanOrEqual(posB);
    expect(change.toA).toBeGreaterThanOrEqual(change.fromA);
    expect(change.toB).toBeGreaterThanOrEqual(change.fromB);
    expect(a.slice(posA, change.fromA)).toBe(b.slice(posB, change.fromB));
    out += a.slice(posA, change.fromA) + b.slice(change.fromB, change.toB);
    posA = change.toA;
    posB = change.toB;
  }
  expect(a.slice(posA)).toBe(b.slice(posB));
  return out + a.slice(posA);
}

function random(seed: number) {
  let state = seed;
  return () => {
    state = (state * 1103515245 + 12345) & 0x7fffffff;
    return state / 0x7fffffff;
  };
}

const source = (count: number, name = "value") =>
  Array.from(
    { length: count },
    (_, i) => `const ${name}${i} = compute(${i}, "${name}"); // step ${i}`,
  );

const text = (lines: string[]) => Text.of(lines.join("\n").split("\n"));

describe("lineDiff", () => {
  it("reports nothing for identical documents", () => {
    expect(lineDiff("a\nb\n", "a\nb\n")).toEqual([]);
  });

  it("narrows a changed line down to the changed word", () => {
    const a = "alpha\nthe beta value\ngamma\n";
    const b = "alpha\nthe betA value\ngamma\n";
    const changes = lineDiff(a, b);
    expect(changes).toHaveLength(1);
    expect(a.slice(changes[0].fromA, changes[0].toA)).toBe("beta");
    expect(b.slice(changes[0].fromB, changes[0].toB)).toBe("betA");
    expect(applyChanges(a, b, changes)).toBe(b);
  });

  it("isolates an edit inside a line too long to refine", () => {
    const long = "x".repeat(15_000);
    const a = `${long}a${long}\nnext\n`;
    const b = `${long}b${long}\nnext\n`;
    const changes = lineDiff(a, b);
    expect(changes).toEqual([new Change(15_000, 15_001, 15_000, 15_001)]);
    expect(applyChanges(a, b, changes)).toBe(b);
    const emojiA = `${long}\u{1F600}\n`;
    const emojiB = `${long}\u{1F601}\n`;
    expect(lineDiff(emojiA, emojiB)).toEqual([
      new Change(15_000, 15_002, 15_000, 15_002),
    ]);
  });

  it("keeps edits separated by single blank lines in separate chunks", () => {
    const pairs = (word: string) =>
      Array.from({ length: 400 }, () => [word, ""]).flat();
    const a = text(pairs("old"));
    const b = text(pairs("NEW"));
    const chunks = Chunk.build(a, b, lineDiffConfig);
    expect(chunks).toHaveLength(400);
    for (const chunk of chunks) {
      expect(a.lineAt(chunk.fromA).number).toBe(a.lineAt(chunk.endA).number);
      expect(b.lineAt(chunk.fromB).number).toBe(b.lineAt(chunk.endB).number);
      expect(a.lineAt(chunk.fromA).text).toBe("old");
    }
  });

  it("keeps every unchanged line of a large file with many rewritten lines", () => {
    const before = source(4000);
    const after = before.map((line, i) =>
      i % 10 === 5 ? `throw new Error("rewritten line ${i} entirely");` : line,
    );
    const a = text(before);
    const b = text(after);
    const chunks = Chunk.build(a, b, lineDiffConfig);
    expect(chunks).toHaveLength(400);
    for (const chunk of chunks) {
      expect(a.lineAt(chunk.fromA).number).toBe(a.lineAt(chunk.endA).number);
      expect(b.lineAt(chunk.fromB).number).toBe(b.lineAt(chunk.endB).number);
      expect(a.lineAt(chunk.fromA).number).toBe(b.lineAt(chunk.fromB).number);
    }
  });

  it("aligns inserted and deleted blocks as whole lines", () => {
    const before = source(300);
    const inserted = source(12, "added");
    const after = [
      ...before.slice(0, 100),
      ...inserted,
      ...before.slice(100, 200),
      ...before.slice(230),
    ];
    const a = text(before);
    const b = text(after);
    const chunks = Chunk.build(a, b, lineDiffConfig);
    expect(chunks).toHaveLength(2);
    expect(chunks[0].fromA).toBe(chunks[0].toA);
    expect(b.lineAt(chunks[0].fromB).number).toBe(101);
    expect(b.lineAt(chunks[0].endB).number).toBe(112);
    expect(chunks[1].fromB).toBe(chunks[1].toB);
    expect(a.lineAt(chunks[1].fromA).number).toBe(201);
    expect(a.lineAt(chunks[1].endA).number).toBe(230);
  });

  it("reproduces the new document for random line edits", () => {
    const next = random(7);
    for (let round = 0; round < 60; round++) {
      const before = source(80 + Math.floor(next() * 120));
      const after: string[] = [];
      for (const line of before) {
        const roll = next();
        if (roll < 0.08) continue;
        if (roll < 0.16) after.push(line.replace("compute", "measure"));
        else if (roll < 0.22) after.push(line, `// inserted ${after.length}`);
        else after.push(line);
      }
      const a = before.join("\n") + (round % 2 ? "\n" : "");
      const b = after.join("\n") + (round % 3 ? "\n" : "");
      expect(applyChanges(a, b, lineDiff(a, b))).toBe(b);
    }
  });

  it("aligns repeated lines such as braces and blank lines", () => {
    const block = (name: string) => [
      `function ${name}() {`,
      "  if (ready) {",
      "    return 1;",
      "  }",
      "",
      "}",
      "",
    ];
    const before = ["a", "b", "c", "d"].flatMap(block);
    const after = ["a", "b2", "c", "d"].flatMap(block);
    after.splice(after.indexOf("function d() {"), 0, ...block("inserted"));
    const a = before.join("\n");
    const b = after.join("\n");
    const changes = lineDiff(a, b);
    expect(applyChanges(a, b, changes)).toBe(b);
    const chunks = Chunk.build(text(before), text(after), lineDiffConfig);
    expect(chunks).toHaveLength(2);
  });

  it("handles a missing final newline on either side", () => {
    for (const [a, b] of [
      ["x\ny", "x\ny\nz"],
      ["x\ny\n", "x\ny"],
      ["", "only\n"],
      ["gone\n", ""],
    ]) {
      expect(applyChanges(a, b, lineDiff(a, b))).toBe(b);
    }
  });

  it("falls back to a valid coarse diff when alignment runs out of time", () => {
    let clock = 0;
    const now = () => (clock += 1_000);
    const before = source(200);
    const after = before.map((_, i) => before[(i * 37) % before.length]);
    const a = before.join("\n");
    const b = after.join("\n");
    const changes = lineDiff(a, b, { now, timeoutMs: 1 });
    expect(changes).toHaveLength(1);
    expect(applyChanges(a, b, changes)).toBe(b);
    const precise = lineDiff(a, b);
    expect(precise.length).toBeGreaterThan(1);
    expect(applyChanges(a, b, precise)).toBe(b);
  });
});
