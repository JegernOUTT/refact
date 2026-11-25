import { fireEvent, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { BrowserTabFrame } from "./BrowserTabFrame";
import type { ProjectBrowserInputRequest } from "../../services/refact/browser";

function paste(text: string, runtimeId = "runtime") {
  const input = vi.fn<(request: ProjectBrowserInputRequest) => void>();
  render(
    <BrowserTabFrame
      frame={{
        mime: "image/jpeg",
        image: new Image(),
        runtime_id: runtimeId,
        tab_id: "tab",
        width: 800,
        height: 400,
        viewport: { width: 800, height: 400, device_scale_factor: 1 },
        url: "about:blank",
        title: "",
        spatial_input: false,
        spatial_revision: "",
      }}
      disabled={false}
      readSpatialEpoch={() => undefined}
      onInput={input}
    />,
  );
  fireEvent.paste(screen.getByRole("textbox", { name: "Browser page input" }), {
    clipboardData: { getData: () => text },
  });
  return input.mock.calls.map(([request]) => request);
}

it("keeps the first 8192 Unicode scalars in one paste request", () => {
  const prefix = "漢".repeat(8191) + "🙂";
  const requests = paste(prefix + "discarded");
  expect(requests).toHaveLength(1);
  expect(requests[0].kind === "text" && requests[0].text === prefix).toBe(true);
});

it("fits escaped clipboard text and its fence in the actual JSON body limit", () => {
  const runtimeId = "測".repeat(8000);
  const requests = paste("\u0001".repeat(8192), runtimeId);
  expect(requests).toHaveLength(1);
  const request = requests[0];
  if (request.kind !== "text") throw new Error("expected paste");
  const bytes = (text: string) =>
    new TextEncoder().encode(JSON.stringify({ ...request, text })).length;
  expect(bytes(request.text)).toBeLessThanOrEqual(64 * 1024);
  expect(bytes(request.text + "\u0001")).toBeGreaterThan(64 * 1024);
  expect(request.text === "\u0001".repeat(request.text.length)).toBe(true);
});
