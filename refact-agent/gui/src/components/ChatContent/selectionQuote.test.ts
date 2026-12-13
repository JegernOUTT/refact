import { describe, expect, it } from "vitest";
import { appendSelectionQuote } from "./selectionQuote";

describe("appendSelectionQuote", () => {
  it.each([
    ["", ""],
    ["draft", "draft\n\n"],
    ["draft\n", "draft\n\n"],
    ["draft\n\n", "draft\n\n"],
    ["draft\n\n\n", "draft\n\n\n"],
    ["draft\n  \n", "draft\n  \n"],
    ["draft\r\n\r\n", "draft\r\n\r\n"],
  ])("fills only missing blank lines after %j", (draft, prefix) => {
    const once = appendSelectionQuote(draft, "first");
    expect(once).toBe(`${prefix}> first\n\n`);
    expect(appendSelectionQuote(once, "second")).toBe(`${once}> second\n\n`);
  });

  it("preserves indentation, spaces and internal blank lines, not paragraph boundaries", () => {
    expect(appendSelectionQuote("", "\n  one  \r\n\r\n\ttwo\n\n")).toBe(
      ">   one  \n> \n> \ttwo\n\n",
    );
    expect(appendSelectionQuote("draft", "\t\n")).toBe("draft");
  });
});
