import { act } from "react-dom/test-utils";
import { screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import { http, HttpResponse } from "msw";
import { expect, it } from "vitest";
import { server } from "../../../utils/mockServer";
import { NavControls } from "./NavControls";
import {
  applyShellFixture,
  renderWithShell,
  shellHistory,
  shellTab,
} from "./testUtils";

const history = () => shellHistory("runtime-a");
const tab = { runtimeId: "runtime-a", tabId: "tab-a" };
function Harness() {
  const [hint, setHint] = useState<string>();
  return (
    <>
      <NavControls
        {...tab}
        disabled={false}
        run={async (perform) => {
          setHint(undefined);
          try {
            await perform();
            return true;
          } catch (error) {
            setHint(browserShellErrorMessage(error));
            return false;
          }
        }}
      />
      {hint && <span role="status">{hint}</span>}
    </>
  );
}
function setup() {
  const requests: unknown[] = [];
  server.use(
    http.post("*/v1/browser/project/navigate", async ({ request }) => {
      requests.push(await request.json());
      return HttpResponse.json({ running: true, connected: true, tabs: [] });
    }),
  );
  const view = renderWithShell(<Harness />);
  const events = history();
  act(() =>
    applyShellFixture(
      view.store,
      events.snapshot([shellTab(tab.tabId, { can_go_forward: true })]),
    ),
  );
  return { ...view, requests, events };
}

it("uses tab history availability and switches Reload to Stop while loading", async () => {
  const { store, events, user, requests } = setup();
  expect(screen.getByRole("button", { name: "Back" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Forward" })).toBeEnabled();
  expect(screen.getByRole("button", { name: "Reload" })).toBeInTheDocument();
  act(() =>
    applyShellFixture(
      store,
      events.next({
        type: "tab_updated",
        tab_id: tab.tabId,
        patch: { loading: true },
      }),
    ),
  );
  expect(
    screen.queryByRole("button", { name: "Reload" }),
  ).not.toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Stop" }));
  await waitFor(() =>
    expect(requests).toEqual([{ op: "stop", tab_id: tab.tabId }]),
  );
});

it("bypasses the cache only on Shift+Reload", async () => {
  const { user, requests } = setup();
  const reload = screen.getByRole("button", { name: "Reload" });
  await user.click(reload);
  await waitFor(() =>
    expect(requests).toEqual([{ op: "reload", tab_id: tab.tabId }]),
  );
  await user.keyboard("{Shift>}");
  await user.click(reload);
  await user.keyboard("{/Shift}");
  await waitFor(() =>
    expect(requests).toEqual([
      { op: "reload", tab_id: tab.tabId },
      { op: "reload", tab_id: tab.tabId, ignore_cache: true },
    ]),
  );
});

it("presents an agent-busy retry hint for a 409", async () => {
  const { user } = setup();
  server.use(
    http.post("*/v1/browser/project/navigate", () =>
      HttpResponse.json(
        { code: "tab_busy", holder: "agent", detail: "busy" },
        { status: 409 },
      ),
    ),
  );
  await user.click(screen.getByRole("button", { name: "Reload" }));
  expect(await screen.findByRole("status")).toHaveTextContent(
    "The agent is using this tab — retry",
  );
});

it("retains Phase 1 back and forward controls before shell state arrives", () => {
  renderWithShell(
    <NavControls {...tab} disabled={false} run={() => Promise.resolve(true)} />,
  );
  expect(screen.getByRole("button", { name: "Back" })).toBeEnabled();
  expect(screen.getByRole("button", { name: "Forward" })).toBeEnabled();
});
