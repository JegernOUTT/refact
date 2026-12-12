import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { fireEvent, render, screen } from "../../utils/test-utils";
import { UsersSetup } from "./UsersSetup";
import type { UsersSetupProps } from "./UsersSetup";

const initialHref = window.location.href;
const enable = { name: "Turn on multi-user mode…" };
const mode = { name: "Multi-user mode" };
const submit = { name: "Turn on and sign in" };
const submissions: {
  prevented: boolean;
  action: string;
  method: string;
  entries: [string, FormDataEntryValue][];
}[] = [];

function recordSubmission(event: SubmitEvent) {
  if (!(event.target instanceof HTMLFormElement)) {
    throw new Error("Expected a form submission");
  }
  submissions.push({
    prevented: event.defaultPrevented,
    action: event.target.action,
    method: event.target.method,
    entries: Array.from(new FormData(event.target).entries()),
  });
  event.preventDefault();
}

function eligible(mount = "/", setupIdentity = "engine-a"): UsersSetupProps {
  return {
    session: { mode: "off", caller: { kind: "owner", account: null } },
    setupIdentity,
    availability: { status: "available", setupIdentity, mount },
    panelActions: {
      onRetry: vi.fn(),
      onInvite: vi.fn(),
      onRequestDisable: vi.fn(),
      onChangeRole: vi.fn(),
      onResetPassword: vi.fn(),
      onRemove: vi.fn(),
      onManageAccess: vi.fn(),
      onRevokeInvite: vi.fn(),
    },
  };
}

function expectNoSetup() {
  expect(screen.queryByRole("switch", mode)).toBeNull();
  expect(screen.queryByRole("button", enable)).toBeNull();
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(screen.queryByLabelText("Password")).toBeNull();
  expect(submissions).toHaveLength(0);
}

beforeEach(() => {
  submissions.length = 0;
  document.addEventListener("submit", recordSubmission);
});

afterEach(() => {
  document.removeEventListener("submit", recordSubmission);
  window.history.replaceState(null, "", initialHref);
  vi.restoreAllMocks();
});

describe("UsersSetup", () => {
  it.each(["/", "/p/demo/"])(
    "opens setup from Users at %s and leaves the native POST to the browser",
    async (mount) => {
      window.history.replaceState(null, "", mount);
      const fetchSpy = vi.spyOn(globalThis, "fetch");
      const props = eligible(mount);
      const { user } = render(<UsersSetup {...props} />);
      expect(screen.getByText("Off")).toBeInTheDocument();
      expect(screen.queryByRole("dialog")).toBeNull();
      await user.click(screen.getByRole("button", enable));
      const dialog = screen.getByRole("dialog", {
        name: "Create your admin account",
      });
      expect(dialog.querySelector("form")).toHaveAttribute(
        "action",
        "v1/auth/enable",
      );
      await user.type(screen.getByLabelText("Username"), "ada");
      await user.type(screen.getByLabelText("Password"), "correct horse");
      expect(submissions).toHaveLength(0);
      await user.click(screen.getByRole("button", submit));

      expect(submissions).toEqual([
        {
          prevented: false,
          method: "post",
          action: `${window.location.origin}${mount}v1/auth/enable`,
          entries: [
            ["username", "ada"],
            ["password", "correct horse"],
          ],
        },
      ]);
      expect(dialog).toBeInTheDocument();
      expect(fetchSpy).not.toHaveBeenCalled();
      for (const handler of Object.values(props.panelActions)) {
        expect(handler).not.toHaveBeenCalled();
      }
    },
  );

  it("requires new confirmation to restore accounts and posts only the resume action", async () => {
    const mount = "/p/demo/";
    window.history.replaceState(null, "", mount);
    const props = eligible(mount);
    const { user, rerender } = render(<UsersSetup {...props} />);
    await user.click(screen.getByRole("switch", mode));
    await user.type(screen.getByLabelText("Password"), "discarded");
    rerender(
      <UsersSetup
        {...props}
        availability={{
          status: "available",
          setupIdentity: props.setupIdentity,
          mount,
          resume: true,
        }}
      />,
    );
    expect(screen.queryByRole("dialog")).toBeNull();
    await user.click(screen.getByRole("switch", mode));
    expect(
      screen.getByRole("dialog", { name: "Turn multi-user mode back on?" }),
    ).toBeInTheDocument();
    expect(screen.queryByLabelText("Username")).toBeNull();
    expect(screen.queryByLabelText("Password")).toBeNull();
    expect(submissions).toHaveLength(0);
    await user.click(screen.getByRole("button", { name: "Turn back on" }));
    expect(submissions).toEqual([
      {
        prevented: false,
        method: "post",
        action: `${window.location.origin}${mount}v1/auth/enable`,
        entries: [["action", "resume"]],
      },
    ]);
  });

  it("opens from the switch and discards the draft on cancel without sending", async () => {
    const fetchSpy = vi.spyOn(globalThis, "fetch");
    const sendSpy = vi.spyOn(XMLHttpRequest.prototype, "send");
    const { user } = render(<UsersSetup {...eligible()} />);
    await user.click(screen.getByRole("switch", mode));
    await user.type(screen.getByLabelText("Password"), "private draft");
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.getByRole("switch", mode)).toHaveAttribute(
      "aria-checked",
      "false",
    );
    await user.click(screen.getByRole("button", enable));
    expect(screen.getByLabelText("Password")).toHaveValue("");
    expect(submissions).toHaveLength(0);
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(sendSpy).not.toHaveBeenCalled();
  });

  it("requires host eligibility even for an Off owner and forgets withdrawn approval", async () => {
    const props = eligible();
    const unavailable = (
      <UsersSetup {...props} availability={{ status: "unavailable" }} />
    );
    const { user, rerender } = render(unavailable);
    expectNoSetup();
    rerender(<UsersSetup {...props} />);
    await user.click(screen.getByRole("button", enable));
    expect(screen.getByLabelText("Password")).toBeInTheDocument();
    rerender(unavailable);
    expectNoSetup();
    rerender(<UsersSetup {...props} />);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.getByRole("button", enable)).toBeEnabled();
  });

  it("rejects an admin account and an already enabled owner despite availability", () => {
    const account = { id: "a", role: "admin", username: "ada" } as const;
    const props = eligible();
    const { rerender } = render(
      <UsersSetup
        {...props}
        session={{ mode: "on", caller: { kind: "account", account } }}
      />,
    );
    expectNoSetup();
    rerender(
      <UsersSetup
        {...props}
        session={{ mode: "on", caller: { kind: "owner", account } }}
      />,
    );
    expectNoSetup();
  });

  it("preserves a same-target draft but requires a new opening and matching host identity after a switch", async () => {
    const props = eligible();
    const { user, rerender } = render(<UsersSetup {...props} />);
    await user.click(screen.getByRole("button", enable));
    await user.type(screen.getByLabelText("Password"), "first draft");
    rerender(<UsersSetup {...eligible()} />);
    expect(screen.getByLabelText("Password")).toHaveValue("first draft");
    rerender(<UsersSetup {...eligible("/", "engine-b")} />);
    expect(screen.queryByRole("dialog")).toBeNull();
    await user.click(screen.getByRole("button", enable));
    expect(screen.getByLabelText("Password")).toHaveValue("");
    rerender(<UsersSetup {...props} setupIdentity="engine-b" />);
    expectNoSetup();
    rerender(<UsersSetup {...eligible("/", "")} />);
    expectNoSetup();
  });

  it("rejects an unsupported mount even when the host names it", () => {
    window.history.replaceState(null, "", "/p/demo/users");
    render(<UsersSetup {...eligible("/p/demo/users")} />);
    expectNoSetup();
  });

  it("rechecks the mount when opening even without a navigation event", async () => {
    const { user } = render(<UsersSetup {...eligible()} />);
    const trigger = screen.getByRole("button", enable);
    window.history.replaceState(null, "", "/p/demo/");
    await user.click(trigger);
    expectNoSetup();
    window.history.replaceState(null, "", "/");
    fireEvent(window, new Event("popstate"));
    expect(screen.getByRole("button", enable)).toBeEnabled();
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("drops the open form on project navigation and requires a fresh opening on return", async () => {
    const { user } = render(<UsersSetup {...eligible()} />);
    await user.click(screen.getByRole("button", enable));
    await user.type(screen.getByLabelText("Password"), "private draft");
    window.history.replaceState(null, "", "/p/demo/");
    fireEvent(window, new Event("popstate"));
    expectNoSetup();
    window.history.replaceState(null, "", "/");
    fireEvent(window, new Event("popstate"));
    expect(screen.queryByRole("dialog")).toBeNull();
    await user.click(screen.getByRole("button", enable));
    expect(screen.getByLabelText("Password")).toHaveValue("");
  });
});
