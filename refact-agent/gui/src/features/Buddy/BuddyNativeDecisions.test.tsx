import { http, HttpResponse } from "msw";
import { beforeEach, describe, it, expect, vi } from "vitest";
import { screen, fireEvent, waitFor, within } from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import { BuddyNativeDecisions } from "./BuddyNativeDecisions";
import { resetBuddyPersistentState } from "./ui";
import { parseNativeDecisionSnapshot } from "../../services/refact/buddyDecisions";
import {
  act,
  installNativeBuddyBus,
  nativeBuddySnapshot,
  renderNativeBuddy,
} from "./__tests__/nativeBuddyBusFixture";

const question = {
  tool_call_id: "ask-1",
  asked_at_ms: 1,
  status: "pending",
  questions: [{ id: "continue", type: "yes_no", text: "Continue the check?" }],
};
const row = { project_root: "/scratch", chat_id: "chat-a", question };
const snapshot = {
  schema_version: 1,
  project_root: "/scratch",
  coverage: "loaded_native_sessions",
  truncated: false,
  questions: [row],
};
const workSession = {
  chat_id: "chat-a",
  title: "Finish multi-agent parity M1–M10",
  model: "chosen/model",
  state: "waiting_user_input",
  persistence_pending: false,
  goal: null,
  agents: [],
  agents_truncated: false,
  pending_questions: 1,
  approval_count: 0,
  browser_decision_pending: false,
  error: null,
};
const work = {
  schema_version: 1,
  project_root: "/scratch",
  coverage: "loaded_native_sessions",
  next_cursor: null,
  sessions: [workSession],
};
const decisionsFrame = (body = snapshot, revision?: number) =>
  nativeBuddySnapshot("buddy.decisions", body, revision);
const workFrame = (body = work) => nativeBuddySnapshot("buddy.work", body);
const resolution = {
  project_root: row.project_root,
  chat_id: row.chat_id,
  tool_call_id: question.tool_call_id,
  asked_at_ms: question.asked_at_ms,
};

describe("Buddy native decisions", () => {
  beforeEach(() => resetBuddyPersistentState());

  it("rejects unknown versions, invalid choices and duplicate question IDs", () => {
    expect(() =>
      parseNativeDecisionSnapshot({ ...snapshot, schema_version: 2 }),
    ).toThrow();
    for (const questions of [
      [{ id: "x", text: "Pick", type: "single_select" }],
      [question.questions[0], question.questions[0]],
      [{ id: "x", text: "Pick", type: "execute_script" }],
    ])
      expect(() =>
        parseNativeDecisionSnapshot({
          ...snapshot,
          questions: [{ ...row, question: { ...question, questions } }],
        }),
      ).toThrow();
  });

  it("headlines a decision with the chat title and keeps the id as secondary detail", async () => {
    installNativeBuddyBus([decisionsFrame(), workFrame()]);
    renderNativeBuddy(<BuddyNativeDecisions />);
    expect(
      await screen.findByText("Finish multi-agent parity M1–M10"),
    ).toBeTruthy();
    expect(screen.queryByText("Question from an untitled chat")).toBeNull();
    expect(screen.queryByText("Chat chat-a")).toBeNull();
  });

  it("names an untitled chat and truncates its id instead of headlining a UUID", async () => {
    const chatId = "53ee2bb5-b29a-4488-a69e-b1b63113101e";
    const untitled = {
      ...row,
      chat_id: chatId,
      question: { ...question, tool_call_id: "ask-untitled" },
    };
    installNativeBuddyBus([
      decisionsFrame({ ...snapshot, questions: [untitled] }),
      workFrame({
        ...work,
        sessions: [{ ...workSession, chat_id: chatId, title: "   " }],
      }),
    ]);
    renderNativeBuddy(<BuddyNativeDecisions />);
    expect(
      await screen.findByText("Question from an untitled chat"),
    ).toBeTruthy();
    expect(screen.queryByText(chatId)).toBeNull();
    expect(screen.getByText("Chat 53ee2bb5")).toHaveAttribute("title", chatId);
  });

  it("does not borrow a chat title from another project root", async () => {
    installNativeBuddyBus([
      decisionsFrame(),
      workFrame({ ...work, project_root: "/other" }),
    ]);
    renderNativeBuddy(<BuddyNativeDecisions />);
    expect(
      await screen.findByText("Question from an untitled chat"),
    ).toBeTruthy();
    expect(screen.queryByText("Finish multi-agent parity M1–M10")).toBeNull();
  });

  it("lists Home questions as compact rows and opens the answer form on demand", async () => {
    const detailed = {
      ...row,
      chat_id: "chat-long",
      question: {
        ...question,
        tool_call_id: "ask-long",
        questions: [
          {
            id: "ship",
            type: "yes_no",
            text: "**Ship the fix?** It changes `.ide-engine-owner` handling.\n\n- first\n- second",
          },
          { id: "notes", type: "free_text", text: "Anything else?" },
        ],
      },
    };
    const others = ["chat-2", "chat-3", "chat-4"].map((chatId) => ({
      ...row,
      chat_id: chatId,
      question: { ...question, tool_call_id: `ask-${chatId}` },
    }));
    installNativeBuddyBus([
      decisionsFrame({ ...snapshot, questions: [detailed, ...others] }),
      workFrame(),
    ]);
    renderNativeBuddy(<BuddyNativeDecisions compact />);
    const preview = await screen.findByText(
      "Ship the fix? It changes .ide-engine-owner handling. first second",
    );
    const item = preview.closest("li");
    if (!item) throw new Error("expected a question row");
    expect(within(item).getByText("Untitled chat")).toBeTruthy();
    expect(within(item).getByText(/2 parts/)).toBeTruthy();
    expect(screen.getAllByRole("button", { name: "Answer" })).toHaveLength(3);
    expect(
      screen.getByRole("button", { name: "1 more question" }),
    ).toBeTruthy();
    expect(screen.queryByRole("radio", { name: "Yes" })).toBeNull();

    const toggle = within(item).getByRole("button", { name: "Answer" });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveAccessibleDescription("Untitled chat");
    const body = document.getElementById(
      toggle.getAttribute("aria-controls") ?? "",
    );
    if (!body) throw new Error("expected the toggle to control the form");
    expect(body).not.toBeVisible();
    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(toggle).toHaveTextContent("Hide");
    expect(body).toBeVisible();
    const yes = within(body).getByRole("radio", { name: "Yes" });
    expect(preview).not.toBeInTheDocument();
    expect(screen.getAllByRole("radio", { name: "Yes" })).toHaveLength(1);
    await waitFor(() => expect(yes).toBeEnabled());
    fireEvent.click(yes);

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveTextContent("Answer");
    expect(body).not.toBeVisible();
    expect(
      within(item).getByText(
        "Ship the fix? It changes .ide-engine-owner handling. first second",
      ),
    ).toBeTruthy();
    fireEvent.click(toggle);
    expect(within(body).getByRole("radio", { name: "Yes" })).toBeChecked();
  });

  it("keeps a resolved Home row's status visible while the row stays collapsed", async () => {
    const bus = installNativeBuddyBus([decisionsFrame(), workFrame()]);
    renderNativeBuddy(<BuddyNativeDecisions compact />);
    const toggle = await screen.findByRole("button", { name: "Answer" });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    await bus.push(
      nativeBuddySnapshot(
        "buddy.decisions",
        {
          ...snapshot,
          questions: [],
          recent: [{ ...resolution, durable: true, status: "cancelled" }],
        },
        2,
      ),
    );
    expect(screen.getByText(/Cancelled in the chat/)).toBeVisible();
    expect(screen.getByText("Finish multi-agent parity M1–M10")).toBeVisible();
    expect(screen.queryByRole("button", { name: "Answer" })).toBeNull();
    expect(toggle).toHaveTextContent("Details");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(toggle);
    expect(screen.getByRole("radio", { name: "Yes" })).toBeDisabled();
  });

  it("previews question text without rewriting paths, globs or code", async () => {
    const literal = {
      ...row,
      question: {
        ...question,
        questions: [
          {
            id: "glob",
            type: "yes_no",
            text: "Delete `src/**/*.test.ts` under src/__tests__ and __init__.py? See [docs](https://example.com/a_(b)) for 2 * 3.\n\n```diff\n- old\n+ new\n```\n\nRun ```npm test``` - then commit\n\n> keep\n>\n> going\n-\nend",
          },
        ],
      },
    };
    installNativeBuddyBus([
      decisionsFrame({ ...snapshot, questions: [literal] }),
      workFrame(),
    ]);
    renderNativeBuddy(<BuddyNativeDecisions compact />);
    expect(
      await screen.findByText(
        "Delete src/**/*.test.ts under src/__tests__ and __init__.py? See docs for 2 * 3. - old + new Run npm test - then commit keep going end",
      ),
    ).toBeTruthy();
  });

  it("previews all of a command that contains a fence", async () => {
    const text =
      "It wants to run:\n\n````\necho '```'; make clean\n````\n\nFolder: `/src`";
    const questions = [{ id: "command", type: "yes_no", text }];
    const asked = { ...row, question: { ...question, questions } };
    installNativeBuddyBus([
      decisionsFrame({ ...snapshot, questions: [asked] }),
      workFrame(),
    ]);
    renderNativeBuddy(<BuddyNativeDecisions compact />);
    const preview = "It wants to run: echo '```'; make clean Folder: /src";
    expect(await screen.findByText(preview)).toBeTruthy();
  });

  it("sends a native answer once and waits for native resolution rather than HTTP queue acceptance", async () => {
    const commands: Record<string, unknown>[] = [];
    const bus = installNativeBuddyBus([decisionsFrame()]);
    server.use(
      http.post(
        "*/v1/buddy/decisions/questions/chat-a/ask-1",
        async ({ request }) => {
          commands.push((await request.json()) as Record<string, unknown>);
          return HttpResponse.json({ status: "queued" });
        },
      ),
    );
    renderNativeBuddy(<BuddyNativeDecisions />);
    const choice = await screen.findByRole("radio", { name: "Yes" });
    await waitFor(() => expect(choice).toBeEnabled());
    fireEvent.click(choice);
    const submit = screen.getByRole("button", { name: "Submit answer" });
    fireEvent.click(submit);
    fireEvent.click(submit);
    expect(await screen.findByText(/Answer queued/)).toBeTruthy();
    expect(commands).toHaveLength(1);
    expect(commands[0]).toMatchObject({
      project_root: "/scratch",
      asked_at_ms: 1,
      answers: [{ id: "continue", answer: true }],
    });
    expect(screen.queryByText(/Answered — confirmed/)).toBeNull();
    await bus.push(
      nativeBuddySnapshot(
        "buddy.decisions",
        {
          ...snapshot,
          questions: [],
          recent: [{ ...resolution, durable: false, status: null }],
        },
        2,
      ),
    );
    expect(screen.getByText(/Answer queued/)).toBeTruthy();
    expect(screen.queryByText(/Answered — confirmed/)).toBeNull();
    bus.setSnapshot(
      nativeBuddySnapshot(
        "buddy.decisions",
        {
          ...snapshot,
          questions: [],
          recent: [{ ...resolution, durable: true, status: "answered" }],
        },
        3,
      ),
    );
    fireEvent.click(
      screen.getByRole("button", { name: "Refresh decision status" }),
    );
    expect(await screen.findByText(/Answered — confirmed/)).toBeTruthy();
    expect(bus.controls.at(-1)?.reset?.map(({ topic }) => topic)).toEqual([
      "buddy.decisions",
    ]);
    expect(bus.buddyRequests).toEqual([expect.stringMatching(/^POST /)]);
    expect(commands).toHaveLength(1);
  });

  it("blocks a stale card when another client cancelled the native question", async () => {
    const bus = installNativeBuddyBus([decisionsFrame()]);
    renderNativeBuddy(<BuddyNativeDecisions />);
    expect(await screen.findByRole("radio", { name: "Yes" })).toBeEnabled();
    await bus.push(
      nativeBuddySnapshot(
        "buddy.decisions",
        {
          ...snapshot,
          questions: [],
          recent: [{ ...resolution, durable: true, status: "cancelled" }],
        },
        2,
      ),
    );
    expect(screen.getByText(/Cancelled in the chat/)).toBeTruthy();
    expect(
      screen.getByRole("button", { name: "Submit answer" }),
    ).toBeDisabled();
    expect(screen.getByRole("radio", { name: "Yes" })).toBeDisabled();
  });

  it("shows a newly asked question without a manual refresh and keeps prior cards", async () => {
    const bus = installNativeBuddyBus([decisionsFrame()]);
    renderNativeBuddy(<BuddyNativeDecisions />);
    expect(await screen.findByText("Chat chat-a")).toBeTruthy();
    await bus.push(
      decisionsFrame(
        {
          ...snapshot,
          questions: [
            row,
            {
              ...row,
              chat_id: "chat-b",
              question: { ...question, tool_call_id: "ask-2" },
            },
          ],
        },
        2,
      ),
    );
    fireEvent.click(screen.getByRole("button", { name: "1 more question" }));
    expect(screen.getByText("Chat chat-b")).toBeTruthy();
    expect(screen.getByText("Chat chat-a")).toBeTruthy();
    expect(bus.controls).toHaveLength(1);
  });

  it("keeps an acknowledged card visible after the list drops it and never claims resolution from absence alone", async () => {
    const bus = installNativeBuddyBus([decisionsFrame()]);
    server.use(
      http.post("*/v1/buddy/decisions/questions/chat-a/ask-1", () =>
        HttpResponse.json({ status: "queued" }),
      ),
    );
    const view = renderNativeBuddy(<BuddyNativeDecisions />);
    const choice = await screen.findByRole("radio", { name: "Yes" });
    expect(choice).toBeEnabled();
    fireEvent.click(choice);
    fireEvent.click(screen.getByRole("button", { name: "Submit answer" }));
    expect(await screen.findByText(/Answer queued/)).toBeTruthy();
    const empty = decisionsFrame({ ...snapshot, questions: [] }, 2);
    bus.setSnapshot(empty);
    fireEvent.click(screen.getByRole("button", { name: "Refresh questions" }));
    await waitFor(() => {
      const projection = Object.values(
        view.store.getState().eventBus.byKey,
      ).find(({ frame } = {}) => frame?.topic === "buddy.decisions");
      expect(projection?.frame?.payload).toEqual(empty.payload);
      expect(projection?.ready).toBe(true);
    });
    expect(bus.controls.at(-1)?.reset?.map(({ topic }) => topic)).toEqual([
      "buddy.decisions",
    ]);
    expect(screen.getByText("Chat chat-a")).toBeTruthy();
    expect(screen.queryByText(/No pending questions/)).toBeNull();
    expect(screen.queryByText(/Answered — confirmed/)).toBeNull();
    await bus.push(
      nativeBuddySnapshot(
        "buddy.decisions",
        {
          ...snapshot,
          questions: [],
          recent: [{ ...resolution, durable: true, status: "answered" }],
        },
        3,
      ),
    );
    expect(screen.getByText(/Answered — confirmed/)).toBeTruthy();
  });

  it("keeps a typed draft across ordinary list updates for the same question", async () => {
    const freeText = {
      ...question,
      tool_call_id: "ask-text",
      questions: [{ id: "why", type: "free_text", text: "Why continue?" }],
    };
    const textRow = { ...row, question: freeText };
    const bus = installNativeBuddyBus([
      decisionsFrame({ ...snapshot, questions: [textRow] }),
    ]);
    renderNativeBuddy(<BuddyNativeDecisions />);
    const field = await screen.findByRole("textbox", {
      name: "Why continue?",
    });
    await waitFor(() => expect(field).toBeEnabled());
    fireEvent.change(field, { target: { value: "keep this draft" } });
    await bus.push(decisionsFrame({ ...snapshot, questions: [textRow] }, 2));
    expect(screen.getByRole("textbox", { name: "Why continue?" })).toHaveValue(
      "keep this draft",
    );
  });

  it("does not confirm a different question instance as answered", async () => {
    const bus = installNativeBuddyBus([decisionsFrame()]);
    renderNativeBuddy(<BuddyNativeDecisions />);
    const original = await screen.findByRole("listitem", { name: "Question" });
    const choice = within(original).getByRole("radio", { name: "Yes" });
    fireEvent.click(choice);
    expect(
      within(original).getByRole("button", { name: "Submit answer" }),
    ).toBeEnabled();
    await bus.push(
      nativeBuddySnapshot(
        "buddy.decisions",
        {
          ...snapshot,
          questions: [{ ...row, question: { ...question, asked_at_ms: 2 } }],
          recent: [
            {
              ...resolution,
              asked_at_ms: 3,
              durable: true,
              status: "answered",
            },
          ],
        },
        2,
      ),
    );
    fireEvent.click(screen.getByRole("button", { name: "1 more question" }));
    const staleCard = screen.getByRole("alert").closest("li");
    if (!staleCard) throw new Error("Expected the stale question card");
    expect(screen.getByRole("alert")).toHaveTextContent(
      /This question changed/,
    );
    expect(screen.queryByText(/Answered — confirmed/)).toBeNull();
    expect(
      within(staleCard).getByRole("button", { name: "Submit answer" }),
    ).toBeDisabled();
  });

  it("does not carry questions or answer drafts across a changed response root", async () => {
    const bus = installNativeBuddyBus([decisionsFrame()]);
    renderNativeBuddy(<BuddyNativeDecisions />);
    const choice = await screen.findByRole("radio", { name: "Yes" });
    fireEvent.click(choice);
    expect(choice).toBeChecked();
    await bus.push(
      decisionsFrame({ ...snapshot, project_root: "/other", questions: [] }, 2),
    );
    expect(screen.queryByText("Chat chat-a")).toBeNull();
    expect(screen.queryByRole("button", { name: "Submit answer" })).toBeNull();
  });

  it("renders nothing at all when there are no questions", async () => {
    const empty = decisionsFrame({ ...snapshot, questions: [] });
    installNativeBuddyBus([empty]);
    const view = renderNativeBuddy(<BuddyNativeDecisions />);
    await waitFor(() => {
      const projection = Object.values(
        view.store.getState().eventBus.byKey,
      ).find(({ frame } = {}) => frame?.topic === "buddy.decisions");
      expect(projection?.frame?.payload).toEqual(empty.payload);
      expect(projection?.ready).toBe(true);
    });
    expect(screen.queryByTestId("buddy-home-questions")).toBeNull();
    expect(
      screen.queryByRole("button", { name: "Refresh questions" }),
    ).toBeNull();
  });

  it("shows an error with a retry instead of an empty state when the topic is unavailable", async () => {
    const bus = installNativeBuddyBus([
      nativeBuddySnapshot("buddy.decisions", { status: "unavailable" }),
    ]);
    renderNativeBuddy(<BuddyNativeDecisions />);
    expect(await screen.findByText("Couldn't load questions.")).toBeTruthy();
    expect(screen.queryByText(/No pending questions/)).toBeNull();
    bus.setSnapshot(decisionsFrame({ ...snapshot, questions: [] }, 2));
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() =>
      expect(screen.queryByTestId("buddy-home-questions")).toBeNull(),
    );
    expect(bus.controls.at(-1)?.reset?.map(({ topic }) => topic)).toEqual([
      "buddy.decisions",
    ]);
    expect(bus.buddyRequests).toEqual([]);
  });

  it("does not retry an unavailable topic without user interaction", async () => {
    vi.useFakeTimers();
    const bus = installNativeBuddyBus(
      [nativeBuddySnapshot("buddy.decisions", { status: "busy" })],
      { heartbeat: true },
    );
    renderNativeBuddy(<BuddyNativeDecisions />);
    await vi.waitFor(() =>
      expect(screen.getByText("Couldn't load questions.")).toBeTruthy(),
    );
    await act(async () => vi.advanceTimersByTimeAsync(30_000));
    expect(screen.getByText("Couldn't load questions.")).toBeTruthy();
    expect(bus.controls).toHaveLength(1);
    expect(bus.buddyRequests).toEqual([]);
  });
});
