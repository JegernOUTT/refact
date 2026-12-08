import { afterEach, describe, expect, it } from "vitest";

import { Text } from "@codemirror/state";

import { createDiffEditors, type DiffEditorsController } from "./diffEditors";
import { chunkLines, collapsedRanges } from "./githubPresentation";

const mounted: DiffEditorsController[] = [];

afterEach(() => {
  mounted.splice(0).forEach((controller) => controller.destroy());
  document.body.replaceChildren();
});

function mount(
  mode: "side-by-side" | "unified",
  left: string,
  right: string,
  collapseUnchanged = false,
) {
  const parent = document.body.appendChild(document.createElement("div"));
  const controller = createDiffEditors({
    parent,
    mode,
    left,
    right,
    collapseUnchanged,
    isDark: true,
    language: null,
    leftLabel: "Base",
    rightLabel: "Head",
    presentation: "github",
  });
  mounted.push(controller);
  return controller;
}

const visibleCells = (root: HTMLElement, gutter: string) =>
  Array.from(
    root.querySelectorAll<HTMLElement>(`.${gutter} .cm-gutterElement`),
  ).filter((cell) => cell.style.visibility !== "hidden");

const lines = (count: number, changed: Partial<Record<number, string>> = {}) =>
  Array.from({ length: count }, (_, i) => changed[i + 1] ?? `line ${i + 1}`)
    .join("\n")
    .concat("\n");

describe("GitHub diff presentation", () => {
  it("tints removed lines on the old side and added lines on the new side", () => {
    const { a, b } = mount(
      "side-by-side",
      "one\ntwo\nthree\n",
      "one\nTWO\nthree\nfour\n",
    ).views();
    if (!a) throw new Error("Expected split editors");
    expect(
      Array.from(
        a.dom.querySelectorAll(".cm-line.rf-gh-line-del"),
        (line) => line.textContent,
      ),
    ).toEqual(["two"]);
    expect(
      Array.from(
        b.dom.querySelectorAll(".cm-line.rf-gh-line-add"),
        (line) => line.textContent,
      ),
    ).toEqual(["TWO", "four"]);
    expect(
      b.dom.querySelector(".rf-diff-modified, .rf-diff-inserted"),
    ).toBeNull();
    const signs = (root: HTMLElement, kind: string) =>
      visibleCells(root, "rf-gh-signs").filter((cell) =>
        cell.querySelector(`.rf-gh-sign-${kind}`),
      ).length;
    expect(signs(a.dom, "del")).toBe(1);
    expect(signs(a.dom, "add")).toBe(0);
    expect(signs(b.dom, "add")).toBe(2);
    expect(signs(b.dom, "del")).toBe(0);
  });

  it("does not count the empty line after a final newline as changed", () => {
    expect(chunkLines(Text.of([""]), 0, 1)).toBeNull();
    expect(chunkLines(Text.of(["a", ""]), 2, 3)).toBeNull();
    expect(chunkLines(Text.of(["a", "b"]), 2, 4)).toEqual([2, 2]);
    expect(chunkLines(Text.of(["a", "", ""]), 2, 3)).toEqual([2, 2]);
    const added = mount("unified", "", "only").views().b;
    expect(
      visibleCells(added.dom, "rf-gh-signs").flatMap((cell) =>
        Array.from(cell.querySelectorAll(".rf-gh-sign"), (sign) =>
          sign.classList.contains("rf-gh-sign-add") ? "+" : "-",
        ),
      ),
    ).toEqual(["+"]);
    expect(added.dom.querySelectorAll(".rf-gh-line-del")).toHaveLength(0);
    expect(added.dom.querySelectorAll(".cm-deletedLine")).toHaveLength(0);
    const removed = mount("unified", "only", "").views().b;
    expect(
      visibleCells(removed.dom, "rf-gh-old-numbers").map((cell) =>
        Array.from(
          cell.querySelectorAll(".rf-gh-number"),
          (n) => n.textContent,
        ),
      ),
    ).toEqual([["1"], []]);
    const unterminated = mount("unified", "old\n", "old").views().b;
    expect(
      Array.from(
        unterminated.dom.querySelectorAll(".cm-deletedLine"),
        (line) => line.textContent,
      ),
    ).toEqual(["old"]);
    const { a, b } = mount("side-by-side", "only", "").views();
    if (!a) throw new Error("Expected split editors");
    expect(a.dom.querySelectorAll(".cm-line.rf-gh-line-del")).toHaveLength(1);
    expect(b.dom.querySelectorAll(".cm-line.rf-gh-line-add")).toHaveLength(0);
    expect(b.dom.querySelectorAll(".cm-changedLine")).toHaveLength(0);
    expect(
      visibleCells(b.dom, "rf-gh-signs").filter((cell) =>
        cell.querySelector(".rf-gh-sign-add"),
      ),
    ).toHaveLength(0);
  });

  it("numbers old and new lines in the unified view, including deleted lines", () => {
    const { b } = mount(
      "unified",
      "keep\nold one\nold two\nend\n",
      "keep\nnew\nend\n",
    ).views();
    expect(
      visibleCells(b.dom, "rf-gh-old-numbers").map((cell) =>
        Array.from(
          cell.querySelectorAll(".rf-gh-number"),
          (n) => n.textContent,
        ),
      ),
    ).toEqual([["1"], ["2", "3"], [], ["4"], ["5"]]);
    const deleted = b.dom.querySelector(".cm-deletedChunk");
    expect(deleted?.querySelectorAll(".cm-deletedLine")).toHaveLength(2);
    const signs = visibleCells(b.dom, "rf-gh-signs").map(
      (cell) => cell.querySelectorAll(".rf-gh-sign-del").length,
    );
    expect(signs).toEqual([0, 2, 0, 0, 0]);
    expect(
      visibleCells(b.dom, "rf-gh-old-numbers")[1].classList.contains(
        "rf-gh-gutter-del",
      ),
    ).toBe(true);
  });

  it("expands unified context for lines of the original document", () => {
    const original = lines(100);
    const changed = [
      "FIRST",
      ...Array.from({ length: 10 }, (_, i) => `inserted ${i + 1}`),
      ...Array.from({ length: 49 }, (_, i) => `line ${i + 2}`),
      ...Array.from({ length: 29 }, (_, i) => `line ${i + 71}`),
      "LAST",
    ]
      .join("\n")
      .concat("\n");
    const folds = (controller: DiffEditorsController) => {
      const { b } = controller.views();
      return collapsedRanges(b).map(
        (range) => b.state.doc.lineAt(range.from).number,
      );
    };
    const initial = folds(mount("unified", original, changed, true));
    expect(initial).toHaveLength(2);
    const [afterInsert, afterDelete] = initial;
    const probe = (line: number) => {
      const controller = mount("unified", original, changed, true);
      controller.expandLines("a", [{ from: line, to: line }]);
      return folds(controller);
    };
    expect(probe(afterInsert - 11)).toEqual(initial);
    expect(probe(afterInsert - 10)).toEqual([afterDelete]);
    expect(probe(60)).toEqual(initial);
    expect(probe(afterDelete + 9)).toEqual(initial);
    expect(probe(afterDelete + 10)).toEqual([afterInsert]);
  });

  it("expands every collapsed region a long span overlaps", () => {
    const changed = lines(2600, {
      1: "first",
      1100: "second",
      2200: "third",
      2600: "fourth",
    });
    const controller = mount("side-by-side", lines(2600), changed, true);
    expect(controller.collapsedCount()).toBe(3);
    controller.expandLines("b", [{ from: 10, to: 2350 }]);
    expect(controller.collapsedCount()).toBe(0);
  });

  it("expands collapsed context on both sides of a split view", () => {
    const controller = mount(
      "side-by-side",
      lines(40),
      lines(40, { 1: "first", 20: "middle", 40: "last" }),
      true,
    );
    const { a, b } = controller.views();
    if (!a) throw new Error("Expected split editors");
    expect(collapsedRanges(a)).toHaveLength(2);
    expect(collapsedRanges(b)).toHaveLength(2);
    expect(controller.collapsedCount()).toBe(2);
    controller.expandLines("b", [{ from: 10, to: 10 }]);
    expect(collapsedRanges(a)).toHaveLength(1);
    expect(collapsedRanges(b)).toHaveLength(1);
    controller.expandLines("a", [
      { from: 3, to: 3 },
      { from: 20, to: 20 },
    ]);
    expect(controller.collapsedCount()).toBe(1);
    controller.expandAll();
    expect(collapsedRanges(a)).toHaveLength(0);
    expect(controller.collapsedCount()).toBe(0);
  });
});
