import React, {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { ArrowLeft, Bell, BellOff, SmilePlus, Users, X } from "lucide-react";
import { useAppSelector } from "../../hooks/useAppSelector";
import { usePaneSurfaceActive } from "../Workspace/PaneHeaderContext";
import { useDocumentVisible } from "./client";
import { useCapsForToolUse } from "../../hooks/useCapsForToolUse";
import { selectMessagesById } from "../Chat/Thread/selectors";
import type { ChatMessage } from "../../services/refact/types";
import { Markdown } from "../../components/Markdown";
import { Avatar, Button, IconButton, Popover } from "../../components/ui";
import {
  ReactionChips,
  ReactionPicker,
  useCollaborationContext,
  type CollaborationContextValue,
} from "./Collaboration";
import { AnchorSummary } from "./Anchors";
import { ReferencePicker, type Reference } from "./ReferencePicker";
import {
  referenceFromEventTarget,
  referenceMarkdown,
} from "./referenceMarkdown";
import {
  RUN_STATUS_LABELS,
  activeMentionQuery,
  findThread,
  formatTime,
  insertMention,
  isActiveRun,
  isAnchorLockError,
  liveMentions,
  mentionCandidates,
  quoteReply,
  replyRun,
  threadKey,
  typingActors,
  type MentionCandidate,
  type MentionQuery,
} from "./shared";
import {
  DEFAULT_TURN_CAP,
  type Anchor,
  type Reply,
  type Run,
  type RunMode,
  type Snapshot,
} from "./types";
import styles from "./ThreadPane.module.css";

export type ThreadPaneProps = {
  messageId: string;
  anchor: Anchor | null;
  /** Open with the Ask options revealed. */
  initialAsk?: boolean;
  /** Side by side with the transcript (else a take-over pane). */
  wide: boolean;
};

const MAX_TURN_CAP = 1000;
const NEAR_BOTTOM_PX = 48;
const MODES: { value: RunMode; label: string }[] = [
  { value: "independent", label: "Independent" },
  { value: "discussion", label: "Discussion" },
  { value: "consensus", label: "Consensus" },
];

function messageText(message: ChatMessage | undefined): string | null {
  if (!message) return null;
  const { content } = message as { content?: unknown };
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .map((part: unknown) => {
      if (typeof part !== "object" || part === null) return "";
      if ("text" in part && typeof part.text === "string") return part.text;
      if (
        "m_type" in part &&
        part.m_type === "text" &&
        "m_content" in part &&
        typeof part.m_content === "string"
      )
        return part.m_content;
      return "";
    })
    .filter(Boolean)
    .join("\n");
}

function errorText(error: unknown, fallback: string) {
  return error instanceof Error && error.message ? error.message : fallback;
}

export function ThreadPane(props: ThreadPaneProps) {
  const ctx = useCollaborationContext();
  if (!ctx?.snapshot) return null;
  return <ThreadPaneBody {...props} ctx={ctx} snapshot={ctx.snapshot} />;
}

type BodyProps = ThreadPaneProps & {
  ctx: CollaborationContextValue;
  snapshot: Snapshot;
};

function ThreadPaneBody({
  messageId,
  anchor,
  initialAsk = false,
  wide,
  ctx,
  snapshot,
}: BodyProps) {
  const key = threadKey(messageId, anchor);
  const thread = findThread(snapshot, messageId, anchor);
  const replies = useMemo(() => thread?.replies ?? [], [thread]);
  const anchorMessage = useAppSelector((state) =>
    selectMessagesById(state, ctx.chatId).find(
      (message) => message.message_id === messageId,
    ),
  );
  const anchorText = messageText(anchorMessage);
  const { usableModels, currentModel } = useCapsForToolUse();

  // Separate draft per discussion; survives switching threads, not reloads.
  const initial = ctx.drafts.get(key);
  const [text, setText] = useState(initial.text);
  const [picked, setPicked] = useState<MentionCandidate[]>(initial.mentions);
  // The anchor content the author saw when the draft began. It is stored
  // with the draft, so closing and reopening the pane keeps the re-review
  // guard when the same message id is edited meanwhile.
  const baseline = useRef<string | null>(
    initial.baseline ?? (initial.text ? anchorText : null),
  );
  const [changed, setChanged] = useState(false);
  const drafts = ctx.drafts;
  useEffect(() => {
    if (!text) baseline.current = null;
    else if (baseline.current === null) baseline.current = anchorText;
    drafts.set(key, { text, mentions: picked, baseline: baseline.current });
  }, [drafts, key, text, picked, anchorText]);

  const [askOpen, setAskOpen] = useState(initialAsk);
  const [models, setModels] = useState<string[]>(() =>
    currentModel ? [currentModel] : [],
  );
  const [mode, setMode] = useState<RunMode>("independent");
  const [turnCap, setTurnCap] = useState(DEFAULT_TURN_CAP);
  const [sending, setSending] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [query, setQuery] = useState<MentionQuery | null>(null);
  const [activeOption, setActiveOption] = useState(0);
  const candidates = useMemo(
    () => (query ? mentionCandidates(snapshot, query.query) : []),
    [query, snapshot],
  );
  const pickerOpen = query !== null && candidates.length > 0;
  const input = useRef<HTMLTextAreaElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const listboxId = React.useId();

  useEffect(() => {
    if (models.length === 0 && currentModel) setModels([currentModel]);
  }, [models.length, currentModel]);

  // Keyboard target: the thread composer, without scrolling the transcript.
  useEffect(() => {
    input.current?.focus({ preventScroll: true });
  }, []);

  // Separate scroll position per discussion.
  const scrollStore = ctx.drafts.scroll;
  useEffect(() => {
    const element = list.current;
    if (!element) return;
    const saved = scrollStore.get(key);
    element.scrollTop = saved ?? element.scrollHeight;
    return () => {
      scrollStore.set(key, element.scrollTop);
    };
  }, [scrollStore, key]);
  const seenCount = useRef(replies.length);
  useEffect(() => {
    const element = list.current;
    const grew = replies.length > seenCount.current;
    seenCount.current = replies.length;
    if (!element || !grew) return;
    const nearBottom =
      element.scrollHeight - element.scrollTop - element.clientHeight <
      NEAR_BOTTOM_PX * 4;
    if (nearBottom) element.scrollTop = element.scrollHeight;
  }, [replies.length]);

  // Replies are marked seen only while someone can actually read them: the
  // document is visible and this pane is active. The cursor moves through
  // the last rendered reply, never past it, and never marks other items.
  const send = ctx.send;
  const visible = useDocumentVisible();
  const surfaceActive = usePaneSurfaceActive();
  const seenThrough = useRef<string>();
  const threadId = thread?.id;
  const unread = thread?.unread ?? 0;
  const lastReplyId = replies.at(-1)?.id;
  useEffect(() => {
    if (!threadId || !lastReplyId || unread === 0) return;
    if (!visible || !surfaceActive) return;
    const marker = `${threadId}:${lastReplyId}`;
    if (seenThrough.current === marker) return;
    seenThrough.current = marker;
    send({
      type: "seen",
      thread_id: threadId,
      through_reply_id: lastReplyId,
    }).catch((error: unknown) => {
      seenThrough.current = undefined;
      setFailure(errorText(error, "Could not mark the thread as read."));
    });
  }, [send, threadId, lastReplyId, unread, visible, surfaceActive]);
  const markAllRead = useCallback(() => {
    if (!threadId) return;
    send({ type: "seen", thread_id: threadId, all: true }).catch(
      (error: unknown) =>
        setFailure(errorText(error, "Could not mark the thread as read.")),
    );
  }, [send, threadId]);

  const notePresence = ctx.notePresence;
  const updateText = useCallback(
    (next: string, caret: number) => {
      setText(next);
      setChanged(false);
      setQuery(activeMentionQuery(next, caret));
      setActiveOption(0);
      notePresence(messageId, next.length > 0);
    },
    [notePresence, messageId],
  );

  const insertAtCaret = useCallback(
    (snippet: string) => {
      const element = input.current;
      const start = element?.selectionStart ?? text.length;
      const end = element?.selectionEnd ?? text.length;
      const next = text.slice(0, start) + snippet + text.slice(end);
      updateText(next, start + snippet.length);
      window.requestAnimationFrame(() => {
        element?.focus({ preventScroll: true });
        element?.setSelectionRange(
          start + snippet.length,
          start + snippet.length,
        );
      });
    },
    [text, updateText],
  );

  const pick = useCallback(
    (candidate: MentionCandidate, at: MentionQuery | null) => {
      const caret = input.current?.selectionStart ?? text.length;
      const target = at ?? { start: caret, end: caret, query: "" };
      const result = insertMention(text, target, candidate);
      setPicked((previous) =>
        previous.some((entry) => entry.id === candidate.id)
          ? previous
          : [...previous, candidate],
      );
      updateText(result.text, result.caret);
      setQuery(null);
      window.requestAnimationFrame(() => {
        input.current?.focus({ preventScroll: true });
        input.current?.setSelectionRange(result.caret, result.caret);
      });
    },
    [text, updateText],
  );

  const onReference = useCallback(
    (ref: Reference) => {
      if (ref.kind === "member" || ref.kind === "agent") {
        pick(
          {
            id: ref.id,
            name: ref.label,
            kind: ref.kind === "agent" ? "agent" : "user",
          },
          null,
        );
        return;
      }
      insertAtCaret(referenceMarkdown(ref));
    },
    [pick, insertAtCaret],
  );

  const clearDraft = useCallback(() => {
    setText("");
    setPicked([]);
    setQuery(null);
    baseline.current = null;
    setChanged(false);
    notePresence(messageId, false);
  }, [notePresence, messageId]);

  const submit = useCallback(
    async (asking: boolean, reviewed = false) => {
      const body = text.trim();
      if (!body || sending) return;
      // The anchor changed after the draft began: require an explicit review.
      if (
        !reviewed &&
        baseline.current !== null &&
        anchorText !== null &&
        baseline.current !== anchorText
      ) {
        setChanged(true);
        return;
      }
      const mentions = liveMentions(text, picked);
      const people = mentions
        .filter((candidate) => candidate.kind === "user")
        .map((candidate) => candidate.id);
      const agents = mentions.filter((candidate) => candidate.kind === "agent");
      setFailure(undefined);
      if (agents.length > 1) {
        setFailure("Mention one existing agent per request.");
        return;
      }
      if (asking && agents.length > 0) {
        setFailure(
          `Ask agent starts new agents. To ask ${agents[0].name}, use Send reply to preview a request.`,
        );
        return;
      }
      if (asking && models.length === 0) {
        setFailure("Choose at least one model.");
        return;
      }
      setSending(true);
      try {
        if (agents.length === 1) {
          const sent = await ctx.requestAgent({
            recipient: agents[0],
            question: body,
            messageId,
            anchor,
            mentions: people,
          });
          if (sent) clearDraft();
          return;
        }
        await send({
          type: asking ? "ask" : "reply",
          message_id: messageId,
          body,
          mentions: people,
          ...(anchor ? { anchor } : {}),
          ...(asking
            ? {
                models,
                mode: models.length > 1 ? mode : "independent",
                turn_cap: turnCap,
              }
            : {}),
        });
        clearDraft();
        window.requestAnimationFrame(() => {
          const element = list.current;
          if (element) element.scrollTop = element.scrollHeight;
        });
      } catch (error) {
        setFailure(errorText(error, "The reply was not posted."));
      } finally {
        setSending(false);
      }
    },
    [
      text,
      sending,
      anchorText,
      picked,
      models,
      ctx,
      messageId,
      anchor,
      clearDraft,
      send,
      mode,
      turnCap,
    ],
  );

  const onComposerKeyDown = (
    event: React.KeyboardEvent<HTMLTextAreaElement>,
  ) => {
    if (event.nativeEvent.isComposing) return;
    if (pickerOpen) {
      if (event.key === "ArrowDown" || event.key === "ArrowUp") {
        event.preventDefault();
        const step = event.key === "ArrowDown" ? 1 : -1;
        setActiveOption(
          (index) => (index + step + candidates.length) % candidates.length,
        );
        return;
      }
      if (event.key === "Enter" || event.key === "Tab") {
        event.preventDefault();
        pick(candidates[activeOption], query);
        return;
      }
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        setQuery(null);
        return;
      }
    }
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      void submit(false);
    }
  };

  const typing = typingActors(snapshot, messageId, Date.now());
  const following = thread?.following ?? false;
  const close = ctx.close;

  return (
    <section
      aria-label="Thread"
      className={styles.pane}
      data-layout={wide ? "side" : "takeover"}
      onKeyDown={(event) => {
        if (event.key === "Escape" && !event.defaultPrevented) {
          event.preventDefault();
          close();
        }
      }}
    >
      <header className={styles.header}>
        <IconButton
          size="sm"
          variant="ghost"
          icon={wide ? X : ArrowLeft}
          aria-label="Close thread"
          title="Close thread (Esc)"
          onClick={close}
        />
        <h2 className={styles.title}>Thread</h2>
        <div className={styles.headerActions}>
          {thread && unread > 0 && (
            <Button size="sm" variant="ghost" onClick={markAllRead}>
              Mark thread read
            </Button>
          )}
          {thread && (
            <IconButton
              size="sm"
              variant="ghost"
              icon={following ? BellOff : Bell}
              aria-label={following ? "Unfollow thread" : "Follow thread"}
              aria-pressed={following}
              title={following ? "Unfollow thread" : "Follow thread"}
              onClick={() => {
                send({
                  type: "follow",
                  thread_id: thread.id,
                  following: !following,
                }).catch((error: unknown) =>
                  setFailure(errorText(error, "Could not update following.")),
                );
              }}
            />
          )}
          <Button
            size="sm"
            variant="ghost"
            leftIcon={Users}
            onClick={() => ctx.openTeam("home", { messageId })}
          >
            Team
          </Button>
        </div>
      </header>
      <div className={styles.anchor}>
        <span className={styles.anchorRole}>
          {anchorMessage?.role === "assistant" ? "Assistant" : "Message"}
        </span>
        <p className={styles.anchorText}>
          {anchorText === null
            ? "This message is outside the loaded history."
            : anchorText.trim() || "(no text)"}
        </p>
        {anchor && <AnchorSummary anchor={anchor} />}
      </div>

      <div ref={list} className={styles.replies}>
        {replies.length === 0 ? (
          <p className={styles.empty}>
            No replies yet. Discussion stays out of the main conversation.
          </p>
        ) : (
          replies.map((reply) => (
            <ReplyArticle
              key={reply.id}
              reply={reply}
              run={replyRun(snapshot, reply)}
              snapshot={snapshot}
              ctx={ctx}
              messageId={messageId}
              onFailure={setFailure}
            />
          ))
        )}
      </div>
      {typing.length > 0 && (
        <p role="status" className={styles.typing}>
          {typing.map((actor) => actor.name).join(", ")} typing…
        </p>
      )}
      <div className={styles.composer}>
        {changed && (
          <div role="alert" className={styles.warning}>
            <span>
              The message this thread is anchored to changed after you started
              writing. Review it above before sending.
            </span>
            <Button
              size="sm"
              variant="soft"
              onClick={() => {
                baseline.current = anchorText;
                drafts.set(key, {
                  text,
                  mentions: picked,
                  baseline: anchorText,
                });
                setChanged(false);
              }}
            >
              I reviewed it
            </Button>
          </div>
        )}
        {failure && (
          <div role="alert" className={styles.alert}>
            <span>{failure}</span>
            {isAnchorLockError(failure) && (
              <Button
                size="sm"
                variant="soft"
                onClick={() => ctx.branch(messageId)}
              >
                Branch from here
              </Button>
            )}
          </div>
        )}
        <div className={styles.inputWrap}>
          <textarea
            ref={input}
            className={styles.input}
            aria-label="Thread reply"
            placeholder="Reply… @ to mention"
            rows={3}
            value={text}
            disabled={sending}
            role="combobox"
            aria-autocomplete="list"
            aria-expanded={pickerOpen}
            aria-controls={pickerOpen ? listboxId : undefined}
            aria-activedescendant={
              pickerOpen ? `${listboxId}-${activeOption}` : undefined
            }
            onChange={(event) =>
              updateText(event.target.value, event.target.selectionStart)
            }
            onKeyDown={onComposerKeyDown}
            onBlur={() => notePresence(messageId, false)}
          />
          {pickerOpen && (
            <ul
              id={listboxId}
              role="listbox"
              aria-label="Mention"
              className={styles.mentions}
            >
              {candidates.map((candidate, index) => (
                <li
                  key={candidate.id}
                  id={`${listboxId}-${index}`}
                  role="option"
                  aria-selected={index === activeOption}
                  className={styles.mentionOption}
                  onMouseDown={(event) => {
                    event.preventDefault();
                    pick(candidate, query);
                  }}
                >
                  <Avatar
                    decorative
                    kind={candidate.kind === "agent" ? "agent" : "person"}
                    name={candidate.name}
                    size="xs"
                  />
                  <span>{candidate.name}</span>
                  <span className={styles.mentionKind}>
                    {candidate.kind === "agent" ? "agent" : "member"}
                  </span>
                </li>
              ))}
            </ul>
          )}
        </div>

        <div className={styles.actions}>
          <ReferencePicker
            snapshot={snapshot}
            chatId={ctx.chatId}
            messageId={messageId}
            onPick={onReference}
            disabled={sending}
          />
          <Button
            size="sm"
            variant="ghost"
            aria-expanded={askOpen}
            onClick={() => setAskOpen((open) => !open)}
          >
            Ask options
          </Button>
          <span className={styles.spacer} />
          <Button
            size="sm"
            variant="soft"
            disabled={!text.trim() || sending}
            onClick={() => void submit(true)}
            title="Start agents on the latest main conversation and this thread"
          >
            Ask agent
          </Button>
          <Button
            size="sm"
            variant="primary"
            loading={sending}
            disabled={!text.trim() || sending}
            onClick={() => void submit(false)}
          >
            Send reply
          </Button>
        </div>
        {askOpen && (
          <fieldset aria-label="Ask options" className={styles.askOptions}>
            <div role="group" aria-label="Models" className={styles.models}>
              {usableModels.length === 0 && (
                <span className={styles.muted}>No models available.</span>
              )}
              {usableModels.map((model) => (
                <label key={model} className={styles.option}>
                  <input
                    type="checkbox"
                    aria-label={model}
                    checked={models.includes(model)}
                    onChange={(event) =>
                      setModels((previous) =>
                        event.target.checked
                          ? [...previous, model]
                          : previous.filter((entry) => entry !== model),
                      )
                    }
                  />
                  <span>{model}</span>
                </label>
              ))}
            </div>
            <div role="radiogroup" aria-label="Mode" className={styles.modes}>
              {MODES.map((option) => (
                <label key={option.value} className={styles.option}>
                  <input
                    type="radio"
                    name={`${key}:mode`}
                    aria-label={option.label}
                    checked={mode === option.value}
                    onChange={() => setMode(option.value)}
                  />
                  <span>{option.label}</span>
                </label>
              ))}
            </div>
            <label className={styles.option}>
              <span>Turn limit</span>
              <input
                type="number"
                aria-label="Turn limit"
                className={styles.turnCap}
                min={1}
                max={MAX_TURN_CAP}
                value={turnCap}
                onChange={(event) => {
                  const value = Math.round(Number(event.target.value));
                  if (Number.isFinite(value))
                    setTurnCap(Math.min(MAX_TURN_CAP, Math.max(1, value)));
                }}
              />
            </label>
            <p className={styles.hint}>
              Agents start from the latest complete main conversation and this
              thread, in the current workspace with this chat’s tools and
              approvals. Their answers return here, not to the main chat.
            </p>
          </fieldset>
        )}
      </div>
    </section>
  );
}

function ReplyArticle({
  reply,
  run,
  snapshot,
  ctx,
  messageId,
  onFailure,
}: {
  reply: Reply;
  run: Run | undefined;
  snapshot: Snapshot;
  ctx: CollaborationContextValue;
  messageId: string;
  onFailure: (message: string) => void;
}) {
  const mine = useMemo(
    () =>
      new Set(
        snapshot.reactions
          .filter(
            (reaction) =>
              reaction.message_id === reply.id &&
              reaction.actor.id === snapshot.me.id,
          )
          .map((reaction) => reaction.emoji),
      ),
    [snapshot.reactions, snapshot.me.id, reply.id],
  );
  const question = reply.ask === true;
  const working = question && run !== undefined && isActiveRun(run);
  return (
    <article
      aria-label={`Reply from ${reply.author.name}`}
      className={styles.reply}
      data-kind={reply.author.kind}
    >
      <header className={styles.replyHeader}>
        <Avatar
          decorative
          kind={reply.author.kind === "agent" ? "agent" : "person"}
          name={reply.author.name}
          size="sm"
        />
        <span className={styles.author}>{reply.author.name}</span>
        {question && (
          <span className={styles.question}>
            Question{working && <span aria-label="working"> ⏳</span>}
          </span>
        )}
        <time
          className={styles.time}
          dateTime={new Date(reply.created_at_ms).toISOString()}
        >
          {formatTime(reply.created_at_ms)}
        </time>
      </header>
      <div
        className={styles.body}
        onClickCapture={(event) => {
          // In-chat references open here; anything else navigates normally.
          const ref = referenceFromEventTarget(event.target);
          if (!ref || ref.chatId !== ctx.chatId) return;
          if (ref.kind === "message") {
            event.preventDefault();
            event.stopPropagation();
            ctx.openThread(ref.id);
          } else if (ref.kind === "decision") {
            const decision = snapshot.decisions.find(
              (entry) => entry.id === ref.id,
            );
            event.preventDefault();
            event.stopPropagation();
            if (decision?.message_id) ctx.openThread(decision.message_id);
            else ctx.openTeam("decisions", { messageId });
          }
        }}
      >
        {/* Validated artifact cards and chips stay available; puzzle links
            and other interactivity stay off for shared text. */}
        <Markdown canHaveInteractiveElements={false} artifacts>
          {reply.body}
        </Markdown>
      </div>
      {question && run && (
        <RunCard
          run={run}
          snapshot={snapshot}
          ctx={ctx}
          onFailure={onFailure}
        />
      )}
      <footer className={styles.replyFooter}>
        <ReactionChips
          targetId={reply.id}
          snapshot={snapshot}
          send={ctx.send}
        />
        <Popover>
          <Popover.Trigger asChild>
            <IconButton
              size="sm"
              variant="ghost"
              icon={SmilePlus}
              aria-label="Add reaction"
            />
          </Popover.Trigger>
          <Popover.Content align="start" sideOffset={4}>
            <ReactionPicker
              mine={mine}
              onPick={(emoji) => {
                ctx
                  .send({
                    type: "react",
                    message_id: reply.id,
                    emoji,
                    add: !mine.has(emoji),
                  })
                  .catch((error: unknown) =>
                    onFailure(errorText(error, "The reaction was not saved.")),
                  );
              }}
            />
          </Popover.Content>
        </Popover>
        <Button
          size="sm"
          variant="ghost"
          disabled={!ctx.canQuote}
          title={
            ctx.canQuote
              ? "Quote into the main draft (does not send)"
              : "The main composer is not available"
          }
          onClick={() => ctx.quote(quoteReply(reply))}
        >
          Quote to draft
        </Button>
        <Button
          size="sm"
          variant="ghost"
          onClick={() =>
            ctx.openTeam("propose", { messageId, sources: [reply.id] })
          }
        >
          Propose decision
        </Button>
      </footer>
    </article>
  );
}

function RunCard({
  run,
  snapshot,
  ctx,
  onFailure,
}: {
  run: Run;
  snapshot: Snapshot;
  ctx: CollaborationContextValue;
  onFailure: (message: string) => void;
}) {
  const [busy, setBusy] = useState(false);
  const act = (command: { type: string; [key: string]: unknown }) => {
    setBusy(true);
    ctx
      .send(command)
      .catch((error: unknown) =>
        onFailure(errorText(error, "The action was not applied.")),
      )
      .finally(() => setBusy(false));
  };
  const active = isActiveRun(run);
  const approval = run.approval;
  const owner = approval
    ? snapshot.members.find((member) => member.id === approval.owner_id)
    : undefined;
  return (
    <div className={styles.run} data-status={run.status}>
      <div className={styles.runLine}>
        <span role="status" className={styles.runStatus}>
          {active && <span aria-hidden="true">⏳ </span>}
          {RUN_STATUS_LABELS[run.status]}
        </span>
        <span className={styles.runMeta}>
          {run.models.join(", ")}
          {run.models.length > 1 ? ` · ${run.mode}` : ""} · {run.turns}/
          {run.turn_cap} turns
        </span>
        {active && (
          <Button
            size="sm"
            variant="ghost"
            disabled={busy}
            onClick={() => act({ type: "cancel_run", run_id: run.id })}
            title="Stops the agents; effects already made stay"
          >
            Stop run
          </Button>
        )}
      </div>
      {run.detail && <p className={styles.runDetail}>{run.detail}</p>}
      {approval && active && (
        <div
          role="group"
          aria-label="Approval required"
          className={styles.approval}
        >
          <p className={styles.approvalText}>{approval.text}</p>
          {approval.owner_id === snapshot.me.id ? (
            <div className={styles.approvalActions}>
              <Button
                size="sm"
                variant="primary"
                disabled={busy}
                onClick={() =>
                  act({
                    type: "approve",
                    run_id: run.id,
                    approval_id: approval.id,
                  })
                }
              >
                Approve
              </Button>
              <Button
                size="sm"
                variant="danger"
                disabled={busy}
                onClick={() =>
                  act({
                    type: "deny",
                    run_id: run.id,
                    approval_id: approval.id,
                  })
                }
              >
                Deny
              </Button>
            </div>
          ) : (
            <div className={styles.approvalActions}>
              <span className={styles.muted}>
                Waiting for {owner?.name ?? "the requester"}
              </span>
              {approval.can_take_over && (
                <Button
                  size="sm"
                  variant="soft"
                  disabled={busy}
                  onClick={() =>
                    act({
                      type: "takeover",
                      run_id: run.id,
                      approval_id: approval.id,
                    })
                  }
                >
                  Take over
                </Button>
              )}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
