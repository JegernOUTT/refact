import { beforeEach, describe, expect, test, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { act as testingAct } from "@testing-library/react";
import type { act as reactAct } from "react-dom/test-utils";

import { MCPInteractionCenter } from "../components/MCPInteractionCenter";
import { updateConfig, type Config } from "../features/Config/configSlice";
import { topicKeyId } from "../services/refact/eventBus/protocol";
import {
  busProjectionReceived,
  eventBusSlice,
} from "../services/refact/eventBus/store";
import type { AppStore } from "../app/store";
import type { MCPInteraction } from "../services/refact/mcpInteractions";
import { server } from "../utils/mockServer";
import { render, screen, waitFor } from "../utils/test-utils";

const act = testingAct as typeof reactAct;

const PRELOADED_STATE = {
  config: {
    apiKey: "test",
    lspPort: 8001,
    themeProps: {},
    host: "vscode" as const,
  },
};

const NOW = Date.now();

function interaction(overrides: Partial<MCPInteraction>): MCPInteraction {
  return {
    id: "interaction-1",
    config_path: "/tmp/mcp.yaml",
    server_name: "Test MCP",
    kind: "elicitation",
    created_at_ms: NOW,
    timeout_at_ms: NOW + 60_000,
    ...overrides,
  } as MCPInteraction;
}

function publishInteractions(store: AppStore, interactions: MCPInteraction[]) {
  const scope = { kind: "project" as const, project_id: "project-fixture" };
  const topic = "mcp.interactions" as const;
  act(() => {
    store.dispatch(
      eventBusSlice.actions.helloReceived({
        kind: "worker",
        instance_id: "instance-fixture",
        project_id: scope.project_id,
      }),
    );
    store.dispatch(
      busProjectionReceived({
        id: topicKeyId({ topic, scope }),
        projection: {
          ready: true,
          frame: {
            v: 1,
            topic,
            scope,
            epoch: "mcp-fixture",
            seq: "1",
            subscription_revision: 1,
            type: "snapshot",
            payload: {
              interactions: interactions.map(
                ({ id, kind, created_at_ms, timeout_at_ms }) => ({
                  id,
                  kind,
                  created_at_ms,
                  timeout_at_ms,
                }),
              ),
            },
          },
        },
      }),
    );
  });
}

function mockInteractions(interactions: MCPInteraction[]) {
  const requests = vi.fn();
  server.use(
    http.post("*/v1/mcp/interactions/detail", async ({ request }) => {
      const body = (await request.json()) as { id: string };
      requests(body, request.headers.get("Authorization"));
      const target = interactions.find(({ id }) => id === body.id);
      return target
        ? HttpResponse.json(target)
        : new HttpResponse(null, { status: 404 });
    }),
  );
  return requests;
}

function renderCenter(
  interactions: MCPInteraction[],
  config?: Partial<Config>,
) {
  const result = render(<MCPInteractionCenter />, {
    preloadedState: { config: { ...PRELOADED_STATE.config, ...config } },
  });
  publishInteractions(result.store, interactions);
  return result;
}

function mockRespond(onBody: (body: unknown) => void = () => undefined) {
  server.use(
    http.post("*/v1/mcp/interactions/respond", async ({ request }) => {
      onBody(await request.json());
      return HttpResponse.json({ success: true });
    }),
  );
}

describe("MCPInteractionCenter", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockRespond();
  });

  test.each(
    (["ide", "vscode", "jetbrains"] as const).flatMap((host) => [
      { host, lspPort: 0 },
      {
        host,
        lspPort: 8001,
        backendReady: false,
        connectionStatus: "failed" as const,
      },
    ]),
  )(
    "shows only ready plugin interactions without implicit HTTP: %j",
    async (config) => {
      const pending = interaction({
        kind: "sampling_approval",
        preview: "Approval sentinel",
      });
      const requests = vi.fn();
      server.use(
        http.all("*/v1/mcp/interactions*", () => {
          requests();
          return new HttpResponse(null, { status: 500 });
        }),
      );
      vi.useFakeTimers();
      try {
        const { store } = renderCenter([pending], config);
        expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
        act(() => {
          store.dispatch(
            updateConfig({
              lspPort: 8001,
              backendReady: true,
              connectionStatus: "ready",
            }),
          );
        });
        publishInteractions(store, [pending]);
        expect(
          screen.getByRole("button", { name: "Review request" }),
        ).toBeInTheDocument();
        expect(screen.queryByText("Approval sentinel")).not.toBeInTheDocument();
        await act(async () => {
          window.dispatchEvent(new Event("focus"));
          document.dispatchEvent(new Event("visibilitychange"));
          await vi.advanceTimersByTimeAsync(6500);
        });
        expect(requests).not.toHaveBeenCalled();
        act(() => {
          store.dispatch(
            updateConfig({
              lspPort: 0,
              backendReady: false,
              connectionStatus: "failed",
            }),
          );
        });
        expect(
          screen.queryByRole("button", { name: "Review request" }),
        ).not.toBeInTheDocument();
        expect(requests).not.toHaveBeenCalled();
      } finally {
        vi.useRealTimers();
      }
    },
  );

  test.each<Partial<Config>>([
    { dev: true },
    { engineServed: true },
    { lspUrl: "http://127.0.0.1:8001" },
  ])("allows explicit review in configured web mode: %j", async (config) => {
    const pending = interaction({
      kind: "sampling_approval",
      preview: "Approval sentinel",
    });
    const requests = mockInteractions([pending]);
    const { user } = renderCenter([pending], { host: "web", ...config });
    expect(requests).not.toHaveBeenCalled();
    await user.click(screen.getByRole("button", { name: "Review request" }));
    expect(await screen.findByText("Approval sentinel")).toBeInTheDocument();
    expect(requests.mock.calls).toEqual([[{ id: pending.id }, "Bearer test"]]);
  });

  test("renders nothing when the projection contains no interactions", () => {
    renderCenter([]);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Review request" }),
    ).not.toBeInTheDocument();
  });

  test("elicitation with schema submits typed content", async () => {
    let postedBody: unknown;
    const pending = [
      interaction({
        message: "Choose deployment options",
        requested_schema: {
          type: "object",
          properties: {
            project: {
              type: "string",
              title: "Project name",
              description: "Name to deploy",
            },
            dryRun: {
              type: "boolean",
              title: "Dry run",
              default: false,
            },
            environment: {
              type: "string",
              title: "Environment",
              enum: ["staging", "prod"],
              default: "staging",
            },
            retries: {
              type: "integer",
              title: "Retries",
              default: 2,
            },
          },
          required: ["project"],
        },
      }),
    ];
    mockInteractions(pending);
    mockRespond((body) => {
      postedBody = body;
    });

    const { user } = renderCenter(pending);
    await user.click(screen.getByRole("button", { name: "Review request" }));

    expect(
      await screen.findByText("Choose deployment options"),
    ).toBeInTheDocument();
    expect(screen.getByLabelText(/Project name/)).toBeInTheDocument();
    expect(screen.getByText("Name to deploy")).toBeInTheDocument();
    expect(screen.getByLabelText("Dry run")).toBeInTheDocument();
    expect(screen.getByLabelText("Environment")).toBeInTheDocument();

    const submit = screen.getByRole("button", { name: "Submit" });
    expect(submit).toBeDisabled();

    await user.type(screen.getByLabelText(/Project name/), "Refact");
    await user.click(screen.getByLabelText("Dry run"));
    expect(submit).toBeEnabled();

    await user.click(submit);

    await waitFor(() => {
      expect(postedBody).toEqual({
        id: "interaction-1",
        action: "accept",
        content: {
          project: "Refact",
          dryRun: true,
          environment: "staging",
          retries: 2,
        },
      });
    });
  });

  test("decline button POSTs decline", async () => {
    let postedBody: unknown;
    const pending = [
      interaction({
        message: "Need input",
        requested_schema: {
          properties: {
            answer: { type: "string", title: "Answer" },
          },
        },
      }),
    ];
    mockInteractions(pending);
    mockRespond((body) => {
      postedBody = body;
    });

    const { user } = renderCenter(pending);
    await user.click(screen.getByRole("button", { name: "Review request" }));

    await user.click(await screen.findByRole("button", { name: "Decline" }));

    await waitFor(() => {
      expect(postedBody).toEqual({ id: "interaction-1", action: "decline" });
    });
  });

  test("sampling approval renders preview and allow posts accept", async () => {
    let postedBody: unknown;
    const pending = [
      interaction({
        kind: "sampling_approval",
        preview: "User: summarize this repository",
        message_count: 3,
        max_tokens: 2048,
      }),
    ];
    mockInteractions(pending);
    mockRespond((body) => {
      postedBody = body;
    });

    const { user } = renderCenter(pending);
    await user.click(screen.getByRole("button", { name: "Review request" }));

    expect(
      await screen.findByText("User: summarize this repository"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("User: summarize this repository"),
    ).toBeInTheDocument();
    expect(screen.getByText("Messages: 3")).toBeInTheDocument();
    expect(screen.getByText("Max tokens: 2048")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Deny" })).toBeInTheDocument();

    await user.click(
      screen.getByRole("button", { name: "Allow for this session" }),
    );

    await waitFor(() => {
      expect(postedBody).toEqual({ id: "interaction-1", action: "accept" });
    });
  });

  test("URL elicitation shows Open in browser", async () => {
    const openSpy = vi.spyOn(window, "open").mockImplementation(() => null);
    const pending = [
      interaction({
        message: "Authorize the server",
        url: "https://example.com/oauth",
      }),
    ];
    mockInteractions(pending);

    const { user } = renderCenter(pending);
    await user.click(screen.getByRole("button", { name: "Review request" }));

    expect(await screen.findByText("Authorize the server")).toBeInTheDocument();
    expect(screen.getByText("https://example.com/oauth")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Open in browser" }));

    expect(openSpy).toHaveBeenCalledWith(
      "https://example.com/oauth",
      "_blank",
      "noopener,noreferrer",
    );
    expect(
      screen.getByRole("button", { name: "I've completed it" }),
    ).toBeInTheDocument();

    openSpy.mockRestore();
  });

  test("bus arrival does not move focus; dismissing a review does not respond", async () => {
    const detail = interaction({ url: "https://example.com/oauth" });
    mockInteractions([detail]);
    const respond = vi.fn();
    mockRespond(respond);
    const { store, user } = render(
      <>
        <button>Existing focus</button>
        <MCPInteractionCenter />
      </>,
      { preloadedState: PRELOADED_STATE },
    );
    screen.getByRole("button", { name: "Existing focus" }).focus();
    publishInteractions(store, [detail]);
    expect(
      screen.getByRole("button", { name: "Existing focus" }),
    ).toHaveFocus();
    expect(screen.queryByRole("dialog")).toBeNull();
    await user.click(screen.getByRole("button", { name: "Review request" }));
    await screen.findByRole("button", { name: "Open in browser" });
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(respond).not.toHaveBeenCalled();
  });

  test("an expired retained URL request cannot open the browser", async () => {
    const detail = interaction({
      url: "https://example.com/oauth",
      timeout_at_ms: Date.now() + 60_000,
    });
    mockInteractions([detail]);
    const open = vi.spyOn(window, "open").mockImplementation(() => null);
    try {
      const { user } = renderCenter([detail]);
      await user.click(screen.getByRole("button", { name: "Review request" }));
      const openButton = await screen.findByRole("button", {
        name: "Open in browser",
      });
      const now = vi.spyOn(Date, "now").mockReturnValue(detail.timeout_at_ms);
      try {
        await user.click(openButton);
        expect(open).not.toHaveBeenCalled();
        expect(
          screen.getByText("This MCP request expired."),
        ).toBeInTheDocument();
        expect(screen.queryByText(detail.url ?? "unused")).toBeNull();
      } finally {
        now.mockRestore();
      }
    } finally {
      open.mockRestore();
    }
  });
});
