import { describe, expect, it, vi } from "vitest";

import { render, screen, within } from "../../../utils/test-utils";
import type { AccessChoice } from "../AccessSheet";
import { CreateInviteDialog } from "./CreateInviteDialog";
import type {
  CreateInviteRequest,
  CreatedInvite,
  InviteAuthority,
} from "./createInviteModel";

type CreateCallback = (request: CreateInviteRequest) => Promise<CreatedInvite>;
type CopyCallback = (text: string) => Promise<void>;

const CODE = "q8Xv2LmT0pRz-9_aB3cD";
const INVITE: CreatedInvite = {
  id: "inv_7q2m",
  url: `https://refact.example/#/invite/${CODE}`,
};
const OTHER_CODE = "Zk4-w0Lp_8rNe2Qy";
const OTHER_INVITE: CreatedInvite = {
  id: "inv_p9w4",
  url: `https://refact.example/#/invite/${OTHER_CODE}`,
};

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
  },
  { key: "task:task-pricing", title: "Pricing page", topic: "Growth" },
  { key: "chat:root-scratch", title: "Scratchpad", smallName: "fox-88" },
];

const BILLING = "Chat: Billing retries otter-41";
const REFUNDS = "Task: Refund audit lynx-07";
const ONBOARDING = "Chat: Onboarding copy heron-12";
const PRICING = "Task: Pricing page";
const SCRATCH = "Chat: Scratchpad fox-88";

const DEFAULT_REQUEST: CreateInviteRequest = {
  projectId: "proj-a",
  role: "user",
  access: { mode: "selected", keys: [] },
  uses: 1,
  expiry: "7d",
};

const BILLING_REQUEST: CreateInviteRequest = {
  ...DEFAULT_REQUEST,
  access: { mode: "selected", keys: ["chat:root-billing"] },
};

const DENIED_TEXT = "Only the owner or an admin can invite people.";
const CREATE_FAILED = "Couldn’t create the invite link. Try again.";

const LEAK_MARKER = "leak-marker-41d7c0";
const LEAKED_CODE = "Vn3t8Yq-LkP0wE5_x";
const LEAKED_URL = `https://refact.example/#/invite/${LEAKED_CODE}`;
const LEAKED_DETAIL = `Invite ${LEAKED_URL} refused, ref ${LEAK_MARKER}`;

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason: unknown) => void;
}

function deferred<T>(): Deferred<T> {
  let resolve: (value: T) => void = () => undefined;
  let reject: (reason: unknown) => void = () => undefined;
  const promise = new Promise<T>((onResolve, onReject) => {
    resolve = onResolve;
    reject = onReject;
  });
  return { promise, resolve, reject };
}

function settle<T>(
  late: Deferred<T>,
  outcome: "resolves" | "rejects",
  value: T,
) {
  if (outcome === "resolves") {
    late.resolve(value);
  } else {
    late.reject(new Error("Late failure"));
  }
  return late.promise.catch(() => undefined);
}

interface Inputs {
  open: boolean;
  projectId: string;
  authority: InviteAuthority | null;
}

function setup(
  overrides: Partial<Inputs> = {},
  list: readonly AccessChoice[] = choices,
) {
  let inputs: Inputs = {
    open: true,
    projectId: "proj-a",
    authority: "admin",
    ...overrides,
  };
  const createInvite = vi.fn<CreateCallback>(() => Promise.resolve(INVITE));
  const copyText = vi.fn<CopyCallback>(() => Promise.resolve());
  const onClose = vi.fn<() => void>();
  const dialog = () => (
    <CreateInviteDialog
      authority={inputs.authority}
      choices={list}
      copyText={copyText}
      createInvite={createInvite}
      onClose={onClose}
      open={inputs.open}
      projectId={inputs.projectId}
    />
  );
  const view = render(dialog());
  const update = (next: Partial<Inputs>) => {
    inputs = { ...inputs, ...next };
    view.rerender(dialog());
  };
  return { user: view.user, createInvite, copyText, onClose, update };
}

function radio(group: string, name: string) {
  return within(screen.getByRole("radiogroup", { name: group })).getByRole(
    "radio",
    { name },
  );
}

const createButton = () => screen.getByRole("button", { name: "Create link" });
const linkBox = () => screen.queryByRole("textbox", { name: "Invite link" });
const searchBox = () =>
  screen.getByRole("searchbox", { name: "Search chats and tasks" });
const checkbox = (name: string) => screen.getByRole("checkbox", { name });
const rowNames = (boxes: HTMLElement[]) =>
  boxes.map((box) => box.closest("label")?.textContent);

async function readyDialog() {
  return screen.findByRole("dialog", { name: "Invite link ready" });
}

function expectNothingLeaked() {
  for (const fragment of [LEAK_MARKER, LEAKED_CODE, LEAKED_URL]) {
    expect(document.body.innerHTML).not.toContain(fragment);
    expect(screen.queryByDisplayValue(fragment, { exact: false })).toBeNull();
  }
}

describe("CreateInviteDialog", () => {
  it.each(["owner", "admin"] as const)(
    "lets the %s create a single-use user invite that starts with nothing selected",
    async (authority) => {
      const { user, createInvite, copyText } = setup({ authority });

      const form = screen.getByRole("dialog", { name: "Invite people" });
      expect(form).toHaveTextContent(
        "Anyone with the link can create an account on this Refact.",
      );
      expect(form).toHaveTextContent("This link creates accounts");
      expect(form).toHaveTextContent("It isn’t a read-only public link.");
      expect(radio("Role", "User")).toBeChecked();
      expect(radio("Can open", "Selected")).toBeChecked();
      expect(radio("Link works", "For one person")).toBeChecked();
      expect(radio("Expires", "In 7 days")).toBeChecked();
      expect(
        screen.getByRole("group", { name: "Starting chats and tasks" }),
      ).toHaveTextContent("0 selected");
      for (const box of screen.getAllByRole("checkbox")) {
        expect(box).not.toBeChecked();
      }
      expect(linkBox()).toBeNull();
      expect(form).not.toHaveTextContent(/\bsign(ed)?[ -]?in\b|\bsecret/i);
      expect(createInvite).not.toHaveBeenCalled();

      await user.click(createButton());

      const ready = await readyDialog();
      expect(createInvite.mock.calls).toStrictEqual([[DEFAULT_REQUEST]]);
      expect(linkBox()).toHaveValue(INVITE.url);
      for (const fact of [
        "User",
        "Nothing yet",
        "One person",
        "Expires in 7 days",
      ]) {
        expect(within(ready).getByText(fact)).toBeInTheDocument();
      }
      expect(ready).toHaveTextContent(
        "Listed under Invite links as User invite inv_7q2m.",
      );
      expect(ready).not.toHaveTextContent(/\bsign(ed)?[ -]?in\b|\bsecret/i);
      expect(copyText).not.toHaveBeenCalled();
    },
  );

  it("invites an admin to everything without carrying a user allow-list", async () => {
    const { user, createInvite } = setup();

    await user.click(checkbox(BILLING));
    await user.click(checkbox(REFUNDS));
    expect(screen.getByText("2 selected")).toBeInTheDocument();

    await user.click(radio("Role", "Admin"));

    expect(
      screen.getByText(
        "Admins can open every chat and task, invite people and manage users. That comes from the admin role, so it can’t be limited here.",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByRole("radiogroup", { name: "Can open" })).toBeNull();
    expect(screen.queryByRole("checkbox")).toBeNull();

    await user.click(radio("Role", "User"));

    expect(radio("Can open", "Selected")).toBeChecked();
    expect(screen.getByText("0 selected")).toBeInTheDocument();
    expect(checkbox(BILLING)).not.toBeChecked();
    expect(checkbox(REFUNDS)).not.toBeChecked();

    await user.click(checkbox(SCRATCH));
    await user.click(radio("Role", "Admin"));
    await user.click(createButton());

    const ready = await readyDialog();
    expect(createInvite.mock.calls).toStrictEqual([
      [{ projectId: "proj-a", role: "admin", uses: 1, expiry: "7d" }],
    ]);
    expect(within(ready).getByText("Admin")).toBeInTheDocument();
    expect(within(ready).getByText("Everything")).toBeInTheDocument();
    expect(ready).toHaveTextContent(
      "Listed under Invite links as Admin invite inv_7q2m.",
    );
  });

  it("sends the individual chat and task keys picked, including ones a search hides", async () => {
    const { user, createInvite } = setup();

    expect(
      rowNames(
        within(screen.getByRole("group", { name: "Payments" })).getAllByRole(
          "checkbox",
        ),
      ),
    ).toStrictEqual([BILLING, REFUNDS]);

    await user.click(checkbox(BILLING));
    await user.type(searchBox(), "refund");
    expect(screen.queryByRole("checkbox", { name: BILLING })).toBeNull();
    await user.click(checkbox(REFUNDS));
    expect(screen.getByText("2 selected")).toBeInTheDocument();

    await user.clear(searchBox());
    await user.type(searchBox(), "tasks");
    expect(rowNames(screen.getAllByRole("checkbox"))).toStrictEqual([
      REFUNDS,
      PRICING,
    ]);
    await user.click(checkbox(PRICING));

    await user.clear(searchBox());
    await user.type(searchBox(), "heron");
    await user.click(checkbox(ONBOARDING));
    await user.click(checkbox(ONBOARDING));

    await user.clear(searchBox());
    await user.type(searchBox(), "zzz");
    expect(
      screen.getByText("No chats or tasks match “zzz”."),
    ).toBeInTheDocument();
    expect(screen.getByText("3 selected")).toBeInTheDocument();

    await user.clear(searchBox());
    expect(checkbox(BILLING)).toBeChecked();
    expect(checkbox(REFUNDS)).toBeChecked();
    expect(checkbox(PRICING)).toBeChecked();
    expect(checkbox(ONBOARDING)).not.toBeChecked();
    expect(checkbox(SCRATCH)).not.toBeChecked();

    await user.click(createButton());

    const ready = await readyDialog();
    expect(createInvite.mock.calls).toStrictEqual([
      [
        {
          ...DEFAULT_REQUEST,
          access: {
            mode: "selected",
            keys: [
              "chat:root-billing",
              "task:task-pricing",
              "task:task-refunds",
            ],
          },
        },
      ],
    ]);
    expect(within(ready).getByText("1 chat, 2 tasks")).toBeInTheDocument();
  });

  it("says so when the project has no chats or tasks yet", async () => {
    const { user, createInvite } = setup({}, []);

    expect(
      screen.getByText("There are no chats or tasks in this project yet."),
    ).toBeInTheDocument();

    await user.click(createButton());

    await readyDialog();
    expect(createInvite.mock.calls).toStrictEqual([[DEFAULT_REQUEST]]);
  });

  it("includes older chats in Everything and sends no picked keys", async () => {
    const { user, createInvite } = setup();

    await user.click(checkbox(BILLING));
    await user.click(radio("Can open", "Everything"));

    expect(
      screen.getByText(
        "All current and future chats and tasks in this project, including those from before multi-user mode. Members can post in any chat they can open.",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByRole("checkbox")).toBeNull();

    await user.click(radio("Can open", "Selected"));
    expect(checkbox(BILLING)).toBeChecked();

    await user.click(radio("Can open", "Everything"));
    await user.click(createButton());

    const ready = await readyDialog();
    expect(createInvite.mock.calls).toStrictEqual([
      [{ ...DEFAULT_REQUEST, access: { mode: "all_project" } }],
    ]);
    expect(within(ready).getByText("Everything")).toBeInTheDocument();
  });

  it.each([
    ["In 1 day", "1d", "Expires in 1 day"],
    ["In 7 days", "7d", "Expires in 7 days"],
    ["Never", "never", "Never expires"],
  ] as const)(
    "creates a link for up to 10 people that expires: %s",
    async (label, expiry, fact) => {
      const { user, createInvite } = setup();

      await user.click(radio("Link works", "For up to 10"));
      await user.click(radio("Expires", label));
      expect(radio("Expires", label)).toBeChecked();
      await user.click(createButton());

      const ready = await readyDialog();
      expect(createInvite.mock.calls).toStrictEqual([
        [{ ...DEFAULT_REQUEST, uses: 10, expiry }],
      ]);
      expect(within(ready).getByText("Up to 10 people")).toBeInTheDocument();
      expect(within(ready).getByText(fact)).toBeInTheDocument();
    },
  );

  const REFUSALS: [string, unknown][] = [
    ["an error that names an invite link", new Error(LEAKED_DETAIL)],
    ["a non-error value", "denied"],
    ["a thrown string that names an invite link", LEAKED_DETAIL],
    [
      "a status body that names an invite link",
      { status: 500, data: { detail: LEAKED_DETAIL } },
    ],
    [
      "an error whose stack names an invite link",
      Object.assign(new Error("Bad gateway"), {
        stack: `Error: ${LEAKED_DETAIL}`,
      }),
    ],
  ];

  it.each(REFUSALS)(
    "reports a refusal with %s in a fixed alert, shows no link and keeps the draft",
    async (_label, failure) => {
      const { user, createInvite, copyText } = setup();
      createInvite.mockRejectedValueOnce(failure);

      await user.click(checkbox(BILLING));
      await user.click(radio("Expires", "Never"));
      await user.click(createButton());

      expect((await screen.findByRole("alert")).textContent).toBe(
        CREATE_FAILED,
      );
      expectNothingLeaked();
      expect(
        screen.getByRole("dialog", { name: "Invite people" }),
      ).toBeInTheDocument();
      expect(
        screen.queryByRole("dialog", { name: "Invite link ready" }),
      ).toBeNull();
      expect(screen.queryByRole("status")).toBeNull();
      expect(linkBox()).toBeNull();
      expect(screen.queryByRole("button", { name: "Copy link" })).toBeNull();
      expect(checkbox(BILLING)).toBeChecked();
      expect(radio("Expires", "Never")).toBeChecked();
      expect(createButton()).toBeEnabled();

      await user.click(createButton());

      await readyDialog();
      const expected = { ...BILLING_REQUEST, expiry: "never" };
      expect(createInvite.mock.calls).toStrictEqual([[expected], [expected]]);
      expect(screen.queryByRole("alert")).toBeNull();
      expect(linkBox()).toHaveValue(INVITE.url);
      expectNothingLeaked();
      expect(copyText).not.toHaveBeenCalled();
    },
  );

  it("locks the draft and the create action while a link is being created", async () => {
    const pending = deferred<CreatedInvite>();
    const { user, createInvite } = setup();
    createInvite.mockImplementationOnce(() => pending.promise);

    await user.click(checkbox(BILLING));
    await user.click(createButton());

    expect(createButton()).toBeDisabled();
    expect(radio("Role", "Admin")).toBeDisabled();
    expect(radio("Can open", "Everything")).toBeDisabled();
    expect(checkbox(REFUNDS)).toBeDisabled();
    expect(searchBox()).toBeDisabled();
    expect(radio("Link works", "For up to 10")).toBeDisabled();
    expect(radio("Expires", "Never")).toBeDisabled();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeEnabled();

    await user.click(createButton());
    await user.click(radio("Role", "Admin"));
    expect(createInvite.mock.calls).toStrictEqual([[BILLING_REQUEST]]);

    pending.resolve(INVITE);

    await readyDialog();
    expect(linkBox()).toHaveValue(INVITE.url);
    expect(createInvite).toHaveBeenCalledTimes(1);
  });

  const UNSUPPORTED_AUTHORITIES: [string, unknown][] = [
    ["no authority", null],
    ["undefined", undefined],
    ["an ordinary user role", "user"],
    ["a differently cased role", "Owner"],
    ["a padded role", " admin"],
    ["an empty string", ""],
    ["a boolean", true],
    ["an object", { role: "admin" }],
  ];

  it.each(UNSUPPORTED_AUTHORITIES)(
    "offers no invite actions for %s",
    async (_label, authority) => {
      const { user, createInvite, copyText, onClose } = setup({
        authority: authority as InviteAuthority | null,
      });

      const dialog = screen.getByRole("dialog", { name: "Invite people" });
      expect(dialog).toHaveTextContent(DENIED_TEXT);
      expect(within(dialog).queryByRole("radio")).toBeNull();
      expect(within(dialog).queryByRole("checkbox")).toBeNull();
      expect(within(dialog).queryByRole("textbox")).toBeNull();
      expect(within(dialog).queryByRole("searchbox")).toBeNull();
      expect(
        within(dialog)
          .getAllByRole("button")
          .map((button) => button.textContent),
      ).toStrictEqual(["Close"]);

      await user.click(within(dialog).getByRole("button", { name: "Close" }));

      expect(onClose).toHaveBeenCalledTimes(1);
      expect(createInvite).not.toHaveBeenCalled();
      expect(copyText).not.toHaveBeenCalled();
    },
  );

  it("copies only the returned link on request and names it by its management id", async () => {
    const { user, copyText } = setup();
    const writeText = vi.spyOn(navigator.clipboard, "writeText");

    await user.click(createButton());

    const ready = await readyDialog();
    const link = within(ready).getByRole("textbox", { name: "Invite link" });
    expect(link).toHaveValue(INVITE.url);
    expect(link).toHaveAttribute("readonly");
    expect(copyText).not.toHaveBeenCalled();
    expect(INVITE.url).not.toContain(INVITE.id);
    expect(within(ready).getByText(INVITE.id)).toBeInTheDocument();
    expect(ready).toHaveTextContent(
      "Listed under Invite links as User invite inv_7q2m. Revoke it there to stop it creating accounts.",
    );
    expect(document.body.textContent).not.toContain(CODE);
    const leaks = Array.from(document.body.querySelectorAll("*")).flatMap(
      (element) =>
        Array.from(element.attributes)
          .filter(
            (attribute) =>
              attribute.value.includes(CODE) &&
              !(element === link && attribute.name === "value"),
          )
          .map((attribute) => `${element.tagName}[${attribute.name}]`),
    );
    expect(leaks).toStrictEqual([]);

    await user.click(within(ready).getByRole("button", { name: "Copy link" }));

    expect(await within(ready).findByRole("status")).toHaveTextContent(
      "Invite link copied.",
    );
    expect(copyText.mock.calls).toStrictEqual([[INVITE.url]]);
    expect(writeText).not.toHaveBeenCalled();
    writeText.mockRestore();
  });

  it("keeps the link on screen when copying fails", async () => {
    const { user, copyText } = setup();
    copyText.mockRejectedValueOnce(new Error("denied"));

    await user.click(createButton());
    await user.click(await screen.findByRole("button", { name: "Copy link" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Couldn’t copy the invite link. Select it and copy it manually.",
    );
    expect(linkBox()).toHaveValue(INVITE.url);

    await user.click(screen.getByRole("button", { name: "Copy link" }));

    expect(await screen.findByRole("status")).toHaveTextContent(
      "Invite link copied.",
    );
    expect(screen.queryByRole("alert")).toBeNull();
    expect(copyText.mock.calls).toStrictEqual([[INVITE.url], [INVITE.url]]);
  });

  it.each(["Done", "Escape"] as const)(
    "forgets the link and the draft after closing with %s",
    async (how) => {
      const { user, onClose, update } = setup();

      await user.click(checkbox(BILLING));
      await user.click(radio("Expires", "Never"));
      await user.click(createButton());
      await readyDialog();

      if (how === "Done") {
        await user.click(screen.getByRole("button", { name: "Done" }));
      } else {
        await user.keyboard("{Escape}");
      }
      expect(onClose).toHaveBeenCalledTimes(1);

      update({ open: false });
      expect(screen.queryByRole("dialog")).toBeNull();
      update({ open: true });

      expect(
        screen.getByRole("dialog", { name: "Invite people" }),
      ).toBeInTheDocument();
      expect(linkBox()).toBeNull();
      expect(document.body.innerHTML).not.toContain(CODE);
      expect(checkbox(BILLING)).not.toBeChecked();
      expect(screen.getByText("0 selected")).toBeInTheDocument();
      expect(radio("Expires", "In 7 days")).toBeChecked();
    },
  );

  it.each(["resolves", "rejects"] as const)(
    "ignores a creation that %s after the dialog was closed and reopened",
    async (outcome) => {
      const late = deferred<CreatedInvite>();
      const { user, createInvite, onClose, update } = setup();
      createInvite.mockImplementationOnce(() => late.promise);

      await user.click(checkbox(BILLING));
      await user.click(createButton());
      await user.click(screen.getByRole("button", { name: "Cancel" }));
      expect(onClose).toHaveBeenCalledTimes(1);
      update({ open: false });
      update({ open: true });

      await settle(late, outcome, INVITE);
      await user.click(checkbox(SCRATCH));

      expect(
        screen.getByRole("dialog", { name: "Invite people" }),
      ).toBeInTheDocument();
      expect(linkBox()).toBeNull();
      expect(screen.queryByRole("alert")).toBeNull();
      expect(checkbox(BILLING)).not.toBeChecked();
      expect(createButton()).toBeEnabled();

      createInvite.mockResolvedValueOnce(OTHER_INVITE);
      await user.click(createButton());

      const ready = await readyDialog();
      expect(linkBox()).toHaveValue(OTHER_INVITE.url);
      expect(ready).toHaveTextContent(
        "Listed under Invite links as User invite inv_p9w4.",
      );
      expect(document.body.innerHTML).not.toContain(CODE);
      expect(createInvite.mock.calls).toStrictEqual([
        [BILLING_REQUEST],
        [
          {
            ...DEFAULT_REQUEST,
            access: { mode: "selected", keys: ["chat:root-scratch"] },
          },
        ],
      ]);
    },
  );

  it.each(["resolves", "rejects"] as const)(
    "starts over for another project and ignores a creation that %s late",
    async (outcome) => {
      const late = deferred<CreatedInvite>();
      const { user, createInvite, update } = setup();
      createInvite.mockImplementationOnce(() => late.promise);

      await user.click(checkbox(BILLING));
      await user.click(createButton());
      update({ projectId: "proj-b" });

      expect(
        screen.getByRole("dialog", { name: "Invite people" }),
      ).toBeInTheDocument();
      expect(createButton()).toBeEnabled();
      expect(checkbox(BILLING)).not.toBeChecked();
      expect(screen.getByText("0 selected")).toBeInTheDocument();

      await settle(late, outcome, INVITE);
      await user.click(radio("Expires", "In 1 day"));

      expect(linkBox()).toBeNull();
      expect(screen.queryByRole("alert")).toBeNull();

      createInvite.mockResolvedValueOnce(OTHER_INVITE);
      await user.click(createButton());

      await readyDialog();
      expect(linkBox()).toHaveValue(OTHER_INVITE.url);
      expect(createInvite.mock.calls).toStrictEqual([
        [BILLING_REQUEST],
        [{ ...DEFAULT_REQUEST, projectId: "proj-b", expiry: "1d" }],
      ]);
    },
  );

  it("drops a link already on screen when the project changes", async () => {
    const { user, update } = setup();

    await user.click(createButton());
    await readyDialog();
    update({ projectId: "proj-b" });

    expect(
      screen.getByRole("dialog", { name: "Invite people" }),
    ).toBeInTheDocument();
    expect(linkBox()).toBeNull();
    expect(document.body.innerHTML).not.toContain(CODE);
  });

  it.each([
    ["loses authority", null],
    ["changes from admin to owner", "owner"],
  ] as const)(
    "ignores a late creation when the viewer %s",
    async (_label, next) => {
      const late = deferred<CreatedInvite>();
      const { user, createInvite, update } = setup({ authority: "admin" });
      createInvite.mockImplementationOnce(() => late.promise);

      await user.click(createButton());
      update({ authority: next });
      if (next === null) {
        expect(
          screen.getByRole("dialog", { name: "Invite people" }),
        ).toHaveTextContent(DENIED_TEXT);
      }

      await settle(late, "resolves", INVITE);
      update({ authority: "owner" });
      await user.click(radio("Link works", "For up to 10"));

      expect(linkBox()).toBeNull();
      expect(createButton()).toBeEnabled();
      expect(document.body.innerHTML).not.toContain(CODE);
    },
  );

  it("drops a link on screen when authority is lost and does not bring it back", async () => {
    const { user, update } = setup();

    await user.click(createButton());
    await readyDialog();
    update({ authority: null });

    expect(
      screen.getByRole("dialog", { name: "Invite people" }),
    ).toHaveTextContent(DENIED_TEXT);
    expect(linkBox()).toBeNull();
    expect(document.body.innerHTML).not.toContain(CODE);

    update({ authority: "admin" });

    expect(
      screen.getByRole("dialog", { name: "Invite people" }),
    ).toBeInTheDocument();
    expect(linkBox()).toBeNull();
    expect(document.body.innerHTML).not.toContain(CODE);
  });
});
