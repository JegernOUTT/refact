import { expect, test } from "vitest";
import { isHostMessage } from "../isHostMessage";

test("host events remain supported while embedded frame events are rejected", () => {
  expect(isHostMessage(new MessageEvent("message"))).toBe(true);
  expect(isHostMessage(new MessageEvent("message", { source: window }))).toBe(
    true,
  );
  const frame = document.createElement("iframe");
  document.body.append(frame);
  expect(
    isHostMessage(new MessageEvent("message", { source: frame.contentWindow })),
  ).toBe(false);
  frame.remove();
});

test("accepts the VS Code host frame after the webview overrides window.parent", () => {
  const hostFrame = document.createElement("iframe");
  document.body.append(hostFrame);
  const host = hostFrame.contentWindow;
  if (!host) throw new Error("Expected an iframe content window");
  Object.defineProperties(host, {
    0: { value: window },
    length: { value: 1 },
    frames: { value: host },
  });
  expect(window.parent).toBe(window);
  expect(isHostMessage(new MessageEvent("message", { source: host }))).toBe(
    true,
  );
  hostFrame.remove();
});
