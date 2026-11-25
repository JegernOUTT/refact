import { act } from "react-dom/test-utils";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { afterEach, expect, it, vi } from "vitest";
import { server } from "../../../utils/mockServer";
import { selectBrowserViewOwners } from "../../Workspace/workspaceSlice";
import { openTab } from "../../Workspace/workspaceSlice";
import { createDefaultChatState } from "../../../utils/test-utils";
import { AddressBar } from "./AddressBar";
import {
  applyShellFixture,
  renderWithShell,
  shellHistory,
  shellTab,
} from "./testUtils";

const url = "https://xn--mnchen-3ya.example/path?q=1";
const runtimeId = "runtime-a";
const tabId = "tab-a";

afterEach(() => vi.useRealTimers());
function setup() {
  const chat = createDefaultChatState();
  const requests: unknown[] = [];
  server.use(
    http.post("*/v1/browser/project/navigate", async ({ request }) => {
      requests.push(await request.json());
      return HttpResponse.json({ running: true, connected: true, tabs: [] });
    }),
    http.post("*/v1/browser/project/history/suggest", () =>
      HttpResponse.json({ items: [] }),
    ),
  );
  const run = async (perform: () => Promise<unknown>) => {
    await perform();
    return true;
  };
  const view = renderWithShell(
    <div data-browser-shell="">
      <AddressBar
        tabId={tabId}
        runtimeId={runtimeId}
        url={url}
        disabled={false}
        run={run}
        onError={vi.fn()}
      />
      <textarea aria-label="Browser page input" data-browser-page-input="" />
    </div>,
    { preloadedState: { chat } },
  );
  return {
    ...view,
    chatId: chat.current_thread_id,
    requests,
    address: screen.getByLabelText<HTMLInputElement>("Address"),
  };
}

it("navigates a typed URL on Enter, with no Go button", async () => {
  const { address, user, requests } = setup();
  expect(
    screen.queryByRole("button", { name: /^go$/i }),
  ).not.toBeInTheDocument();
  await user.click(address);
  fireEvent.change(address, { target: { value: "example.test/path" } });
  await user.keyboard("{Enter}");
  await waitFor(() =>
    expect(requests).toEqual([
      { tab_id: tabId, url: "https://example.test/path", transition: "typed" },
    ]),
  );
  await waitFor(() =>
    expect(screen.getByLabelText("Browser page input")).toHaveFocus(),
  );
});

it("emphasizes the host without https, selects the full URL on focus and returns focus on Escape", async () => {
  const { address, user } = setup();
  expect(
    screen.getByText("xn--mnchen-3ya.example", { selector: "bdi[dir=ltr]" }),
  ).toBeInTheDocument();
  expect(address).not.toHaveValue(url);
  expect(address).toHaveAttribute("aria-autocomplete", "both");
  await user.tab();
  expect(address).toHaveFocus();
  expect(address).toHaveValue(url);
  expect([address.selectionStart, address.selectionEnd]).toEqual([
    0,
    url.length,
  ]);
  await user.keyboard("oops{Escape}");
  expect(screen.getByLabelText("Browser page input")).toHaveFocus();
  await user.tab({ shift: true });
  expect(address).toHaveValue(url);
});

it("shows an inline validation error without sending invalid search text or credentials", async () => {
  const { address, user, requests } = setup();
  const lookedUp = vi.fn();
  server.use(
    http.post("*/v1/browser/project/history/suggest", () => {
      lookedUp();
      return HttpResponse.json({ items: [] });
    }),
  );
  await user.click(address);
  vi.useFakeTimers();
  fireEvent.change(address, { target: { value: "private search words" } });
  await act(async () => {
    await vi.advanceTimersByTimeAsync(300);
  });
  fireEvent.keyDown(address, { key: "Enter" });
  expect(screen.getByRole("alert")).toHaveTextContent("Not a web address");
  expect(address).toHaveAttribute("aria-invalid", "true");
  const credentialAddress = new URL("https://example.test");
  credentialAddress.username = "fixture-user";
  credentialAddress.password = "fixture-pass";
  fireEvent.change(address, { target: { value: credentialAddress.href } });
  await act(async () => {
    await vi.advanceTimersByTimeAsync(300);
  });
  fireEvent.keyDown(address, { key: "Enter" });
  expect(screen.getByRole("alert")).toHaveTextContent("Not a web address");
  expect(requests).toEqual([]);
  expect(lookedUp).not.toHaveBeenCalled();
});

it("uses ranked history, keyboard selection, and Shift+Delete with exact wire bodies", async () => {
  const historyBodies: unknown[] = [];
  const deleteBodies: unknown[] = [];
  const first = "https://example.test/top";
  const second = "https://example.test/second";
  let deleted = false;
  const { address, user, requests } = setup();
  server.use(
    http.post("*/v1/browser/project/history/suggest", async ({ request }) => {
      historyBodies.push(await request.json());
      return HttpResponse.json({
        items: [
          {
            url: first,
            title: "Top History",
            score: 8,
            typed: true,
            source: "history",
          },
          ...(!deleted
            ? [
                {
                  url: second,
                  title: "Second History",
                  score: 1,
                  typed: false,
                  source: "history",
                },
              ]
            : []),
        ],
      });
    }),
    http.post("*/v1/browser/project/history/delete", async ({ request }) => {
      deleteBodies.push(await request.json());
      deleted = true;
      return HttpResponse.json({ deleted: 1 });
    }),
  );
  await user.click(address);
  fireEvent.change(address, { target: { value: "exam" } });
  await screen.findByRole("option", { name: /Top History/ });
  expect(historyBodies).toEqual([{ q: "exam" }]);
  expect(address).toHaveValue("example.test");
  await waitFor(() =>
    expect([address.selectionStart, address.selectionEnd]).toEqual([4, 12]),
  );
  await user.keyboard("{ArrowDown}{ArrowDown}{Shift>}{Delete}{/Shift}");
  await waitFor(() => expect(deleteBodies).toEqual([{ urls: [second] }]));
  await waitFor(() =>
    expect(
      screen.queryByRole("option", { name: /Second History/ }),
    ).not.toBeInTheDocument(),
  );
  // The engine may record the same URL again after deleting older visits.
  deleted = false;
  fireEvent.change(address, { target: { value: "example" } });
  await screen.findByRole("option", { name: /Second History/ });
  await user.keyboard("{ArrowDown}{ArrowDown}{ArrowUp}{Enter}");
  await waitFor(() =>
    expect(requests).toEqual([
      { tab_id: tabId, url: first, transition: "suggestion" },
    ]),
  );
});

it("offers matching open tabs ahead of history without navigating", async () => {
  const { address, user, requests, store, chatId } = setup();
  act(() => {
    store.dispatch(openTab(`chat:${chatId}`));
  });
  act(() =>
    applyShellFixture(
      store,
      shellHistory(runtimeId).snapshot([
        shellTab(tabId),
        shellTab("tab-b", {
          title: "Project Docs",
          url: "https://docs.example.test",
        }),
      ]),
    ),
  );
  await user.click(address);
  fireEvent.change(address, { target: { value: "docs" } });
  const option = await screen.findByRole("option", {
    name: /Project Docs.*Switch to tab/,
  });
  await user.click(option);
  expect(selectBrowserViewOwners(store.getState())).toEqual({
    "tab-b": chatId,
  });
  expect(requests).toEqual([]);
});

function historyRows(
  ...rows: { url: string; title: string; typed: boolean }[]
) {
  server.use(
    http.post("*/v1/browser/project/history/suggest", () =>
      HttpResponse.json({
        items: rows.map((row) => ({ ...row, source: "history", score: 42 })),
      }),
    ),
  );
}

it("shows matching tabs and untyped history without completing an untyped host", async () => {
  const { address, user, requests, store } = setup();
  historyRows({
    url: "https://example.co.other.test",
    title: "Other history",
    typed: false,
  });
  act(() =>
    applyShellFixture(
      store,
      shellHistory(runtimeId).snapshot([
        shellTab("tab-c", {
          title: "Other tab",
          url: "https://example.co.unrelated.test/",
        }),
      ]),
    ),
  );
  await user.click(address);
  fireEvent.change(address, { target: { value: "example.co" } });
  await screen.findByRole("option", { name: /Other history/ });
  expect(
    screen.getByRole("option", { name: /Other tab.*Switch to tab/ }),
  ).toBeInTheDocument();
  expect(address).toHaveValue("example.co");
  await user.keyboard("{Enter}");
  await waitFor(() =>
    expect(requests).toEqual([
      { tab_id: tabId, url: "https://example.co/", transition: "typed" },
    ]),
  );
});

it("accepts only a typed history completion and preserves its full origin", async () => {
  const { address, user, requests } = setup();
  historyRows(
    {
      url: "https://example.co.unrelated.test",
      title: "Untyped",
      typed: false,
    },
    { url: "http://example.com:8080/private", title: "Typed", typed: true },
  );
  await user.click(address);
  fireEvent.change(address, { target: { value: "example.co" } });
  await screen.findByRole("option", { name: /Typed.*History/ });
  expect(address).toHaveValue("example.com:8080");
  await user.keyboard("{Enter}");
  await waitFor(() =>
    expect(requests).toEqual([
      {
        tab_id: tabId,
        url: "http://example.com:8080/",
        transition: "suggestion",
      },
    ]),
  );
});

it.each(["Backspace", "Delete"])(
  "suppresses the selected completion after %s",
  async (key) => {
    const { address, user, requests } = setup();
    historyRows({
      url: "https://example.com/saved",
      title: "Typed",
      typed: true,
    });
    await user.click(address);
    fireEvent.change(address, { target: { value: "example.co" } });
    await waitFor(() => {
      expect(address).toHaveValue("example.com");
      expect([address.selectionStart, address.selectionEnd]).toEqual([10, 11]);
    });
    await user.keyboard(`{${key}}`);
    expect(address).toHaveValue("example.co");
    await user.keyboard("{Enter}");
    await waitFor(() =>
      expect(requests).toEqual([
        { tab_id: tabId, url: "https://example.co/", transition: "typed" },
      ]),
    );
  },
);

it.each(["click", "shortcut"])(
  "keeps address focus after %s during page-input recovery",
  async (method) => {
    const { address, user, requests, commands } = setup();
    const page =
      screen.getByLabelText<HTMLTextAreaElement>("Browser page input");
    page.disabled = true;
    await user.click(address);
    fireEvent.change(address, { target: { value: "example.co" } });
    await user.keyboard("{Enter}");
    await waitFor(() => expect(requests).toHaveLength(1));
    await waitFor(() => expect(address).not.toHaveValue("example.co"));
    address.blur();
    if (method === "click") await user.click(address);
    else
      act(() => {
        commands.dispatch("focusAddress");
      });
    expect(address).toHaveFocus();
    await act(async () => {
      page.disabled = false;
      await Promise.resolve();
    });
    expect(address).toHaveFocus();
  },
);

it.each(["End", "ArrowRight"])(
  "accepts completion with %s then deletes without reviving it",
  async (key) => {
    const { address, user, requests } = setup();
    historyRows({
      url: "https://example.test/saved",
      title: "Typed",
      typed: true,
    });
    await user.click(address);
    await user.clear(address);
    await user.keyboard("example.t");
    await waitFor(() =>
      expect([address.selectionStart, address.selectionEnd]).toEqual([9, 12]),
    );
    await user.keyboard(`{${key}}{Backspace}`);
    expect(address).toHaveValue("example.tes");
    await user.keyboard("{Enter}");
    await waitFor(() =>
      expect(requests).toEqual([
        { tab_id: tabId, url: "https://example.tes/", transition: "typed" },
      ]),
    );
  },
);

it("keeps the caret in the draft when history arrives after a middle insertion", async () => {
  const { address, user } = setup();
  historyRows({ url: "https://example.test/", title: "Typed", typed: true });
  await user.click(address);
  await user.clear(address);
  await user.keyboard("exmple.t");
  address.setSelectionRange(2, 2);
  await user.keyboard("a");
  await screen.findByRole("option", { name: /Typed.*History/ });
  expect(address).toHaveValue("example.t");
  expect([address.selectionStart, address.selectionEnd]).toEqual([3, 3]);
});

it("keeps the Go to option typed for history ranking", async () => {
  const { address, user, requests } = setup();
  await user.click(address);
  fireEvent.change(address, { target: { value: "example.co" } });
  await user.click(
    screen.getByRole("option", { name: /Go to https:\/\/example.co/ }),
  );
  await waitFor(() =>
    expect(requests).toEqual([
      { tab_id: tabId, url: "https://example.co/", transition: "typed" },
    ]),
  );
});
