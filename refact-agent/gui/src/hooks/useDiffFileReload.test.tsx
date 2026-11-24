import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act } from "react-dom/test-utils";
import { pythonCall } from "../__tests__/pythonFixtures";
import { applyChatEvent } from "../features/Chat/Thread/actions";
import { selectCurrentThreadId } from "../features/Chat/Thread/selectors";
import { reducer as configReducer } from "../features/Config/configSlice";
import type {
  ChatMessage,
  DiffChunk,
  DiffMessage,
  PythonRunExtra,
} from "../services/refact";
import { render } from "../utils/test-utils";
import { ideForceReloadFileByPath } from "./useEventBusForIDE";
import { useDiffFileReload } from "./useDiffFileReload";

const postMessage = vi.fn<(message: unknown) => void>();

function reloadActions() {
  return postMessage.mock.calls.map(([message]) => message);
}

function Probe() {
  useDiffFileReload();
  return null;
}

function setup(host: "jetbrains" | "vscode" = "jetbrains") {
  const config = configReducer(undefined, { type: "test/init" });
  const { store } = render(<Probe />, {
    preloadedState: { config: { ...config, host } },
  });
  const chatId = selectCurrentThreadId(store.getState());
  let index = 0;
  return (...messages: ChatMessage[]) => {
    act(() => {
      for (const message of messages) {
        store.dispatch(
          applyChatEvent({
            chat_id: chatId,
            index,
            seq: String(++index),
            type: "message_added",
            message,
          }),
        );
      }
    });
  };
}

function diff(file_name: string, file_name_rename?: string): DiffChunk {
  return {
    file_name,
    file_name_rename,
    file_action: file_name_rename ? "rename" : "edit",
    line1: 1,
    line2: 2,
    lines_remove: "old",
    lines_add: "new",
  };
}

function changedFile(
  file_name: string,
  file_action = "edit",
  file_name_rename: string | null = null,
) {
  return { file_name, file_action, file_name_rename };
}

function pythonResult(overrides: Partial<PythonRunExtra> = {}) {
  const result: PythonRunExtra = {
    schema: 1,
    run_id: "reload-test",
    status: "completed",
    background: false,
    started_at_ms: 1,
    finished_at_ms: 2,
    workspace_dir: "/workspace",
    run_dir: "/workspace/run",
    calls: [{ ...pythonCall, status: "ok" }],
    calls_total: 1,
    calls_truncated: false,
    stdout_preview: "",
    stdout_bytes: 0,
    result_preview: "",
    result_bytes: 0,
    error: null,
    files_read: ["/read-only"],
    files_written: [],
    artifacts: [],
    state: { restored: false, reset_reason: null, persisted: false, bytes: 0 },
    ...overrides,
  };
  return {
    role: "tool",
    tool_call_id: "python",
    content: "",
    extra: { python: result },
  } as const;
}

describe("useDiffFileReload", () => {
  beforeEach(() => {
    postMessage.mockClear();
    vi.stubGlobal("postIntellijMessage", postMessage);
  });
  afterEach(() => vi.unstubAllGlobals());

  it("reloads each changed path exactly once for a Python result", () => {
    const add = setup();
    const result = pythonResult({
      calls: [
        {
          ...pythonCall,
          status: "ok",
          diffs: [diff("/nested"), diff("/old", "/renamed")],
        },
        {
          ...pythonCall,
          seq: 2,
          call_id: "partial-edit",
          status: "failed",
          diffs: [diff("/nested"), diff("/partial")],
        },
      ],
      calls_total: 2,
      files_written: [
        { path: "/nested", bytes: 5, diffs: [diff("/nested")] },
        { path: "/direct", bytes: 4, diffs: [] },
        {
          path: "/direct-old",
          bytes: 0,
          diffs: [diff("/direct-old", "/direct-renamed")],
        },
      ],
    });
    add(result);
    add({ role: "user", content: "next message" });
    add(result);
    expect(reloadActions()).toEqual([
      ideForceReloadFileByPath("/nested"),
      ideForceReloadFileByPath("/old"),
      ideForceReloadFileByPath("/renamed"),
      ideForceReloadFileByPath("/partial"),
      ideForceReloadFileByPath("/direct"),
      ideForceReloadFileByPath("/direct-old"),
      ideForceReloadFileByPath("/direct-renamed"),
    ]);
  });

  it("reloads each edit or add reported only by changed_files once", () => {
    const add = setup();
    const result = pythonResult({
      calls: [
        {
          ...pythonCall,
          status: "ok",
          diffs: [],
          changed_files: [
            changedFile("/edited"),
            changedFile("/added", "add"),
            changedFile("/edited"),
          ],
        },
      ],
    });
    add(result);
    add(result);
    expect(reloadActions()).toEqual([
      ideForceReloadFileByPath("/edited"),
      ideForceReloadFileByPath("/added"),
    ]);
  });

  it("reloads both rename paths and the removed path from changed_files", () => {
    const add = setup();
    add(
      pythonResult({
        calls: [
          {
            ...pythonCall,
            status: "ok",
            diffs: [],
            changed_files: [
              changedFile("/old", "rename", "/new"),
              changedFile("/removed", "remove"),
            ],
          },
        ],
      }),
    );
    expect(reloadActions()).toEqual([
      ideForceReloadFileByPath("/old"),
      ideForceReloadFileByPath("/new"),
      ideForceReloadFileByPath("/removed"),
    ]);
  });

  it("reloads a file reported only by run-level changed_files once", () => {
    const add = setup();
    const result = pythonResult({
      calls: [],
      calls_truncated: true,
      changed_files: [changedFile("/run-only")],
    });
    add(result);
    add(result);
    expect(reloadActions()).toEqual([ideForceReloadFileByPath("/run-only")]);
  });

  it("dedupes run-level and per-call changed_files against nested diffs, top-level diffs, and files_written", () => {
    const add = setup();
    const patch: DiffMessage = {
      role: "diff",
      tool_call_id: "patch",
      content: [diff("/top-level")],
    };
    add(
      patch,
      pythonResult({
        calls: [
          {
            ...pythonCall,
            status: "ok",
            diffs: [diff("/nested")],
            changed_files: [
              changedFile("/nested"),
              changedFile("/top-level"),
              changedFile("/direct"),
              changedFile("/diff-dropped"),
            ],
          },
        ],
        changed_files: [
          changedFile("/nested"),
          changedFile("/top-level"),
          changedFile("/direct"),
          changedFile("/diff-dropped"),
          changedFile("/run-old", "rename", "/run-new"),
          changedFile("/run-removed", "remove"),
        ],
        files_written: [{ path: "/direct", bytes: 4, diffs: [] }],
      }),
    );
    expect(reloadActions()).toEqual([
      ideForceReloadFileByPath("/top-level"),
      ideForceReloadFileByPath("/nested"),
      ideForceReloadFileByPath("/direct"),
      ideForceReloadFileByPath("/diff-dropped"),
      ideForceReloadFileByPath("/run-old"),
      ideForceReloadFileByPath("/run-new"),
      ideForceReloadFileByPath("/run-removed"),
    ]);
  });

  it("ignores malformed changed_files fields and entries without dropping valid edits", () => {
    const add = setup();
    const result = pythonResult();
    add({
      ...result,
      extra: {
        python: {
          ...result.extra.python,
          changed_files: [null, changedFile(""), changedFile("/valid-run")],
          calls: [
            {
              ...pythonCall,
              diffs: [diff("/nested")],
              changed_files: changedFile("/not-an-array"),
            },
            {
              ...pythonCall,
              seq: 2,
              call_id: "mixed-headers",
              changed_files: [
                null,
                "/not-an-object",
                changedFile(""),
                { ...changedFile("/bad-path"), file_name: 123 },
                { ...changedFile("/bad-action"), file_action: 123 },
                {
                  ...changedFile("/bad-rename", "rename"),
                  file_name_rename: 123,
                },
                { file_name: "/missing-rename-field", file_action: "add" },
                changedFile("/valid"),
              ],
            },
          ],
          calls_total: 2,
        },
      },
    });
    expect(reloadActions()).toEqual([
      ideForceReloadFileByPath("/nested"),
      ideForceReloadFileByPath("/valid"),
      ideForceReloadFileByPath("/valid-run"),
    ]);
  });

  it("keeps per-message reloads for top-level diffs, including renames", () => {
    const add = setup();
    const patch: DiffMessage = {
      role: "diff",
      tool_call_id: "patch",
      content: [diff("/old", "/new"), diff("/new")],
    };
    add(patch);
    add({ role: "user", content: "next message" });
    add(patch);
    expect(reloadActions()).toEqual([
      ideForceReloadFileByPath("/old"),
      ideForceReloadFileByPath("/new"),
      ideForceReloadFileByPath("/old"),
      ideForceReloadFileByPath("/new"),
    ]);
  });

  it("does not reload for messages without reported edits", () => {
    const add = setup();
    add(
      { role: "user", content: "no edits" },
      { role: "tool", tool_call_id: "read", content: "read only" },
      pythonResult(),
    );
    expect(reloadActions()).toEqual([]);
  });

  it("does not request reloads for other IDEs", () => {
    const add = setup("vscode");
    add(
      pythonResult({
        calls: [{ ...pythonCall, status: "ok", diffs: [diff("/nested")] }],
      }),
    );
    expect(reloadActions()).toEqual([]);
  });
});
