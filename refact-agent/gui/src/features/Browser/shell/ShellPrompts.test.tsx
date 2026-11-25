import { http, HttpResponse } from "msw";
import { describe, expect, it, vi } from "vitest";
import type {
  ShellAuthChallenge,
  ShellChooser,
  ShellDialog,
  ShellEvent,
} from "../../../services/refact/browserShellEvents";
import { server } from "../../../utils/mockServer";
import { act as rtlAct } from "@testing-library/react";
import { render, screen, waitFor, within } from "../../../utils/test-utils";
import { BrowserShell } from "./BrowserShell";
import { applyShellEvents } from "./browserShellSlice";
import { createShellCommandBus } from "./shellCommands";
import { shellHistory, shellTab } from "./testUtils";
import type { ShellNavigationRunner } from "./types";

const syncAct = rtlAct as unknown as (callback: () => void) => void;

const RUNTIME = "runtime-a";
const TAB = "tab-1";

const dialog = (overrides: Partial<ShellDialog> = {}): ShellDialog => ({
  dialog_id: "dlg-1",
  kind: "confirm",
  message: "Delete everything?",
  default_prompt: "",
  frame_origin: "https://example.test",
  during_agent: false,
  opened_ms: 1_000,
  ...overrides,
});

const challenge = (
  overrides: Partial<ShellAuthChallenge> = {},
): ShellAuthChallenge => ({
  auth_id: "auth-1",
  origin: "https://example.test",
  realm: "Staging",
  scheme: "basic",
  is_proxy: false,
  retry: false,
  insecure: false,
  opened_ms: 1_000,
  ...overrides,
});

const chooser = (overrides: Partial<ShellChooser> = {}): ShellChooser => ({
  chooser_id: "chooser-1",
  mode: "multiple",
  accept: [],
  directory: false,
  frame_origin: "https://example.test",
  opened_ms: 1_000,
  ...overrides,
});

function respond(path: string, reply?: () => Response) {
  const bodies: Record<string, unknown>[] = [];
  server.use(
    http.post(`*/v1/browser/project/${path}`, async ({ request }) => {
      bodies.push((await request.json()) as Record<string, unknown>);
      return reply?.() ?? HttpResponse.json({ ok: true });
    }),
  );
  return bodies;
}

function setup({ composer = false }: { composer?: boolean } = {}) {
  const commands = createShellCommandBus();
  const run = vi.fn<ShellNavigationRunner>(async (perform) => {
    await perform();
    return true;
  });
  const view = render(
    <div>
      {composer && <input aria-label="Chat composer" />}
      <BrowserShell
        tabId={TAB}
        runtimeId={RUNTIME}
        url="https://example.test/page"
        live
        disabled={false}
        run={run}
        onError={() => undefined}
        commands={commands}
      >
        <button type="button">Page input</button>
      </BrowserShell>
    </div>,
  );
  const history = shellHistory(RUNTIME);
  const apply = (...events: ShellEvent[]) =>
    syncAct(() => {
      view.store.dispatch(
        applyShellEvents(events.map((event) => history.next(event))),
      );
    });
  syncAct(() => {
    view.store.dispatch(applyShellEvents([history.snapshot([shellTab(TAB)])]));
  });
  return { ...view, apply };
}

describe("page prompts inside the browser shell", () => {
  it("shows a pending page dialog over the page area, and removes it when the engine closes it", async () => {
    const bodies = respond("dialog/respond");
    const { apply, user } = setup();
    const pageInput = screen.getByRole("button", { name: "Page input" });
    pageInput.focus();
    expect(screen.queryByRole("dialog")).toBeNull();

    apply({ type: "dialog_opened", tab_id: TAB, dialog: dialog() });
    const modal = await screen.findByRole("dialog", { name: "Page dialog" });
    expect(modal).toHaveTextContent("Delete everything?");
    expect(
      screen.getByRole("toolbar", { name: "Browser toolbar" }),
    ).not.toContainElement(modal);
    await waitFor(() =>
      expect(within(modal).getByRole("button", { name: "OK" })).toHaveFocus(),
    );

    await user.click(within(modal).getByRole("button", { name: "OK" }));
    await waitFor(() =>
      expect(bodies).toEqual([
        {
          runtime_id: RUNTIME,
          tab_id: TAB,
          dialog_id: "dlg-1",
          accept: true,
        },
      ]),
    );
    expect(screen.getByRole("dialog")).toBeInTheDocument();

    apply({
      type: "dialog_closed",
      tab_id: TAB,
      dialog_id: "dlg-1",
      by: "user",
    });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await waitFor(() => expect(pageInput).toHaveFocus());
  });

  it("closes quietly when the engine says the dialog was already answered", async () => {
    respond("dialog/respond", () =>
      HttpResponse.json(
        { detail: "gone", code: "stale_prompt" },
        { status: 409 },
      ),
    );
    const { apply, user } = setup();
    apply({ type: "dialog_opened", tab_id: TAB, dialog: dialog() });
    await user.click(await screen.findByRole("button", { name: "OK" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toBeDisabled(),
    );
    expect(screen.queryByRole("alert")).toBeNull();

    apply({
      type: "dialog_closed",
      tab_id: TAB,
      dialog_id: "dlg-1",
      by: "agent",
    });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("shows the next dialog of the page fresh when it replaces the answered one in one batch", async () => {
    respond("dialog/respond");
    const { apply, user } = setup();
    apply({
      type: "dialog_opened",
      tab_id: TAB,
      dialog: dialog({ kind: "prompt", default_prompt: "one" }),
    });
    await user.click(await screen.findByRole("button", { name: "OK" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toBeDisabled(),
    );

    apply(
      { type: "dialog_closed", tab_id: TAB, dialog_id: "dlg-1", by: "user" },
      {
        type: "dialog_opened",
        tab_id: TAB,
        dialog: dialog({
          dialog_id: "dlg-2",
          kind: "prompt",
          default_prompt: "two",
          opened_ms: 2_000,
        }),
      },
    );
    await waitFor(() => expect(screen.getByRole("textbox")).toHaveValue("two"));
    expect(screen.getByRole("button", { name: "OK" })).toBeEnabled();
  });

  it("keeps Enter and Escape working for back-to-back dialogs that arrive in one batch", async () => {
    const bodies = respond("dialog/respond");
    const { apply, user } = setup();
    screen.getByRole("button", { name: "Page input" }).focus();
    apply({ type: "dialog_opened", tab_id: TAB, dialog: dialog() });
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
    );
    await user.keyboard("{Enter}");
    await waitFor(() => expect(bodies).toHaveLength(1));

    apply(
      { type: "dialog_closed", tab_id: TAB, dialog_id: "dlg-1", by: "user" },
      {
        type: "dialog_opened",
        tab_id: TAB,
        dialog: dialog({
          dialog_id: "dlg-2",
          message: "Second?",
          opened_ms: 2_000,
        }),
      },
    );
    await screen.findByText("Second?");
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
    );
    await user.keyboard("{Escape}");
    await waitFor(() => expect(bodies).toHaveLength(2));
    expect(bodies[1]).toMatchObject({ dialog_id: "dlg-2", accept: false });

    apply(
      { type: "dialog_closed", tab_id: TAB, dialog_id: "dlg-2", by: "user" },
      {
        type: "dialog_opened",
        tab_id: TAB,
        dialog: dialog({
          dialog_id: "dlg-3",
          kind: "prompt",
          message: "Third?",
          default_prompt: "x",
          opened_ms: 3_000,
        }),
      },
    );
    const field = await screen.findByRole("textbox");
    await waitFor(() => expect(field).toHaveFocus());
    await user.type(field, "y{Enter}");
    await waitFor(() => expect(bodies).toHaveLength(3));
    expect(bodies[2]).toMatchObject({
      dialog_id: "dlg-3",
      accept: true,
      prompt_text: "xy",
    });
  });

  it("focuses the username field of a repeated sign-in challenge that arrives in the same batch as the resolution", async () => {
    const bodies = respond("auth/respond");
    const { apply, user } = setup();
    screen.getByRole("button", { name: "Page input" }).focus();
    apply({ type: "auth_required", tab_id: TAB, auth: challenge() });
    const username = await screen.findByLabelText("Username");
    await waitFor(() => expect(username).toHaveFocus());
    await user.type(screen.getByLabelText("Password"), "wrong{Enter}");
    await waitFor(() => expect(bodies).toHaveLength(1));

    apply(
      { type: "auth_resolved", tab_id: TAB, auth_id: "auth-1", by: "user" },
      {
        type: "auth_required",
        tab_id: TAB,
        auth: challenge({ auth_id: "auth-2", retry: true, opened_ms: 2_000 }),
      },
    );

    await waitFor(() =>
      expect(screen.getByLabelText("Username")).toHaveFocus(),
    );
    await user.type(screen.getByLabelText("Password"), "right");
    await user.keyboard("{Escape}");
    await waitFor(() => expect(bodies).toHaveLength(2));
    expect(bodies[1]).toMatchObject({ auth_id: "auth-2", action: "cancel" });
  });

  it("never takes the focus from the chat composer for a dialog that replaces another", async () => {
    respond("dialog/respond");
    const { apply } = setup({ composer: true });
    const chat = screen.getByRole("textbox", { name: "Chat composer" });
    chat.focus();
    apply({ type: "dialog_opened", tab_id: TAB, dialog: dialog() });
    await screen.findByRole("dialog");
    expect(chat).toHaveFocus();

    apply(
      { type: "dialog_closed", tab_id: TAB, dialog_id: "dlg-1", by: "page" },
      {
        type: "dialog_opened",
        tab_id: TAB,
        dialog: dialog({
          dialog_id: "dlg-2",
          message: "Second?",
          opened_ms: 2_000,
        }),
      },
    );
    await screen.findByText("Second?");
    await new Promise((resolve) => setTimeout(resolve, 30));

    expect(chat).toHaveFocus();
  });

  it("asks for sign-in after the dialog is gone, and asks again with an incorrect notice", async () => {
    const bodies = respond("auth/respond");
    const { apply, user } = setup();
    apply(
      { type: "dialog_opened", tab_id: TAB, dialog: dialog() },
      { type: "auth_required", tab_id: TAB, auth: challenge() },
    );
    const modal = await screen.findByRole("dialog", { name: "Page dialog" });
    expect(within(modal).queryByText("Sign in")).toBeNull();

    apply({
      type: "dialog_closed",
      tab_id: TAB,
      dialog_id: "dlg-1",
      by: "user",
    });
    const signIn = await screen.findByRole("dialog", { name: "Sign in" });
    await user.type(within(signIn).getByLabelText("Username"), "ada");
    await user.type(within(signIn).getByLabelText("Password"), "pw{Enter}");
    await waitFor(() =>
      expect(bodies).toEqual([
        {
          runtime_id: RUNTIME,
          tab_id: TAB,
          auth_id: "auth-1",
          action: "provide",
          username: "ada",
          password: "pw",
        },
      ]),
    );

    apply(
      { type: "auth_resolved", tab_id: TAB, auth_id: "auth-1", by: "user" },
      {
        type: "auth_required",
        tab_id: TAB,
        auth: challenge({ auth_id: "auth-2", retry: true, opened_ms: 2_000 }),
      },
    );
    await waitFor(() =>
      expect(screen.getByRole("alert")).toHaveTextContent("Incorrect username"),
    );
    expect(screen.getByLabelText("Username")).toHaveValue("");
    expect(screen.getByLabelText("Password")).toBeEnabled();

    apply({
      type: "auth_resolved",
      tab_id: TAB,
      auth_id: "auth-2",
      by: "cancel",
    });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("shows a pending file chooser as an info bar over the page, not as a modal", async () => {
    const bodies = respond("chooser/cancel");
    const { apply, user } = setup();
    apply({ type: "file_chooser_opened", tab_id: TAB, chooser: chooser() });
    const bar = await screen.findByRole("group", {
      name: "File upload request",
    });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(bar).toHaveTextContent("https://example.test wants files");

    await user.click(within(bar).getByRole("button", { name: "Cancel" }));
    await waitFor(() =>
      expect(bodies).toEqual([
        { runtime_id: RUNTIME, tab_id: TAB, chooser_id: "chooser-1" },
      ]),
    );
    apply({
      type: "file_chooser_closed",
      tab_id: TAB,
      chooser_id: "chooser-1",
      by: "cancel",
    });
    await waitFor(() => expect(screen.queryByRole("group")).toBeNull());
  });
});
