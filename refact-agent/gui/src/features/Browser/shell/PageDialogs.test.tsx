import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import type { ShellDialog } from "../../../services/refact/browserShellEvents";
import { server } from "../../../utils/mockServer";
import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../../utils/test-utils";
import { PageDialogs } from "./PageDialogs";
import {
  mentioning,
  recordingStore,
  renderWithRecordedStore,
  shellApiActions,
} from "./promptTestUtils";
import { TabModal } from "./TabModal";

const RUNTIME = "runtime-a";
const TAB = "tab-1";

function dialogFixture(overrides: Partial<ShellDialog> = {}): ShellDialog {
  return {
    dialog_id: "dlg-1",
    kind: "alert",
    message: "Hello from the page",
    default_prompt: "",
    frame_origin: "https://example.test",
    during_agent: false,
    opened_ms: 1_000,
    ...overrides,
  };
}

function respondRoute(reply?: () => Response | Promise<Response>) {
  const bodies: Record<string, unknown>[] = [];
  server.use(
    http.post("*/v1/browser/project/dialog/respond", async ({ request }) => {
      bodies.push((await request.json()) as Record<string, unknown>);
      return reply ? reply() : HttpResponse.json({ ok: true });
    }),
  );
  return bodies;
}

const stale = () =>
  HttpResponse.json(
    { detail: "dialog already closed", code: "stale_prompt" },
    { status: 409 },
  );

function Surface({ dialog }: { dialog: ShellDialog | null }) {
  return (
    <div data-browser-shell="">
      <button type="button">Page input</button>
      <TabModal open={dialog !== null} label="Page dialog">
        {dialog && (
          <PageDialogs runtimeId={RUNTIME} tabId={TAB} dialog={dialog} />
        )}
      </TabModal>
    </div>
  );
}

function renderDialog(dialog: ShellDialog) {
  const view = render(<Surface dialog={dialog} />);
  return {
    ...view,
    show: (next: ShellDialog | null) =>
      view.rerender(<Surface dialog={next} />),
  };
}

const answer = (dialog: ShellDialog, accept: boolean, extra = {}) => ({
  runtime_id: RUNTIME,
  tab_id: TAB,
  dialog_id: dialog.dialog_id,
  accept,
  ...extra,
});

describe("PageDialogs content", () => {
  it("titles the dialog with the engine-reported origin and quotes the page's message", () => {
    renderDialog(dialogFixture({ message: "Save the world?" }));
    const dialog = screen.getByRole("dialog", { name: "Page dialog" });
    expect(
      screen.getByRole("heading", { name: "https://example.test says" }),
    ).toBeInTheDocument();
    expect(dialog).toHaveTextContent("Save the world?");
  });

  it("falls back to a neutral title when the engine reports no origin", () => {
    renderDialog(dialogFixture({ frame_origin: "" }));
    expect(
      screen.getByRole("heading", { name: "This page says" }),
    ).toBeInTheDocument();
  });

  it("shows invisible and bidi characters of every page string as visible markers", () => {
    renderDialog(
      dialogFixture({
        frame_origin: "https://exa\u200Bmple.test",
        message: "Pay \u202E100\u200B now",
      }),
    );
    expect(
      screen.getByRole("heading", {
        name: "https://exa⟨U+200B⟩mple.test says",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText("Pay ⟨U+202E⟩100⟨U+200B⟩ now")).toBeInTheDocument();
  });

  it("cuts an oversized message and keeps it as plain text", () => {
    renderDialog(
      dialogFixture({
        message: `<img src=x onerror=alert(1)>${"x".repeat(6000)}`,
      }),
    );
    const quote = screen.getByText((text) => text.startsWith("<img src=x"));
    expect(quote.textContent).toHaveLength(4096);
    expect(quote.textContent?.endsWith("…")).toBe(true);
    expect(quote.querySelector("img")).toBeNull();
  });

  it("omits the quote for an empty message", () => {
    renderDialog(dialogFixture({ message: "" }));
    expect(screen.getByRole("dialog").querySelectorAll("div[id]")).toHaveLength(
      0,
    );
  });

  it("notes a dialog that opened while the agent was working, and only then", () => {
    const { show } = renderDialog(dialogFixture({ during_agent: true }));
    expect(
      screen.getByText("The agent was using this tab when this dialog opened."),
    ).toBeInTheDocument();
    show(dialogFixture({ dialog_id: "dlg-2", during_agent: false }));
    expect(screen.queryByText(/The agent was using this tab/)).toBeNull();
  });

  it.each([
    ["alert", ["OK"]],
    ["confirm", ["Cancel", "OK"]],
    ["prompt", ["Cancel", "OK"]],
    ["beforeunload", ["Leave", "Stay"]],
  ] as const)("offers the %s choices in order", (kind, labels) => {
    renderDialog(dialogFixture({ kind }));
    expect(
      within(screen.getByRole("dialog"))
        .getAllByRole("button")
        .map((button) => button.textContent),
    ).toEqual([...labels]);
  });

  it("asks the fixed beforeunload question and ignores any page-supplied text", () => {
    renderDialog(
      dialogFixture({ kind: "beforeunload", message: "Free iPad inside" }),
    );
    expect(screen.getByText("Leave site?")).toBeInTheDocument();
    expect(screen.getByRole("dialog")).toHaveTextContent(
      "Leave site? Changes you made may not be saved.",
    );
    expect(screen.queryByText(/Free iPad/)).toBeNull();
    expect(screen.queryByRole("checkbox")).toBeNull();
  });
});

describe("PageDialogs answers", () => {
  it("accepts an alert with OK", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture();
    const { user } = renderDialog(dialog);
    await user.click(screen.getByRole("button", { name: "OK" }));
    await waitFor(() => expect(bodies).toEqual([answer(dialog, true)]));
  });

  it("answers a confirm with Cancel or OK", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture({ kind: "confirm" });
    const { user, show } = renderDialog(dialog);
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(bodies).toEqual([answer(dialog, false)]));

    const second = dialogFixture({ kind: "confirm", dialog_id: "dlg-2" });
    show(second);
    await user.click(screen.getByRole("button", { name: "OK" }));
    await waitFor(() =>
      expect(bodies).toEqual([answer(dialog, false), answer(second, true)]),
    );
  });

  it("answers a prompt with the typed text, and with no text on Cancel", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture({
      kind: "prompt",
      message: "Your name?",
      default_prompt: "Ada",
    });
    const { user, show } = renderDialog(dialog);
    const field = screen.getByRole<HTMLInputElement>("textbox", {
      name: "Your name?",
    });
    expect(field).toHaveValue("Ada");
    await user.clear(field);
    await user.type(field, "Grace");
    await user.click(screen.getByRole("button", { name: "OK" }));
    await waitFor(() =>
      expect(bodies).toEqual([answer(dialog, true, { prompt_text: "Grace" })]),
    );

    const second = dialogFixture({ kind: "prompt", dialog_id: "dlg-2" });
    show(second);
    await user.type(screen.getByRole("textbox"), "ignored");
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(bodies[1]).toEqual(answer(second, false)));
  });

  it("returns an untouched default exactly as the page gave it, though it is shown with markers", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture({
      kind: "prompt",
      default_prompt: "a\u200Bb",
    });
    const { user } = renderDialog(dialog);
    expect(screen.getByRole("textbox")).toHaveValue("a⟨U+200B⟩b");
    await user.click(screen.getByRole("button", { name: "OK" }));
    await waitFor(() =>
      expect(bodies).toEqual([
        answer(dialog, true, { prompt_text: "a\u200Bb" }),
      ]),
    );
  });

  it("leaves or stays on a beforeunload prompt", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture({ kind: "beforeunload" });
    const { user, show } = renderDialog(dialog);
    await user.click(screen.getByRole("button", { name: "Leave" }));
    await waitFor(() => expect(bodies).toEqual([answer(dialog, true)]));

    const second = dialogFixture({ kind: "beforeunload", dialog_id: "dlg-2" });
    show(second);
    await user.click(screen.getByRole("button", { name: "Stay" }));
    await waitFor(() => expect(bodies[1]).toEqual(answer(second, false)));
  });

  it("sends a single answer when OK is pressed twice quickly", async () => {
    const bodies = respondRoute(
      () =>
        new Promise((resolve) =>
          setTimeout(() => resolve(HttpResponse.json({ ok: true })), 30),
        ),
    );
    const { user } = renderDialog(dialogFixture());
    const ok = screen.getByRole("button", { name: "OK" });
    await user.dblClick(ok);
    await waitFor(() => expect(bodies).toHaveLength(1));
    await new Promise((resolve) => setTimeout(resolve, 80));
    expect(bodies).toHaveLength(1);
  });
});

describe("PageDialogs keys", () => {
  it("accepts on Enter from the focused primary button", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture({ kind: "confirm" });
    const { user } = renderDialog(dialog);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
    );
    await user.keyboard("{Enter}");
    await waitFor(() => expect(bodies).toEqual([answer(dialog, true)]));
  });

  it("lets Enter on the focused Cancel button press Cancel, not OK", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture({ kind: "confirm" });
    const { user } = renderDialog(dialog);
    screen.getByRole("button", { name: "Cancel" }).focus();
    await user.keyboard("{Enter}");
    await waitFor(() => expect(bodies).toEqual([answer(dialog, false)]));
  });

  it("accepts a prompt on Enter in the field, with the typed text", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture({ kind: "prompt", default_prompt: "x" });
    const { user } = renderDialog(dialog);
    const field = screen.getByRole("textbox");
    await waitFor(() => expect(field).toHaveFocus());
    await user.type(field, "yz{Enter}");
    await waitFor(() =>
      expect(bodies).toEqual([answer(dialog, true, { prompt_text: "xyz" })]),
    );
  });

  it.each(["alert", "confirm", "prompt", "beforeunload"] as const)(
    "declines a %s on Escape",
    async (kind) => {
      const bodies = respondRoute();
      const dialog = dialogFixture({ kind });
      const { user } = renderDialog(dialog);
      await waitFor(() =>
        expect(screen.getByRole("dialog")).toContainElement(
          document.activeElement as HTMLElement,
        ),
      );
      await user.keyboard("{Escape}");
      await waitFor(() => expect(bodies).toEqual([answer(dialog, false)]));
    },
  );

  it("still answers keys after the user clicked on the message text", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture({ kind: "confirm", message: "Sure?" });
    const { user } = renderDialog(dialog);
    await user.click(screen.getByText("Sure?"));
    await user.keyboard("{Escape}");
    await waitFor(() => expect(bodies).toEqual([answer(dialog, false)]));
  });

  it("ignores auto-repeated Enter and Enter that commits an input method", async () => {
    const bodies = respondRoute();
    renderDialog(dialogFixture({ kind: "prompt" }));
    const field = screen.getByRole("textbox");
    fireEvent.keyDown(field, { key: "Enter", repeat: true });
    fireEvent.keyDown(field, { key: "Enter", isComposing: true });
    fireEvent.keyDown(field, { key: "Escape", isComposing: true });
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(bodies).toEqual([]);
  });
});

describe("PageDialogs suppression", () => {
  it("offers the checkbox for alert, confirm and prompt but not beforeunload", () => {
    const { show } = renderDialog(dialogFixture({ kind: "alert" }));
    const label = "Prevent this page from creating additional dialogs";
    expect(screen.getByRole("checkbox", { name: label })).not.toBeChecked();
    show(dialogFixture({ kind: "confirm", dialog_id: "2" }));
    expect(screen.getByRole("checkbox", { name: label })).toBeInTheDocument();
    show(dialogFixture({ kind: "prompt", dialog_id: "3" }));
    expect(screen.getByRole("checkbox", { name: label })).toBeInTheDocument();
    show(dialogFixture({ kind: "beforeunload", dialog_id: "4" }));
    expect(screen.queryByRole("checkbox")).toBeNull();
  });

  it("asks the engine to suppress further dialogs for either answer, and only when checked", async () => {
    const bodies = respondRoute();
    const dialog = dialogFixture({ kind: "confirm" });
    const { user, show } = renderDialog(dialog);
    await user.click(screen.getByRole("checkbox"));
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() =>
      expect(bodies).toEqual([
        answer(dialog, false, { suppress_further: true }),
      ]),
    );

    const second = dialogFixture({ kind: "confirm", dialog_id: "dlg-2" });
    show(second);
    expect(screen.getByRole("checkbox")).not.toBeChecked();
    await user.click(screen.getByRole("button", { name: "OK" }));
    await waitFor(() => expect(bodies[1]).toEqual(answer(second, true)));
  });
});

describe("PageDialogs failures", () => {
  it("closes quietly when the prompt is already gone: no error, no further answers", async () => {
    const bodies = respondRoute(stale);
    const dialog = dialogFixture({ kind: "confirm" });
    const { user, show } = renderDialog(dialog);
    await user.click(screen.getByRole("button", { name: "OK" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toBeDisabled(),
    );
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeDisabled();
    fireEvent.keyDown(screen.getByRole("heading"), { key: "Escape" });
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(bodies).toHaveLength(1);

    show(null);
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it.each([
    ["a restarted browser", 409, { code: "stale_runtime", detail: "x" }],
    ["a closed tab", 410, { code: "tab_gone", detail: "x" }],
    ["an unknown prompt", 404, { code: "not_found", detail: "x" }],
  ])("treats %s as nothing left to answer", async (_label, status, body) => {
    respondRoute(() => HttpResponse.json(body, { status }));
    const { user } = renderDialog(dialogFixture());
    await user.click(screen.getByRole("button", { name: "OK" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toBeDisabled(),
    );
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("reports any other failure and lets the user try again", async () => {
    let calls = 0;
    const bodies = respondRoute(() =>
      ++calls === 1
        ? HttpResponse.json({ detail: "Engine is busy" }, { status: 500 })
        : HttpResponse.json({ ok: true }),
    );
    const dialog = dialogFixture({ kind: "confirm" });
    const { user } = renderDialog(dialog);
    await user.click(screen.getByRole("button", { name: "OK" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Engine is busy",
    );
    const ok = screen.getByRole("button", { name: "OK" });
    expect(ok).toBeEnabled();

    await user.click(ok);
    await waitFor(() =>
      expect(bodies).toEqual([answer(dialog, true), answer(dialog, true)]),
    );
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
  });
});

describe("PageDialogs focus and identity", () => {
  it.each([
    ["alert", "OK"],
    ["confirm", "OK"],
    ["beforeunload", "Leave"],
  ] as const)("focuses the primary button of a %s", async (kind, name) => {
    renderDialog(dialogFixture({ kind }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name })).toHaveFocus(),
    );
  });

  it("focuses and selects the field of a prompt", async () => {
    renderDialog(dialogFixture({ kind: "prompt", default_prompt: "draft" }));
    const field = screen.getByRole<HTMLInputElement>("textbox");
    await waitFor(() => expect(field).toHaveFocus());
    expect([field.selectionStart, field.selectionEnd]).toEqual([0, 5]);
  });

  it("returns focus to the page input once the dialog is gone", async () => {
    const { rerender } = render(<Surface dialog={null} />);
    const pageInput = screen.getByRole("button", { name: "Page input" });
    pageInput.focus();
    rerender(<Surface dialog={dialogFixture()} />);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
    );
    rerender(<Surface dialog={null} />);
    await waitFor(() => expect(pageInput).toHaveFocus());
  });

  it("starts a following dialog of the same page from scratch", async () => {
    respondRoute(stale);
    const first = dialogFixture({ kind: "prompt", default_prompt: "one" });
    const { user, show } = renderDialog(first);
    await user.click(screen.getByRole("checkbox"));
    await user.type(screen.getByRole("textbox"), "-edited");
    await user.click(screen.getByRole("button", { name: "OK" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toBeDisabled(),
    );

    show(
      dialogFixture({
        kind: "prompt",
        dialog_id: "dlg-2",
        default_prompt: "two",
        opened_ms: 2_000,
      }),
    );
    expect(screen.getByRole("textbox")).toHaveValue("two");
    expect(screen.getByRole("textbox")).toBeEnabled();
    expect(screen.getByRole("checkbox")).not.toBeChecked();
    expect(screen.getByRole("button", { name: "OK" })).toBeEnabled();
  });
});

function WithComposer({ dialog }: { dialog: ShellDialog | null }) {
  return (
    <div>
      <input aria-label="Chat composer" />
      <Surface dialog={dialog} />
    </div>
  );
}

describe("PageDialogs when one dialog replaces another", () => {
  it.each([
    ["alert", "OK"],
    ["confirm", "OK"],
    ["beforeunload", "Leave"],
  ] as const)(
    "gives the focus to the primary button of a %s that replaces the answered dialog",
    async (kind, name) => {
      const { show } = renderDialog(dialogFixture({ kind: "confirm" }));
      await waitFor(() =>
        expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
      );

      show(dialogFixture({ kind, dialog_id: "dlg-2", opened_ms: 2_000 }));

      await waitFor(() =>
        expect(screen.getByRole("button", { name })).toHaveFocus(),
      );
    },
  );

  it("gives the focus to, and selects, the field of a prompt that replaces the answered dialog", async () => {
    const { show } = renderDialog(dialogFixture({ kind: "confirm" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
    );

    show(
      dialogFixture({
        kind: "prompt",
        dialog_id: "dlg-2",
        default_prompt: "draft",
        opened_ms: 2_000,
      }),
    );

    const field = await screen.findByRole<HTMLInputElement>("textbox");
    await waitFor(() => expect(field).toHaveFocus());
    expect([field.selectionStart, field.selectionEnd]).toEqual([0, 5]);
  });

  it("answers the replacing dialog from the keyboard at once", async () => {
    const bodies = respondRoute();
    const { show, user } = renderDialog(dialogFixture({ kind: "confirm" }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
    );
    const second = dialogFixture({
      kind: "confirm",
      dialog_id: "dlg-2",
      opened_ms: 2_000,
    });

    show(second);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "OK" })).toHaveFocus(),
    );
    await user.keyboard("{Escape}");

    await waitFor(() => expect(bodies).toEqual([answer(second, false)]));
  });

  it("does not take the focus from the chat composer for a dialog that replaces another", async () => {
    const view = render(<WithComposer dialog={null} />);
    const chat = screen.getByRole("textbox", { name: "Chat composer" });
    chat.focus();

    view.rerender(<WithComposer dialog={dialogFixture({ kind: "confirm" })} />);
    await screen.findByRole("dialog");
    view.rerender(
      <WithComposer
        dialog={dialogFixture({
          kind: "confirm",
          dialog_id: "dlg-2",
          opened_ms: 2_000,
        })}
      />,
    );
    await new Promise((resolve) => setTimeout(resolve, 30));

    expect(chat).toHaveFocus();
  });
});

describe("PageDialogs privacy of the typed answer", () => {
  const ANSWER = "pin-4711-correct-horse";

  it("sends the typed answer to the engine but never lets it into a dispatched action or the store", async () => {
    const bodies = respondRoute();
    const { store, actions } = recordingStore();
    const dialog = dialogFixture({ kind: "prompt", message: "Your PIN?" });
    const { user } = renderWithRecordedStore(
      <Surface dialog={dialog} />,
      store,
    );

    await user.type(screen.getByRole("textbox"), ANSWER);
    await user.click(screen.getByRole("button", { name: "OK" }));
    await waitFor(() => expect(bodies).toHaveLength(1));

    expect(bodies).toEqual([answer(dialog, true, { prompt_text: ANSWER })]);
    expect(mentioning(actions, ANSWER)).toEqual([]);
    expect(shellApiActions(actions)).toEqual([]);
    expect(JSON.stringify(store.getState())).not.toContain(ANSWER);
  });

  it("keeps the answer out of every action when the engine refuses it too", async () => {
    const bodies = respondRoute(() =>
      HttpResponse.json({ detail: "Engine is busy" }, { status: 500 }),
    );
    const { store, actions } = recordingStore();
    const dialog = dialogFixture({ kind: "prompt", message: "Your PIN?" });
    const { user } = renderWithRecordedStore(
      <Surface dialog={dialog} />,
      store,
    );

    await user.type(screen.getByRole("textbox"), ANSWER);
    await user.click(screen.getByRole("button", { name: "OK" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Engine is busy",
    );
    expect(bodies).toHaveLength(1);
    expect(mentioning(actions, ANSWER)).toEqual([]);
  });

  it("answers through the engine address and authorization header every other browser request uses", async () => {
    const seen: { url: string; authorization: string | null }[] = [];
    server.use(
      http.post("*/v1/browser/project/dialog/respond", ({ request }) => {
        seen.push({
          url: request.url,
          authorization: request.headers.get("authorization"),
        });
        return HttpResponse.json({ ok: true });
      }),
    );
    const { store } = recordingStore({ apiKey: "key-123", lspPort: 8123 });
    const { user } = renderWithRecordedStore(
      <Surface dialog={dialogFixture()} />,
      store,
    );

    await user.click(screen.getByRole("button", { name: "OK" }));

    await waitFor(() =>
      expect(seen).toEqual([
        {
          url: "http://127.0.0.1:8123/v1/browser/project/dialog/respond",
          authorization: "Bearer key-123",
        },
      ]),
    );
  });
});

describe("PageDialogs held keys", () => {
  it.each(["alert", "confirm", "beforeunload"] as const)(
    "refuses an auto-repeated Enter even when it lands on the focused button of a %s",
    async (kind) => {
      const bodies = respondRoute();
      renderDialog(dialogFixture({ kind }));
      const primary = screen
        .getAllByRole("button")
        .find((button) => button.hasAttribute("data-autofocus"));
      if (!primary) throw new Error("no primary button");
      await waitFor(() => expect(primary).toHaveFocus());

      expect(fireEvent.keyDown(primary, { key: "Enter", repeat: true })).toBe(
        false,
      );
      expect(fireEvent.keyDown(primary, { key: "Enter" })).toBe(true);
      await new Promise((resolve) => setTimeout(resolve, 20));
      expect(bodies).toEqual([]);
    },
  );
});
