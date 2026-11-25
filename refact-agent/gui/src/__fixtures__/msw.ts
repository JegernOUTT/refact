import { http, HttpResponse, type HttpHandler } from "msw";
import { EMPTY_CAPS_RESPONSE, STUB_CAPS_RESPONSE } from "./caps";
import { SYSTEM_PROMPTS } from "./prompts";
import { STUB_LINKS_FOR_CHAT_RESPONSE } from "./chat_links_response";
import { TOOLS, CHAT_LINKS_URL } from "../services/refact/consts";
import { STUB_TOOL_RESPONSE } from "./tools_response";
import type { LinksForChatResponse } from "../services/refact/links";
import { ToolConfirmationResponse } from "../services/refact";
import type { ChatModesMetadata } from "../services/refact/chatModes";

const CHAT_MODES_RESPONSE: ChatModesMetadata = {
  modes: [
    {
      id: "agent",
      title: "Agent",
      description: "Autonomous coding with project tools",
      tools_count: 12,
      thread_defaults: {
        include_project_info: true,
        auto_approve_editing_tools: false,
        auto_approve_dangerous_commands: false,
      },
      ui: { order: 1, tags: ["editing", "tools"] },
    },
    {
      id: "ask",
      title: "Ask",
      description: "Discuss the codebase without making edits",
      tools_count: 2,
      thread_defaults: {
        include_project_info: true,
        auto_approve_editing_tools: false,
        auto_approve_dangerous_commands: false,
      },
      ui: { order: 2, tags: ["chat"] },
    },
  ],
};

export const goodPing: HttpHandler = http.get("*/v1/ping", () => {
  return HttpResponse.text("pong");
});

export const emptyWorktrees: HttpHandler = http.get("*/v1/worktrees", () => {
  return HttpResponse.json({
    project_hash: "test",
    source_workspace_root: "/tmp/refact-test",
    worktrees: [],
  });
});

export function makeClientStateFixture(
  caps: unknown = STUB_CAPS_RESPONSE,
  modes: ChatModesMetadata = CHAT_MODES_RESPONSE,
) {
  let sink: ReadableStreamDefaultController<Uint8Array> | undefined;
  const send = (event: string, payload: unknown) => {
    sink?.enqueue(
      new TextEncoder().encode(
        `event: ${event}\ndata: ${JSON.stringify(payload)}\n\n`,
      ),
    );
  };
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      sink = controller;
      send("snapshot", {
        schema_version: 1,
        sections: { indexing: null, modes, caps },
      });
    },
    cancel() {
      sink = undefined;
    },
  });
  return {
    response: new HttpResponse(body, {
      headers: { "Content-Type": "text/event-stream" },
    }),
    pushCaps: (value: unknown) =>
      send("change", { schema_version: 1, section: "caps", value }),
    disconnect: () => {
      sink?.close();
      sink = undefined;
    },
  };
}

export function capsSnapshot(value: unknown = STUB_CAPS_RESPONSE): HttpHandler {
  return http.get(
    "*/v1/client-state/subscribe",
    () => makeClientStateFixture(value).response,
  );
}

export const goodCaps = capsSnapshot();

export function chatModesSnapshotResponse(modes: ChatModesMetadata) {
  return makeClientStateFixture(STUB_CAPS_RESPONSE, modes).response;
}

export function chatModesSnapshot(metadata: ChatModesMetadata): HttpHandler {
  return http.get("*/v1/client-state/subscribe", () =>
    chatModesSnapshotResponse(metadata),
  );
}

export const goodChatModes = chatModesSnapshot(CHAT_MODES_RESPONSE);

export const goodCapsWithKnowledgeFeature = capsSnapshot({
  ...STUB_CAPS_RESPONSE,
  metadata: { features: ["knowledge"] },
});

export const emptyCaps = capsSnapshot(EMPTY_CAPS_RESPONSE);

export const noTools: HttpHandler = http.get("*/v1/tools", () => {
  return HttpResponse.json([]);
});

export const goodPrompts: HttpHandler = http.get("*/v1/customization", () => {
  return HttpResponse.json({ system_prompts: SYSTEM_PROMPTS });
});

export const noCompletions: HttpHandler = http.post(
  "*/v1/at-command-completion",
  () => {
    return HttpResponse.json({
      completions: [],
      replace: [0, 0],
      is_cmd_executable: false,
    });
  },
);

export const noCommandPreview: HttpHandler = http.post(
  "*/v1/at-command-preview",
  () => {
    return HttpResponse.json({
      messages: [],
    });
  },
);

export const goodUser: HttpHandler = http.get("*/v1/providers", () =>
  HttpResponse.json({
    providers: [
      {
        name: "openai",
        base_provider: "openai",
        display_name: "OpenAI",
        enabled: true,
        readonly: false,
        has_credentials: true,
        status: "active",
        model_count: 5,
      },
    ],
  }),
);

export const chatLinks: HttpHandler = http.post(`*${CHAT_LINKS_URL}`, () => {
  return HttpResponse.json(STUB_LINKS_FOR_CHAT_RESPONSE);
});

export const noChatLinks: HttpHandler = http.post(`*${CHAT_LINKS_URL}`, () => {
  const res: LinksForChatResponse = {
    uncommited_changes_warning: "",
    new_chat_suggestion: false,
    links: [],
  };
  return HttpResponse.json(res);
});

export const goodTools: HttpHandler = http.get(`*${TOOLS}`, () => {
  return HttpResponse.json(STUB_TOOL_RESPONSE);
});

export const ToolConfirmation = http.post(
  "*/v1/tools-check-if-confirmation-needed",
  () => {
    const response: ToolConfirmationResponse = {
      pause: false,
      pause_reasons: [],
    };

    return HttpResponse.json(response);
  },
);

export const emptyTrajectories: HttpHandler = http.get(
  "*/v1/trajectories",
  () => {
    return HttpResponse.json([]);
  },
);

export const trajectoryGet: HttpHandler = http.get(
  "*/v1/trajectories/:id",
  () => {
    return HttpResponse.json({ status: "not_found" }, { status: 404 });
  },
);

export const trajectorySave: HttpHandler = http.put(
  "*/v1/trajectories/:id",
  () => {
    return HttpResponse.json({ status: "ok" });
  },
);

export const trajectoryDelete: HttpHandler = http.delete(
  "*/v1/trajectories/:id",
  () => {
    return HttpResponse.json({ status: "ok" });
  },
);

// Chat Session (Stateless Trajectory UI) handlers
export const chatSessionSubscribe: HttpHandler = http.get(
  /\/v1\/chats\/subscribe(?:-many)?$/,
  () => {
    // Return an SSE stream that immediately closes (no events)
    const encoder = new TextEncoder();
    const stream = new ReadableStream({
      start(controller) {
        // Send a comment to keep connection alive, then close
        controller.enqueue(encoder.encode(": keep-alive\n\n"));
        // Don't close - let the client handle disconnection
      },
    });
    return new HttpResponse(stream, {
      headers: {
        "Content-Type": "text/event-stream",
        "Cache-Control": "no-cache",
        Connection: "keep-alive",
      },
    });
  },
);

export const chatSessionCommand: HttpHandler = http.post(
  "*/v1/chats/:id/commands",
  () => {
    return HttpResponse.json({ status: "queued" });
  },
);

export const chatSessionAbort: HttpHandler = http.post(
  "*/v1/chats/:id/abort",
  () => {
    return HttpResponse.json({ status: "ok" });
  },
);

// Sidebar subscription endpoint (SSE)
export const sidebarSubscribe: HttpHandler = http.get(
  "*/v1/sidebar/subscribe",
  () => {
    const encoder = new TextEncoder();
    const stream = new ReadableStream({
      start(controller) {
        const events = [
          {
            protocol_version: 2,
            seq: 0,
            subscription_id: "test-sidebar",
            event: {
              type: "section_snapshot",
              section: "workspace",
              status: "ready",
              snapshot: { workspace_roots: ["/tmp/refact-test"] },
            },
          },
          {
            protocol_version: 2,
            seq: 1,
            subscription_id: "test-sidebar",
            event: {
              type: "section_snapshot",
              section: "chats",
              status: "ready",
              snapshot: { trajectories: [] },
            },
          },
          {
            protocol_version: 2,
            seq: 2,
            subscription_id: "test-sidebar",
            event: {
              type: "section_snapshot",
              section: "tasks",
              status: "ready",
              snapshot: { tasks: [] },
            },
          },
          {
            protocol_version: 2,
            seq: 3,
            subscription_id: "test-sidebar",
            event: {
              type: "section_snapshot",
              section: "buddy",
              status: "ready",
              snapshot: { buddy: null },
            },
          },
        ];
        for (const event of events) {
          controller.enqueue(
            encoder.encode(`data: ${JSON.stringify(event)}\n\n`),
          );
        }
      },
    });
    return new HttpResponse(stream, {
      headers: {
        "Content-Type": "text/event-stream",
        "Cache-Control": "no-cache",
        Connection: "keep-alive",
      },
    });
  },
);

// Tasks list endpoint
export const emptyTasks: HttpHandler = http.get("*/v1/tasks", () => {
  return HttpResponse.json([]);
});
