import { parseBuddySnapshotEnvelope } from "../../features/Buddy/bus/envelope";
import { describe, expect, it } from "vitest";
import {
  assertEditorialIdentity,
  parseEditorialAck,
  parseBuddyEditorialBody,
  parsePanelEditorialClaim,
  validateSpeechId,
} from "./buddyEditorial";
import { buddyOperatorIdentity } from "./buddyOperator";

describe("editorial transport contract", () => {
  it("keeps notification claims and feedback as permission-free boolean acknowledgements", () => {
    expect(
      parseEditorialAck(
        { claimed: true, permission_granted: false },
        "claimed",
      ),
    ).toBe(true);
    expect(
      parseEditorialAck(
        { claimed: false, permission_granted: false },
        "claimed",
      ),
    ).toBe(false);
    for (const value of [
      null,
      {},
      { claimed: "true", permission_granted: false },
      { claimed: true, permission_granted: true },
      { claimed: true, permission_granted: false, settings: {} },
    ])
      expect(() => parseEditorialAck(value, "claimed")).toThrow();
    expect(
      parseEditorialAck(
        { recorded: true, permission_granted: false },
        "recorded",
      ),
    ).toBe(true);
  });
  it("accepts text only on a permission-free winning Panel claim", () => {
    const text = "Synthetic claim-only editorial text";
    const win = { claimed: true, permission_granted: false, text };
    expect(parsePanelEditorialClaim(win)).toEqual({ claimed: true, text });
    expect(
      parsePanelEditorialClaim({ claimed: false, permission_granted: false }),
    ).toEqual({ claimed: false });
    for (const value of [
      null,
      {},
      { claimed: true, permission_granted: false },
      { ...win, claimed: false },
      { ...win, claimed: "true" },
      { ...win, permission_granted: true },
      { ...win, permission_granted: undefined },
      { ...win, text: null },
      { ...win, text: 1 },
      { ...win, text: "" },
      { ...win, text: " \n\t" },
      { ...win, settings: {} },
    ])
      expect(() => parsePanelEditorialClaim(value)).toThrow();
    expect(() => parseEditorialAck(win, "claimed")).toThrow();
    expect(() =>
      parseEditorialAck(
        { recorded: true, permission_granted: false, text },
        "recorded",
      ),
    ).toThrow();
  });
  it("rejects unsafe or oversized speech identities", () => {
    expect(() => validateSpeechId("speech:one-2")).not.toThrow();
    for (const id of ["", "a".repeat(129), "private/token", "token=secret"])
      expect(() => validateSpeechId(id)).toThrow();
  });
  it("binds project and endpoint before and after asynchronous work", () => {
    const state = {
      config: { host: "vscode" as const, lspPort: 8001 },
      current_project: { name: "one", workspaceRoots: ["/one"] },
    };
    const identity = buddyOperatorIdentity(state);
    expect(() => assertEditorialIdentity(state, identity)).not.toThrow();
    expect(() =>
      assertEditorialIdentity(
        {
          ...state,
          current_project: { name: "two", workspaceRoots: ["/two"] },
        },
        identity,
      ),
    ).toThrow();
    expect(() =>
      assertEditorialIdentity(
        { ...state, config: { ...state.config, lspPort: 8002 } },
        identity,
      ),
    ).toThrow();
  });
});

describe("Buddy editorial projection envelope", () => {
  const metrics = {
    generated: 5,
    eligible: 4,
    selected: 3,
    delivered: 2,
    skipped: 1,
  };
  const frame = { schema_version: 1, revision: 2, privileged: true, metrics };
  it("parses counters and preserves unavailable metrics", () => {
    expect(
      parseBuddySnapshotEnvelope(frame, parseBuddyEditorialBody).body,
    ).toEqual({ privileged: true, metrics });
    expect(
      parseBuddySnapshotEnvelope(
        { ...frame, privileged: false, metrics: null },
        parseBuddyEditorialBody,
      ).body,
    ).toEqual({ privileged: false, metrics: null });
  });
  it.each([
    { schema_version: 2 },
    { revision: undefined },
    { privileged: "true" },
    { metrics: [] },
    { metrics: { ...metrics, generated: "5" } },
    { metrics: { ...metrics, delivered: -1 } },
    { metrics: { ...metrics, skipped: undefined } },
  ])("rejects an invalid editorial frame %j", (overrides) => {
    expect(() =>
      parseBuddySnapshotEnvelope(
        { ...frame, ...overrides },
        parseBuddyEditorialBody,
      ),
    ).toThrow();
  });
});
