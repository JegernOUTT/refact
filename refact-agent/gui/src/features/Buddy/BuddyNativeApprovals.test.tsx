import { http, HttpResponse } from "msw";
import { describe, it, expect } from "vitest";
import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { screen, fireEvent, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { BuddyNativeApprovals } from "./BuddyNativeApprovals";
import {
  installNativeBuddyBus,
  nativeBuddySnapshot,
  renderNativeBuddy,
} from "./__tests__/nativeBuddyBusFixture";

const session = {
  chat_id: "chat-a",
  source_version: "a".repeat(64),
  browser_request_id: null,
  warnings: [],
  tools: [
    {
      type: "confirmation",
      tool_call_id: "tool-1",
      tool_name: "shell",
      command: "cat private",
      rule: "Privacy approval required: command read guarded files",
    },
  ],
};
const snapshot = {
  schema_version: 1,
  project_root: "/scratch",
  engine_identity: "engine-a",
  coverage: "loaded_native_sessions",
  truncated: false,
  warnings: [],
  sessions: [session],
};
const approvalsFrame = (
  body: Record<string, unknown> = snapshot,
  revision?: number,
) => nativeBuddySnapshot("buddy.approvals", body, revision);

function workFrame(chatId: string, title: string, projectRoot = "/scratch") {
  return nativeBuddySnapshot("buddy.work", {
    project_root: projectRoot,
    coverage: "loaded_native_sessions",
    next_cursor: null,
    sessions: [
      {
        chat_id: chatId,
        title,
        model: "chosen/model",
        state: "waiting_user_input",
        persistence_pending: false,
        goal: null,
        agents: [],
        agents_truncated: false,
        pending_questions: 0,
        approval_count: 1,
        browser_decision_pending: false,
        error: null,
      },
    ],
  });
}

describe("Buddy native approvals without intelligence", () => {
  const providerWarning = /model provider setup reported a load error/;
  const privacyWarning = /privacy policy didn't load reliably/;

  it("shows only fixed warning copy for a producer caps failure snapshot", async () => {
    const bus = installNativeBuddyBus([
      approvalsFrame(),
      {
        topic: "catalog.caps",
        payload: {
          schema_version: 1,
          sections: { caps: { status: "unavailable" } },
        },
      },
      {
        topic: "settings.privacy-status",
        payload: { config_error: "private-config-error-sentinel" },
      },
    ]);
    renderNativeBuddy(<BuddyNativeApprovals />);

    expect(await screen.findByText(providerWarning)).toBeVisible();
    expect(await screen.findByText(privacyWarning)).toBeVisible();
    expect(screen.queryByText(/private-config-error-sentinel/)).toBeNull();
    expect(bus.buddyRequests).toEqual([]);
  });

  it("distinguishes pending caps from failure and clears only the provider warning on recovery", async () => {
    const bus = installNativeBuddyBus([
      approvalsFrame(),
      {
        topic: "catalog.caps",
        payload: { schema_version: 1, sections: { caps: null } },
      },
      {
        topic: "settings.privacy-status",
        payload: { config_error: "policy failed" },
      },
    ]);
    renderNativeBuddy(<BuddyNativeApprovals />);
    expect(await screen.findByText(privacyWarning)).toBeVisible();
    expect(screen.queryByText(providerWarning)).toBeNull();

    await bus.push({
      topic: "catalog.caps",
      type: "delta",
      payload: {
        schema_version: 1,
        section: "caps",
        value: { status: "unavailable" },
      },
    });
    expect(await screen.findByText(providerWarning)).toBeVisible();

    await bus.push({
      topic: "catalog.caps",
      type: "delta",
      payload: {
        schema_version: 1,
        section: "caps",
        value: STUB_CAPS_RESPONSE,
      },
    });
    await waitFor(() => expect(screen.queryByText(providerWarning)).toBeNull());
    expect(screen.getByText(privacyWarning)).toBeVisible();
    expect(bus.buddyRequests).toEqual([]);
  });

  it("requires an explicit selection and never treats queue acceptance as resolution", async () => {
    const commands: unknown[] = [];
    installNativeBuddyBus([approvalsFrame()]);
    server.use(
      http.post("*/v1/buddy/approvals/chat-a/response", async ({ request }) => {
        commands.push(await request.json());
        return HttpResponse.json({ status: "queued" }, { status: 202 });
      }),
    );
    renderNativeBuddy(<BuddyNativeApprovals />);
    const choice = await screen.findByRole("radio", {
      name: "Accept this request",
    });
    await waitFor(() => expect(choice).toBeEnabled());
    const submit = screen.getByRole("button", { name: "Submit tool decision" });
    expect(submit).toBeDisabled();
    expect(choice).not.toBeChecked();
    expect(screen.getByText(/command already ran/)).toBeTruthy();
    fireEvent.click(choice);
    fireEvent.click(submit);
    fireEvent.click(submit);
    expect(
      await screen.findByText(/Response queued, not resolved/),
    ).toBeTruthy();
    expect(commands).toHaveLength(1);
    expect(commands[0]).toMatchObject({
      project_root: "/scratch",
      engine_identity: "engine-a",
      source_version: "a".repeat(64),
      response: { kind: "tool", tool_call_id: "tool-1", accepted: true },
    });
    expect(submit).toBeDisabled();
  });

  it("uses the joined chat title without exposing the chat id", async () => {
    const chatId = "53ee2bb5-b29a-4488-a69e-b1b63113101e";
    installNativeBuddyBus([
      approvalsFrame({
        ...snapshot,
        sessions: [{ ...session, chat_id: chatId }],
      }),
      workFrame(chatId, "Fix the garden path"),
    ]);
    renderNativeBuddy(<BuddyNativeApprovals />);
    expect(await screen.findByText("Fix the garden path")).toBeTruthy();
    expect(screen.queryByText(chatId)).toBeNull();
    expect(screen.getByRole("group", { name: "Shell" })).toBeTruthy();
  });

  it("uses an untitled fallback when there is no matching nonblank title", async () => {
    installNativeBuddyBus([
      approvalsFrame({
        ...snapshot,
        sessions: [{ ...session, chat_id: "other-chat" }],
      }),
      nativeBuddySnapshot("buddy.work", {
        project_root: "/scratch",
        coverage: "loaded_native_sessions",
        next_cursor: null,
        sessions: [],
      }),
    ]);
    renderNativeBuddy(<BuddyNativeApprovals />);
    expect(await screen.findByText("Untitled chat")).toBeTruthy();
  });

  it("does not borrow a title from another project root", async () => {
    installNativeBuddyBus([
      approvalsFrame({
        ...snapshot,
        sessions: [{ ...session, chat_id: "other-chat" }],
      }),
      workFrame("other-chat", "Foreign project title", "/other"),
    ]);
    renderNativeBuddy(<BuddyNativeApprovals />);
    expect(await screen.findByText("Untitled chat")).toBeTruthy();
    expect(screen.queryByText("Foreign project title")).toBeNull();
  });

  it("disambiguates repeated humanized tool labels without exposing call ids", async () => {
    installNativeBuddyBus([
      approvalsFrame({
        ...snapshot,
        sessions: [
          {
            ...session,
            tools: [
              session.tools[0],
              { ...session.tools[0], tool_call_id: "tool-2" },
            ],
          },
        ],
      }),
    ]);
    renderNativeBuddy(<BuddyNativeApprovals />);
    expect(
      await screen.findByRole("group", { name: "Shell, request 1 of 2" }),
    ).toBeTruthy();
    expect(
      screen.getByRole("group", { name: "Shell, request 2 of 2" }),
    ).toBeTruthy();
    expect(screen.queryByText("tool-1")).toBeNull();
    expect(screen.queryByText("tool-2")).toBeNull();
  });

  it("explains a failed response without referring to the native chat", async () => {
    installNativeBuddyBus([
      approvalsFrame(),
      workFrame("chat-a", "Fix the garden path"),
    ]);
    server.use(
      http.post("*/v1/buddy/approvals/chat-a/response", () =>
        HttpResponse.json({ error: "offline" }, { status: 503 }),
      ),
    );
    renderNativeBuddy(<BuddyNativeApprovals />);
    fireEvent.click(
      await screen.findByRole("radio", { name: "Accept this request" }),
    );
    fireEvent.click(
      screen.getByRole("button", { name: "Submit tool decision" }),
    );
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain('"Fix the garden path"');
    expect(alert.textContent?.toLowerCase()).not.toContain("the native chat");
    expect(screen.getByRole("button", { name: "Open chat" })).toBeTruthy();
  });

  it("has no default browser consent and forwards only explicitly selected categories", async () => {
    const commands: unknown[] = [];
    installNativeBuddyBus([
      approvalsFrame({
        ...snapshot,
        sessions: [{ ...session, tools: [], browser_request_id: "browser-1" }],
      }),
    ]);
    server.use(
      http.post("*/v1/buddy/approvals/chat-a/response", async ({ request }) => {
        commands.push(await request.json());
        return HttpResponse.json({ status: "queued" }, { status: 202 });
      }),
    );
    renderNativeBuddy(<BuddyNativeApprovals />);
    const checkbox = await screen.findByRole("checkbox", {
      name: "Include screenshot",
    });
    await waitFor(() => expect(checkbox).toBeEnabled());
    for (const input of screen.getAllByRole("checkbox"))
      expect(input).not.toBeChecked();
    const send = screen.getByRole("button", {
      name: "Send with selected context",
    });
    expect(send).toBeDisabled();
    fireEvent.click(checkbox);
    fireEvent.click(
      screen.getByRole("checkbox", {
        name: /I confirm this context selection/,
      }),
    );
    fireEvent.click(send);
    await screen.findByText(/Response queued, not resolved/);
    expect(commands[0]).toMatchObject({
      response: {
        kind: "browser",
        pending_message_id: "browser-1",
        include_actions: false,
        include_console: false,
        include_network: false,
        include_mutations: false,
        include_screenshot: true,
      },
    });
  });

  it("clears selections after root, engine or source changes and blocks submission on failed refresh", async () => {
    let current = snapshot;
    let revision = 1;
    const bus = installNativeBuddyBus([approvalsFrame()]);
    renderNativeBuddy(<BuddyNativeApprovals />);
    await screen.findByRole("radio", { name: "Accept this request" });
    for (const change of [
      { project_root: "/other" },
      { engine_identity: "engine-b" },
      { sessions: [{ ...session, source_version: "b".repeat(64) }] },
    ]) {
      const choice = screen.getByRole("radio", { name: "Accept this request" });
      expect(choice).toBeEnabled();
      fireEvent.click(choice);
      expect(choice).toBeChecked();
      current = { ...current, ...change };
      await bus.push(approvalsFrame(current, ++revision));
      expect(
        screen.getByRole("radio", { name: "Accept this request" }),
      ).not.toBeChecked();
    }
    bus.setSnapshot(
      nativeBuddySnapshot("buddy.approvals", { status: "busy" }, ++revision),
    );
    fireEvent.click(screen.getByRole("button", { name: "Refresh approvals" }));
    await screen.findByText("Couldn't load approvals.");
    expect(
      screen.queryByRole("button", { name: "Submit tool decision" }),
    ).toBeNull();
    expect(screen.queryByText(/No approvals or warnings/)).toBeNull();
    expect(bus.controls.at(-1)?.reset?.map(({ topic }) => topic)).toEqual([
      "buddy.approvals",
    ]);
    expect(bus.buddyRequests).toEqual([]);
  });

  it("renders nothing at all when there is nothing to approve", async () => {
    installNativeBuddyBus([approvalsFrame({ ...snapshot, sessions: [] })]);
    const view = renderNativeBuddy(<BuddyNativeApprovals />);
    await waitFor(() => {
      const projection = Object.values(
        view.store.getState().eventBus.byKey,
      ).find(({ frame } = {}) => frame?.topic === "buddy.approvals");
      expect(projection?.ready).toBe(true);
    });
    expect(screen.queryByTestId("buddy-home-approvals")).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Refresh approvals" }),
    ).toBeNull();
  });

  it("shows an error and resets the bus topic when retrying", async () => {
    const bus = installNativeBuddyBus([
      nativeBuddySnapshot("buddy.approvals", { status: "unavailable" }),
    ]);
    renderNativeBuddy(<BuddyNativeApprovals />);
    expect(await screen.findByText("Couldn't load approvals.")).toBeTruthy();
    expect(screen.queryByText(/No approvals or warnings/)).toBeNull();
    bus.setSnapshot(approvalsFrame({ ...snapshot, sessions: [] }, 2));
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() =>
      expect(screen.queryByTestId("buddy-home-approvals")).toBeNull(),
    );
    expect(bus.controls.at(-1)?.reset?.map(({ topic }) => topic)).toEqual([
      "buddy.approvals",
    ]);
    expect(bus.buddyRequests).toEqual([]);
  });

  it("marks a blocked request group as visibly disabled", async () => {
    installNativeBuddyBus([approvalsFrame()]);
    server.use(
      http.post("*/v1/buddy/approvals/chat-a/response", () =>
        HttpResponse.json({ status: "queued" }, { status: 202 }),
      ),
    );
    renderNativeBuddy(<BuddyNativeApprovals />);
    const choice = await screen.findByRole("radio", {
      name: "Accept this request",
    });
    await waitFor(() => expect(choice).toBeEnabled());
    const group = screen.getByRole("group", { name: "Shell" });
    expect(group).not.toHaveAttribute("data-disabled");
    fireEvent.click(choice);
    fireEvent.click(
      screen.getByRole("button", { name: "Submit tool decision" }),
    );
    await waitFor(() =>
      expect(screen.getByRole("group", { name: "Shell" })).toHaveAttribute(
        "data-disabled",
        "true",
      ),
    );
    expect(choice).toBeDisabled();
  });
});
