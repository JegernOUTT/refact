import { describe, expect, it } from "vitest";
import { encodeVariant, MAX_VARIANT_BYTES } from "./variant";

describe("encodeVariant", () => {
  it("matches the engine encoder byte for byte", () => {
    expect(encodeVariant("diff", { path: "src/main.rs", staged: true })).toBe(
      "diff-eyJwYXRoIjoic3JjL21haW4ucnMiLCJzdGFnZWQiOnRydWV9",
    );
    expect(
      encodeVariant("search", { q: 'ünïcode ✓ "quoted"\n', limit: 5 }),
    ).toBe(
      "search-eyJxIjoiw7xuw69jb2RlIOKckyBcInF1b3RlZFwiXG4iLCJsaW1pdCI6NX0",
    );
  });

  it("omits absent optionals and uses the bus selector alphabet", () => {
    const variant = encodeVariant("diff", {
      path: "src/main.rs",
      staged: undefined,
    });
    expect(variant).toBe(encodeVariant("diff", { path: "src/main.rs" }));
    expect(variant).toMatch(/^[A-Za-z0-9_-]+$/);
  });

  it("refuses selectors beyond the bus limit", () => {
    expect(
      encodeVariant("diff", { path: "x".repeat(MAX_VARIANT_BYTES) }),
    ).toBeUndefined();
  });
});
