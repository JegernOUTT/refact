import { provideSessionPermissions } from "../../src/features/Auth/AuthGate/authPermissions";
import { provideUsersNavigation } from "../../src/features/Users/AccountNavigation";
import { ChatSharingProvider } from "../../src/features/Sharing/NamedAccess/NamedAccess";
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
import { setThemeMode } from "../../src/features/Config/configSlice";
import { sessionAdded } from "../../src/features/Workspace/TerminalPanel/terminalSlice";
import type {
  ChatMessages,
  PythonRunExtra,
  BackgroundAgentSummary,
} from "../../src/services/refact/types";
import styles from "./trajectory.module.css";

const chatId = "consent-review";
const store = setUpStore();
const params = new URLSearchParams(location.search);
const light = params.has("light");
store.dispatch(setThemeMode(light ? "light" : "dark"));
store.dispatch(createChatWithId({ id: chatId }));
const start = Date.now() - 3692000;
const messages: ChatMessages = [];
function request(id: string, name: string, content: string, at: number) {
  messages.push({
    role: "user",
    message_id: id,
    author: { id: name, name, at_ms: at },
    content,
  });
}
function script(id: string, description: string, at: number, paths: string[]) {
  const python: PythonRunExtra = {
    schema: 1,
    run_id: id,
    status: "completed",
    background: false,
    started_at_ms: at,
    finished_at_ms: at + 1710,
    workspace_dir: "",
    run_dir: "",
    calls: paths.map((path, i) => ({
      seq: i + 1,
      call_id: `${id}_${i}`,
      tool: "cat",
      args_preview: JSON.stringify({ path }),
      status: "ok",
      summary: `Read ${path} · lines 74–91`,
      started_at_ms: at + i * 30,
      duration_ms: 132,
      approval: "not_needed",
      diffs: [],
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
          completed_at_ms: at + 1710,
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
  const metadata = { subkind: "system_notice", source, payload };
  messages.push({
    role: "event",
    message_id: id,
    content,
    event: metadata,
    ...metadata,
    extra: { route },
  });
}
request(
  "first",
  "sam",
  "Replace the image button with a paperclip. Ask before sending a file to a provider.",
  start - 90000,
);
notice("skill", "skill.activation", "Activated code navigation", {
  origin: "model",
  id: "refact-code-navigation",
});
for (let i = 0; i < 48; i++) {
  script(
    `audit-${i}`,
    i === 0 ? "Trace attachment handling" : `Inspect attachment provider ${i}`,
    start - 88000 + i * 1300,
    i === 4
      ? [
          "openai_chat.rs",
          ...Array.from({ length: 24 }, (_, n) => `provider_${n}.rs`),
        ]
      : ["ChatForm.tsx", "actions.ts"],
  );
  if (i % 3 === 0)
    messages.push({
      role: "assistant",
      message_id: `progress-${i}`,
      content: "I’ll check which model receives the file before sending it.",
    });
}
messages.push({
  role: "assistant",
  message_id: "report",
  content:
    "The paperclip now accepts files and keeps the original in the workspace. Changing models during staging still needs a consent check.",
});
request(
  "second",
  "jules",
  "Keep the file local if I decline. Can we cover switching models too?",
  start - 20000,
);
script("verify", "Check consent before switching providers", start - 18000, [
  "consent.ts",
  "attachments.ts",
]);
notice("context", "context", "Added workspace context", {});
messages.push({
  role: "assistant",
  message_id: "report2",
  content:
    "Declining now leaves the file in the workspace. Switching providers asks for consent again.",
});
request(
  "third",
  "sam",
  "Please run the attachment tests and check the workspace build.",
  start,
);
notice(
  "child",
  "agents.spawn",
  "The attachment checks passed on Linux, Windows and macOS. The full workspace run is separate.",
  { status: "completed", parent_chat_id: chatId, child_chat_id: "probe" },
  {
    kind: "subagent_finished",
    from: { chat_id: "probe", alias: "swift-51" },
    to: { chat_id: chatId, alias: "sage-09" },
  },
);
messages.push({
  role: "assistant",
  message_id: "reply",
  content:
    "The GUI build passed. I’ll isolate the Rust failure before changing anything else.",
});
script("recheck", "Check the attachment test inputs", start + 6120, [
  "attachment_send_tests.rs",
  "providers.rs",
]);
messages.push({
  role: "assistant",
  message_id: "tail",
  content: params.has("thinking")
    ? ""
    : "The isolated case passed. I’m checking the rest of the suite.",
  reasoning_content: "Compare the focused and workspace runs",
});
const agent: BackgroundAgentSummary = {
  agent_id: "suite",
  parent_chat_id: chatId,
  child_chat_id: "suite-chat",
  kind: "subagent",
  status: "running",
  title: "Check the workspace build",
  progress: "Running tests",
  step_count: 3,
  last_activity: null,
  target_files: [],
  edited_files: [],
  diff_summary: null,
  conflict_summary: null,
  result_summary: null,
  error: null,
  started_at: null,
  finished_at: null,
  change_seq: 1,
};
let seq = 1;
store.dispatch(
  applyChatEvent({
    chat_id: chatId,
    seq: String(seq++),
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
      state: "generating",
      paused: false,
      error: null,
      queue_size: 0,
      pause_reasons: [],
      queued_items: [],
    },
    messages,
    background_agents: [agent],
  }),
);
store.dispatch(
  sessionAdded({
    chatId,
    session: {
      process_id: "workspace",
      status: "running",
      label: "cargo test --lib",
      title: "Workspace tests",
    },
  }),
);
window.addEventListener("trajectory-finish", () =>
  store.dispatch(
    applyChatEvent({
      chat_id: chatId,
      seq: String(seq++),
      type: "stream_finished",
      message_id: "tail",
      finish_reason: "stop",
    }),
  ),
);
window.addEventListener("trajectory-stream", () =>
  store.dispatch(
    applyChatEvent({
      chat_id: chatId,
      seq: String(seq++),
      type: "stream_delta",
      message_id: "tail",
      ops: [
        {
          op: "append_content",
          text: "\n\nWorkspace tests are still running.".repeat(15),
        },
      ],
    }),
  ),
);
window.fetch = () => Promise.resolve(Response.json({ users: [], links: [] }));
const session = params.get("session");
const content = (
  <ChatSharingProvider chatId={chatId}>
    <main className={styles.page}>
      <ChatContent terminalAvailable onStopStreaming={() => undefined} />
    </main>
  </ChatSharingProvider>
);
if (session) history.replaceState(null, "", "/p/test/");
const scoped = session
  ? provideSessionPermissions(
      {
        mode: "on",
        caller: {
          kind: "account",
          account: {
            id: "a",
            username: "Sam",
            role: session === "admin" ? "admin" : "user",
          },
        },
      },
      provideUsersNavigation(
        {
          projectId: "test",
          mount: "/p/test/",
          setupIdentity: "test",
          onDisabled: () => undefined,
          availability: { status: "unavailable" },
        },
        content,
      ),
    )
  : content;
const root = document.getElementById("root");
if (!root) throw new Error("Missing test root");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <AbortControllerProvider>
        <ChatThreadProvider chatId={chatId}>{scoped}</ChatThreadProvider>
      </AbortControllerProvider>
    </Theme>
  </Provider>,
);
