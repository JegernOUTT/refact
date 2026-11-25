import { http, HttpResponse } from "msw";
import { describe, expect, it, vi } from "vitest";
import { setUpStore } from "../../app/store";
import { restoreChat } from "../../features/Chat/Thread/actions";
import { server } from "../../utils/mockServer";
import { createDefaultChatState, render, screen } from "../../utils/test-utils";
import { ChatContent } from "./ChatContent";

describe("historical chat messages with workspace checkpoint metadata", () => {
  it("restores and renders the transcript without workspace undo and keeps normal retry and branching", async () => {
    const branchCommand = vi.fn();
    server.use(
      http.post("*/v1/chats/:id/commands", async ({ request }) => {
        const command: unknown = await request.json();
        branchCommand(command);
        return HttpResponse.json({ status: "queued" });
      }),
    );
    const chat = createDefaultChatState();
    const chatId = chat.current_thread_id;
    const store = setUpStore({
      chat,
      config: { host: "vscode", lspPort: 8001, themeProps: {} },
    });
    const legacyCheckpoints = [
      { workspace_folder: "/workspace", commit_hash: "abc123" },
    ];
    store.dispatch(
      restoreChat({
        ...chat.threads[chatId].thread,
        title: "Saved chat",
        createdAt: "2025-01-01T00:00:00Z",
        updatedAt: "2025-01-01T00:01:00Z",
        messages: [
          {
            role: "user",
            content: "",
            message_id: "legacy-metadata-only",
            checkpoints: legacyCheckpoints,
          },
          {
            role: "user",
            content: "Saved request",
            message_id: "legacy-request",
            checkpoints: legacyCheckpoints,
          },
        ],
      }),
    );
    const onRetry = vi.fn();
    const { user } = render(
      <ChatContent onRetry={onRetry} onStopStreaming={() => undefined} />,
      { store },
    );

    await user.click(await screen.findByText("Saved request"));
    const input = screen.getByRole("textbox");
    await user.clear(input);
    await user.type(input, "Edited request");
    await user.click(screen.getByRole("button", { name: "Submit" }));
    expect(onRetry).toHaveBeenCalledWith(1, "Edited request");

    expect(
      screen.queryByRole("button", { name: "Revert agent changes" }),
    ).not.toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Branch from here" }));
    await vi.waitFor(() =>
      expect(branchCommand).toHaveBeenCalledWith(
        expect.objectContaining({
          type: "branch_from_chat",
          source_chat_id: chatId,
          up_to_message_id: "legacy-request",
        }),
      ),
    );
  });
});
