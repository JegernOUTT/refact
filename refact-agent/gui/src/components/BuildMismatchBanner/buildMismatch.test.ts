import { afterEach, describe, expect, it, vi } from "vitest";
import {
  detectBuildMismatch,
  getBundledBuildId,
  isBuildMismatch,
  normalizeBuildId,
  readStylesheetBuildId,
} from "./buildMismatch";

const stylesheets: HTMLStyleElement[] = [];

function loadStylesheet(css: string) {
  const style = document.createElement("style");
  style.textContent = css;
  document.head.appendChild(style);
  stylesheets.push(style);
}

afterEach(() => {
  vi.unstubAllGlobals();
  for (const style of stylesheets.splice(0)) style.remove();
});

describe("normalizeBuildId", () => {
  it.each([
    ['"abc123"', "abc123"],
    ["'abc123'", "abc123"],
    ['  "abc123"  ', "abc123"],
    ['" abc123 "', "abc123"],
    ["abc123", "abc123"],
    ['""', ""],
    ["", ""],
    ["   ", ""],
    ['"abc123', '"abc123'],
    ["\"abc123'", "\"abc123'"],
  ])("normalizes %j to %j", (raw, expected) => {
    expect(normalizeBuildId(raw)).toBe(expected);
  });
});

describe("isBuildMismatch", () => {
  it("accepts a stylesheet id equal to the bundled id", () => {
    expect(isBuildMismatch("a1b2c3", "a1b2c3")).toBe(false);
  });

  it("flags a stylesheet id from a different build", () => {
    expect(isBuildMismatch("a1b2c3", "ffffff")).toBe(true);
  });

  it("flags an empty stylesheet id", () => {
    expect(isBuildMismatch("a1b2c3", "")).toBe(true);
  });

  it("skips the check when the bundle carries no build id", () => {
    expect(isBuildMismatch(undefined, "")).toBe(false);
    expect(isBuildMismatch(undefined, "ffffff")).toBe(false);
  });
});

describe("getBundledBuildId", () => {
  it("is undefined when no build id was injected", () => {
    expect(getBundledBuildId()).toBeUndefined();
  });

  it("returns the injected build id", () => {
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");
    expect(getBundledBuildId()).toBe("a1b2c3");
  });
});

describe("readStylesheetBuildId", () => {
  it("is empty when no stylesheet carries the property", () => {
    expect(readStylesheetBuildId()).toBe("");
  });

  it.each([
    ['--rf-build-id: "a1b2c3"', "double-quoted"],
    ["--rf-build-id: 'a1b2c3'", "single-quoted"],
    ["--rf-build-id:a1b2c3", "unquoted"],
    ['--rf-build-id:   "a1b2c3"   ', "padded"],
  ])("reads %s from :root (%s)", (declaration) => {
    loadStylesheet(`:root{${declaration}}`);
    expect(readStylesheetBuildId()).toBe("a1b2c3");
  });
});

describe("detectBuildMismatch", () => {
  it("does not apply without an injected build id", () => {
    expect(detectBuildMismatch()).toBe(false);
    loadStylesheet(':root{--rf-build-id:"other"}');
    expect(detectBuildMismatch()).toBe(false);
  });

  it("passes when the stylesheet carries the bundled id", () => {
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");
    loadStylesheet(':root{--rf-build-id:"a1b2c3"}');
    expect(detectBuildMismatch()).toBe(false);
  });

  it("fails when the stylesheet carries another build id", () => {
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");
    loadStylesheet(':root{--rf-build-id:"ffffff"}');
    expect(detectBuildMismatch()).toBe(true);
  });

  it("fails when the stylesheet does not carry the property", () => {
    vi.stubGlobal("__REFACT_GUI_BUILD_ID__", "a1b2c3");
    loadStylesheet(":root{--other:1}");
    expect(detectBuildMismatch()).toBe(true);
  });
});
