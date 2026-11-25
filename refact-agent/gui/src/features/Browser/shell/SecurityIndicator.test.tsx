import { act } from "react-dom/test-utils";
import { screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { expect, it, vi } from "vitest";
import type { ShellSecurity } from "../../../services/refact/browserShellEvents";
import { server } from "../../../utils/mockServer";
import { SecurityIndicator } from "./SecurityIndicator";
import {
  applyShellFixture,
  renderWithShell,
  shellHistory,
  shellTab,
} from "./testUtils";

const runtimeId = "runtime-a";
const tabId = "tab-a";
function setup(security: ShellSecurity, url = "https://example.test/") {
  const view = renderWithShell(
    <SecurityIndicator runtimeId={runtimeId} tabId={tabId} />,
  );
  act(() =>
    applyShellFixture(
      view.store,
      shellHistory(runtimeId).snapshot([
        shellTab(tabId, { url, security, zoom: 1.25 }),
      ]),
    ),
  );
  return view;
}
const secure = {
  level: "secure",
  cert_checks: "on",
  mixed_content: false,
  source: "visible_state",
} as const;

it.each([
  [secure, "Secure", "https://example.test/"],
  [{ ...secure, cert_checks: "ignored" }, "Secure", "https://example.test/"],
  [
    { ...secure, level: "warning", cert_checks: "ignored" },
    "Security warning",
    "https://self-signed.example.test/",
  ],
  [
    { ...secure, mixed_content: true },
    "Security warning",
    "https://example.test/",
  ],
  [{ ...secure, level: "insecure" }, "Not secure", "http://example.test/"],
  [
    { ...secure, level: "neutral" },
    "Local or internal page",
    "http://localhost/",
  ],
  [
    { ...secure, level: "unknown", source: "none" },
    "Security status unknown",
    "https://example.test/",
  ],
] satisfies [ShellSecurity, string, string][])(
  "labels %# according to its reported security and certificate state",
  (security, name, url) => {
    setup(security, url);
    expect(screen.getByRole("button", { name })).toBeInTheDocument();
  },
);

it.each(["neutral", "insecure"] as const)(
  "preserves %s over mixed content and ignored certificates",
  (level) => {
    setup({ ...secure, level, cert_checks: "ignored", mixed_content: true });
    expect(
      screen.getByRole("button", {
        name: level === "neutral" ? "Local or internal page" : "Not secure",
      }),
    ).toBeVisible();
  },
);

it("returns focus through the menu callback when dismissing site security", async () => {
  const { user, commands } = setup(secure);
  const returnFocus = vi.fn();
  act(() => {
    commands.dispatch("openSecurity", returnFocus);
  });
  await screen.findByText("The browser reports a secure connection.");
  await user.keyboard("{Escape}");
  await waitFor(() => expect(returnFocus).toHaveBeenCalledOnce());
});

it("explains warnings and source, exposes zoom, and lets the user take over the tab", async () => {
  const { user, commands } = setup({
    ...secure,
    cert_checks: "ignored",
    mixed_content: true,
    source: "response",
  });
  const bodies: unknown[] = [];
  server.use(
    http.post("*/v1/browser/project/tab", async ({ request }) => {
      bodies.push(await request.json());
      return HttpResponse.json({ running: true, connected: true, tabs: [] });
    }),
  );
  const zoom = vi.fn();
  commands.register("openZoom", zoom);
  await user.click(screen.getByRole("button", { name: "Security warning" }));
  expect(
    await screen.findByText(/certificate checks are ignored/i),
  ).toBeInTheDocument();
  expect(screen.getByText(/mixed content/i)).toBeInTheDocument();
  expect(screen.getByText(/main document response/i)).toBeInTheDocument();
  expect(screen.getByText("Shared")).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Zoom 125%" }));
  expect(zoom).toHaveBeenCalledOnce();
  await user.click(screen.getByRole("button", { name: "Security warning" }));
  await user.click(screen.getByRole("button", { name: "Take over" }));
  await waitFor(() =>
    expect(bodies).toEqual([
      { op: "set_access", tab_id: tabId, agent_access: "user_only" },
    ]),
  );
});
