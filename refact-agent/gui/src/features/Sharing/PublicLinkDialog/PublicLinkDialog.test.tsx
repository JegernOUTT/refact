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
const COPY_OFF = "Copying is off here, so nothing goes to your clipboard.";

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

type DialogInputs = {
  target: PublicLinkTarget;
  authority: PublicLinkAuthority | null;
  canCopy: boolean;
};

function unsupportedAuthority(label: string, value: unknown) {
  return { label, authority: value as PublicLinkAuthority };
}

const UNSUPPORTED_AUTHORITIES = [
  unsupportedAuthority("undefined", undefined),
  unsupportedAuthority("an unknown role", "member"),
  unsupportedAuthority("a differently cased role", "Owner"),
  unsupportedAuthority("a padded role", " admin"),
  unsupportedAuthority("an empty string", ""),
  unsupportedAuthority("a boolean", true),
  unsupportedAuthority("an object", { role: "owner" }),
];

function setup(overrides: Partial<DialogInputs> = {}) {
  let inputs: DialogInputs = {
    target: { kind: "chat", id: "chat-1" },
    authority: "owner",
    canCopy: true,
    ...overrides,
  };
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
  const currentDialog = () => (
    <PublicLinkDialog
      authority={inputs.authority}
      copyText={inputs.canCopy ? copyText : null}
      createLink={createLink}
      onOpenChange={onOpenChange}
      open
      revokeLink={revokeLink}
      target={inputs.target}
    />
  );
  const view = render(currentDialog());
  const update = (next: Partial<DialogInputs>) => {
    inputs = { ...inputs, ...next };
    view.rerender(currentDialog());
  };
  return {
    ...view,
    createLink,
    revokeLink,
    copyText,
    retarget: (target: PublicLinkTarget) => {
      update({ target });
    },
    setAuthority: (authority: PublicLinkAuthority | null) => {
      update({ authority });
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

function buttonLabels() {
  return within(dialog())
    .getAllByRole("button")
    .map((button) => button.textContent);
}

function expectNoSharedLink() {
  expect(linkField()).toBeNull();
  expect(screen.queryByDisplayValue(LINK.url)).toBeNull();
  expect(dialog()).not.toHaveTextContent(SECRET);
  expect(screen.queryByRole("button", { name: "Copy link" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Revoke link" })).toBeNull();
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

  it("reports a copy only after copying succeeds", async () => {
    const pendingCopy = deferred<undefined>();
    const { user, copyText } = setup();
    copyText.mockReturnValueOnce(pendingCopy.promise);
    await user.click(createButton());
    await screen.findByRole("textbox", { name: "Public link" });

    await user.click(screen.getByRole("button", { name: "Copy link" }));

    expect(copyText.mock.calls).toStrictEqual([[LINK.url]]);
    expect(screen.getByRole("button", { name: "Copy link" })).toBeDisabled();
    expect(within(dialog()).queryByRole("status")).toBeNull();
    expect(dialog()).not.toHaveTextContent(/copied/i);

    await act(async () => {
      pendingCopy.resolve(undefined);
      await pendingCopy.promise;
    });

    expect(within(dialog()).getByRole("status")).toHaveTextContent(
      "Link copied.",
    );
    expect(within(dialog()).queryByRole("alert")).toBeNull();
    expect(within(dialog()).queryByText(COPY_OFF)).toBeNull();
  });

  it("offers no copy action and says nothing is copied when copying is off", async () => {
    const { user, revokeLink } = setup({ canCopy: false });

    await user.click(createButton());

    expect(
      await screen.findByRole("textbox", { name: "Public link" }),
    ).toHaveValue(LINK.url);
    expect(buttonLabels()).toStrictEqual(["Revoke link", "Done"]);
    expect(within(dialog()).getByText(COPY_OFF)).toBeInTheDocument();
    expect(dialog()).not.toHaveTextContent(/copied/i);
    expect(within(dialog()).queryByRole("status")).toBeNull();
    expect(within(dialog()).queryByRole("alert")).toBeNull();

    await user.click(screen.getByRole("button", { name: "Revoke link" }));

    expect(await within(dialog()).findByText(REVOKED_TEXT)).toBeInTheDocument();
    expect(revokeLink.mock.calls).toStrictEqual([[LINK.id]]);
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

  it.each(UNSUPPORTED_AUTHORITIES)(
    "offers no link actions when authority is $label",
    ({ authority }) => {
      const { createLink, revokeLink, copyText } = setup({ authority });

      expect(
        within(dialog()).getByText(
          "Only the owner or an admin can create or revoke public links.",
        ),
      ).toBeInTheDocument();
      expect(buttonLabels()).toStrictEqual(["Done"]);
      expect(screen.queryByRole("radiogroup")).toBeNull();
      expect(
        within(dialog()).queryByText("Anyone with the link, no sign-in"),
      ).toBeNull();
      expect(linkField()).toBeNull();
      expect(createLink).not.toHaveBeenCalled();
      expect(revokeLink).not.toHaveBeenCalled();
      expect(copyText).not.toHaveBeenCalled();
    },
  );

  it.each([
    { label: "null", authority: null },
    unsupportedAuthority("undefined", undefined),
    unsupportedAuthority("an unknown role", "member"),
  ])(
    "drops a shown link when authority becomes $label and never shows it again",
    async ({ authority }) => {
      const { user, createLink, setAuthority } = setup();
      await user.click(createButton());
      await screen.findByRole("textbox", { name: "Public link" });

      setAuthority(authority);

      expectNoSharedLink();
      expect(buttonLabels()).toStrictEqual(["Done"]);

      setAuthority("owner");

      expectNoSharedLink();
      expect(screen.getByRole("radio", { name: "Snapshot" })).toBeChecked();
      expect(createButton()).toBeEnabled();
      expect(within(dialog()).queryByRole("status")).toBeNull();
      expect(createLink).toHaveBeenCalledTimes(1);
    },
  );

  it.each(["before", "after"] as const)(
    "ignores a creation that resolves %s authority returns",
    async (when) => {
      const staleLink = deferred<PublicLink>();
      const { user, createLink, setAuthority } = setup();
      createLink
        .mockReturnValueOnce(staleLink.promise)
        .mockResolvedValueOnce(SECOND_LINK);
      await user.click(createButton());
      const resolveStale = () =>
        act(async () => {
          staleLink.resolve(LINK);
          await staleLink.promise;
        });

      setAuthority(null);
      if (when === "before") await resolveStale();
      setAuthority("owner");
      expect(createButton()).toBeEnabled();
      if (when === "after") await resolveStale();

      expectNoSharedLink();
      expect(within(dialog()).queryByRole("alert")).toBeNull();
      expect(createButton()).not.toHaveAttribute("aria-busy", "true");

      await user.click(createButton());

      expect(createLink.mock.calls).toStrictEqual([
        [{ kind: "chat", id: "chat-1", mode: "snapshot" }],
        [{ kind: "chat", id: "chat-1", mode: "snapshot" }],
      ]);
      expect(
        await screen.findByRole("textbox", { name: "Public link" }),
      ).toHaveValue(SECOND_LINK.url);
    },
  );

  it.each([
    { outcome: "resolves", when: "before" },
    { outcome: "resolves", when: "after" },
    { outcome: "rejects", when: "before" },
    { outcome: "rejects", when: "after" },
  ] as const)(
    "reports nothing when a revoke $outcome $when authority returns",
    async ({ outcome, when }) => {
      const staleRevoke = deferred<undefined>();
      const { user, createLink, revokeLink, setAuthority } = setup();
      createLink.mockResolvedValueOnce(LINK).mockResolvedValueOnce(SECOND_LINK);
      revokeLink.mockReturnValueOnce(staleRevoke.promise);
      await user.click(createButton());
      await screen.findByRole("textbox", { name: "Public link" });
      await user.click(screen.getByRole("button", { name: "Revoke link" }));
      const settleStale = () =>
        act(async () => {
          if (outcome === "resolves") staleRevoke.resolve(undefined);
          else staleRevoke.reject(new Error("late"));
          await staleRevoke.promise.catch(() => undefined);
        });

      setAuthority(null);
      if (when === "before") await settleStale();
      setAuthority("owner");

      expectNoSharedLink();
      expect(within(dialog()).queryByRole("status")).toBeNull();
      expect(within(dialog()).queryByRole("alert")).toBeNull();
      await user.click(createButton());
      expect(
        await screen.findByRole("textbox", { name: "Public link" }),
      ).toHaveValue(SECOND_LINK.url);
      if (when === "after") await settleStale();

      expect(linkField()).toHaveValue(SECOND_LINK.url);
      expect(screen.getByRole("button", { name: "Copy link" })).toBeEnabled();
      expect(screen.getByRole("button", { name: "Revoke link" })).toBeEnabled();
      expect(within(dialog()).queryByRole("status")).toBeNull();
      expect(within(dialog()).queryByRole("alert")).toBeNull();
      expect(revokeLink.mock.calls).toStrictEqual([[LINK.id]]);
    },
  );

  it("discards the link when authority switches between owner and admin", async () => {
    const { user, createLink, setAuthority } = setup();
    createLink.mockResolvedValueOnce(LINK).mockResolvedValueOnce(SECOND_LINK);
    await user.click(createButton());
    await screen.findByRole("textbox", { name: "Public link" });

    setAuthority("admin");

    expectNoSharedLink();
    expect(createButton()).toBeEnabled();

    await user.click(createButton());
    expect(
      await screen.findByRole("textbox", { name: "Public link" }),
    ).toHaveValue(SECOND_LINK.url);

    setAuthority("owner");

    expect(linkField()).toBeNull();
    expect(screen.queryByDisplayValue(SECOND_LINK.url)).toBeNull();
    expect(createButton()).toBeEnabled();
  });

  it.each(["owner", "admin"] as const)(
    "lets an explicit %s create, copy and revoke a link",
    async (authority) => {
      const { user, createLink, copyText, revokeLink } = setup({ authority });

      await user.click(createButton());
      expect(
        await screen.findByRole("textbox", { name: "Public link" }),
      ).toHaveValue(LINK.url);
      await user.click(screen.getByRole("button", { name: "Copy link" }));
      expect(await within(dialog()).findByRole("status")).toHaveTextContent(
        "Link copied.",
      );
      await user.click(screen.getByRole("button", { name: "Revoke link" }));
      expect(
        await within(dialog()).findByText(REVOKED_TEXT),
      ).toBeInTheDocument();

      expect(linkField()).toBeNull();
      expect(createLink.mock.calls).toStrictEqual([
        [{ kind: "chat", id: "chat-1", mode: "snapshot" }],
      ]);
      expect(copyText.mock.calls).toStrictEqual([[LINK.url]]);
      expect(revokeLink.mock.calls).toStrictEqual([[LINK.id]]);
    },
  );

  it("keeps every target protected while authority is lost", async () => {
    const { user, createLink, setAuthority, retarget } = setup();
    await user.click(createButton());
    await screen.findByRole("textbox", { name: "Public link" });

    setAuthority(null);
    retarget({ kind: "app", id: "app-1" });

    expect(buttonLabels()).toStrictEqual(["Done"]);
    expect(linkField()).toBeNull();

    setAuthority("admin");
    retarget({ kind: "chat", id: "chat-1" });

    expectNoSharedLink();
    expect(createButton()).toBeEnabled();
    expect(createLink).toHaveBeenCalledTimes(1);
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
