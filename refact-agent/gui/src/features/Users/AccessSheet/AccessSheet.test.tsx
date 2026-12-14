import { describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "../../../utils/test-utils";
import { AccessSheet } from "./AccessSheet";
import type { AccessSheetProps } from "./AccessSheet";
import type {
  AccessAccount,
  AccessChoice,
  AccessGrant,
  AccessSaveRequest,
} from "./accessSheetModel";

type SaveCallback = (request: AccessSaveRequest) => Promise<void>;

const maria: AccessAccount = {
  id: "acct-maria",
  name: "maria.k",
  role: "user",
  joined: "Mar 4",
  lastActive: "today",
};
const sam: AccessAccount = { id: "acct-sam", name: "sam.lee", role: "user" };
const ada: AccessAccount = { id: "acct-ada", name: "ada", role: "admin" };

const choices: AccessChoice[] = [
  {
    key: "chat:root-billing",
    title: "Billing retries",
    smallName: "otter-41",
    topic: "Payments",
  },
  {
    key: "task:task-refunds",
    title: "Refund audit",
    smallName: "lynx-07",
    topic: "Payments",
  },
  {
    key: "chat:root-onboarding",
    title: "Onboarding copy",
    smallName: "heron-12",
    topic: "Growth",
    ownerAccountId: "acct-maria",
  },
  { key: "task:task-pricing", title: "Pricing page", topic: "Growth" },
  { key: "chat:root-scratch", title: "Scratchpad", smallName: "fox-88" },
];

const BILLING = "Chat: Billing retries otter-41";
const REFUNDS = "Task: Refund audit lynx-07";
const ONBOARDING = "Chat: Onboarding copy heron-12 started by maria.k";
const PRICING = "Task: Pricing page";
const SCRATCH = "Chat: Scratchpad fox-88";
const ALL_ROWS = [BILLING, REFUNDS, ONBOARDING, PRICING, SCRATCH];

const SAVE_FAILED = "Couldn’t save access. Try again.";
const LEAK_MARKER = "leak-marker-5c19e2";

function deferred() {
  let resolve: () => void = () => undefined;
  let reject: (reason: unknown) => void = () => undefined;
  const promise = new Promise<void>((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, resolve, reject };
}

function setup(overrides: Partial<AccessSheetProps> = {}) {
  const onSave = vi.fn<SaveCallback>(() => Promise.resolve());
  const onClose = vi.fn<() => void>();
  const props: AccessSheetProps = {
    open: true,
    projectId: "proj-a",
    account: maria,
    choices,
    grant: { mode: "selected", keys: [] },
    onSave,
    onClose,
    ...overrides,
  };
  const view = render(<AccessSheet {...props} />);
  const rerender = (next: Partial<AccessSheetProps>) => {
    view.rerender(<AccessSheet {...props} {...next} />);
  };
  return { user: view.user, onSave, onClose, rerender };
}

function searchBox() {
  return screen.getByRole("searchbox", { name: "Search chats and tasks" });
}

function saveButton() {
  return screen.getByRole("button", { name: "Save access" });
}

function expectRows(visible: string[]) {
  expect(screen.queryAllByRole("checkbox")).toHaveLength(visible.length);
  for (const name of ALL_ROWS) {
    if (visible.includes(name)) {
      expect(screen.getByRole("checkbox", { name })).toBeInTheDocument();
    } else {
      expect(screen.queryByRole("checkbox", { name })).toBeNull();
    }
  }
}

function expectNothingLeaked() {
  expect(document.body.innerHTML).not.toContain(LEAK_MARKER);
  expect(screen.queryByDisplayValue(LEAK_MARKER, { exact: false })).toBeNull();
}

describe("AccessSheet", () => {
  it("edits a member's grant in a labelled dialog that is not a public link", () => {
    setup({ grant: { mode: "selected", keys: ["chat:root-billing"] } });

    const dialog = screen.getByRole("dialog", { name: "maria.k" });
    expect(dialog).toHaveAccessibleDescription(
      "User · joined Mar 4 · last active today",
    );
    expect(screen.getByRole("group", { name: "Can open" })).toBeInTheDocument();
    expect(
      screen.getByRole("radio", { name: "Selected chats and tasks" }),
    ).toBeChecked();
    expect(screen.getByRole("radio", { name: "Everything" })).not.toBeChecked();
    expect(screen.getByRole("group", { name: "Payments" })).toBeInTheDocument();
    expect(screen.getByRole("group", { name: "Growth" })).toBeInTheDocument();
    expect(screen.getByRole("group", { name: "No topic" })).toBeInTheDocument();
    expectRows(ALL_ROWS);
    expect(screen.getByRole("checkbox", { name: BILLING })).toBeChecked();
    expect(screen.getByRole("checkbox", { name: REFUNDS })).not.toBeChecked();
    expect(screen.getByRole("checkbox", { name: SCRATCH })).not.toBeChecked();
    expect(
      screen.getByRole("checkbox", { name: REFUNDS }).closest("label"),
    ).toContainHTML("<svg");
    expect(
      screen
        .getByRole("checkbox", { name: BILLING })
        .closest("label")
        ?.querySelector("svg"),
    ).toBeNull();
    expect(screen.getByText("1 selected")).toBeInTheDocument();
    expect(
      screen.getByText(
        "People can post in chats they can open. This does not create a public link.",
      ),
    ).toBeInTheDocument();
  });

  it("preserves older grants that exclude items without a recorded creator", async () => {
    const { user } = setup({ grant: { mode: "everything" } });

    const everything = screen.getByRole("radio", { name: "Everything" });
    expect(everything).not.toBeChecked();
    expect(everything).toHaveAccessibleDescription(
      /including those from before multi-user mode/,
    );
    const recorded = screen.getByRole("radio", {
      name: "With a recorded creator",
    });
    expect(recorded).toBeChecked();
    expect(recorded).toHaveAccessibleDescription(
      "All current and future chats and tasks with a recorded creator.",
    );
    const warning = screen.getByText(
      "Older chats and tasks without a recorded creator are excluded. Choose Everything to include them.",
    );
    expect(warning.textContent).not.toMatch(/\d/);
    expect(screen.queryByRole("searchbox")).toBeNull();
    expect(screen.queryAllByRole("checkbox")).toHaveLength(0);

    await user.click(
      screen.getByRole("radio", { name: "Selected chats and tasks" }),
    );

    expect(
      screen.queryByText(/Older chats and tasks without a recorded creator/),
    ).toBeNull();
    expect(searchBox()).toBeInTheDocument();
    expect(screen.getByText("0 selected")).toBeInTheDocument();
  });

  it("searches titles, small names and kinds while keeping hidden chat and task selections", async () => {
    const { user, onSave } = setup({
      grant: { mode: "selected", keys: ["chat:root-billing"] },
    });

    await user.click(screen.getByRole("checkbox", { name: REFUNDS }));
    expect(screen.getByText("2 selected")).toBeInTheDocument();

    await user.type(searchBox(), "OTTER");
    expectRows([BILLING]);
    expect(screen.getByText("2 selected")).toBeInTheDocument();

    await user.clear(searchBox());
    await user.type(searchBox(), "pricing");
    expectRows([PRICING]);

    await user.clear(searchBox());
    await user.type(searchBox(), "tasks");
    expectRows([REFUNDS, PRICING]);
    expect(screen.getByRole("checkbox", { name: REFUNDS })).toBeChecked();

    await user.clear(searchBox());
    await user.type(searchBox(), "chat");
    expectRows([BILLING, ONBOARDING, SCRATCH]);
    expect(screen.getByRole("checkbox", { name: BILLING })).toBeChecked();

    await user.clear(searchBox());
    expectRows(ALL_ROWS);
    expect(screen.getByRole("checkbox", { name: BILLING })).toBeChecked();
    expect(screen.getByRole("checkbox", { name: REFUNDS })).toBeChecked();
    expect(screen.getByText("2 selected")).toBeInTheDocument();

    await user.click(saveButton());

    expect(onSave).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledWith({
      projectId: "proj-a",
      accountId: "acct-maria",
      grant: {
        mode: "selected",
        keys: ["chat:root-billing", "task:task-refunds"],
      },
    });
  });

  it("group toggles change only visible grantable rows and never send the recipient's own items", async () => {
    const { user, onSave } = setup();

    const own = screen.getByRole("checkbox", { name: ONBOARDING });
    expect(own).toBeChecked();
    expect(own).toBeDisabled();
    expect(screen.getByText("0 selected")).toBeInTheDocument();

    await user.type(searchBox(), "onboarding");
    expectRows([ONBOARDING]);
    expect(screen.queryByRole("button", { name: /in Growth$/ })).toBeNull();

    await user.clear(searchBox());
    await user.type(searchBox(), "refund");
    await user.click(
      screen.getByRole("button", { name: "Select shown results in Payments" }),
    );
    expect(screen.getByRole("checkbox", { name: REFUNDS })).toBeChecked();
    expect(
      screen.getByRole("button", { name: "Clear shown results in Payments" }),
    ).toBeInTheDocument();

    await user.clear(searchBox());
    expect(screen.getByRole("checkbox", { name: BILLING })).not.toBeChecked();
    expect(
      screen.getByRole("button", { name: "Select all in Payments" }),
    ).toBeInTheDocument();

    await user.click(
      screen.getByRole("button", { name: "Select all in Growth" }),
    );
    expect(screen.getByRole("checkbox", { name: PRICING })).toBeChecked();
    await user.click(
      screen.getByRole("button", { name: "Clear all in Growth" }),
    );
    expect(screen.getByRole("checkbox", { name: PRICING })).not.toBeChecked();
    expect(screen.getByRole("checkbox", { name: ONBOARDING })).toBeChecked();
    await user.click(
      screen.getByRole("button", { name: "Select all in Growth" }),
    );
    expect(screen.getByText("2 selected")).toBeInTheDocument();

    await user.click(saveButton());

    expect(onSave).toHaveBeenCalledWith({
      projectId: "proj-a",
      accountId: "acct-maria",
      grant: {
        mode: "selected",
        keys: ["task:task-pricing", "task:task-refunds"],
      },
    });
  });

  it("labels a filtered group's bulk action as shown results and changes only those rows", async () => {
    const { user, onSave } = setup({
      grant: {
        mode: "selected",
        keys: ["chat:root-billing", "task:task-refunds"],
      },
    });

    expect(
      screen.getByRole("button", { name: "Clear all in Payments" }),
    ).toHaveTextContent(/^Clear$/);

    await user.type(searchBox(), "refund");
    expectRows([REFUNDS]);
    expect(screen.queryByRole("button", { name: /all/i })).toBeNull();
    const clearShown = screen.getByRole("button", {
      name: "Clear shown results in Payments",
    });
    expect(clearShown).toHaveTextContent(/^Clear shown results$/);

    await user.click(clearShown);

    expect(screen.getByRole("checkbox", { name: REFUNDS })).not.toBeChecked();
    expect(screen.getByText("1 selected")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Select shown results in Payments" }),
    ).toHaveTextContent(/^Select shown results$/);

    await user.clear(searchBox());
    await user.type(searchBox(), "scratch");
    expectRows([SCRATCH]);
    expect(
      screen.getByRole("button", { name: "Select all in No topic" }),
    ).toHaveTextContent(/^Select all$/);

    await user.clear(searchBox());
    expect(screen.getByRole("checkbox", { name: BILLING })).toBeChecked();
    expect(screen.getByRole("checkbox", { name: REFUNDS })).not.toBeChecked();
    expect(
      screen.getByRole("button", { name: "Select all in Payments" }),
    ).toHaveTextContent(/^Select all$/);

    await user.click(saveButton());

    expect(onSave).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledWith({
      projectId: "proj-a",
      accountId: "acct-maria",
      grant: { mode: "selected", keys: ["chat:root-billing"] },
    });
  });

  it("saves an empty Selected set and closes only once the save resolves", async () => {
    const pending = deferred();
    const { user, onSave, onClose } = setup({ grant: { mode: "everything" } });
    onSave.mockImplementationOnce(() => pending.promise);

    await user.click(
      screen.getByRole("radio", { name: "Selected chats and tasks" }),
    );
    await user.click(saveButton());

    expect(onSave).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledWith({
      projectId: "proj-a",
      accountId: "acct-maria",
      grant: { mode: "selected", keys: [] },
    });
    expect(onClose).not.toHaveBeenCalled();

    pending.resolve();

    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("saves Everything for the stable account id without listing keys", async () => {
    const { user, onSave, onClose } = setup({
      grant: { mode: "selected", keys: ["chat:root-billing"] },
    });

    await user.click(screen.getByRole("radio", { name: "Everything" }));
    await user.click(
      screen.getByRole("radio", { name: "Selected chats and tasks" }),
    );
    expect(screen.getByRole("checkbox", { name: BILLING })).toBeChecked();
    await user.click(screen.getByRole("radio", { name: "Everything" }));
    await user.click(saveButton());

    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(onSave).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledWith({
      projectId: "proj-a",
      accountId: "acct-maria",
      grant: { mode: "all_project" },
    });
  });

  it("cancel discards the draft and leaves the grant unchanged", async () => {
    const grant: AccessGrant = {
      mode: "selected",
      keys: ["chat:root-billing"],
    };
    const { user, onSave, onClose, rerender } = setup({ grant });

    await user.click(screen.getByRole("checkbox", { name: REFUNDS }));
    await user.click(screen.getByRole("radio", { name: "Everything" }));
    await user.click(screen.getByRole("button", { name: "Cancel" }));

    expect(onClose).toHaveBeenCalledTimes(1);
    expect(onSave).not.toHaveBeenCalled();
    expect(grant).toEqual({ mode: "selected", keys: ["chat:root-billing"] });

    rerender({ open: false });
    expect(screen.queryByRole("dialog")).toBeNull();
    rerender({ open: true });

    expect(
      screen.getByRole("radio", { name: "Selected chats and tasks" }),
    ).toBeChecked();
    expect(screen.getByRole("checkbox", { name: BILLING })).toBeChecked();
    expect(screen.getByRole("checkbox", { name: REFUNDS })).not.toBeChecked();
    expect(screen.getByText("1 selected")).toBeInTheDocument();

    await user.keyboard("{Escape}");
    expect(onClose).toHaveBeenCalledTimes(2);
    expect(onSave).not.toHaveBeenCalled();
  });

  it("locks every action while a save is pending", async () => {
    const pending = deferred();
    const { user, onSave, onClose } = setup();
    onSave.mockImplementation(() => pending.promise);

    await user.click(screen.getByRole("checkbox", { name: REFUNDS }));
    await user.click(saveButton());
    expect(onSave).toHaveBeenCalledTimes(1);
    expect(saveButton()).toBeDisabled();
    expect(saveButton()).toHaveAttribute("aria-busy", "true");

    await user.click(saveButton());
    expect(onSave).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("button", { name: "Cancel" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Close" })).toBeDisabled();
    expect(screen.getByRole("checkbox", { name: REFUNDS })).toBeDisabled();
    expect(screen.getByRole("radio", { name: "Everything" })).toBeDisabled();
    expect(searchBox()).toBeDisabled();
    expect(
      screen.getByRole("button", { name: "Select all in Payments" }),
    ).toBeDisabled();

    screen.getByRole("dialog", { name: "maria.k" }).focus();
    await user.keyboard("{Escape}");
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "maria.k" })).toBeInTheDocument();

    pending.resolve();

    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(onSave).toHaveBeenCalledTimes(1);
  });

  const SAVE_FAILURES: [string, unknown][] = [
    [
      "an error that names a secret",
      new Error(`Grant refused, ref ${LEAK_MARKER}`),
    ],
    [
      "an error whose stack names a secret",
      Object.assign(new Error("Bad gateway"), {
        stack: `Error: ${LEAK_MARKER}`,
      }),
    ],
    ["a thrown string that names a secret", `denied, ref ${LEAK_MARKER}`],
    [
      "a status body that names a secret",
      { status: 500, data: { detail: LEAK_MARKER } },
    ],
  ];

  it.each(SAVE_FAILURES)(
    "shows a fixed alert when the save rejects with %s, keeps the draft and retries the same request",
    async (_label, failure) => {
      const { user, onSave, onClose } = setup({
        grant: { mode: "selected", keys: ["chat:root-billing"] },
      });
      onSave.mockRejectedValueOnce(failure);
      const request: AccessSaveRequest = {
        projectId: "proj-a",
        accountId: "acct-maria",
        grant: {
          mode: "selected",
          keys: ["chat:root-billing", "task:task-refunds"],
        },
      };

      await user.click(screen.getByRole("checkbox", { name: REFUNDS }));
      await user.click(saveButton());

      expect((await screen.findByRole("alert")).textContent).toBe(SAVE_FAILED);
      expectNothingLeaked();
      expect(onSave).toHaveBeenCalledTimes(1);
      expect(onClose).not.toHaveBeenCalled();
      expect(
        screen.getByRole("dialog", { name: "maria.k" }),
      ).toBeInTheDocument();
      expect(
        screen.getByRole("radio", { name: "Selected chats and tasks" }),
      ).toBeChecked();
      expect(screen.getByRole("checkbox", { name: BILLING })).toBeChecked();
      expect(screen.getByRole("checkbox", { name: REFUNDS })).toBeChecked();
      expect(screen.getByRole("checkbox", { name: REFUNDS })).toBeEnabled();
      expect(saveButton()).toBeEnabled();

      await user.click(saveButton());

      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
      expect(onSave.mock.calls).toStrictEqual([[request], [request]]);
      expect(screen.queryByRole("alert")).toBeNull();
      expectNothingLeaked();
      expect(onClose).toHaveBeenCalledTimes(1);
    },
  );

  it("resets the draft when the target account changes so grants never carry over", async () => {
    const { user, onSave, rerender } = setup({
      grant: { mode: "selected", keys: ["chat:root-billing"] },
    });

    await user.click(screen.getByRole("checkbox", { name: REFUNDS }));
    await user.type(searchBox(), "re");
    await user.click(screen.getByRole("radio", { name: "Everything" }));

    rerender({
      account: sam,
      grant: { mode: "selected", keys: ["chat:root-scratch"] },
    });

    expect(screen.getByRole("dialog", { name: "sam.lee" })).toBeInTheDocument();
    expect(screen.queryByRole("dialog", { name: "maria.k" })).toBeNull();
    expect(
      screen.getByRole("radio", { name: "Selected chats and tasks" }),
    ).toBeChecked();
    expect(searchBox()).toHaveValue("");
    expect(screen.getByRole("checkbox", { name: BILLING })).not.toBeChecked();
    expect(screen.getByRole("checkbox", { name: REFUNDS })).not.toBeChecked();
    expect(screen.getByRole("checkbox", { name: SCRATCH })).toBeChecked();
    const onboarding = screen.getByRole("checkbox", {
      name: "Chat: Onboarding copy heron-12",
    });
    expect(onboarding).not.toBeChecked();
    expect(onboarding).toBeEnabled();
    expect(screen.getByText("1 selected")).toBeInTheDocument();

    await user.click(saveButton());

    expect(onSave).toHaveBeenCalledTimes(1);
    expect(onSave).toHaveBeenCalledWith({
      projectId: "proj-a",
      accountId: "acct-sam",
      grant: { mode: "selected", keys: ["chat:root-scratch"] },
    });
  });

  it.each(["resolves", "rejects"] as const)(
    "ignores a save for the previous account that %s after the target changed",
    async (outcome) => {
      const pending = deferred();
      const { user, onSave, onClose, rerender } = setup({
        grant: { mode: "selected", keys: ["chat:root-billing"] },
      });
      onSave.mockImplementationOnce(() => pending.promise);

      await user.click(saveButton());
      expect(onSave).toHaveBeenCalledTimes(1);

      rerender({ account: sam, grant: { mode: "selected", keys: [] } });
      expect(
        screen.getByRole("dialog", { name: "sam.lee" }),
      ).toBeInTheDocument();
      expect(saveButton()).toBeEnabled();

      if (outcome === "resolves") {
        pending.resolve();
      } else {
        pending.reject(new Error("Late failure"));
      }
      await pending.promise.catch(() => undefined);
      await user.click(screen.getByRole("checkbox", { name: REFUNDS }));

      expect(screen.getByRole("checkbox", { name: REFUNDS })).toBeChecked();
      expect(onClose).not.toHaveBeenCalled();
      expect(screen.queryByRole("alert")).toBeNull();
      expect(saveButton()).toBeEnabled();
      expect(screen.getByRole("checkbox", { name: BILLING })).not.toBeChecked();
    },
  );

  it.each(["resolves", "rejects"] as const)(
    "starts a fresh draft when the same account moves to another project while a save %s late",
    async (outcome) => {
      const pending = deferred();
      const { user, onSave, onClose, rerender } = setup({
        grant: { mode: "selected", keys: ["chat:root-billing"] },
      });
      onSave.mockImplementationOnce(() => pending.promise);
      const onSaveOther = vi.fn<SaveCallback>(() => Promise.resolve());

      await user.click(screen.getByRole("checkbox", { name: REFUNDS }));
      await user.type(searchBox(), "re");
      await user.click(saveButton());
      expect(onSave).toHaveBeenCalledWith({
        projectId: "proj-a",
        accountId: "acct-maria",
        grant: {
          mode: "selected",
          keys: ["chat:root-billing", "task:task-refunds"],
        },
      });
      expect(saveButton()).toBeDisabled();

      rerender({
        projectId: "proj-b",
        grant: { mode: "selected", keys: ["chat:root-scratch"] },
        onSave: onSaveOther,
      });

      expect(
        screen.getByRole("dialog", { name: "maria.k" }),
      ).toBeInTheDocument();
      expect(searchBox()).toHaveValue("");
      expect(searchBox()).toBeEnabled();
      expectRows(ALL_ROWS);
      expect(screen.getByRole("checkbox", { name: BILLING })).not.toBeChecked();
      expect(screen.getByRole("checkbox", { name: REFUNDS })).not.toBeChecked();
      expect(screen.getByRole("checkbox", { name: SCRATCH })).toBeChecked();
      expect(screen.getByText("1 selected")).toBeInTheDocument();
      expect(saveButton()).toBeEnabled();

      if (outcome === "resolves") {
        pending.resolve();
      } else {
        pending.reject(new Error("Late failure"));
      }
      await pending.promise.catch(() => undefined);
      await user.click(screen.getByRole("checkbox", { name: PRICING }));

      expect(onClose).not.toHaveBeenCalled();
      expect(screen.queryByRole("alert")).toBeNull();
      expect(saveButton()).toBeEnabled();
      expect(screen.getByRole("checkbox", { name: REFUNDS })).not.toBeChecked();
      expect(screen.getByText("2 selected")).toBeInTheDocument();

      await user.click(saveButton());

      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
      expect(onSave).toHaveBeenCalledTimes(1);
      expect(onSaveOther).toHaveBeenCalledTimes(1);
      expect(onSaveOther).toHaveBeenCalledWith({
        projectId: "proj-b",
        accountId: "acct-maria",
        grant: {
          mode: "selected",
          keys: ["chat:root-scratch", "task:task-pricing"],
        },
      });
    },
  );

  it("keeps the draft when the same project and account re-render with fresh props", async () => {
    const { user, onSave, rerender } = setup({
      grant: { mode: "selected", keys: ["chat:root-billing"] },
    });
    const onSaveLatest = vi.fn<SaveCallback>(() => Promise.resolve());

    await user.click(screen.getByRole("checkbox", { name: REFUNDS }));
    await user.type(searchBox(), "re");

    rerender({
      projectId: "proj-a",
      account: { ...maria },
      choices: choices.map((choice) => ({ ...choice })),
      grant: { mode: "selected", keys: ["chat:root-billing"] },
      onSave: onSaveLatest,
    });

    expect(searchBox()).toHaveValue("re");
    expectRows([BILLING, REFUNDS]);
    expect(screen.getByRole("checkbox", { name: REFUNDS })).toBeChecked();
    expect(screen.getByText("2 selected")).toBeInTheDocument();

    await user.click(saveButton());

    expect(onSave).not.toHaveBeenCalled();
    expect(onSaveLatest).toHaveBeenCalledTimes(1);
    expect(onSaveLatest).toHaveBeenCalledWith({
      projectId: "proj-a",
      accountId: "acct-maria",
      grant: {
        mode: "selected",
        keys: ["chat:root-billing", "task:task-refunds"],
      },
    });
  });

  it("never shares a draft between project and account ids that only split differently", async () => {
    const { user, rerender } = setup({
      projectId: "proj:x",
      account: { ...sam, id: "y" },
    });

    await user.click(screen.getByRole("checkbox", { name: REFUNDS }));
    expect(screen.getByText("1 selected")).toBeInTheDocument();

    rerender({ projectId: "proj", account: { ...sam, id: "x:y" } });

    expect(screen.getByRole("checkbox", { name: REFUNDS })).not.toBeChecked();
    expect(screen.getByText("0 selected")).toBeInTheDocument();
  });

  it("shows an admin as non-editable instead of offering grants", async () => {
    const { user, onSave, onClose } = setup({ account: ada });

    expect(
      screen.getByRole("dialog", { name: "ada" }),
    ).toHaveAccessibleDescription("Admin");
    expect(
      screen.getByText(
        "ada is an admin, and admins can open every chat and task. That access comes from the admin role, so it can’t be limited here.",
      ),
    ).toBeInTheDocument();
    expect(screen.queryAllByRole("radio")).toHaveLength(0);
    expect(screen.queryAllByRole("checkbox")).toHaveLength(0);
    expect(screen.queryByRole("button", { name: "Save access" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();

    await user.click(screen.getByRole("button", { name: "Close" }));

    expect(onClose).toHaveBeenCalledTimes(1);
    expect(onSave).not.toHaveBeenCalled();
  });

  it("uses neutral chat and task copy when nothing is listed or nothing matches", async () => {
    const { user, rerender } = setup({ choices: [] });

    expect(
      screen.getByText("There are no chats or tasks in this project yet."),
    ).toBeInTheDocument();
    expect(screen.queryAllByRole("checkbox")).toHaveLength(0);

    rerender({ choices });
    await user.type(searchBox(), "zzz");

    expect(
      screen.getByText("No chats or tasks match “zzz”."),
    ).toBeInTheDocument();
    expect(screen.queryAllByRole("checkbox")).toHaveLength(0);
  });
});
