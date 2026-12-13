import { pythonCall } from "../../src/__tests__/pythonFixtures";
import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { setUpStore } from "../../src/app/store";
import { Theme } from "../../src/components/Theme";
import { ChatContent } from "../../src/components/ChatContent/ChatContent";
import { AbortControllerProvider } from "../../src/contexts/AbortControllers";
import { ChatThreadProvider } from "../../src/features/Chat/Thread";
import {
  applyChatEvent,
  createChatWithId,
} from "../../src/features/Chat/Thread/actions";
import type {
  ChatMessages,
  PythonRunExtra,
} from "../../src/services/refact/types";
import styles from "./trajectory.module.css";

const chatId = "geometry";
const store = setUpStore();
store.dispatch(createChatWithId({ id: chatId }));
const at = Date.now() - 300_000;
const extra = { created_at_ms: at };
const from = {
  chat_id: "child",
  alias: "swift-51-with-an-extra-long-recipient-name",
};
const to = { chat_id: chatId, alias: "sage-09" };
const kind = "subagent_finished";
const messages: ChatMessages = [];
function script(id: string, description: string, at: number, paths: string[]) {
  const finished = at + (paths.length > 1 ? 132500 : 1710);
  const python: PythonRunExtra = {
    schema: 1,
    run_id: id,
    status: "completed",
    background: false,
    started_at_ms: at,
    finished_at_ms: finished,
    workspace_dir: "",
    run_dir: "",
    calls: paths.map((path, i) => ({
      ...pythonCall,
      seq: i + 1,
      call_id: `${id}_${i}`,
      tool: "cat",
      args_preview: JSON.stringify({ path }),
      status: "ok",
      approval: i === 1 ? "allowed_for_chat" : "not_needed",
      summary: `Read ${path} · lines 74–91`,
      started_at_ms: at + i * 30,
      duration_ms: i === 1 ? 132000 : 132,
    })),
    calls_total: paths.length,
    calls_truncated: false,
    stdout_preview: "",
    stdout_bytes: 0,
    result_preview: "",
    result_bytes: 0,
    error: null,
    files_read: [],
    files_written: [],
    artifacts: [],
    state: { restored: false, reset_reason: null, persisted: false, bytes: 0 },
  };
  messages.push(
    {
      role: "assistant",
      message_id: id,
      content: "",
      tool_calls: [
        {
          id,
          index: 0,
          started_at_ms: at,
          completed_at_ms: finished,
          function: {
            name: "python",
            arguments: JSON.stringify({
              description,
              code: "print('Checked attachments')",
            }),
          },
        },
      ],
    },
    {
      role: "tool",
      tool_call_id: id,
      content: "Checked attachments",
      extra: { python },
    },
  );
}
function notice(
  id: string,
  source: string,
  content: string,
  payload: Record<string, unknown>,
  route?: unknown,
) {
  const metadata = {
    subkind: "system_notice",
    source,
    payload: { ...payload, at_ms: at },
  };
  messages.push({
    role: "event",
    message_id: id,
    content,
    event: metadata,
    ...metadata,
    extra: { route },
  });
}

messages.push({
  role: "user",
  message_id: "request",
  author: { id: "me", name: "sam", at_ms: at },
  content: "Check the attachment tests and the workspace build.",
});
notice("skill", "skill.activation", "Activated code navigation", {
  origin: "slash",
  id: "refact-code-navigation",
});
notice(
  "child",
  "agents.spawn",
  "The attachment tests passed.",
  { status: "completed", parent_chat_id: chatId, child_chat_id: from.chat_id },
  { kind, from, to },
);
messages.push({
  role: "assistant",
  message_id: "reply",
  extra,
  content: "I will check the workspace build too.",
});
script("grouped", "Inspect a long workspace path and verify the project", at, [
  "providers.rs",
  "attachments.rs",
]);
notice("context", "context", "Added workspace context", {});
notice("model", "skill.activation", "Activated workspace skill", {
  origin: "model",
  id: "workspace",
});
messages.push({
  role: "event",
  message_id: "tests",
  subkind: "process_completed",
  source: "shell",
  payload: { process_id: "test", at_ms: at, exit_code: 1 },
  content: "Tests stopped",
});
script("check", "Check the project for errors", at + 133000, ["project.ts"]);
messages.push(
  {
    role: "assistant",
    message_id: "result",
    extra,
    content: "Project verified.",
  },
  {
    role: "user",
    message_id: "followup",
    author: {
      id: "other",
      name: "a-very-long-author-name-for-narrow-viewports",
      at_ms: at,
    },
    content: "Check the files in the attachment directory one more time.",
  },
);
script(
  "solo",
  "Recheck the selected files in the attachment directory",
  at + 140000,
  ["attachment_send_tests.rs", "index.ts"],
);
messages.push(
  {
    role: "assistant",
    message_id: "summary",
    reasoning_content: "**First**\nCheck paths.\n**Then**\nVerify results.",
    extra,
    content: "Review complete.",
  },
  {
    role: "assistant",
    message_id: "delivery",
    extra: {
      ...extra,
      delivery_receipt: {
        kind,
        route: { kind, from: to, to: from },
        to: from,
        delivery_id: "result",
        accepted: true,
        outcome: "recorded",
      },
    },
    content: "No files missing.",
  },
);
const params = new URLSearchParams(location.search);
if (params.has("series")) {
  messages.splice(1);
  for (let n = 0; n < 6; n++)
    script(`batch-${n}`, `Check step ${n}`, at + n * 2000, [`item-${n}.ts`]);
}
if (params.has("exchange")) {
  messages.splice(1);
  script("inspect", "Trace the attachment handling", at, [
    "providers.rs",
    "attachments.rs",
  ]);
  notice("context", "context", "Added workspace context", {});
  script("delegate", "Ask for an independent check", at + 140000, ["subagent"]);
  const result = messages.at(-1);
  if (result?.role !== "tool" || !result.extra) throw Error("Missing script");
  const run = result.extra.python as PythonRunExtra;
  const child = {
    chat_id: "subchat-child",
    agent_id: "bgagent-1",
    alias: "swift-51",
  };
  const assignment =
    "Check the selected attachment tests on Linux and Windows.";
  run.calls[0] = {
    ...run.calls[0],
    tool: "subagent",
    args_preview: "{}",
    summary: "Queued",
    native: {
      tool_call_id: "delegate_0",
      name: "subagent",
      arguments: JSON.stringify({ task: assignment }),
      content: "Queued",
      tool_failed: false,
      extra: {
        background_agent_id: child.agent_id,
        background_agent_kind: "subagent",
        background_agent_status: "queued",
        child_chat_id: child.chat_id,
        background_agent_parent_chat_id: chatId,
        delivery_receipt: {
          kind: "subagent",
          route: { kind: "subagent_brief", from: to, to: child },
          to: child,
          delivery_id: "launch",
          outcome: "queued",
          accepted: true,
          seq: 1,
          call_id: "delegate_0",
        },
      },
    },
  };
}
const started = Date.now() - 134000;
messages.push({
  role: "assistant",
  message_id: "active",
  content: "",
  tool_calls: [
    {
      index: 0,
      id: "active",
      started_at_ms: started,
      function: {
        name: "python",
        arguments: JSON.stringify({
          description: "Check the release build against the current worktree",
          code: "print(1)",
        }),
      },
    },
  ],
});
store.dispatch(
  applyChatEvent({
    chat_id: chatId,
    seq: "1",
    type: "snapshot",
    thread: {
      id: chatId,
      title: "Paperclip attachments",
      model: "test",
      mode: "AGENT",
      tool_use: "agent",
      boost_reasoning: false,
      context_tokens_cap: null,
      include_project_info: true,
      is_title_generated: false,
    },
    runtime: {
      state: "executing_tools",
      python_runs: [
        {
          tool_call_id: "active",
          run_id: "active",
          status: "running",
          started_at_ms: started,
          stdout_tail: "",
          calls: [
            ...(params.has("exchange")
              ? [
                  {
                    ...pythonCall,
                    tool: "update_textdoc",
                    seq: 0,
                    call_id: "edit",
                    status: "ok" as const,
                    started_at_ms: started,
                    duration_ms: 78,
                    args_preview: '{"path":"attachment.ts"}',
                    diffs: [
                      {
                        file_name: "attachment.ts",
                        file_action: "edit",
                        line1: 1,
                        line2: 1,
                        lines_remove: "const limit = 1;\n",
                        lines_add: "const limit = 2;\n",
                      },
                    ],
                  },
                ]
              : []),
            {
              ...pythonCall,
              started_at_ms: started,
              args_preview: '{"command":"npm run build"}',
            },
          ],
        },
      ],
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    messages,
    background_agents: [],
  }),
);
window.addEventListener("next-message", () =>
  store.dispatch(
    applyChatEvent({
      chat_id: chatId,
      seq: "2",
      type: "message_added",
      index: messages.length,
      message: params.has("blank")
        ? { role: "assistant", message_id: "next", content: "" }
        : { role: "user", message_id: "next", content: "One more thing" },
    }),
  ),
);
window.fetch = () => Promise.resolve(Response.json({ users: [], links: [] }));
const root = document.getElementById("root");
if (!root) throw new Error("Missing test root");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <AbortControllerProvider>
        <ChatThreadProvider chatId={chatId}>
          <main className={styles.page}>
            <ChatContent onStopStreaming={() => undefined} />
          </main>
        </ChatThreadProvider>
      </AbortControllerProvider>
    </Theme>
  </Provider>,
);
