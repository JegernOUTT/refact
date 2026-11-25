import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ShellAuthChallenge } from "../../../services/refact/browserShellEvents";
import { server } from "../../../utils/mockServer";
import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../../utils/test-utils";
import { AuthPrompt } from "./AuthPrompt";
import {
  mentioning,
  recordingStore,
  renderWithRecordedStore,
  shellApiActions,
} from "./promptTestUtils";
import { TabModal } from "./TabModal";

const RUNTIME = "runtime-a";
const TAB = "tab-1";
const SECRET = "hunter2-correct-horse";

function authFixture(
  overrides: Partial<ShellAuthChallenge> = {},
): ShellAuthChallenge {
  return {
    auth_id: "auth-1",
    origin: "https://example.test",
    realm: "Staging area",
    scheme: "basic",
    is_proxy: false,
    retry: false,
    insecure: false,
    opened_ms: 1_000,
    ...overrides,
  };
}

function respondRoute(reply?: () => Response | Promise<Response>) {
  const bodies: Record<string, unknown>[] = [];
  server.use(
    http.post("*/v1/browser/project/auth/respond", async ({ request }) => {
      bodies.push((await request.json()) as Record<string, unknown>);
      return reply ? reply() : HttpResponse.json({ ok: true });
    }),
  );
  return bodies;
}

const stale = () =>
  HttpResponse.json(
    { detail: "challenge already resolved", code: "stale_prompt" },
    { status: 409 },
  );

function Surface({ auth }: { auth: ShellAuthChallenge | null }) {
  return (
    <div data-browser-shell="">
      <TabModal open={auth !== null} label="Sign in">
        {auth && <AuthPrompt runtimeId={RUNTIME} tabId={TAB} auth={auth} />}
      </TabModal>
    </div>
  );
}

function renderPrompt(auth: ShellAuthChallenge) {
  const view = render(<Surface auth={auth} />);
  return {
    ...view,
    show: (next: ShellAuthChallenge | null) =>
      view.rerender(<Surface auth={next} />),
  };
}

const username = () =>
  screen.getByRole<HTMLInputElement>("textbox", { name: "Username" });
const password = () => screen.getByLabelText<HTMLInputElement>("Password");

const answer = (extra: Record<string, unknown>, id = "auth-1") => ({
  runtime_id: RUNTIME,
  tab_id: TAB,
  auth_id: id,
  ...extra,
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe("AuthPrompt content", () => {
  it("asks the user to sign in to the engine-reported origin and shows the realm as quoted site text", () => {
    renderPrompt(authFixture());
    const dialog = screen.getByRole("dialog", { name: "Sign in" });
    expect(
      within(dialog).getByRole("heading", { name: "Sign in" }),
    ).toBeInTheDocument();
    expect(dialog).toHaveTextContent(
      "https://example.test requires a username and password.",
    );
    expect(within(dialog).getByText("Realm")).toBeInTheDocument();
    expect(within(dialog).getByText("Staging area")).toBeInTheDocument();
    expect(password()).toHaveAttribute("type", "password");
  });

  it("names the proxy when the challenge comes from one", () => {
    renderPrompt(
      authFixture({ is_proxy: true, origin: "http://proxy.lan:3128" }),
    );
    expect(screen.getByRole("dialog")).toHaveTextContent(
      "The proxy http://proxy.lan:3128 requires a username and password.",
    );
  });

  it("omits the realm section when the site gave none", () => {
    renderPrompt(authFixture({ realm: "" }));
    expect(
      screen.getByRole("heading", { name: "Sign in" }),
    ).toBeInTheDocument();
    expect(screen.queryByText("Realm")).toBeNull();
  });

  it("shows invisible and bidi characters of the origin and realm as visible markers", () => {
    renderPrompt(
      authFixture({
        origin: "https://exa\u200Bmple.test",
        realm: "Admin \u202Etxt.exe",
      }),
    );
    expect(screen.getByRole("dialog")).toHaveTextContent(
      "https://exa⟨U+200B⟩mple.test requires",
    );
    expect(screen.getByText("Admin ⟨U+202E⟩txt.exe")).toBeInTheDocument();
  });

  it("warns that credentials travel unencrypted on an insecure connection, and only then", () => {
    const { show } = renderPrompt(authFixture({ insecure: true }));
    expect(
      screen.getByText(
        /Your username and password will be sent without encryption/,
      ),
    ).toBeInTheDocument();
    show(authFixture({ auth_id: "auth-2", insecure: false }));
    expect(screen.queryByText(/without encryption/)).toBeNull();
  });

  it("flags a repeated challenge as incorrect credentials, and only then", () => {
    const { show } = renderPrompt(authFixture({ retry: true }));
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Incorrect username or password",
    );
    show(authFixture({ auth_id: "auth-2", retry: false }));
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("tells the host browser's password manager not to save or fill a site's credentials under the GUI's own origin", () => {
    renderPrompt(authFixture());
    expect(password()).toHaveAttribute("autocomplete", "new-password");
    expect(username()).toHaveAttribute("autocomplete", "off");
    expect(screen.getByRole("dialog").querySelector("form")).toHaveAttribute(
      "autocomplete",
      "off",
    );
  });

  it("focuses the username field", async () => {
    renderPrompt(authFixture());
    await waitFor(() => expect(username()).toHaveFocus());
  });
});

describe("AuthPrompt answers", () => {
  it("provides the typed credentials", async () => {
    const bodies = respondRoute();
    const { user } = renderPrompt(authFixture());
    await user.type(username(), "ada");
    await user.type(password(), SECRET);
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() =>
      expect(bodies).toEqual([
        answer({ action: "provide", username: "ada", password: SECRET }),
      ]),
    );
  });

  it("submits on Enter from either field", async () => {
    const bodies = respondRoute();
    const { user } = renderPrompt(authFixture());
    await user.type(username(), "ada");
    await user.type(password(), "pw{Enter}");
    await waitFor(() =>
      expect(bodies).toEqual([
        answer({ action: "provide", username: "ada", password: "pw" }),
      ]),
    );
  });

  it("cancels without ever sending what was typed", async () => {
    const bodies = respondRoute();
    const { user } = renderPrompt(authFixture());
    await user.type(username(), "ada");
    await user.type(password(), SECRET);
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(bodies).toEqual([answer({ action: "cancel" })]));
    expect(username()).toHaveValue("");
    expect(password()).toHaveValue("");
  });

  it("cancels on Escape, also without the typed text", async () => {
    const bodies = respondRoute();
    const { user } = renderPrompt(authFixture());
    await user.type(password(), SECRET);
    await user.keyboard("{Escape}");
    await waitFor(() => expect(bodies).toEqual([answer({ action: "cancel" })]));
  });

  it("still cancels on Escape after the user clicked on the heading", async () => {
    const bodies = respondRoute();
    const { user } = renderPrompt(authFixture());
    await user.click(screen.getByRole("heading", { name: "Sign in" }));
    await user.keyboard("{Escape}");
    await waitFor(() => expect(bodies).toEqual([answer({ action: "cancel" })]));
  });

  it("ignores Escape that ends an input-method composition", async () => {
    const bodies = respondRoute();
    renderPrompt(authFixture());
    fireEvent.keyDown(username(), { key: "Escape", isComposing: true });
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(bodies).toEqual([]);
  });

  it("clears both fields once the credentials are sent, and sends them once", async () => {
    const bodies = respondRoute(
      () =>
        new Promise((resolve) =>
          setTimeout(() => resolve(HttpResponse.json({ ok: true })), 30),
        ),
    );
    const { user } = renderPrompt(authFixture());
    await user.type(username(), "ada");
    await user.type(password(), SECRET);
    const submit = screen.getByRole("button", { name: "Sign in" });
    await user.dblClick(submit);
    await waitFor(() => expect(password()).toHaveValue(""));
    expect(username()).toHaveValue("");
    expect(username()).toBeDisabled();
    expect(submit).toBeDisabled();
    expect(bodies).toHaveLength(1);
  });

  it("starts a repeated challenge with empty, enabled fields", async () => {
    respondRoute();
    const { user, show } = renderPrompt(authFixture());
    await user.type(username(), "ada");
    await user.type(password(), "wrong");
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(username()).toBeDisabled());

    show(authFixture({ auth_id: "auth-2", retry: true, opened_ms: 2_000 }));
    expect(username()).toBeEnabled();
    expect(username()).toHaveValue("");
    expect(password()).toHaveValue("");
    expect(screen.getByRole("button", { name: "Sign in" })).toBeEnabled();
  });
});

const USER_NAME = "ada.lovelace@example.test";

describe("AuthPrompt credential hygiene", () => {
  it("sends the credentials to the engine but never lets them into a dispatched action, the store, the console or web storage", async () => {
    const logged = (["log", "info", "warn", "error", "debug"] as const).map(
      (method) => vi.spyOn(console, method).mockImplementation(() => undefined),
    );
    const bodies = respondRoute();
    const { store, actions } = recordingStore();
    const { user } = renderWithRecordedStore(
      <Surface auth={authFixture()} />,
      store,
    );
    await user.type(username(), USER_NAME);
    await user.type(password(), SECRET);
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(bodies).toHaveLength(1));
    await waitFor(() => expect(password()).toHaveValue(""));

    expect(bodies).toEqual([
      answer({ action: "provide", username: USER_NAME, password: SECRET }),
    ]);
    expect(mentioning(actions, SECRET, USER_NAME)).toEqual([]);
    expect(shellApiActions(actions)).toEqual([]);
    const stored = [localStorage, sessionStorage].flatMap((storage) =>
      Array.from({ length: storage.length }, (_, index) => {
        const key = storage.key(index);
        return key === null ? "" : `${key}=${storage.getItem(key) ?? ""}`;
      }),
    );
    for (const secret of [SECRET, USER_NAME]) {
      expect(JSON.stringify(store.getState())).not.toContain(secret);
      expect(JSON.stringify(logged.map((spy) => spy.mock.calls))).not.toContain(
        secret,
      );
      expect(stored.join("\n")).not.toContain(secret);
      expect(document.body.innerHTML).not.toContain(secret);
    }
  });

  it("keeps the credentials out of every action when the engine refuses the answer too", async () => {
    const bodies = respondRoute(() =>
      HttpResponse.json({ detail: "Engine is busy" }, { status: 500 }),
    );
    const { store, actions } = recordingStore();
    const { user } = renderWithRecordedStore(
      <Surface auth={authFixture()} />,
      store,
    );
    await user.type(username(), USER_NAME);
    await user.type(password(), SECRET);
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Engine is busy",
    );
    expect(bodies).toHaveLength(1);
    expect(mentioning(actions, SECRET, USER_NAME)).toEqual([]);
    expect(JSON.stringify(store.getState())).not.toContain(SECRET);
  });

  it("answers through the engine address and authorization header every other browser request uses", async () => {
    const seen: { url: string; authorization: string | null }[] = [];
    server.use(
      http.post("*/v1/browser/project/auth/respond", ({ request }) => {
        seen.push({
          url: request.url,
          authorization: request.headers.get("authorization"),
        });
        return HttpResponse.json({ ok: true });
      }),
    );
    const { store } = recordingStore({ apiKey: "key-123", lspPort: 8123 });
    const { user } = renderWithRecordedStore(
      <Surface auth={authFixture()} />,
      store,
    );
    await user.type(password(), "pw");
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() =>
      expect(seen).toEqual([
        {
          url: "http://127.0.0.1:8123/v1/browser/project/auth/respond",
          authorization: "Bearer key-123",
        },
      ]),
    );
  });

  it("drops an unanswered request when the prompt goes away", async () => {
    let dropped = false;
    const requested = { value: false };
    server.use(
      http.post("*/v1/browser/project/auth/respond", ({ request }) => {
        requested.value = true;
        request.signal.addEventListener("abort", () => {
          dropped = true;
        });
        return new Promise<Response>(() => undefined);
      }),
    );
    const { user, show } = renderPrompt(authFixture());
    await user.type(password(), SECRET);
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(requested.value).toBe(true));

    show(null);

    await waitFor(() => expect(dropped).toBe(true));
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});

describe("AuthPrompt failures", () => {
  it("closes quietly when the challenge is already gone", async () => {
    const bodies = respondRoute(stale);
    const { user, show } = renderPrompt(authFixture());
    await user.type(password(), SECRET);
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(password()).toBeDisabled());
    expect(screen.queryByRole("alert")).toBeNull();
    expect(password()).toHaveValue("");
    expect(screen.getByRole("button", { name: "Cancel" })).toBeDisabled();
    fireEvent.keyDown(screen.getByRole("heading"), { key: "Escape" });
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(bodies).toHaveLength(1);

    show(null);
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("reports any other failure, keeps what was typed and lets the user retry", async () => {
    let calls = 0;
    const bodies = respondRoute(() =>
      ++calls === 1
        ? HttpResponse.json({ detail: "Engine is busy" }, { status: 500 })
        : HttpResponse.json({ ok: true }),
    );
    const { user } = renderPrompt(authFixture());
    await user.type(username(), "ada");
    await user.type(password(), "pw");
    await user.click(screen.getByRole("button", { name: "Sign in" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Engine is busy",
    );
    expect(username()).toHaveValue("ada");
    expect(password()).toHaveValue("pw");
    expect(username()).toBeEnabled();

    await user.click(screen.getByRole("button", { name: "Sign in" }));
    await waitFor(() => expect(bodies).toHaveLength(2));
    expect(bodies[1]).toEqual(
      answer({ action: "provide", username: "ada", password: "pw" }),
    );
    await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
  });
});

describe("AuthPrompt when a challenge replaces another", () => {
  it("focuses the username field of a repeated challenge that replaces the answered one", async () => {
    respondRoute();
    const { user, show } = renderPrompt(authFixture());
    await waitFor(() => expect(username()).toHaveFocus());
    await user.type(password(), "wrong{Enter}");
    await waitFor(() => expect(username()).toBeDisabled());

    show(authFixture({ auth_id: "auth-2", retry: true, opened_ms: 2_000 }));

    await waitFor(() => expect(username()).toHaveFocus());
    expect(username()).toBeEnabled();
  });

  it("lets the user type and cancel the repeated challenge from the keyboard at once", async () => {
    const bodies = respondRoute();
    const { user, show } = renderPrompt(authFixture());
    await waitFor(() => expect(username()).toHaveFocus());
    await user.type(password(), "wrong{Enter}");
    await waitFor(() => expect(bodies).toHaveLength(1));

    show(authFixture({ auth_id: "auth-2", retry: true, opened_ms: 2_000 }));
    await waitFor(() => expect(username()).toHaveFocus());
    await user.keyboard("{Escape}");

    await waitFor(() =>
      expect(bodies[1]).toEqual(answer({ action: "cancel" }, "auth-2")),
    );
  });
});

describe("AuthPrompt held keys", () => {
  it("refuses an auto-repeated Enter, which would submit whatever is typed so far, but not a deliberate one", () => {
    renderPrompt(authFixture());

    expect(fireEvent.keyDown(password(), { key: "Enter", repeat: true })).toBe(
      false,
    );
    expect(fireEvent.keyDown(username(), { key: "Enter", repeat: true })).toBe(
      false,
    );
    expect(fireEvent.keyDown(password(), { key: "Enter" })).toBe(true);
  });
});
