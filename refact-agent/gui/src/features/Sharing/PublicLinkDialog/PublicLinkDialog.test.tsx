import { afterEach, describe, expect, it, vi } from "vitest";
import type { act as DomAct } from "react-dom/test-utils";
import {
  act as rtlAct,
  render,
  screen,
  within,
} from "../../../utils/test-utils";
import { PublicLinkDialog } from "./PublicLinkDialog";
import type {
  PublicLink,
  PublicLinkAuthority,
  PublicLinkRequest,
  PublicLinkTarget,
} from "./PublicLinkDialog";

const act = rtlAct as typeof DomAct;

const SECRET = "tok-9f8e7d6c5b4a";
const LINK: PublicLink = {
  id: "grant-7",
  url: `https://share.example/p/${SECRET}`,
};
const SECOND_LINK: PublicLink = {
  id: "grant-8",
  url: "https://share.example/p/tok-second",
};
const CHAT_LIVE_TEXT =
  "Live: later edits and new replies become visible to anyone with the link.";
const CHAT_LIVE_CONFIRMATION =
  "I understand later edits and new replies will be visible";
const REVOKED_TEXT =
  "Link revoked. Copies people already saved can't be taken back.";

type Deferred<T> = {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason: unknown) => void;
};

function deferred<T>(): Deferred<T> {
  let resolve: (value: T) => void = () => undefined;
  let reject: (reason: unknown) => void = () => undefined;
  const promise = new Promise<T>((onResolve, onReject) => {
    resolve = onResolve;
    reject = onReject;
  });
  return { promise, resolve, reject };
}

function serialize(value: unknown): string {
  if (typeof value === "string") return value;
  try {
    return JSON.stringify(value);
  } catch {
    return typeof value;
  }
}

function setup({
  target = { kind: "chat", id: "chat-1" },
  authority = "owner",
}: {
  target?: PublicLinkTarget;
  authority?: PublicLinkAuthority | null;
} = {}) {
  const createLink = vi.fn<(request: PublicLinkRequest) => Promise<PublicLink>>(
    () => Promise.resolve(LINK),
  );
  const revokeLink = vi.fn<(linkId: string) => Promise<void>>(() =>
    Promise.resolve(),
  );
  const copyText = vi.fn<(text: string) => Promise<void>>(() =>
    Promise.resolve(),
  );
  const onOpenChange = vi.fn<(open: boolean) => void>();
  const dialogFor = (nextTarget: PublicLinkTarget) => (
    <PublicLinkDialog
      authority={authority}
      copyText={copyText}
      createLink={createLink}
      onOpenChange={onOpenChange}
      open
      revokeLink={revokeLink}
      target={nextTarget}
    />
  );
  const view = render(dialogFor(target));
  return {
    ...view,
    createLink,
    revokeLink,
    copyText,
    retarget: (nextTarget: PublicLinkTarget) => {
      view.rerender(dialogFor(nextTarget));
    },
  };
}

function dialog() {
  return screen.getByRole("dialog", { name: "Public link" });
}

function createButton() {
  return screen.getByRole("button", { name: "Create link" });
}

function linkField() {
  return screen.queryByRole("textbox", { name: "Public link" });
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("PublicLinkDialog", () => {
  it.each([
    {
      target: { kind: "message", id: "msg-1" },
      request: { kind: "message", id: "msg-1", mode: "snapshot" },
    },
    {
      target: { kind: "chat", id: "chat-1" },
      request: { kind: "chat", id: "chat-1", mode: "snapshot" },
    },
    {
      target: { kind: "app", id: "app-1" },
      request: { kind: "app", id: "app-1" },
    },
  ] satisfies { target: PublicLinkTarget; request: PublicLinkRequest }[])(
    "creates a public $target.kind link and shows it only after success",
    async ({ target, request }) => {
      const pendingLink = deferred<PublicLink>();
      const { user, createLink, copyText } = setup({ target });
      createLink.mockReturnValueOnce(pendingLink.promise);

      expect(
        within(dialog()).getByText("Anyone with the link, no sign-in"),
      ).toBeInTheDocument();
      expect(linkField()).toBeNull();
      expect(screen.queryByRole("button", { name: "Copy link" })).toBeNull();

      await user.click(createButton());

      expect(createLink.mock.calls).toStrictEqual([[request]]);
      expect(createButton()).toHaveAttribute("aria-busy", "true");
      expect(createButton()).toBeDisabled();
      expect(linkField()).toBeNull();

      await act(async () => {
        pendingLink.resolve(LINK);
        await pendingLink.promise;
      });

      const field = linkField();
      expect(field).toHaveValue(LINK.url);
      expect(field).toHaveAttribute("readonly");
      expect(within(dialog()).queryAllByRole("link")).toHaveLength(0);
      expect(screen.getByRole("button", { name: "Copy link" })).toBeEnabled();
      expect(copyText).not.toHaveBeenCalled();
    },
  );

  it.each(["message", "chat"] as const)(
    "defaults a %s link to a snapshot",
    (kind) => {
      setup({ target: { kind, id: `${kind}-1` } });

      expect(screen.getByRole("radio", { name: "Snapshot" })).toBeChecked();
      expect(screen.getByRole("radio", { name: "Live" })).not.toBeChecked();
      expect(
        within(dialog()).getByText(
          /as it is now\. Later edits.* aren't shared\./,
        ),
      ).toBeInTheDocument();
      expect(screen.queryByRole("checkbox")).toBeNull();
      expect(createButton()).toBeEnabled();
    },
  );

  it("requires an explicit confirmation before creating a live chat link", async () => {
    const { user, createLink } = setup();

    await user.click(screen.getByRole("radio", { name: "Live" }));

    expect(within(dialog()).getByText(CHAT_LIVE_TEXT)).toBeInTheDocument();
    expect(
      screen.getByRole("checkbox", { name: CHAT_LIVE_CONFIRMATION }),
    ).not.toBeChecked();
    expect(createButton()).toBeDisabled();
    await user.click(createButton());
    expect(createLink).not.toHaveBeenCalled();

    await user.click(
      screen.getByRole("checkbox", { name: CHAT_LIVE_CONFIRMATION }),
    );
    expect(createButton()).toBeEnabled();

    await user.click(screen.getByRole("radio", { name: "Snapshot" }));
    await user.click(screen.getByRole("radio", { name: "Live" }));
    expect(
      screen.getByRole("checkbox", { name: CHAT_LIVE_CONFIRMATION }),
    ).not.toBeChecked();
    expect(createButton()).toBeDisabled();

    await user.click(
      screen.getByRole("checkbox", { name: CHAT_LIVE_CONFIRMATION }),
    );
    await user.click(createButton());

    expect(createLink.mock.calls).toStrictEqual([
      [{ kind: "chat", id: "chat-1", mode: "live" }],
    ]);
    expect(
      await screen.findByRole("textbox", { name: "Public link" }),
    ).toHaveValue(LINK.url);
    expect(within(dialog()).getByText(CHAT_LIVE_TEXT)).toBeInTheDocument();
  });

  it("shares a single message without adjacent messages, even when live", async () => {
    const { user, createLink } = setup({
      target: { kind: "message", id: "msg-1" },
    });

    expect(
      within(dialog()).getByText(
        "A read-only link to this message only, never the messages around it.",
      ),
    ).toBeInTheDocument();

    await user.click(screen.getByRole("radio", { name: "Live" }));

    expect(
      within(dialog()).getByText(
        "Live: later edits to this message become visible to anyone with the link.",
      ),
    ).toBeInTheDocument();
    expect(dialog()).not.toHaveTextContent(/chat|repl/i);

    await user.click(
      screen.getByRole("checkbox", {
        name: "I understand later edits to this message will be visible",
      }),
    );
    await user.click(createButton());

    expect(createLink.mock.calls).toStrictEqual([
      [{ kind: "message", id: "msg-1", mode: "live" }],
    ]);
    await screen.findByRole("textbox", { name: "Public link" });
    expect(dialog()).not.toHaveTextContent(/chat|repl/i);
  });

  it("shares a published App read-only without modes or write access", async () => {
    const { user, createLink } = setup({
      target: { kind: "app", id: "app-1" },
    });

    expect(
      within(dialog()).getByText(
        "A read-only link to the published App. App actions and saving are off for recipients.",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByRole("radiogroup")).toBeNull();
    expect(screen.queryByRole("checkbox")).toBeNull();
    expect(dialog()).not.toHaveTextContent(/snapshot|live|edit/i);

    await user.click(createButton());

    expect(createLink.mock.calls).toStrictEqual([
      [{ kind: "app", id: "app-1" }],
    ]);
    await screen.findByRole("textbox", { name: "Public link" });
    expect(dialog()).not.toHaveTextContent(/snapshot|live|edit/i);
    expect(within(dialog()).queryByRole("combobox")).toBeNull();
  });

  it("copies the returned link only on explicit request and reports failures", async () => {
    const { user, copyText } = setup();

    await user.click(createButton());
    await screen.findByRole("textbox", { name: "Public link" });
    expect(copyText).not.toHaveBeenCalled();

    await user.click(screen.getByRole("button", { name: "Copy link" }));

    expect(copyText.mock.calls).toStrictEqual([[LINK.url]]);
    expect(await within(dialog()).findByRole("status")).toHaveTextContent(
      "Link copied.",
    );

    copyText.mockRejectedValueOnce(new Error("denied"));
    await user.click(screen.getByRole("button", { name: "Copy link" }));

    expect(await within(dialog()).findByRole("alert")).toHaveTextContent(
      "Couldn't copy the link. Select it and copy it manually.",
    );
    expect(within(dialog()).queryByRole("status")).toBeNull();
    expect(copyText).toHaveBeenCalledTimes(2);
    expect(linkField()).toHaveValue(LINK.url);
  });

  it("shows no link or copy action when creating fails", async () => {
    const { user, createLink, copyText } = setup();
    createLink.mockRejectedValueOnce(new Error("forbidden"));

    await user.click(createButton());

    expect(await within(dialog()).findByRole("alert")).toHaveTextContent(
      "Couldn't create the link.",
    );
    expect(linkField()).toBeNull();
    expect(screen.queryByRole("button", { name: "Copy link" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Revoke link" })).toBeNull();
    expect(dialog()).not.toHaveTextContent(SECRET);
    expect(copyText).not.toHaveBeenCalled();
    expect(createButton()).toBeEnabled();
  });

  it("keeps the link when revoking fails", async () => {
    const pendingRevoke = deferred<undefined>();
    const { user, revokeLink } = setup();
    revokeLink.mockReturnValueOnce(pendingRevoke.promise);
    await user.click(createButton());
    await screen.findByRole("textbox", { name: "Public link" });

    await user.click(screen.getByRole("button", { name: "Revoke link" }));

    expect(revokeLink.mock.calls).toStrictEqual([[LINK.id]]);
    expect(screen.getByRole("button", { name: "Revoke link" })).toHaveAttribute(
      "aria-busy",
      "true",
    );
    expect(screen.getByRole("button", { name: "Copy link" })).toBeDisabled();
    expect(linkField()).toHaveValue(LINK.url);

    await act(async () => {
      pendingRevoke.reject(new Error("offline"));
      await pendingRevoke.promise.catch(() => undefined);
    });

    expect(within(dialog()).getByRole("alert")).toHaveTextContent(
      "Couldn't revoke the link. It may still work.",
    );
    expect(linkField()).toHaveValue(LINK.url);
    expect(screen.getByRole("button", { name: "Revoke link" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Copy link" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Create link" })).toBeNull();
  });

  it("removes the link only after revoking succeeds", async () => {
    const pendingRevoke = deferred<undefined>();
    const { user, revokeLink } = setup();
    revokeLink.mockReturnValueOnce(pendingRevoke.promise);
    await user.click(screen.getByRole("radio", { name: "Live" }));
    await user.click(
      screen.getByRole("checkbox", { name: CHAT_LIVE_CONFIRMATION }),
    );
    await user.click(createButton());
    await screen.findByRole("textbox", { name: "Public link" });

    await user.click(screen.getByRole("button", { name: "Revoke link" }));

    expect(linkField()).toHaveValue(LINK.url);
    expect(within(dialog()).queryByRole("status")).toBeNull();

    await act(async () => {
      pendingRevoke.resolve(undefined);
      await pendingRevoke.promise;
    });

    expect(linkField()).toBeNull();
    expect(dialog()).not.toHaveTextContent(SECRET);
    expect(within(dialog()).getByRole("status")).toHaveTextContent(
      REVOKED_TEXT,
    );
    expect(screen.getByRole("radio", { name: "Snapshot" })).toBeChecked();
    expect(createButton()).toBeEnabled();
  });

  it.each(["message", "chat", "app"] as const)(
    "offers no link actions to an unauthorized caller for a %s",
    (kind) => {
      const { createLink, revokeLink, copyText } = setup({
        target: { kind, id: `${kind}-1` },
        authority: null,
      });

      expect(
        within(dialog()).getByText(
          "Only the owner or an admin can create or revoke public links.",
        ),
      ).toBeInTheDocument();
      expect(
        within(dialog())
          .getAllByRole("button")
          .map((button) => button.textContent),
      ).toStrictEqual(["Done"]);
      expect(screen.queryByRole("radiogroup")).toBeNull();
      expect(linkField()).toBeNull();
      expect(createLink).not.toHaveBeenCalled();
      expect(revokeLink).not.toHaveBeenCalled();
      expect(copyText).not.toHaveBeenCalled();
    },
  );

  it("clears the old link when the target changes", async () => {
    const { user, createLink, retarget } = setup();
    await user.click(createButton());
    await screen.findByRole("textbox", { name: "Public link" });

    retarget({ kind: "message", id: "chat-1" });

    expect(linkField()).toBeNull();
    expect(dialog()).not.toHaveTextContent(SECRET);
    expect(screen.getByRole("radio", { name: "Snapshot" })).toBeChecked();
    expect(createButton()).toBeEnabled();
    expect(createLink).toHaveBeenCalledTimes(1);
  });

  it("ignores a creation that completes after the target changed", async () => {
    const staleLink = deferred<PublicLink>();
    const { user, createLink, retarget } = setup();
    createLink
      .mockReturnValueOnce(staleLink.promise)
      .mockResolvedValueOnce(SECOND_LINK);
    await user.click(createButton());

    retarget({ kind: "chat", id: "chat-2" });
    expect(createButton()).toBeEnabled();

    await act(async () => {
      staleLink.resolve(LINK);
      await staleLink.promise;
    });

    expect(linkField()).toBeNull();
    expect(dialog()).not.toHaveTextContent(SECRET);
    expect(within(dialog()).queryByRole("alert")).toBeNull();
    expect(createButton()).toBeEnabled();

    await user.click(createButton());

    expect(createLink.mock.calls).toStrictEqual([
      [{ kind: "chat", id: "chat-1", mode: "snapshot" }],
      [{ kind: "chat", id: "chat-2", mode: "snapshot" }],
    ]);
    expect(
      await screen.findByRole("textbox", { name: "Public link" }),
    ).toHaveValue(SECOND_LINK.url);
  });

  it("ignores a revoke result that arrives after the target changed", async () => {
    const staleRevoke = deferred<undefined>();
    const { user, revokeLink, retarget } = setup();
    revokeLink.mockReturnValueOnce(staleRevoke.promise);
    await user.click(createButton());
    await screen.findByRole("textbox", { name: "Public link" });
    await user.click(screen.getByRole("button", { name: "Revoke link" }));

    retarget({ kind: "app", id: "app-1" });

    await act(async () => {
      staleRevoke.reject(new Error("late"));
      await staleRevoke.promise.catch(() => undefined);
    });

    expect(within(dialog()).queryByRole("alert")).toBeNull();
    expect(within(dialog()).queryByRole("status")).toBeNull();
    expect(linkField()).toBeNull();
    expect(createButton()).toBeEnabled();
  });

  it("keeps the link secret out of logs and browser storage", async () => {
    const consoleSpies = (
      ["debug", "error", "info", "log", "warn"] as const
    ).map((method) => vi.spyOn(console, method));
    const { user } = setup();

    await user.click(createButton());
    await screen.findByRole("textbox", { name: "Public link" });
    await user.click(screen.getByRole("button", { name: "Copy link" }));
    await within(dialog()).findByText("Link copied.");
    await user.click(screen.getByRole("button", { name: "Revoke link" }));
    await within(dialog()).findByText(REVOKED_TEXT);

    const logged = consoleSpies
      .flatMap((spy) => spy.mock.calls.map((call) => call.map(serialize)))
      .flat()
      .join("\n");
    const stored = [window.localStorage, window.sessionStorage]
      .flatMap((storage) =>
        Array.from({ length: storage.length }, (_, index) => {
          const key = storage.key(index) ?? "";
          return `${key}=${storage.getItem(key) ?? ""}`;
        }),
      )
      .join("\n");
    expect(logged).not.toContain(SECRET);
    expect(stored).not.toContain(SECRET);
  });
});
