import { v4 as uuidv4 } from "uuid";
import { z } from "zod";
import type { AppStore, RootState } from "../../app/store";
import { submitQuestionResponse } from "../../services/refact/chatCommands";
import {
  getEventBusAccount,
  watchEventBusAccount,
} from "../../services/refact/eventBus/account";
import { selectBusAccessDenied } from "../../services/refact/eventBus/store";
import type {
  PendingQuestionSet,
  QuestionResponse,
} from "../../services/refact/types";
import { selectApiKey } from "../Config/configSlice";
import { selectPendingSubmissionIdentity } from "../Chat/PendingSubmission/state";
import { submitChatMessage, withFreshChat } from "../Chat/Thread/actions";
import { draftConnectionUsable } from "../Chat/Thread/draftSettings";
import {
  selectOpenThreadIds,
  selectRuntimeById,
  selectSubmittedChatId,
} from "../Chat/Thread/selectors";
import type { ChatThreadRuntime } from "../Chat/Thread/types";
import type { VoiceView } from "./VoiceControls";
import {
  QUESTION,
  QUESTION_CLOSED,
  startVoiceTransport,
  type VoiceOffer,
  type VoiceTransport,
  type VoiceTransportEvents,
} from "./voiceTransport";

const CREATE_TIMEOUT_MS = 30_000;
const TIMEOUT_MS = 5 * 60_000;
const MAX_CAPTION = 400;
const MAX_REPLY = 4000;
// The engine admits a spoken answer only while the chat waits on nothing else.
const VOICE_ANSWER = "voice-answer:";
type Result = Awaited<ReturnType<VoiceTransportEvents["task"]>>;
type Task = {
  text: string;
  resolve: (result: Result) => void;
  sent?: boolean;
  accepted?: boolean;
  submission?: { request: string; client: string };
  reply?: boolean;
  offer?: VoiceOffer;
  answering?: VoiceOffer;
};

type Snapshot = Pick<
  VoiceView,
  | "phase"
  | "muted"
  | "speakerMuted"
  | "elapsed"
  | "level"
  | "caption"
  | "error"
  | "paused"
> & {
  chatId?: string;
  task?: Task;
};

const idle: Snapshot = {
  phase: "idle",
  muted: false,
  speakerMuted: false,
  elapsed: 0,
  level: 0,
  paused: false,
};

// The engine runs "/" and "@" words as commands with the user's authority, so
// voice sends them only on a click. Unlike \s, Rust whitespace includes U+0085.
export function invokesCommand(text: string) {
  return /(^|[\s\u0085])[/@]/.test(text);
}

export function ordinaryChat(runtime: ChatThreadRuntime | null) {
  const thread = runtime?.thread;
  return Boolean(
    thread &&
      !thread.task_meta &&
      !thread.is_task_chat &&
      !thread.parent_id &&
      !thread.buddy_meta &&
      !thread.link_type &&
      (!thread.root_chat_id || thread.root_chat_id === thread.id),
  );
}

const APPROVAL = "agent-approval:";

function pendingQuestions(rt: ChatThreadRuntime | null | undefined) {
  return (
    rt?.thread.pending_questions?.filter((set) => set.status === "pending") ??
    []
  );
}

// Voice asks and answers only the chat's one waiting question; approval
// requests and several open question sets stay in Refact.
export function voiceQuestion(
  rt: ChatThreadRuntime | null | undefined,
): PendingQuestionSet | undefined {
  const pending = pendingQuestions(rt);
  return pending.length === 1 && !pending[0].tool_call_id.startsWith(APPROVAL)
    ? pending[0]
    : undefined;
}

function sameQuestion(set: PendingQuestionSet, offer?: VoiceOffer) {
  return (
    offer?.tool_call_id === set.tool_call_id &&
    offer.asked_at_ms === set.asked_at_ms
  );
}

function needsAttention(rt: ChatThreadRuntime) {
  return (
    rt.confirmation.pause ||
    rt.session_state === "paused" ||
    rt.session_state === "waiting_ide" ||
    (rt.session_state === "waiting_user_input" && !voiceQuestion(rt)) ||
    Boolean(rt.interruption) ||
    Boolean(rt.pythonApprovals && Object.keys(rt.pythonApprovals).length) ||
    Boolean(
      rt.thread.pending_questions?.some(
        (q) => q.status === "pending" && q.tool_call_id.startsWith(APPROVAL),
      ),
    )
  );
}

function revision(rt: ChatThreadRuntime) {
  return rt.settings_revision ?? rt.fresh_settings_revision;
}

export function canStart(state: RootState, chatId: string) {
  const rt = selectRuntimeById(state, chatId);
  return Boolean(
    rt &&
      ordinaryChat(rt) &&
      !rt.worker_resume_pending &&
      !rt.fresh_send_pending &&
      !rt.fresh_send_unknown &&
      !rt.draft_settings?.creating &&
      !rt.draft_settings?.unknown &&
      (rt.draft_settings ?? revision(rt)) &&
      draftConnectionUsable(state) &&
      !needsAttention(rt),
  );
}

type Message = ChatThreadRuntime["thread"]["messages"][number];

function clientId(message: Message) {
  return (
    message.extra?.client_message_id ??
    ("client_message_id" in message ? message.client_message_id : undefined)
  );
}

const spokenAnswer = z.object({
  type: z.literal("ask_questions_answer"),
  tool_call_id: z.string(),
  answers: z
    .array(z.object({ disposition: z.literal("custom"), answer: z.string() }))
    .min(1),
});

type UserMessage = Extract<Message, { role: "user" }>;

// The spoken words as the chat saved them: the message itself, or every answer
// to the question they replied to.
function submitted(message: UserMessage, task: Task) {
  if (!task.answering) return message.content === task.text;
  if (typeof message.content !== "string") return false;
  try {
    const saved = spokenAnswer.safeParse(JSON.parse(message.content));
    return (
      saved.success &&
      saved.data.tool_call_id === task.answering.tool_call_id &&
      saved.data.answers.every((answer) => answer.answer === task.text)
    );
  } catch {
    return false;
  }
}

// A confirmed command is saved expanded, not as the spoken text, so no answer
// can be matched to the request.
function rewritten(rt: ChatThreadRuntime, task: Task) {
  return rt.thread.messages.some(
    (message) =>
      message.role === "user" &&
      clientId(message) === task.submission?.client &&
      !submitted(message, task),
  );
}

export function reviewedReply(rt: ChatThreadRuntime | null, task: Task) {
  if (
    !rt ||
    !task.submission ||
    needsAttention(rt) ||
    rt.streaming ||
    rt.waiting_for_response ||
    (rt.session_state !== "completed" && rt.session_state !== "idle")
  )
    return;
  const messages = rt.thread.messages;
  let text: string | undefined;
  for (let i = messages.length - 1; i >= 0; i--) {
    const message = messages[i];
    if (message.role === "error") return;
    if (message.role === "user") {
      return clientId(message) === task.submission.client &&
        submitted(message, task)
        ? text
        : undefined;
    }
    if (message.role !== "assistant") continue;
    if (message.tool_calls?.length) {
      if (!text) return;
      continue;
    }
    if (
      text !== undefined ||
      !message.content?.trim() ||
      message.deferred_history_row === true ||
      message.deferred_output === true ||
      message.extra?._ui_only === true ||
      ("_ui_only" in message && message._ui_only === true) ||
      Boolean(message.summarization_tier) ||
      Boolean(message.compression) ||
      !["stop", "end_turn", "completed"].includes(message.finish_reason ?? "")
    )
      return;
    text = Array.from(message.content.slice(0, MAX_REPLY * 2))
      .slice(0, MAX_REPLY)
      .join("");
  }
  return;
}

// The waiting question is this request's result when the engine recorded the
// request as the start of the turn that asked it. Without that record, the
// request's row must come first and nothing but tool calls follow it up to the
// question: "other" once a later turn asked it, undefined while either row is
// not visible yet.
export function questionTurn(
  messages: Message[],
  client: string,
  set: PendingQuestionSet,
): "own" | "other" | undefined {
  if (set.turn_client === client) return "own";
  let asked = false;
  let later = false;
  for (let i = messages.length - 1; i >= 0; i--) {
    const message = messages[i];
    if (message.role === "user" && clientId(message) === client)
      return asked
        ? later || set.turn_client !== undefined
          ? "other"
          : "own"
        : undefined;
    if (!asked) {
      asked =
        message.role === "assistant" &&
        Boolean(
          message.tool_calls?.some((call) => call.id === set.tool_call_id),
        );
    } else if (
      message.role === "user" ||
      (message.role === "assistant" &&
        !message.tool_calls?.length &&
        ["stop", "end_turn", "completed"].includes(message.finish_reason ?? ""))
    ) {
      later = true;
    }
  }
  return;
}

function changed(previous?: string, next?: string) {
  return previous !== undefined && next !== undefined && previous !== next;
}

export class VoiceSession {
  private state = idle;
  private readonly listeners = new Set<() => void>();
  private active?: AbortController;
  private transport?: VoiceTransport;
  private focused?: string;
  private readonly partial = { user: "", assistant: "" };

  constructor(private readonly store: AppStore) {}

  snapshot = () => this.state;
  idleView = () => idle;
  owner = () => this.state.chatId;
  subscribe = (notify: () => void) => {
    this.listeners.add(notify);
    return () => this.listeners.delete(notify);
  };
  private patch(update: Partial<Snapshot>) {
    this.state = { ...this.state, ...update };
    for (const notify of this.listeners) notify();
  }

  end = () => {
    this.active?.abort();
    this.active = undefined;
    this.transport?.close();
    this.transport = undefined;
    this.partial.user = this.partial.assistant = "";
    this.state = idle;
    for (const notify of this.listeners) notify();
  };

  focus(chatId: string) {
    this.focused = chatId;
    this.syncPause();
    return () => {
      if (this.focused === chatId) {
        this.focused = undefined;
        this.syncPause();
      }
    };
  }

  private syncPause = () => {
    const chatId = this.owner();
    if (!chatId || !this.active) return;
    const rt = selectRuntimeById(this.store.getState(), chatId);
    const paused =
      document.hidden ||
      !rt ||
      needsAttention(rt) ||
      (this.focused !== chatId &&
        (!this.focused || this.focused !== rt.client_draft_id));
    if (paused === this.state.paused) return;
    if (paused) {
      this.transport?.setMicMuted(true);
      this.transport?.setSpeakerMuted(true);
      this.patch({ paused, muted: true, level: 0, caption: undefined });
    } else {
      this.transport?.setSpeakerMuted(this.state.speakerMuted);
      this.patch({ paused });
      this.advance();
    }
  };

  start = (id: string) => {
    const state = this.store.getState();
    if (
      this.active !== undefined ||
      !this.focused ||
      (this.focused !== id &&
        this.focused !== selectRuntimeById(state, id)?.client_draft_id) ||
      document.hidden ||
      !canStart(state, id)
    )
      return;
    const lifecycle = new AbortController();
    this.active = lifecycle;
    const { signal } = lifecycle;
    const initial = selectPendingSubmissionIdentity(state, id);
    const account = getEventBusAccount();
    let incarnation = initial.incarnation;
    let timer: number | undefined;
    let chatId = id;
    const inspect = () => {
      if (signal.aborted) return;
      const now = this.store.getState();
      const adopted = selectSubmittedChatId(now, chatId);
      if (
        !adopted ||
        !selectOpenThreadIds(now).includes(adopted) ||
        !draftConnectionUsable(now) ||
        getEventBusAccount() !== account
      ) {
        this.end();
        return;
      }
      chatId = adopted;
      const current = selectPendingSubmissionIdentity(now, chatId);
      const runtime = selectRuntimeById(now, chatId);
      if (
        !runtime ||
        !ordinaryChat(runtime) ||
        selectBusAccessDenied(now, { topic: "chat.thread", chat_id: chatId }) ||
        current.connection !== initial.connection ||
        changed(initial.engineInstanceId, current.engineInstanceId) ||
        changed(initial.busWorkerId, current.busWorkerId) ||
        changed(incarnation, current.incarnation) ||
        changed(incarnation, revision(runtime)?.split(".")[0])
      ) {
        this.end();
        return;
      }
      initial.engineInstanceId ??= current.engineInstanceId;
      initial.busWorkerId ??= current.busWorkerId;
      if (this.owner() !== chatId) this.patch({ chatId });
      this.syncPause();
      const { task } = this.state;
      if (task?.submission) {
        const request = task.submission.request;
        const receipt = runtime.submission_receipts?.[request];
        if (
          receipt?.state === "rejected" ||
          receipt?.state === "cancelled" ||
          runtime.command_acks?.[request]?.accepted === false ||
          rewritten(runtime, task) ||
          runtime.cancelled_command_ids?.includes(request)
        )
          task.resolve("unavailable");
      }
      this.advance();
    };
    const unwatch = watchEventBusAccount(inspect);
    const unsubscribe = this.store.subscribe(inspect);
    document.addEventListener("visibilitychange", this.syncPause, { signal });
    window.addEventListener("pagehide", this.end, { signal });
    signal.addEventListener(
      "abort",
      () => {
        window.clearInterval(timer);
        unwatch();
        unsubscribe();
      },
      { once: true },
    );
    const disconnected = (error: string) => {
      if (signal.aborted) return;
      this.end();
      this.patch({ chatId, phase: "disconnected", error });
    };
    const events: VoiceTransportEvents = {
      connected: () => {
        if (signal.aborted) return;
        const started = Date.now();
        this.patch({ phase: "listening" });
        timer = window.setInterval(
          () =>
            this.patch({ elapsed: Math.floor((Date.now() - started) / 1000) }),
          1000,
        );
      },
      level: (level, speaking) => {
        if (signal.aborted || this.state.paused) return;
        const phase = speaking ? "speaking" : "listening";
        if (phase !== this.state.phase || level !== this.state.level)
          this.patch({ level, phase });
      },
      transcript: (role, text, done) => {
        if (signal.aborted) return;
        this.partial[role] = done
          ? ""
          : (this.partial[role] + text).slice(-MAX_CAPTION);
        if (this.state.paused || (done && this.state.caption?.role !== role))
          return;
        this.patch({
          caption: done ? undefined : { role, text: this.partial[role] },
        });
      },
      disconnected,
      task: (text, abort, reply) =>
        new Promise<Result>((resolve) => {
          if (signal.aborted || abort.aborted || this.state.task) {
            resolve("unavailable");
            return;
          }
          const cancel = () => task.resolve("unavailable");
          const timeout = window.setTimeout(cancel, TIMEOUT_MS);
          const task: Task = {
            text,
            reply: reply !== undefined,
            offer: reply?.question,
            resolve: (value) => {
              window.clearTimeout(timeout);
              abort.removeEventListener("abort", cancel);
              signal.removeEventListener("abort", cancel);
              if (this.state.task?.resolve === task.resolve)
                this.patch({ task: undefined });
              resolve(value);
            },
          };
          signal.addEventListener("abort", cancel);
          abort.addEventListener("abort", cancel);
          this.patch({ task });
          this.advance();
        }),
    };
    this.patch({ ...idle, chatId, phase: "connecting", error: undefined });
    const connect = (targetId: string, rev: string) => {
      if (signal.aborted) return false;
      incarnation = rev.split(".")[0];
      inspect();
      if (this.active !== lifecycle || chatId !== targetId || this.state.paused)
        return false;
      this.transport = startVoiceTransport(
        this.store.getState().config,
        events,
        { chatId, revision: rev },
      );
      if (this.state.muted) this.transport.setMicMuted(true);
      return true;
    };
    const rt = selectRuntimeById(state, id);
    const rev = rt && revision(rt);
    if (rev) {
      if (!connect(id, rev)) this.end();
    } else {
      const create = new AbortController();
      const deadline = window.setTimeout(
        () => create.abort(),
        CREATE_TIMEOUT_MS,
      );
      void withFreshChat(this.store, id, connect, create.signal).then((ok) => {
        window.clearTimeout(deadline);
        if (!ok)
          disconnected(
            "Could not start voice in this chat. Check the connection and try again.",
          );
      });
    }
  };

  // Hands-free: send the spoken request once the chat accepts it, then hand its
  // finished answer back to voice. Both wait while voice is paused; pausing
  // after the handoff only mutes playback, the text is already on its way.
  private advance() {
    const { task, chatId, paused } = this.state;
    if (!task || !chatId || paused) return;
    if (!task.sent) {
      if (!invokesCommand(task.text)) this.send(task, chatId);
      return;
    }
    if (!task.submission) return;
    const rt = selectRuntimeById(this.store.getState(), chatId);
    // The chat stopped to ask something: voice asks it and the next spoken
    // request answers it.
    const asked =
      rt?.session_state === "waiting_user_input"
        ? voiceQuestion(rt)
        : undefined;
    if (asked && !sameQuestion(asked, task.answering)) {
      const client = task.submission.client;
      const turn = rt
        ? questionTurn(rt.thread.messages, client, asked)
        : undefined;
      if (turn === "own")
        task.resolve({
          text: QUESTION + asked.tool_call_id,
          clientMessageId: client,
        });
      else if (turn === "other") task.resolve("unavailable");
      return;
    }
    const text = reviewedReply(rt, task);
    if (text !== undefined)
      task.resolve({ text, clientMessageId: task.submission.client });
  }

  confirm(task: Task) {
    const { chatId, paused } = this.state;
    if (!chatId || paused || this.state.task !== task || task.sent) return;
    this.send(task, chatId);
  }

  private send(task: Task, chatId: string) {
    const state = this.store.getState();
    if (!canStart(state, chatId)) return;
    const rt = selectRuntimeById(state, chatId);
    const waiting = pendingQuestions(rt);
    if (waiting.length) {
      // Only a reply to the very question voice asked answers it; anything
      // else hears the waiting question first.
      const question = voiceQuestion(rt);
      if (task.reply && question && sameQuestion(question, task.offer))
        this.answer(task, chatId, question);
      else task.resolve(QUESTION + waiting[0].tool_call_id);
      return;
    }
    if (task.reply) {
      task.resolve(QUESTION_CLOSED);
      return;
    }
    const sent: Task = { ...task, sent: true };
    this.patch({ task: sent });
    void submitChatMessage(this.store, {
      chatId,
      content: task.text,
      priority: false,
      onRequestId: (request, client) => {
        sent.submission = { request, client };
      },
    }).then(
      (accepted) => {
        if (!accepted) {
          sent.resolve("unavailable");
          return;
        }
        sent.accepted = true;
        if (this.state.task === sent) this.patch({ task: sent });
      },
      () => sent.resolve("unavailable"),
    );
  }

  private answer(task: Task, chatId: string, question: PendingQuestionSet) {
    const request = VOICE_ANSWER + uuidv4();
    const sent: Task = {
      ...task,
      sent: true,
      answering: {
        tool_call_id: question.tool_call_id,
        asked_at_ms: question.asked_at_ms,
      },
      submission: { request, client: request },
    };
    this.patch({ task: sent });
    const response: QuestionResponse = {
      answers: question.questions.map(({ id }) => ({
        id,
        disposition: "custom" as const,
        answer: task.text,
      })),
      overall_comments: "",
    };
    const state = this.store.getState();
    void submitQuestionResponse(
      chatId,
      question.tool_call_id,
      question.asked_at_ms,
      response,
      request,
      state.config,
      selectApiKey(state) ?? undefined,
    ).then(
      () => {
        sent.accepted = true;
        if (this.state.task === sent) this.patch({ task: sent });
      },
      () => sent.resolve("unavailable"),
    );
  }

  mute = () => {
    if (this.state.paused) return;
    const muted = !this.state.muted;
    this.transport?.setMicMuted(muted);
    this.patch({ muted });
  };
  toggleSpeaker = () => {
    const speakerMuted = !this.state.speakerMuted;
    this.transport?.setSpeakerMuted(speakerMuted || this.state.paused);
    this.patch({ speakerMuted });
  };
  interrupt = () => this.transport?.interrupt();
}
