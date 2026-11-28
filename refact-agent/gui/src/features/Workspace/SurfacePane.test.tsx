import { http, HttpResponse } from "msw";
import { beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import { render, screen, waitFor } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { coreBusFixture } from "../../__tests__/coreBusFixture";
import * as busTransport from "../../services/refact/eventBus/transport";
import * as ChatModule from "../Chat/Chat";
import * as DesignModule from "../Design";
import {
  installWorktreeBus,
  renderOnWorktreeBus,
} from "../Worktrees/worktreeBusTestFixture";
import { SurfacePane } from "./SurfacePane";
import { activityTestConfig } from "./activitySse.fixture";
import {
  makeSurfaceKey,
  makeWorktreeDiffSurfaceKey,
  parseSurfaceKey,
} from "./surfaceKey";

vi.spyOn(ChatModule, "Chat").mockImplementation(({ chatId }) => (
  <section data-testid="chat-surface" data-chat-id={chatId ?? ""}>
    Chat surface {chatId ?? ""}
  </section>
));

vi.spyOn(DesignModule, "DesignSurface").mockImplementation(({ surfaceId }) => (
  <section data-testid="design-surface" data-surface-id={surfaceId}>
    Design surface {surfaceId}
  </section>
));

describe("SurfacePane", () => {
  beforeEach(() => {
    server.use(
      http.get("*/v1/files/tree", () =>
        HttpResponse.json({ path: "", entries: [], truncated: false }),
      ),
    );
    server.use(
      http.get("*/v1/files/read", ({ request }) => {
        const path = new URL(request.url).searchParams.get("path") ?? "";
        return HttpResponse.json({
          path,
          content: "const value = 1;",
          language: "typescript",
          size: 16,
          truncated: false,
          line_start: null,
          line_end: null,
          mtime_ms: 1,
        });
      }),
    );
  });

  it("renders an empty placeholder when no surface is selected", () => {
    render(<SurfacePane surfaceKey={null} />);

    expect(screen.getByText("No surface selected")).toBeInTheDocument();
    expect(
      screen.getByText("Open or drag a workspace tab into this pane."),
    ).toBeInTheDocument();
  });

  it.each(["vscode", "jetbrains", "ide"] as const)(
    "renders dedicated worktree reviews on %s without Git panel capability",
    async (host) => {
      const transport = vi.spyOn(busTransport, "ideBusTransport");
      transport.mockImplementation(() =>
        busTransport.fetchBusTransport("http://127.0.0.1:8001/v1/event-bus"),
      );
      onTestFinished(() => transport.mockRestore());
      installWorktreeBus(({ topic }) =>
        topic === "workspace.worktrees"
          ? {
              id: "review-wt",
              status: {},
              files: [],
              stats: {
                files_changed: 0,
                committed_files: 0,
                staged_files: 0,
                unstaged_files: 0,
                untracked_files: 0,
              },
              patch: "",
              patch_truncated: false,
            }
          : undefined,
      );
      renderOnWorktreeBus(
        <SurfacePane
          surfaceKey={makeWorktreeDiffSurfaceKey({
            worktreeId: "review-wt",
            sourceWorkspaceRoot: "/repo",
            root: "/repo/wt",
          })}
        />,
        {
          preloadedState: {
            config: {
              host,
              lspPort: 8001,
              apiKey: null,
              features: {},
              themeProps: { appearance: "dark" },
            },
          },
        },
      );
      expect(
        await screen.findByRole("region", { name: "Worktree diff" }),
      ).toBeInTheDocument();
      expect(
        await screen.findByText("No changed files reported."),
      ).toBeInTheDocument();
      expect(screen.queryByTestId("git-main-panel")).not.toBeInTheDocument();
    },
  );

  it("renders a chat surface for chat surface keys", () => {
    const surfaceKey = makeSurfaceKey("chat", "chat-a");

    expect(parseSurfaceKey(surfaceKey)).toEqual({ kind: "chat", id: "chat-a" });

    render(<SurfacePane surfaceKey={surfaceKey} />);

    expect(screen.getByTestId("chat-surface")).toHaveAttribute(
      "data-chat-id",
      "chat-a",
    );
    expect(
      document.querySelector(`[data-surface-key="${surfaceKey}"]`),
    ).toBeInTheDocument();
    expect(screen.queryByText("No surface selected")).not.toBeInTheDocument();
  });

  it("renders a file viewer surface", async () => {
    const surfaceKey = makeSurfaceKey("file", "/workspace/main.ts");

    render(<SurfacePane surfaceKey={surfaceKey} />);

    const viewer = await screen.findByLabelText("File viewer");
    await waitFor(() =>
      expect(viewer.textContent).toContain("const value = 1;"),
    );
    expect(
      document.querySelector(`[data-surface-key="${surfaceKey}"]`),
    ).toBeInTheDocument();
  });

  it("renders a Design surface for design surface keys", () => {
    const surfaceKey = makeSurfaceKey("design", "chat-a");

    render(<SurfacePane surfaceKey={surfaceKey} />);

    expect(screen.getByTestId("design-surface")).toHaveAttribute(
      "data-surface-id",
      "chat-a",
    );
    expect(
      document.querySelector(`[data-surface-key="${surfaceKey}"]`),
    ).toBeInTheDocument();
  });

  it("renders the main Git surface directly", async () => {
    const bus = coreBusFixture([
      { topic: "workspace.git", payload: { roots: [] } },
    ]);
    server.use(...bus.handlers);
    renderOnWorktreeBus(
      <SurfacePane surfaceKey={makeSurfaceKey("git", "main")} />,
      { preloadedState: { config: activityTestConfig } },
    );

    expect(await screen.findByTestId("git-main-panel")).toBeInTheDocument();
    expect(
      await screen.findByText(
        "Open a folder inside a Git repository to see its log.",
      ),
    ).toBeInTheDocument();
  });

  it.each([
    "dashboard",
    "files:main",
    "terminal:main",
    "chat:",
    "git:other",
    "gitdiff:invalid",
  ])(
    "renders nothing for unsupported or malformed surface %s",
    (surfaceKey) => {
      const { container } = render(<SurfacePane surfaceKey={surfaceKey} />);

      expect(container.firstElementChild).toBeEmptyDOMElement();
      expect(screen.queryByTestId("chat-surface")).not.toBeInTheDocument();
      expect(screen.queryByText("No surface selected")).not.toBeInTheDocument();
    },
  );
});
