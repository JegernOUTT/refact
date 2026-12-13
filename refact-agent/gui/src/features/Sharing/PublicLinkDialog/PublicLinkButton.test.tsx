import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MessageFooter } from "../../../components/ChatContent/MessageFooter";
import { UserInput } from "../../../components/ChatContent/UserInput";
import type { CatalogApp } from "../../../services/refact/apps";
import type { WhoamiSession } from "../../../services/refact/authApi";
import {
  cleanup,
  createDefaultChatState,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../../../utils/test-utils";
import { AppsCatalog } from "../../Apps/AppsCatalog";
import { provideSessionPermissions } from "../../Auth/AuthGate/authPermissions";
import { ChatThreadProvider } from "../../Chat/Thread/ChatThreadContext";
import {
  provideUsersNavigation,
  type UsersNavigationContext,
} from "../../Users/AccountNavigation";
import { PublicLinkButton } from "./PublicLinkButton";

const mount = "/p/atlas/";
const original = window.location.href;
const root = window.location.origin + mount;
const fetchMock = vi.fn<typeof fetch>();
const id = "01abcd23-0123-4567-89ab-0123456789ab";
const code = "1a".repeat(32);
const context: UsersNavigationContext = {
  projectId: "atlas",
  mount,
  setupIdentity: "atlas",
  onDisabled: vi.fn(),
  availability: { status: "unavailable" },
};
const account = { id: "ada", username: "Ada", role: "admin" } as const;
const owner: WhoamiSession = { mode: "on", caller: { kind: "owner", account } };
const admin: WhoamiSession = {
  mode: "on",
  caller: { kind: "account", account },
};
const member: WhoamiSession = {
  mode: "on",
  caller: { kind: "account", account: { ...account, role: "user" } },
};
const off: WhoamiSession = {
  mode: "off",
  caller: { kind: "owner", account: null },
};
const chat = <PublicLinkButton target={{ kind: "chat", id: "chat-id" }} />;

function scope(
  child: React.ReactNode,
  session: WhoamiSession = owner,
  project: UsersNavigationContext | null = context,
) {
  return provideSessionPermissions(
    session,
    provideUsersNavigation(project, child),
  );
}

function button(name: string) {
  return screen.getByRole("button", { name });
}

function response(data: unknown, status = 200) {
  return new Response(JSON.stringify(data), { status });
}

function createResult() {
  fetchMock
    .mockResolvedValueOnce(response({ links: [] }))
    .mockResolvedValueOnce(response({ id, code }, 201));
}

beforeEach(() => {
  window.history.replaceState(null, "", `${mount}?chat=private#/chat/other`);
  vi.stubGlobal("fetch", fetchMock.mockReset());
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  window.history.replaceState(null, "", original);
});

describe("public link management", () => {
  it("requires a verified owner or admin in On mode and matching project, without a background list request", () => {
    const { rerender } = render(chat);
    expect(screen.queryByRole("button")).toBeNull();
    for (const contents of [
      scope(chat, off),
      scope(chat, member),
      scope(chat, owner, null),
      scope(chat, admin, { ...context, projectId: "other" }),
    ]) {
      rerender(contents);
      expect(screen.queryByRole("button")).toBeNull();
    }
    rerender(scope(chat, admin));
    expect(button("Public link to this chat")).toBeInTheDocument();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it.each([
    { mode: "task_planner" },
    { mode: "task_agent" },
    { task_meta: { task_id: "board", role: "planner" } },
    { mode: "buddy" },
    { parent_id: "root", link_type: "subagent" },
    { parent_id: "root" },
    { link_type: "internal:trace" },
  ])("does not offer unsupported chat or message links for %j", (metadata) => {
    const chat = createDefaultChatState();
    const id = chat.current_thread_id;
    Object.assign(chat.threads[id].thread, metadata);
    render(
      scope(
        <>
          <PublicLinkButton target={{ kind: "chat", id }} />
          <PublicLinkButton
            target={{ kind: "message", chatId: id, id: "m1" }}
          />
        </>,
      ),
      { preloadedState: { chat } },
    );
    expect(screen.queryAllByRole("button")).toHaveLength(0);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("offers a message link only when a user attachment has shareable text", async () => {
    const message = (text: string) =>
      scope(
        <ChatThreadProvider chatId="rendered">
          <UserInput messageId="m1" onEdit={vi.fn()}>
            {[
              { type: "text", text },
              {
                type: "image_url",
                image_url: { url: "data:image/png;base64,AA==" },
              },
            ]}
          </UserInput>
        </ChatThreadProvider>,
      );
    const { user, rerender } = render(message("Caption"));
    await user.click(button("Message actions"));
    expect(button("Public link to this message")).toBeInTheDocument();
    rerender(message(" "));
    expect(button("Edit message")).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Public link to this message" }),
    ).toBeNull();
  });

  it("creates only a default snapshot of the selected message in the rendered thread and forgets the URL on closing", async () => {
    createResult();
    const footer = <MessageFooter messageId="m1" onCopy={vi.fn()} />;
    const { user, rerender } = render(scope(footer));
    await user.click(button("Message actions"));
    expect(
      screen.queryByRole("button", { name: "Public link to this message" }),
    ).toBeNull();
    rerender(
      scope(
        <ChatThreadProvider chatId="rendered">{footer}</ChatThreadProvider>,
      ),
    );
    await user.click(button("Message actions"));
    const trigger = button("Public link to this message");
    await user.click(trigger);
    expect(
      screen.getByText(/even if the original is deleted/),
    ).toBeInTheDocument();
    await user.click(button("Create link"));
    expect(
      await screen.findByRole("textbox", { name: "Public link" }),
    ).toHaveValue(`${root}#/share/${code}`);
    const [url, init] = fetchMock.mock.calls[1];
    expect(url).toBe(`${root}v1/shares`);
    expect(init).toMatchObject({
      method: "POST",
      credentials: "same-origin",
      mode: "same-origin",
      cache: "no-store",
      redirect: "error",
      referrerPolicy: "origin",
      headers: { "Content-Type": "application/json" },
    });
    expect(JSON.parse(String(init?.body))).toEqual({
      kind: "message",
      id: "m1",
      chatId: "rendered",
      mode: "snapshot",
    });
    await user.click(button("Done"));
    expect(init?.signal?.aborted).toBe(true);
    expect(document.body.innerHTML).not.toContain(code);
    expect(trigger).toHaveFocus();
  });

  it("suppresses the message tooltip only while Done restores focus", async () => {
    fetchMock.mockResolvedValueOnce(response({ links: [] }));
    const { user } = render(
      scope(
        <PublicLinkButton
          target={{ kind: "message", id: "m1", chatId: "rendered" }}
        />,
      ),
    );
    const label = "Public link to this message";
    const trigger = button(label);
    await user.click(trigger);
    await user.click(button("Done"));
    await waitFor(() => expect(trigger).toHaveFocus());
    expect(screen.queryByRole("tooltip")).toBeNull();

    fireEvent.pointerOut(trigger, {
      pointerType: "mouse",
      relatedTarget: document.body,
    });
    fireEvent.pointerMove(trigger, { pointerType: "mouse" });
    expect(await screen.findByRole("tooltip")).toHaveTextContent(label);
    await user.tab();
    expect(screen.queryByRole("tooltip")).toBeNull();
    await user.tab({ shift: true });
    expect(trigger).toHaveFocus();
    expect(await screen.findByRole("tooltip")).toHaveTextContent(label);
  });

  it("does not show an adjacent message or another chat's links and revokes a matching previously created link", async () => {
    const summary = {
      kind: "message",
      id,
      chatId: "rendered",
      targetId: "m1",
      mode: "snapshot",
    };
    fetchMock
      .mockResolvedValueOnce(
        response({
          links: [
            summary,
            { ...summary, id: `2${id.slice(1)}`, chatId: "other" },
            { ...summary, id: `3${id.slice(1)}`, targetId: "m2" },
          ],
        }),
      )
      .mockResolvedValueOnce(new Response(null, { status: 204 }));
    const { user } = render(
      scope(
        <PublicLinkButton
          target={{ kind: "message", id: "m1", chatId: "rendered" }}
        />,
        admin,
      ),
    );
    await user.click(button("Public link to this message"));
    expect(
      await screen.findAllByRole("button", { name: /Revoke/ }),
    ).toHaveLength(1);
    await user.click(button("Revoke Message · Snapshot · 01abcd23"));
    expect(await screen.findByText("Public link revoked.")).toBeInTheDocument();
    expect(fetchMock.mock.calls[1][0]).toBe(`${root}v1/shares/${id}`);
    expect(fetchMock.mock.calls[1][1]).toMatchObject({
      method: "DELETE",
      credentials: "same-origin",
    });
  });

  it("sends live chat mode only after confirmation and discards the link on identity change", async () => {
    createResult();
    const { user, rerender } = render(scope(chat, admin));
    await user.click(button("Public link to this chat"));
    await user.click(screen.getByRole("radio", { name: "Live" }));
    expect(button("Create link")).toBeDisabled();
    await user.click(screen.getByRole("checkbox"));
    await user.click(button("Create link"));
    expect(await screen.findByRole("textbox")).toHaveValue(
      `${root}#/share/${code}`,
    );
    expect(JSON.parse(String(fetchMock.mock.calls[1][1]?.body))).toEqual({
      kind: "chat",
      id: "chat-id",
      mode: "live",
    });
    rerender(
      scope(chat, {
        mode: "on",
        caller: { kind: "account", account: { ...account, id: "other" } },
      }),
    );
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.body.innerHTML).not.toContain(code);
  });

  it("offers a mode-free link only for the published App, without draft, permissions or actions", async () => {
    createResult();
    const published: CatalogApp = {
      slug: "report",
      revision: "draft",
      active_revision: "published",
      manifest: {
        schema_version: 1,
        app_id: "app-id",
        name: "Report",
        description: "",
        icon: "lucide:timer",
        entrypoint: "ui/index.html",
        sources: [],
        actions: [],
        permissions: [],
      },
    };
    const draft = {
      ...published,
      active_revision: null,
      manifest: { ...published.manifest, name: "Draft", app_id: "other" },
    };
    const { user } = render(
      scope(
        <AppsCatalog
          apps={[published, draft]}
          onNavigate={vi.fn()}
          onRetry={vi.fn()}
          onOpen={vi.fn()}
          loading={false}
          unavailable={false}
          error={false}
        />,
      ),
    );
    const trigger = button("Public link to this app");
    expect(
      within(screen.getByRole("listitem", { name: "Report" })).getByRole(
        "button",
        { name: "Public link to this app" },
      ),
    ).toBe(trigger);
    await user.click(trigger);
    expect(screen.queryByRole("radiogroup")).toBeNull();
    await user.click(button("Create link"));
    expect(await screen.findByRole("textbox")).toHaveValue(
      `${root}#/share/${code}`,
    );
    expect(JSON.parse(String(fetchMock.mock.calls[1][1]?.body))).toEqual({
      kind: "app",
      id: "app-id",
    });
  });

  it("never displays a malformed issuance or a server-supplied URL", async () => {
    fetchMock
      .mockResolvedValueOnce(response({ links: [] }))
      .mockResolvedValueOnce(
        response(
          { id, code: "../bad", url: "https://example.org/unknown" },
          201,
        ),
      );
    const { user } = render(scope(chat));
    await user.click(button("Public link to this chat"));
    await user.click(button("Create link"));
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Couldn't create the link.",
    );
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(document.body.innerHTML).not.toContain("example.org");
  });
});
