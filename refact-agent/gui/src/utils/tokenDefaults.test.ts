import { describe, expect, test } from "vitest";
import {
  defaultAutoCompressionCap,
  defaultOutputTokens,
} from "./tokenDefaults";

describe("tokenDefaults", () => {
  test.each([
    [{}, 32768],
    [{ contextWindow: 1_000_000 }, 32768],
    [{ contextWindow: 1_000_000, maxOutputTokens: 128_000 }, 32768],
    [{ contextWindow: 1_000_000, maxOutputTokens: 8192 }, 8192],
    [{ contextWindow: 16_384 }, 8192],
    [{ contextWindow: 12_000, maxOutputTokens: 500_000 }, 6000],
    [{ contextWindow: 1_000_000, defaultMaxTokens: 8192 }, 8192],
    [
      {
        contextWindow: 1_000_000,
        defaultMaxTokens: 8192,
        maxOutputTokens: 4096,
      },
      4096,
    ],
    [{ contextWindow: 0, maxOutputTokens: null, defaultMaxTokens: 0 }, 32768],
  ])("output default for %j is %d", (limits, expected) => {
    expect(defaultOutputTokens(limits)).toBe(expected);
  });

  test.each([
    [200_000, 120_000],
    [100_001, 60_000],
    [8192, 4915],
    [512, 307],
    [19, 11],
    [1, 0],
  ])("compression cap for a %d window floors 60%% to %d", (window, cap) => {
    expect(defaultAutoCompressionCap(window)).toBe(cap);
  });
});
