import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, test } from "vitest";

const SRC = join(__dirname, "..");

function split(text: string, separator: RegExp): string[] {
  const parts = [""];
  let depth = 0;
  for (const char of text) {
    if ("([".includes(char)) depth++;
    if (")]".includes(char)) depth--;
    if (depth === 0 && separator.test(char)) parts.push("");
    else parts[parts.length - 1] += char;
  }
  return parts.map((part) => part.trim()).filter(Boolean);
}

// Whether a class, id, attribute or a tag that is not everywhere has to match.
function keyed(compound: string): boolean {
  const parts = split(compound, /:/u);
  const own = compound.startsWith(":") ? "" : parts.shift() ?? "";
  if (!/^(?:\*|div|span)?$/u.test(own)) return true;
  return parts.some((pseudo) => {
    const alternatives = /^(?:global|is|where)\((.*)\)$/su.exec(pseudo)?.[1];
    return (
      alternatives !== undefined &&
      split(alternatives, /,/u).every((selector) =>
        keyed(split(selector, /[\s>+~]/u).pop() ?? ""),
      )
    );
  });
}

function restylesEverythingBelow(selector: string): boolean {
  const compounds = split(selector, /[\s>+~]/u);
  const subject = compounds.pop() ?? "";
  return (
    /:(?:has|empty|only|first|last|nth)\b/u.test(compounds.join(" ")) &&
    !keyed(subject)
  );
}

function selectorsOf(css: string): string[] {
  return [
    ...css.replace(/\/\*.*?\*\//gsu, "").matchAll(/([^{};]+)\{/gu),
  ].flatMap(([, prelude]) =>
    prelude.trim().startsWith("@") ? [] : split(prelude, /,/u),
  );
}

// If any rule looks for just anything next to or below a :last-child, Chrome
// restyles all that is below every element that stops being the last child. The
// same goes for :has() and its like. An open tool group has thousands of
// elements, and each new one below it would cost seconds.
describe("selectors that depend on siblings or contents", () => {
  test.each([
    [".a > :last-child > *", true],
    [".a > :last-child > div:hover", true],
    [".a:has(> .b) > :first-child:not(.b)", true],
    [".a:has(> .b) > :not(.b):first-child", true],
    [".a:has(.b) ~ *::before", true],
    [".a:nth-child(2n + 1) :is(.b, :hover)", true],
    [".a > :last-child", false],
    [".a:has(> .b)", false],
    [".a:has(> .b) > .c:first-child", false],
    [".a:empty + svg", false],
    [".a > :last-child > span.b", false],
    [".a > :last-child :global(.b)", false],
    [".a:first-child > :is([data-b], .c > .d):last-child", false],
    [".a > * > :first-child", false],
  ])("%s: %s", (selector, expected) => {
    expect(restylesEverythingBelow(selector)).toBe(expected);
  });

  test("name what they style", () => {
    const sheets = readdirSync(SRC, { encoding: "utf8", recursive: true })
      .filter((path) => path.endsWith(".css"))
      .map((path) => [path, readFileSync(join(SRC, path), "utf8")]);
    expect(sheets.length).toBeGreaterThan(100);
    const found = sheets.flatMap(([path, css]) =>
      selectorsOf(css)
        .filter(restylesEverythingBelow)
        .map((selector) => `${path}: ${selector.replace(/\s+/gu, " ")}`),
    );
    expect(found).toEqual([]);
  });
});
