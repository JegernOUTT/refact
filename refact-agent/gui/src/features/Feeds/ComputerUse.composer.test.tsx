import { http, HttpResponse } from "msw";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AppStore } from "../../app/store";
import { ChatForm } from "../../components/ChatForm/ChatForm";
import { composerRenderer } from "../../components/ChatForm/composerBusFixture";
import {
  emptyWorktrees,
  goodUser,
  noCommandPreview,
  noCompletions,
  noTools,
  server,
  trajectorySave,
} from "../../utils/mockServer";
import { createDefaultChatState, screen, within } from "../../utils/test-utils";
import { provideSessionPermissions } from "../Auth/AuthGate/authPermissions";
import { resetAutomationStore } from "./automationStore";

const config = {
  host: "web" as const,
  themeProps: {},
  lspPort: 8187,
  lspUrl: "http://127.0.0.1:8187",
};
const render = composerRenderer({ modes: [] });
let mounted: AppStore | null = null;

beforeEach(() => {
  server.use(
    goodUser,
    noCommandPreview,
    noCompletions,
    noTools,
    emptyWorktrees,
    trajectorySave,
  );
});

afterEach(() => {
  if (mounted) resetAutomationStore(mounted);
  mounted = null;
});

describe("Computer use in the composer", () => {
  it("offers Start desktop next to the composer actions and docks its status", async () => {
    let enabled = false;
    const progress = {
      run_id: "r",
      label: "Sync rows",
      done: 1,
      total: 4,
      controls: {},
    };
    server.use(
      http.get("*/v1/chats/:id/automation", () =>
        HttpResponse.json({
          desktop: { enabled, available: true },
          feeds: [],
          progress,
        }),
      ),
      http.post("*/v1/chats/:id/automation", async ({ request }) => {
        const body = (await request.json()) as { op: string };
        enabled = body.op === "desktop_start";
        return HttpResponse.json({
          desktop: { enabled, available: true },
          feeds: [],
          progress,
        });
      }),
    );
    const chat = createDefaultChatState();
    const rt = chat.threads[chat.current_thread_id];
    rt.thread.model = "openai/gpt-4o";
    rt.session_state = "idle";
    const view = render(
      provideSessionPermissions(
        { mode: "off", caller: { kind: "owner", account: null } },
        <ChatForm onSubmit={vi.fn()} />,
      ),
      { preloadedState: { chat, config } },
    );
    mounted = view.store;
    await view.user.click(
      await screen.findByRole("button", { name: "Start desktop" }),
    );
    expect(
      await screen.findByRole("button", { name: "Stop desktop" }),
    ).toBeVisible();
    const dock = screen.getByTestId("automation-dock");
    expect(within(dock).getByTestId("desktop-status")).toHaveTextContent(
      "Computer use on",
    );
    expect(
      within(dock).getByRole("progressbar", { name: "Sync rows" }),
    ).toHaveAttribute("aria-valuenow", "1");
  });
});
