import { act } from "react-dom/test-utils";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { server } from "../../../utils/mockServer";
import { BrowserMenu } from "./BrowserMenu";
import { FindBar } from "./FindBar";
import {
  applyShellFixture,
  renderWithShell,
  shellHistory,
  shellTab,
} from "./testUtils";

const path = "*/v1/browser/project/find";
const runtime = "runtime-a";
const tab = "tab-a";
type Request = { find_seq: number; action: string; query: string };

function setup() {
  const history = shellHistory(runtime);
  const { store, commands, user, unmount } = renderWithShell(
    <FindBar runtimeId={runtime} tabId={tab} />,
  );
  act(() => applyShellFixture(store, history.snapshot([shellTab(tab)])));
  act(() => {
    commands.dispatch("find");
  });
  return {
    store,
    history,
    commands,
    user,
    unmount,
    input: screen.getByRole("searchbox", { name: "Find in page" }),
  };
}

describe("FindBar", () => {
  it("keeps focus in the field after choosing Find from the overflow and returns to its trigger on Escape", async () => {
    const { user } = renderWithShell(
      <>
        <BrowserMenu runtimeId={runtime} tabId={tab} disabled={false} />
        <FindBar runtimeId={runtime} tabId={tab} />
      </>,
    );
    const trigger = screen.getByRole("button", { name: "Browser menu" });
    await user.click(trigger);
    await user.click(screen.getByRole("menuitem", { name: "Find…" }));
    const field = await screen.findByRole("searchbox", {
      name: "Find in page",
    });
    await waitFor(() => expect(field).toHaveFocus());
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("searchbox")).not.toBeInTheDocument();
    expect(trigger).toHaveFocus();
  });

  it("restores the focus target supplied by the find command", async () => {
    const { user, commands } = renderWithShell(
      <>
        <button type="button">Return here</button>
        <button type="button">Initial focus</button>
        <FindBar runtimeId={runtime} tabId={tab} />
      </>,
    );
    const target = screen.getByRole("button", { name: "Return here" });
    await user.click(screen.getByRole("button", { name: "Initial focus" }));
    act(() => {
      commands.dispatch("find", () => target.focus());
    });
    expect(screen.getByRole("searchbox")).toHaveFocus();
    await user.keyboard("{Escape}");
    expect(target).toHaveFocus();
  });

  it("returns to this shell's page input when closing Find without a callback", async () => {
    const { user, commands } = renderWithShell(
      <div data-browser-shell="">
        <button type="button">Initial focus</button>
        <textarea data-browser-page-input="" aria-label="Browser page input" />
        <FindBar runtimeId={runtime} tabId={tab} />
      </div>,
    );
    const sink = screen.getByRole("textbox", { name: "Browser page input" });
    await user.click(screen.getByRole("button", { name: "Initial focus" }));
    act(() => {
      commands.dispatch("find");
    });
    await user.click(screen.getByRole("button", { name: "Close find" }));
    expect(sink).toHaveFocus();
  });

  it("clears highlights on unmount after the in-flight request and drops the queued cycle", async () => {
    const requests: Request[] = [];
    let release: () => void = () => undefined;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    server.use(
      http.post(path, async ({ request }) => {
        const body = (await request.json()) as Request;
        requests.push(body);
        if (body.action === "find") await pending;
        return HttpResponse.json({
          find_seq: body.find_seq,
          matches: 0,
          active: 0,
          capped: false,
        });
      }),
    );
    const { input, unmount } = setup();
    fireEvent.change(input, { target: { value: "needle" } });
    await waitFor(() =>
      expect(requests.map(({ action }) => action)).toEqual(["find"]),
    );
    fireEvent.keyDown(input, { key: "Enter" });
    unmount();
    release();
    await waitFor(() =>
      expect(requests.map(({ action }) => action)).toEqual(["find", "clear"]),
    );
    expect(requests[1]).toMatchObject({
      runtime_id: runtime,
      tab_id: tab,
      query: "",
    });
    expect(requests[1].find_seq).toBeGreaterThan(requests[0].find_seq);
  });

  it("types a query, cycles in either direction, changes options and clears on Escape", async () => {
    const requests: unknown[] = [];
    server.use(
      http.post(path, async ({ request }) => {
        const body = (await request.json()) as Request;
        requests.push(body);
        return HttpResponse.json({
          find_seq: body.find_seq,
          matches: body.action === "clear" ? 0 : 17,
          active: body.action === "next" ? 4 : 3,
          capped: false,
        });
      }),
    );
    const { input, user } = setup();
    expect(input).toHaveFocus();
    await user.type(input, "needle");
    await screen.findByText("3/17");
    expect(requests.at(-1)).toMatchObject({
      runtime_id: runtime,
      tab_id: tab,
      action: "find",
      query: "needle",
      match_case: false,
      whole_word: false,
    });
    await user.keyboard("{Enter}");
    await screen.findByText("4/17");
    await user.keyboard("{Shift>}{Enter}{/Shift}");
    await screen.findByText("3/17");
    expect(requests.at(-1)).toMatchObject({ action: "prev" });
    await user.click(screen.getByRole("button", { name: "Match case" }));
    await waitFor(() =>
      expect(requests.at(-1)).toMatchObject({
        action: "find",
        match_case: true,
      }),
    );
    await user.click(screen.getByRole("button", { name: "Whole word" }));
    await waitFor(() =>
      expect(requests.at(-1)).toMatchObject({
        action: "find",
        whole_word: true,
      }),
    );
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("searchbox")).not.toBeInTheDocument();
    await waitFor(() =>
      expect(requests.at(-1)).toMatchObject({ action: "clear", query: "" }),
    );
  });

  it("submits a pending query before an immediate Enter and preserves newer live counts", async () => {
    const requests: Request[] = [];
    let release: () => void = () => undefined;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    let sentNext = false;
    server.use(
      http.post(path, async ({ request }) => {
        const body = (await request.json()) as Request;
        requests.push(body);
        if (body.action === "next") {
          await pending;
          sentNext = true;
        }
        return HttpResponse.json({
          find_seq: body.find_seq,
          matches: 8,
          active: body.action === "next" ? 2 : 1,
          capped: false,
        });
      }),
    );
    const { input, store, history } = setup();
    fireEvent.change(input, { target: { value: "needle" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() =>
      expect(requests.map((request) => request.action)).toEqual([
        "find",
        "next",
      ]),
    );
    act(() =>
      applyShellFixture(
        store,
        history.next({
          type: "find_updated",
          tab_id: tab,
          find_seq: requests[1].find_seq,
          matches: 9,
          active: 4,
          capped: false,
        }),
      ),
    );
    act(() => {
      release();
    });
    await waitFor(() => expect(sentNext).toBe(true));
    expect(screen.getByText("4/9")).toBeInTheDocument();
  });

  it("shows live counts without restoring a pending older reply or event", async () => {
    const requests: Request[] = [];
    let release: () => void = () => undefined;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    server.use(
      http.post(path, async ({ request }) => {
        const body = (await request.json()) as Request;
        requests.push(body);
        if (body.query === "old") await pending;
        return HttpResponse.json({
          find_seq: body.find_seq,
          matches: body.query === "old" ? 5 : 17,
          active: 1,
          capped: false,
        });
      }),
    );
    const { input, history, store } = setup();
    fireEvent.change(input, { target: { value: "old" } });
    await waitFor(() => expect(requests[0]?.query).toBe("old"));
    fireEvent.change(input, { target: { value: "new" } });
    expect(screen.queryByText("1/5")).not.toBeInTheDocument();
    act(() => {
      release();
    });
    await screen.findByText("1/17");
    const old = requests[0].find_seq;
    const latest = requests[1].find_seq;
    expect(latest).toBeGreaterThan(old);
    act(() =>
      applyShellFixture(
        store,
        history.next({
          type: "find_updated",
          tab_id: tab,
          find_seq: latest,
          active: 2,
          matches: 1000,
          capped: true,
        }),
        history.next({
          type: "find_updated",
          tab_id: tab,
          find_seq: old,
          active: 3,
          matches: 5,
          capped: false,
        }),
      ),
    );
    expect(screen.getByText("2/1000+")).toBeInTheDocument();
  });
});
