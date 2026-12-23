import { describe, expect, test } from "vitest";
import {
  chatActivityIdentity,
  chatThreadToTrajectoryData,
  trajectoryDataToChatThread,
  type TrajectoryData,
} from "./trajectories";

const archive: TrajectoryData = {
  id: "saved-chat",
  title: "Saved chat",
  model: "test-model",
  mode: "agent",
  tool_use: "agent",
  created_at: "2026-01-01T00:00:00Z",
  updated_at: "2026-01-01T00:00:01Z",
  messages: [],
};

describe("trajectory reasoning override", () => {
  test("restores an omitted override and writes it back as absence", () => {
    const thread = trajectoryDataToChatThread(archive);
    expect(thread.boost_reasoning).toBeUndefined();
    expect(
      JSON.parse(JSON.stringify(chatThreadToTrajectoryData(thread))),
    ).not.toHaveProperty("boost_reasoning");
  });

  test.each([false, true])("round-trips explicit %s", (boost_reasoning) => {
    const thread = trajectoryDataToChatThread({ ...archive, boost_reasoning });
    expect(thread.boost_reasoning).toBe(boost_reasoning);
    expect(
      JSON.parse(JSON.stringify(chatThreadToTrajectoryData(thread))),
    ).toHaveProperty("boost_reasoning", boost_reasoning);
  });

  test.each([null, 0, "false", {}])(
    "rejects invalid archive value %j",
    (boost_reasoning) => {
      expect(() =>
        trajectoryDataToChatThread({
          ...archive,
          boost_reasoning: boost_reasoning as boolean,
        }),
      ).toThrow(/boost_reasoning/);
    },
  );
});

test("another API key or port is another connection, a theme is not, and the key stays out of the identity", () => {
  const identity = (config: {
    apiKey?: string | null;
    appearance?: string;
    lspPort?: number;
  }) =>
    chatActivityIdentity({ config: { host: "web", lspPort: 8001, ...config } });
  const first = identity({ apiKey: "first-key" });
  const second = identity({ apiKey: "second-key" });
  expect(second).not.toBe(first);
  expect(identity({ apiKey: null })).not.toBe(first);
  expect(identity({ apiKey: "first-key", lspPort: 8002 })).not.toBe(first);
  expect(identity({ apiKey: "first-key", appearance: "light" })).toBe(first);
  expect(first + second).not.toContain("-key");
});
