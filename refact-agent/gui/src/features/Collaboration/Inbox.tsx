import React, { useCallback, useEffect, useMemo, useState } from "react";
import classNames from "classnames";
import type { LucideIcon } from "lucide-react";
import {
  Activity,
  AtSign,
  Bell,
  Bot,
  CheckCheck,
  ClipboardList,
  Eye,
  FileWarning,
  Gavel,
  Handshake,
  History as HistoryIcon,
  MessageSquare,
  MessagesSquare,
  OctagonAlert,
  RefreshCw,
  Search,
  Send,
  ShieldAlert,
  Sparkles,
  Swords,
  Users,
  Vote,
} from "lucide-react";
import {
  Avatar,
  Badge,
  Button,
  EmptyState,
  ErrorState,
  Icon,
  LoadingState,
  SegmentedControl,
  StatusDot,
  Text,
} from "../../components/ui";
import type { BadgeTone, StatusDotStatus } from "../../components/ui";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useInternalNavigation } from "../../hooks/useInternalNavigation";
import { selectBusAccessDenied } from "../../services/refact/eventBus/store";
import {
  isBuddyChatLike,
  isInternalTraceChatLike,
  type ChatHistoryItem,
} from "../History/historySlice";
import {
  AgentSearch,
  DirectoryFooter,
  PageFooter,
  useAgentDirectory,
  usePage,
} from "./AgentList";
import { useCollaborationInbox, useInboxMarkRead } from "./client";
import {
  PRESENCE_TTL_MS,
  TYPING_TTL_MS,
  runPresentation,
  type CollaborationProps,
} from "./shared";
import type {
  Actor,
  Agent,
  Anchor,
  Assignment,
  Decision,
  InboxItem,
  Presence,
  Question,
  Reply,
  Snapshot,
  Thread,
} from "./types";
import styles from "./Inbox.module.css";

const PRESENCE_TICK_MS = 2_000;
const LIST_TICK_MS = 30_000;
/** A cross-chat jump that has not landed within this window is dropped. */
const JUMP_TTL_MS = 60_000;
const EXPERT_LIMIT = 8;
const EVIDENCE_LIMIT = 3;
const FILE_PREVIEW_LIMIT = 3;

export type InboxProps = CollaborationProps & { view: string };
type ChatIndex = Record<string, ChatHistoryItem>;
type Command = Parameters<CollaborationProps["send"]>[0];

// ---------------------------------------------------------------------------
// Cross-chat jump handoff
// ---------------------------------------------------------------------------

interface ThreadTarget {
  messageId: string;
  anchor: Anchor | null;
}

type Resolution =
  | { ok: true; anchor: Anchor | null }
  | { ok: false; error: string };

const THREAD_GONE =
  "That thread is not available to you in this chat any more.";

/**
 * The exact thread an inbox item points at. Items without a thread id are
 * message-level and open the message's own (plain) discussion. A thread id
 * that is missing from this member's snapshot, or that hangs off another
 * message, never falls back to a different thread.
 */
function resolveThread(
  snapshot: Snapshot,
  messageId: string,
  threadId: string | null,
): Resolution {
  if (!threadId) return { ok: true, anchor: null };
  const thread = snapshot.threads.find((entry) => entry.id === threadId);
  if (!thread || thread.message_id !== messageId)
    return { ok: false, error: THREAD_GONE };
  return { ok: true, anchor: thread.anchor ?? null };
}

function openAt(
  openThread: CollaborationProps["openThread"],
  target: ThreadTarget,
): void {
  if (target.anchor) openThread(target.messageId, target.anchor);
  else openThread(target.messageId);
}

interface PendingJump {
  accountId: string;
  chatId: string;
  messageId: string;
  threadId: string | null;
  /** Unread inbox item to mark read once the exact thread opened. */
  itemId: string | null;
  queuedAtMs: number;
}

let pendingJump: PendingJump | null = null;

function queueJump(jump: PendingJump): void {
  pendingJump = jump;
}

function dropJump(chatId: string): void {
  if (pendingJump?.chatId === chatId) pendingJump = null;
}

function takeJump(
  chatId: string,
  accountId: string,
  nowMs: number,
  ready: boolean,
): PendingJump | null {
  const jump = pendingJump;
  if (!jump) return null;
  if (jump.accountId !== accountId || nowMs - jump.queuedAtMs > JUMP_TTL_MS) {
    pendingJump = null;
    return null;
  }
  if (jump.chatId !== chatId || !ready) return null;
  pendingJump = null;
  return jump;
}

/**
 * Finishes a jump started from the inbox, catch-up or expert views in another
 * chat. It waits for this chat's own collaboration snapshot, resolves the
 * exact thread there (anchor included) and only then opens it and marks the
 * inbox item read. A thread this member cannot see is reported, never
 * replaced by another thread, and leaves the item unread. The pending target
 * is single-use, bound to the account that queued it (an identity switch
 * drops it) and expires when the access-checked navigation does not land.
 * Returns the failure to show, if any.
 */
// eslint-disable-next-line react-refresh/only-export-components
export function useInboxJumpConsumer(
  chatId: string,
  accountId: string,
  openThread: CollaborationProps["openThread"],
  snapshot?: Snapshot,
): string | null {
  const markRead = useInboxMarkRead();
  const [failure, setFailure] = useState<string | null>(null);
  useEffect(() => {
    if (!chatId || !accountId) return;
    const ready =
      snapshot !== undefined &&
      snapshot.chat_id === chatId &&
      snapshot.me.id === accountId;
    const jump = takeJump(chatId, accountId, Date.now(), ready);
    if (!jump || !snapshot) return;
    const resolved = resolveThread(snapshot, jump.messageId, jump.threadId);
    if (!resolved.ok) {
      setFailure(resolved.error);
      return;
    }
    setFailure(null);
    openAt(openThread, { messageId: jump.messageId, anchor: resolved.anchor });
    if (jump.itemId)
      markRead(chatId, jump.itemId).catch((cause: unknown) =>
        setFailure(errorText(cause)),
      );
  }, [accountId, chatId, markRead, openThread, snapshot]);
  return failure;
}

interface JumpRequest {
  chatId: string;
  messageId: string;
  threadId: string | null;
  itemId: string | null;
}

function useJump(
  snapshot: Snapshot,
  openThread: CollaborationProps["openThread"],
) {
  const navigation = useInternalNavigation({ scope: snapshot.chat_id });
  const markRead = useInboxMarkRead();
  const { navigate } = navigation;
  const chatId = snapshot.chat_id;
  const accountId = snapshot.me.id;

  const openChat = useCallback(
    (targetChatId: string) =>
      navigate(`refact://chat/${targetChatId}`, { chatId }),
    [chatId, navigate],
  );

  /**
   * Opens the exact thread behind an inbox item, here or in another chat the
   * member can open, and marks the item read only after that succeeded.
   * Throws when the exact thread is not available in this chat.
   */
  const jump = useCallback(
    async (request: JumpRequest): Promise<boolean> => {
      if (request.chatId === chatId) {
        const resolved = resolveThread(
          snapshot,
          request.messageId,
          request.threadId,
        );
        if (!resolved.ok) throw new Error(resolved.error);
        openAt(openThread, {
          messageId: request.messageId,
          anchor: resolved.anchor,
        });
        if (request.itemId) await markRead(chatId, request.itemId);
        return true;
      }
      queueJump({
        accountId,
        chatId: request.chatId,
        messageId: request.messageId,
        threadId: request.threadId,
        itemId: request.itemId,
        queuedAtMs: Date.now(),
      });
      const opened = await openChat(request.chatId);
      if (!opened) dropJump(request.chatId);
      return opened;
    },
    [accountId, chatId, markRead, openChat, openThread, snapshot],
  );

  return {
    jump,
    openChat,
    navigating: navigation.pending,
    navigationError: navigation.error,
  };
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

function useNow(tickMs: number): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), tickMs);
    return () => clearInterval(id);
  }, [tickMs]);
  return now;
}

function ago(atMs: number, nowMs: number): string {
  const seconds = Math.max(0, Math.round((nowMs - atMs) / 1000));
  if (seconds < 10) return "just now";
  if (seconds < 60) return `${seconds}s ago`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h ago`;
  return `${Math.floor(hours / 24)}d ago`;
}

function clock(atMs: number): string {
  return new Date(atMs).toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function isoTime(atMs: number): string {
  return new Date(atMs).toISOString();
}

function excerpt(text: string, max = 96): string {
  const flat = text.replace(/\s+/gu, " ").trim();
  return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat;
}

function plural(count: number, one: string, many = `${one}s`): string {
  return `${count} ${count === 1 ? one : many}`;
}

function humanize(value: string): string {
  const spaced = value.replace(/[_-]+/gu, " ").trim();
  if (!spaced) return "Update";
  return spaced.charAt(0).toUpperCase() + spaced.slice(1);
}

function shortId(id: string): string {
  return id.length > 8 ? id.slice(0, 8) : id;
}

function errorText(cause: unknown): string {
  if (cause instanceof Error) return cause.message;
  if (typeof cause === "string") return cause;
  if (
    typeof cause === "object" &&
    cause !== null &&
    "error" in cause &&
    typeof cause.error === "string"
  )
    return cause.error;
  return "The request failed.";
}

function hasVoted(question: Question, accountId: string): boolean {
  return Object.prototype.hasOwnProperty.call(question.votes, accountId);
}

function voteTally(question: Question): string {
  const counts = question.options.map(() => 0);
  for (const option of Object.values(question.votes)) {
    if (option >= 0 && option < counts.length) counts[option] += 1;
  }
  return question.options
    .map((option, index) => `${option}: ${counts[index]}`)
    .join(" · ");
}

function sortedReplies(thread: Thread): Reply[] {
  return [...thread.replies].sort(
    (a, b) => a.created_at_ms - b.created_at_ms || a.id.localeCompare(b.id),
  );
}

function anchorText(anchor: Anchor): string {
  return `${anchor.kind} · ${anchor.resource} @ ${anchor.revision} · ${anchor.selection}`;
}

function threadLabel(thread: Thread): string {
  if (thread.anchor) {
    const target = thread.anchor.selection || thread.anchor.resource;
    return `${humanize(thread.anchor.kind)} · ${excerpt(target, 60)}`;
  }
  const first = sortedReplies(thread)[0] as Reply | undefined;
  return first
    ? excerpt(first.body, 60)
    : `Message ${shortId(thread.message_id)}`;
}

function lastReplyAt(thread: Thread): number {
  let latest = 0;
  for (const reply of thread.replies)
    latest = Math.max(latest, reply.created_at_ms);
  return latest;
}

function chatLabel(chats: ChatIndex, chatId: string, currentId: string) {
  if (chatId === currentId) return "This chat";
  const entry = chats[chatId] as ChatHistoryItem | undefined;
  if (!entry) return "Another chat";
  if (entry.title) return entry.title;
  if (entry.alias) return entry.alias;
  return "Untitled chat";
}

function sourceChatName(chats: ChatIndex, chatId: string): string {
  const entry = chats[chatId] as ChatHistoryItem | undefined;
  if (entry?.alias) return entry.alias;
  if (entry?.title) return entry.title;
  return chatId;
}

function useChatIndex(): ChatIndex {
  return useAppSelector((state) => state.history.chats);
}

/** Chats whose live projection the event bus has refused for this account. */
function useDeniedChats(chatIds: readonly string[]): ReadonlySet<string> {
  const key = useAppSelector((state) =>
    chatIds
      .filter((chatId) =>
        selectBusAccessDenied(state, { topic: "chat.thread", chat_id: chatId }),
      )
      .join("\n"),
  );
  return useMemo(() => new Set(key ? key.split("\n") : []), [key]);
}

function useBusy() {
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const run = useCallback(
    async (key: string, action: () => Promise<unknown>) => {
      setBusy(key);
      setError(null);
      try {
        await action();
      } catch (cause) {
        setError(errorText(cause));
      } finally {
        setBusy(null);
      }
    },
    [],
  );
  return { busy, error, run };
}

function InlineError({ message }: { message: string | null }) {
  if (!message) return null;
  return (
    <Text as="p" size="1" color="red" role="alert" className={styles.error}>
      {message}
    </Text>
  );
}

/** Status label; Inbox.module.css keeps its text at AA in both themes. */
function Tag({ tone, children }: { tone: BadgeTone; children: string }) {
  return (
    <Badge tone={tone} size="xs" data-tone={tone} className={styles.tag}>
      {children}
    </Badge>
  );
}

// ---------------------------------------------------------------------------
// Inbox ordering and access
// ---------------------------------------------------------------------------

interface KindMeta {
  label: string;
  icon: LucideIcon;
  rank: number;
  tone: BadgeTone;
}

const KIND_META: Partial<Record<string, KindMeta>> = {
  blocker: { label: "Blocker", icon: OctagonAlert, rank: 0, tone: "danger" },
  approval: { label: "Approval", icon: ShieldAlert, rank: 0, tone: "danger" },
  challenge: { label: "Challenge", icon: Swords, rank: 1, tone: "warning" },
  assignment: {
    label: "Assignment",
    icon: ClipboardList,
    rank: 1,
    tone: "accent",
  },
  review: { label: "Review", icon: Eye, rank: 1, tone: "accent" },
  handoff: { label: "Handoff", icon: Handshake, rank: 1, tone: "accent" },
  request: { label: "Request", icon: Send, rank: 1, tone: "accent" },
  question: { label: "Question", icon: Vote, rank: 1, tone: "accent" },
  mention: { label: "Mention", icon: AtSign, rank: 2, tone: "accent" },
  decision_proposed: {
    label: "Decision proposed",
    icon: Gavel,
    rank: 2,
    tone: "default",
  },
  assignment_response: {
    label: "Response",
    icon: ClipboardList,
    rank: 3,
    tone: "muted",
  },
  question_resolved: {
    label: "Question resolved",
    icon: Vote,
    rank: 3,
    tone: "muted",
  },
  decision_resolved: {
    label: "Decision resolved",
    icon: Gavel,
    rank: 3,
    tone: "muted",
  },
  reply: { label: "Reply", icon: MessageSquare, rank: 3, tone: "muted" },
};

function kindMeta(kind: string): KindMeta {
  return (
    KIND_META[kind] ?? {
      label: humanize(kind),
      icon: Bell,
      rank: 4,
      tone: "muted",
    }
  );
}

/** Dedupe reconnect copies; unread blockers first, newest first within. */
function orderInbox(items: readonly InboxItem[]): InboxItem[] {
  const unique = new Map<string, InboxItem>();
  for (const item of items) {
    const known = unique.get(item.id);
    unique.set(
      item.id,
      known ? { ...known, read: known.read || item.read } : item,
    );
  }
  return [...unique.values()].sort(
    (a, b) =>
      Number(a.read) - Number(b.read) ||
      kindMeta(a.kind).rank - kindMeta(b.kind).rank ||
      b.created_at_ms - a.created_at_ms ||
      a.id.localeCompare(b.id),
  );
}

/**
 * The account-scoped inbox, deduplicated and ordered, minus items whose chat
 * the event bus has since refused for this account (revoked access).
 */
function useAuthorizedInbox(chatId: string) {
  const inbox = useCollaborationInbox(chatId);
  const chatIds = useMemo(
    () => [...new Set(inbox.items.map((item) => item.chat_id))].sort(),
    [inbox.items],
  );
  const denied = useDeniedChats(chatIds);
  const items = useMemo(
    () => orderInbox(inbox.items).filter((item) => !denied.has(item.chat_id)),
    [denied, inbox.items],
  );
  return { ...inbox, items };
}

// ---------------------------------------------------------------------------
// Inbox view
// ---------------------------------------------------------------------------

function InboxView({ snapshot, send, openThread }: InboxProps) {
  const inbox = useAuthorizedInbox(snapshot.chat_id);
  const markRead = useInboxMarkRead();
  const chats = useChatIndex();
  const now = useNow(LIST_TICK_MS);
  const { jump, navigating, navigationError } = useJump(snapshot, openThread);
  const { busy, error, run } = useBusy();
  const [filter, setFilter] = useState("unread");
  const [scope, setScope] = useState("all");
  const { refresh } = inbox;
  const fresh = !inbox.loading && !inbox.error;

  const visible = inbox.items.filter(
    (item) =>
      (filter === "all" || !item.read) &&
      (scope === "all" || item.chat_id === snapshot.chat_id),
  );
  const unread = inbox.items.filter((item) => !item.read).length;
  const visibleUnread = visible.filter((item) => !item.read);
  const disabled = busy !== null || navigating;

  const openItem = (item: InboxItem) =>
    run(item.id, () =>
      jump({
        chatId: item.chat_id,
        messageId: item.message_id,
        threadId: item.thread_id ?? null,
        itemId: item.read ? null : item.id,
      }),
    );

  const readItem = (item: InboxItem) =>
    run(item.id, () => markRead(item.chat_id, item.id));

  const readAll = () =>
    run("all", async () => {
      for (const item of visibleUnread) await markRead(item.chat_id, item.id);
    });

  const threads = snapshot.threads
    .filter((thread) => thread.following || thread.unread > 0)
    .sort(
      (a, b) =>
        b.unread - a.unread ||
        lastReplyAt(b) - lastReplyAt(a) ||
        a.id.localeCompare(b.id),
    );

  return (
    <section aria-label="Inbox" className={styles.view}>
      <header className={styles.header}>
        <div className={styles.headerTitle}>
          <Icon icon={Bell} size="sm" tone="muted" />
          <Text as="h3" size="3" weight="medium">
            Inbox
          </Text>
          {fresh || unread > 0 ? (
            <Tag tone={unread > 0 ? "accent" : "muted"}>
              {`${unread} unread`}
            </Tag>
          ) : null}
        </div>
        <div className={styles.headerActions}>
          <Button
            size="sm"
            variant="ghost"
            leftIcon={RefreshCw}
            aria-label="Refresh inbox"
            onClick={refresh}
            disabled={inbox.loading}
          >
            Refresh
          </Button>
          <Button
            size="sm"
            variant="soft"
            leftIcon={CheckCheck}
            onClick={() => void readAll()}
            disabled={disabled || visibleUnread.length === 0}
          >
            Mark all read
          </Button>
        </div>
      </header>
      <div className={styles.filters}>
        <SegmentedControl
          aria-label="Inbox filter"
          size="sm"
          layout="content"
          value={filter}
          onValueChange={setFilter}
          options={[
            { value: "unread", label: "Unread" },
            { value: "all", label: "All" },
          ]}
        />
        <SegmentedControl
          aria-label="Inbox scope"
          size="sm"
          layout="content"
          value={scope}
          onValueChange={setScope}
          options={[
            { value: "all", label: "All chats" },
            { value: "chat", label: "This chat" },
          ]}
        />
      </div>
      <InlineError message={error ?? navigationError} />
      {inbox.error ? (
        <ErrorState
          title="Inbox unavailable"
          description={inbox.error}
          retry={
            <Button size="sm" variant="soft" onClick={refresh}>
              Retry
            </Button>
          }
        />
      ) : null}
      {visible.length > 0 ? (
        <ul aria-label="Inbox items" className={styles.list}>
          {visible.map((item) => (
            <InboxRow
              key={item.id}
              item={item}
              where={chatLabel(chats, item.chat_id, snapshot.chat_id)}
              now={now}
              busy={busy === item.id}
              disabled={disabled}
              onOpen={() => void openItem(item)}
              onRead={() => void readItem(item)}
            />
          ))}
        </ul>
      ) : inbox.loading ? (
        <LoadingState label="Loading inbox" />
      ) : fresh ? (
        <EmptyState
          icon={CheckCheck}
          title={filter === "unread" ? "No unread items" : "Inbox is empty"}
          description="Mentions, assignments, approvals, questions and decisions addressed to you appear here."
        />
      ) : null}
      <ThreadFollows
        threads={threads}
        send={send}
        openThread={openThread}
        now={now}
      />
    </section>
  );
}

function InboxRow({
  item,
  where,
  now,
  busy,
  disabled,
  onOpen,
  onRead,
}: {
  item: InboxItem;
  where: string;
  now: number;
  busy: boolean;
  disabled: boolean;
  onOpen: () => void;
  onRead: () => void;
}) {
  const meta = kindMeta(item.kind);
  return (
    <li
      className={classNames(styles.row, !item.read && styles.unread)}
      data-kind={item.kind}
    >
      <span className={styles.rowIcon}>
        <Icon
          icon={meta.icon}
          size="sm"
          tone={meta.rank === 0 ? "danger" : "muted"}
        />
      </span>
      <div className={styles.rowMain}>
        <Text
          as="p"
          size="2"
          weight={item.read ? "regular" : "medium"}
          className={styles.rowTitle}
        >
          {item.read ? null : <span className={styles.srOnly}>Unread: </span>}
          {item.title}
        </Text>
        <div className={styles.meta}>
          <Tag tone={meta.tone}>{meta.label}</Tag>
          <Text size="1" color="gray">
            {where}
          </Text>
          <Text size="1" color="gray">
            <time dateTime={isoTime(item.created_at_ms)}>
              {ago(item.created_at_ms, now)}
            </time>
          </Text>
        </div>
      </div>
      <div className={styles.rowActions}>
        <Button
          size="sm"
          variant="soft"
          aria-label={`Open: ${item.title}`}
          loading={busy}
          disabled={disabled}
          onClick={onOpen}
        >
          Open
        </Button>
        {item.read ? null : (
          <Button
            size="sm"
            variant="ghost"
            aria-label={`Mark read: ${item.title}`}
            disabled={disabled}
            onClick={onRead}
          >
            Mark read
          </Button>
        )}
      </div>
    </li>
  );
}

function ThreadFollows({
  threads,
  send,
  openThread,
  now,
}: {
  threads: Thread[];
  send: CollaborationProps["send"];
  openThread: CollaborationProps["openThread"];
  now: number;
}) {
  const { busy, error, run } = useBusy();
  if (threads.length === 0) return null;
  const command = (key: string, cmd: Command) => run(key, () => send(cmd));
  return (
    <section
      aria-label="Followed and unread threads"
      className={styles.section}
    >
      <Text as="h4" size="2" weight="medium" className={styles.sectionTitle}>
        Threads in this chat
      </Text>
      <InlineError message={error} />
      <ul className={styles.list}>
        {threads.map((thread) => {
          const label = threadLabel(thread);
          const replies = sortedReplies(thread);
          const latest = replies[replies.length - 1] as Reply | undefined;
          return (
            <li
              key={thread.id}
              className={classNames(
                styles.row,
                thread.unread > 0 && styles.unread,
              )}
            >
              <span className={styles.rowIcon}>
                <Icon icon={MessagesSquare} size="sm" tone="muted" />
              </span>
              <div className={styles.rowMain}>
                <Text as="p" size="2" className={styles.rowTitle}>
                  {label}
                </Text>
                <div className={styles.meta}>
                  {thread.unread > 0 ? (
                    <Tag tone="accent">{`${thread.unread} unread`}</Tag>
                  ) : null}
                  {thread.following ? <Tag tone="muted">Following</Tag> : null}
                  {latest ? (
                    <Text size="1" color="gray">
                      {`${latest.author.name} · ${ago(
                        latest.created_at_ms,
                        now,
                      )}`}
                    </Text>
                  ) : null}
                </div>
              </div>
              <div className={styles.rowActions}>
                <Button
                  size="sm"
                  variant="soft"
                  aria-label={`Open thread: ${label}`}
                  onClick={() =>
                    openThread(thread.message_id, thread.anchor ?? undefined)
                  }
                >
                  Open
                </Button>
                {thread.unread > 0 ? (
                  <Button
                    size="sm"
                    variant="ghost"
                    aria-label={`Mark seen: ${label}`}
                    disabled={busy !== null}
                    onClick={() =>
                      void command(`seen:${thread.id}`, {
                        type: "seen",
                        thread_id: thread.id,
                        all: true,
                      })
                    }
                  >
                    Mark seen
                  </Button>
                ) : null}
                <Button
                  size="sm"
                  variant="ghost"
                  aria-label={`${
                    thread.following ? "Unfollow" : "Follow"
                  } thread: ${label}`}
                  disabled={busy !== null}
                  onClick={() =>
                    void command(`follow:${thread.id}`, {
                      type: "follow",
                      thread_id: thread.id,
                      following: !thread.following,
                    })
                  }
                >
                  {thread.following ? "Unfollow" : "Follow"}
                </Button>
              </div>
            </li>
          );
        })}
      </ul>
    </section>
  );
}

// ---------------------------------------------------------------------------
// Catch up
// ---------------------------------------------------------------------------

interface RecapEntry {
  key: string;
  label: string;
  tone: BadgeTone;
  title: string;
  detail: string | null;
  /** Exact thread to open; null when it cannot be resolved for this member. */
  target: ThreadTarget | null;
  atMs: number | null;
}

interface Recap {
  sinceMs: number | null;
  newReplies: number;
  blockers: RecapEntry[];
  disagreements: RecapEntry[];
  decisions: RecapEntry[];
  work: RecapEntry[];
  threads: RecapEntry[];
  forYou: RecapEntry[];
  otherChatsUnread: number;
  unreadThreadIds: string[];
  unreadItems: InboxItem[];
}

function threadTarget(thread: Thread): ThreadTarget {
  return { messageId: thread.message_id, anchor: thread.anchor ?? null };
}

function plainTarget(messageId: string): ThreadTarget {
  return { messageId, anchor: null };
}

/** An assignment made on an artifact opens that artifact's thread. */
function assignmentTarget(assignment: Assignment): ThreadTarget {
  return {
    messageId: assignment.message_id,
    anchor: assignment.anchor ?? null,
  };
}

/**
 * A decision opens the one thread on its message that holds the replies it
 * cites; with no or several such threads it opens the message itself rather
 * than guessing an artifact thread.
 */
function decisionTarget(snapshot: Snapshot, decision: Decision): ThreadTarget {
  const cited = new Set(decision.sources);
  const homes = snapshot.threads.filter(
    (thread) =>
      thread.message_id === decision.message_id &&
      thread.replies.some((reply) => cited.has(reply.id)),
  );
  return homes.length === 1
    ? threadTarget(homes[0])
    : plainTarget(decision.message_id);
}

function actorNames(snapshot: Snapshot): Map<string, string> {
  const names = new Map<string, string>();
  const note = (actor: Actor) => {
    names.set(actor.id, actor.name);
  };
  snapshot.members.forEach(note);
  for (const agent of snapshot.agents) names.set(agent.id, agent.name);
  for (const thread of snapshot.threads)
    for (const reply of thread.replies) note(reply.author);
  return names;
}

function decisionTone(status: string): BadgeTone {
  if (status === "accepted") return "success";
  if (status === "rejected") return "danger";
  if (status === "superseded") return "muted";
  return "accent";
}

function answerText(question: Question): string {
  const result = question.result;
  if (typeof result === "number" && result >= 0) {
    const option = question.options[result] as string | undefined;
    if (option !== undefined) return `Result: ${option}`;
  }
  return voteTally(question);
}

function byRecency(a: RecapEntry, b: RecapEntry): number {
  const left = a.atMs ?? Number.POSITIVE_INFINITY;
  const right = b.atMs ?? Number.POSITIVE_INFINITY;
  if (left !== right) return right > left ? 1 : -1;
  return a.key.localeCompare(b.key);
}

function freshReplies(thread: Thread): Reply[] {
  const replies = sortedReplies(thread);
  return replies.slice(Math.max(0, replies.length - thread.unread));
}

/**
 * Deterministic, member-specific catch-up built only from this member's
 * authorized snapshot and inbox: "since" is the oldest reply or inbox item
 * still unread for them, so it moves only when they mark things seen.
 */
function buildRecap(snapshot: Snapshot, items: readonly InboxItem[]): Recap {
  const me = snapshot.me.id;
  const names = actorNames(snapshot);
  const threadById = new Map(snapshot.threads.map((t) => [t.id, t]));
  const unreadThreads = snapshot.threads.filter((thread) => thread.unread > 0);
  const unreadThreadIds = new Set(unreadThreads.map((thread) => thread.id));
  const unreadItems = items.filter(
    (item) => !item.read && item.chat_id === snapshot.chat_id,
  );
  const otherChatsUnread = items.filter(
    (item) => !item.read && item.chat_id !== snapshot.chat_id,
  ).length;

  const stamps = unreadItems.map((item) => item.created_at_ms);
  let newReplies = 0;
  for (const thread of unreadThreads) {
    for (const reply of freshReplies(thread)) {
      stamps.push(reply.created_at_ms);
      newReplies += 1;
    }
  }
  const sinceMs = stamps.length > 0 ? Math.min(...stamps) : null;
  const isNew = (atMs: number) => sinceMs !== null && atMs >= sinceMs;
  const flagged = (family: string, messageId: string) =>
    unreadItems.some(
      (item) => item.message_id === messageId && item.kind.startsWith(family),
    );

  const blockers: RecapEntry[] = [];
  const disagreements: RecapEntry[] = [];
  const decisions: RecapEntry[] = [];
  const work: RecapEntry[] = [];
  const threads: RecapEntry[] = [];

  for (const run of snapshot.runs) {
    const thread = threadById.get(run.thread_id);
    const target = thread ? threadTarget(thread) : null;
    const where = thread ? `“${threadLabel(thread)}”` : "a thread";
    const approval = run.approval;
    if (approval && (run.status === "waiting" || run.status === "running")) {
      if (approval.owner_id === me) {
        blockers.push({
          key: `approval:${run.id}`,
          label: "Approval",
          tone: "danger",
          title: `Approval needed: ${excerpt(approval.text)}`,
          detail: `The run in ${where} is paused until you answer.`,
          target,
          atMs: null,
        });
      } else if (approval.can_take_over) {
        const owner = names.get(approval.owner_id) ?? "another member";
        blockers.push({
          key: `approval:${run.id}`,
          label: "Approval",
          tone: "warning",
          title: `Waiting on ${owner}: ${excerpt(approval.text)}`,
          detail: `You can take over this approval from ${where}.`,
          target,
          atMs: null,
        });
      }
    }
    if (!unreadThreadIds.has(run.thread_id)) continue;
    if (run.status === "failed") {
      blockers.push({
        key: `failed:${run.id}`,
        label: "Failed",
        tone: "danger",
        title: `Ask failed in ${where}`,
        detail: run.detail ?? null,
        target,
        atMs: null,
      });
    } else if (run.status === "limited") {
      const shown = runPresentation(run, snapshot.agents);
      const discussion = shown.kind === "discussion";
      disagreements.push({
        key: `limited:${run.id}`,
        label: discussion ? "Turn limit" : "Limit reached",
        tone: "warning",
        title: discussion
          ? `Discussion in ${where} stopped at ${shown.progress} without agreement`
          : `Ask in ${where} reached a limit`,
        detail:
          run.detail ??
          (discussion ? "Every position is preserved in the thread." : null),
        target,
        atMs: null,
      });
    }
  }

  for (const item of snapshot.assignments) {
    const open = item.status !== "done" && item.status !== "declined";
    const base = {
      target: assignmentTarget(item),
      atMs: item.created_at_ms,
    };
    if (item.kind === "blocker" && open) {
      blockers.push({
        ...base,
        key: `blocker:${item.id}`,
        label: "Blocker",
        tone: "danger",
        title: excerpt(item.body),
        detail: `Raised by ${item.author.name} for ${item.assignee.name} · ${item.status}`,
      });
    } else if (item.assignee.id === me && item.status === "pending") {
      blockers.push({
        ...base,
        key: `assigned:${item.id}`,
        label: humanize(item.kind),
        tone: "accent",
        title: excerpt(item.body),
        detail: `From ${item.author.name} · waiting for your response`,
      });
    } else if (item.kind === "challenge" && open) {
      disagreements.push({
        ...base,
        key: `challenge:${item.id}`,
        label: "Challenge",
        tone: "warning",
        title: excerpt(item.body),
        detail: `${item.author.name} challenged ${item.assignee.name} · ${item.status}`,
      });
    } else if (
      (item.status === "done" || item.status === "replied") &&
      (isNew(item.created_at_ms) || flagged("assignment", item.message_id))
    ) {
      work.push({
        ...base,
        key: `done:${item.id}`,
        label: item.status === "done" ? "Done" : "Replied",
        tone: "success",
        title: `${item.assignee.name}: ${excerpt(item.body)}`,
        detail: item.reply ? excerpt(item.reply) : null,
      });
    }
  }

  for (const question of snapshot.questions) {
    const base = {
      target: plainTarget(question.message_id),
      atMs: question.created_at_ms,
    };
    const voted = Object.keys(question.votes).length;
    if (
      question.status === "open" &&
      question.policy !== "advisory" &&
      question.voters.includes(me) &&
      !hasVoted(question, me)
    ) {
      blockers.push({
        ...base,
        key: `vote:${question.id}`,
        label: "Vote",
        tone: "accent",
        title: excerpt(question.body),
        detail: `${humanize(question.policy)} · ${voted}/${
          question.voters.length
        } voted · your vote is needed`,
      });
    } else if (
      question.status === "tie" ||
      question.status === "disagreement"
    ) {
      disagreements.push({
        ...base,
        key: `question:${question.id}`,
        label: question.status === "tie" ? "Tie" : "No agreement",
        tone: "warning",
        title: excerpt(question.body),
        detail: voteTally(question),
      });
    } else if (
      (question.status === "resolved" || question.status === "closed") &&
      (isNew(question.created_at_ms) ||
        flagged("question", question.message_id))
    ) {
      decisions.push({
        ...base,
        key: `answered:${question.id}`,
        label: question.status === "closed" ? "Advisory" : "Answered",
        tone: "success",
        title: excerpt(question.body),
        detail: answerText(question),
      });
    }
  }

  for (const decision of snapshot.decisions) {
    if (
      !isNew(decision.created_at_ms) &&
      !flagged("decision", decision.message_id)
    )
      continue;
    const sources = plural(decision.sources.length, "source");
    const supersedes = decision.supersedes
      ? " · supersedes an earlier decision"
      : "";
    const entry: RecapEntry = {
      key: `decision:${decision.id}`,
      label: humanize(decision.status),
      tone: decisionTone(decision.status),
      title: excerpt(decision.body),
      detail: `${decision.author.name} · ${decision.scope} scope · ${sources}${supersedes}`,
      target: decisionTarget(snapshot, decision),
      atMs: decision.created_at_ms,
    };
    decisions.push(entry);
    if (decision.status === "rejected")
      disagreements.push({
        ...entry,
        key: `rejected:${decision.id}`,
        label: "Rejected",
      });
  }

  for (const thread of unreadThreads) {
    const replies = freshReplies(thread);
    const latest = replies[replies.length - 1] as Reply | undefined;
    const authors = [...new Set(replies.map((reply) => reply.author.name))];
    const from = authors.length > 1 ? ` · from ${authors.join(", ")}` : "";
    threads.push({
      key: `thread:${thread.id}`,
      label: plural(thread.unread, "new reply", "new replies"),
      tone: "accent",
      title: threadLabel(thread),
      detail: latest
        ? `${latest.author.name}: ${excerpt(latest.body)}${from}`
        : null,
      target: threadTarget(thread),
      atMs: latest ? latest.created_at_ms : null,
    });
    for (const reply of replies) {
      if (!reply.run_id || reply.author.kind !== "agent") continue;
      work.push({
        key: `answer:${reply.id}`,
        label: "Answer",
        tone: "success",
        title: `${reply.author.name} answered in “${threadLabel(thread)}”`,
        detail: excerpt(reply.body),
        target: threadTarget(thread),
        atMs: reply.created_at_ms,
      });
    }
  }

  const forYou = unreadItems.map((item): RecapEntry => {
    const meta = kindMeta(item.kind);
    const resolved = resolveThread(
      snapshot,
      item.message_id,
      item.thread_id ?? null,
    );
    return {
      key: `item:${item.id}`,
      label: meta.label,
      tone: meta.tone,
      title: item.title,
      detail: resolved.ok ? null : resolved.error,
      target: resolved.ok
        ? { messageId: item.message_id, anchor: resolved.anchor }
        : null,
      atMs: item.created_at_ms,
    };
  });

  return {
    sinceMs,
    newReplies,
    blockers: blockers.sort(byRecency),
    disagreements: disagreements.sort(byRecency),
    decisions: decisions.sort(byRecency),
    work: work.sort(byRecency),
    threads: threads.sort(byRecency),
    forYou: forYou.sort(byRecency),
    otherChatsUnread,
    unreadThreadIds: [...unreadThreadIds].sort(),
    unreadItems,
  };
}

function recapSummary(recap: Recap): string {
  const open = recap.blockers.length + recap.disagreements.length;
  if (recap.sinceMs === null) {
    return open > 0
      ? `Nothing new since your last visit. Still open: ${plural(
          recap.blockers.length,
          "blocker",
        )}, ${plural(recap.disagreements.length, "disagreement")}.`
      : "You're caught up — nothing new since your last visit.";
  }
  const threadCount = recap.threads.length;
  return `Since ${clock(recap.sinceMs)}: ${plural(
    recap.newReplies,
    "new reply",
    "new replies",
  )} in ${plural(threadCount, "thread")}, ${plural(
    recap.decisions.length,
    "decision",
  )}, ${plural(recap.blockers.length, "blocker")}, ${plural(
    recap.disagreements.length,
    "disagreement",
  )}.`;
}

function RecapView({ snapshot, send, openThread }: InboxProps) {
  const inbox = useAuthorizedInbox(snapshot.chat_id);
  const markRead = useInboxMarkRead();
  const now = useNow(LIST_TICK_MS);
  const { busy, error, run } = useBusy();
  const recap = useMemo(
    () => buildRecap(snapshot, inbox.items),
    [snapshot, inbox.items],
  );
  const cursorWork = recap.unreadThreadIds.length + recap.unreadItems.length;
  const fresh = !inbox.loading && !inbox.error;

  const advance = () =>
    run("advance", async () => {
      for (const threadId of recap.unreadThreadIds)
        await send({ type: "seen", thread_id: threadId, all: true });
      for (const item of recap.unreadItems)
        await markRead(item.chat_id, item.id);
    });

  const sections: [string, LucideIcon, RecapEntry[]][] = [
    ["Blockers", OctagonAlert, recap.blockers],
    ["Disagreements", Swords, recap.disagreements],
    ["Decisions", Gavel, recap.decisions],
    ["Completed work", CheckCheck, recap.work],
    ["New replies", MessagesSquare, recap.threads],
    ["For you", AtSign, recap.forYou],
  ];

  return (
    <section aria-label="Catch up" className={styles.view}>
      <header className={styles.header}>
        <div className={styles.headerTitle}>
          <Icon icon={HistoryIcon} size="sm" tone="muted" />
          <Text as="h3" size="3" weight="medium">
            Catch up
          </Text>
        </div>
        <div className={styles.headerActions}>
          <Button
            size="sm"
            variant="soft"
            leftIcon={CheckCheck}
            loading={busy === "advance"}
            disabled={busy !== null || cursorWork === 0}
            onClick={() => void advance()}
          >
            Mark caught up
          </Button>
        </div>
      </header>
      {fresh || recap.sinceMs !== null ? (
        <Text as="p" size="2" role="status" className={styles.summary}>
          {recapSummary(recap)}
        </Text>
      ) : null}
      {recap.otherChatsUnread > 0 ? (
        <Text as="p" size="1" color="gray">
          {`${plural(
            recap.otherChatsUnread,
            "unread item",
          )} in other chats — open the inbox to review them.`}
        </Text>
      ) : null}
      <InlineError message={error} />
      {inbox.error ? (
        <ErrorState
          title={
            recap.unreadItems.length + recap.otherChatsUnread > 0
              ? "Inbox unavailable — items shown may be out of date"
              : "Inbox unavailable — showing thread activity only"
          }
          description={inbox.error}
          retry={
            <Button size="sm" variant="soft" onClick={inbox.refresh}>
              Retry
            </Button>
          }
        />
      ) : null}
      {inbox.loading && inbox.items.length === 0 ? (
        <LoadingState label="Loading catch-up" />
      ) : null}
      {sections.map(([title, icon, entries]) => (
        <RecapSection
          key={title}
          title={title}
          icon={icon}
          entries={entries}
          now={now}
          onOpen={(target) => openAt(openThread, target)}
        />
      ))}
    </section>
  );
}

function RecapSection({
  title,
  icon,
  entries,
  now,
  onOpen,
}: {
  title: string;
  icon: LucideIcon;
  entries: RecapEntry[];
  now: number;
  onOpen: (target: ThreadTarget) => void;
}) {
  if (entries.length === 0) return null;
  return (
    <section aria-label={title} className={styles.section}>
      <div className={styles.sectionHead}>
        <Icon icon={icon} size="sm" tone="muted" />
        <Text as="h4" size="2" weight="medium">
          {title}
        </Text>
        <Tag tone="muted">{String(entries.length)}</Tag>
      </div>
      <ul className={styles.list}>
        {entries.map((entry) => (
          <li key={entry.key} className={styles.row}>
            <div className={styles.rowMain}>
              <Text as="p" size="2" className={styles.rowTitle}>
                {entry.title}
              </Text>
              <div className={styles.meta}>
                <Tag tone={entry.tone}>{entry.label}</Tag>
                {entry.atMs === null ? null : (
                  <Text size="1" color="gray">
                    <time dateTime={isoTime(entry.atMs)}>
                      {ago(entry.atMs, now)}
                    </time>
                  </Text>
                )}
              </div>
              {entry.detail ? (
                <Text as="p" size="1" color="gray" className={styles.detail}>
                  {entry.detail}
                </Text>
              ) : null}
            </div>
            {entry.target ? (
              <div className={styles.rowActions}>
                <Button
                  size="sm"
                  variant="soft"
                  aria-label={`Open: ${entry.title}`}
                  onClick={() => {
                    if (entry.target) onOpen(entry.target);
                  }}
                >
                  Open
                </Button>
              </div>
            ) : null}
          </li>
        ))}
      </ul>
    </section>
  );
}

// ---------------------------------------------------------------------------
// Presence and work state
// ---------------------------------------------------------------------------

interface PresenceRow {
  presence: Presence;
  typing: boolean;
  thread: Thread | undefined;
}

/** Latest heartbeat per other participant, minus expired ones. */
function livePresence(snapshot: Snapshot, nowMs: number) {
  // Presence is message-level: it maps to the message's own plain thread,
  // never to one of possibly several artifact threads on that message.
  const threadByMessage = new Map(
    snapshot.threads
      .filter((thread) => !thread.anchor)
      .map((thread) => [thread.message_id, thread]),
  );
  const latest = new Map<string, Presence>();
  for (const entry of snapshot.presence) {
    if (entry.actor.id === snapshot.me.id) continue;
    const known = latest.get(entry.actor.id);
    if (!known || entry.at_ms > known.at_ms) latest.set(entry.actor.id, entry);
  }
  const rows: PresenceRow[] = [];
  let idle = 0;
  for (const entry of latest.values()) {
    const age = nowMs - entry.at_ms;
    if (age >= PRESENCE_TTL_MS) {
      idle += 1;
      continue;
    }
    rows.push({
      presence: entry,
      typing: entry.typing && age < TYPING_TTL_MS,
      thread: entry.message_id
        ? threadByMessage.get(entry.message_id)
        : undefined,
    });
  }
  rows.sort(
    (a, b) =>
      Number(b.typing) - Number(a.typing) ||
      b.presence.at_ms - a.presence.at_ms ||
      a.presence.actor.name.localeCompare(b.presence.actor.name),
  );
  return { rows, idle };
}

function agentDot(status: string): StatusDotStatus {
  const value = status.toLowerCase();
  if (/error|fail/u.test(value)) return "error";
  if (/wait|paus|block|approval/u.test(value)) return "needs_attention";
  if (/run|work|generat|execut|active|busy|think/u.test(value))
    return "running";
  if (/done|complete/u.test(value)) return "completed";
  return "idle";
}

function isBusyAgent(status: string): boolean {
  const dot = agentDot(status);
  return dot === "running" || dot === "needs_attention";
}

function normalizePath(path: string): string {
  return path
    .trim()
    .replace(/\\/gu, "/")
    .replace(/^\.\//u, "")
    .replace(/\/{2,}/gu, "/");
}

interface Overlap {
  path: string;
  agents: Agent[];
}

/** Files that two or more agents report working on at the same time. */
function fileOverlaps(agents: readonly Agent[]): Overlap[] {
  const byPath = new Map<string, Map<string, Agent>>();
  for (const agent of agents) {
    for (const raw of agent.files ?? []) {
      const path = normalizePath(raw);
      if (!path) continue;
      const owners = byPath.get(path) ?? new Map<string, Agent>();
      owners.set(agent.id, agent);
      byPath.set(path, owners);
    }
  }
  return [...byPath.entries()]
    .filter(([, owners]) => owners.size > 1)
    .map(([path, owners]) => ({
      path,
      agents: [...owners.values()].sort((a, b) => a.name.localeCompare(b.name)),
    }))
    .sort((a, b) => a.path.localeCompare(b.path));
}

function PresenceView({ snapshot, send, openThread }: InboxProps) {
  const now = useNow(PRESENCE_TICK_MS);
  const { busy, error, run } = useBusy();
  const { rows, idle } = useMemo(
    () => livePresence(snapshot, now),
    [snapshot, now],
  );
  const typing = rows
    .filter((row) => row.typing)
    .map((row) => row.presence.actor.name);
  const follow = (thread: Thread) =>
    run(`follow:${thread.id}`, () =>
      send({
        type: "follow",
        thread_id: thread.id,
        following: !thread.following,
      }),
    );
  const idleNote = idle > 0 ? `${plural(idle, "participant")} went idle.` : "";

  return (
    <section aria-label="Presence" className={styles.view}>
      <header className={styles.header}>
        <div className={styles.headerTitle}>
          <Icon icon={Users} size="sm" tone="muted" />
          <Text as="h3" size="3" weight="medium">
            Presence
          </Text>
          <Tag tone={rows.length > 0 ? "success" : "muted"}>
            {`${rows.length} here`}
          </Tag>
        </div>
      </header>
      <Text
        as="p"
        size="1"
        color="accent"
        aria-live="polite"
        className={styles.typingLine}
      >
        {typing.length > 0
          ? `${typing.join(", ")} ${typing.length === 1 ? "is" : "are"} typing…`
          : ""}
      </Text>
      <InlineError message={error} />
      {rows.length === 0 ? (
        <EmptyState
          icon={Users}
          title="No one else is here right now"
          description={
            idleNote || "Members and agents active in this chat appear here."
          }
        />
      ) : (
        <ul aria-label="Here now" className={styles.list}>
          {rows.map((row) => (
            <PresenceItem
              key={row.presence.actor.id}
              row={row}
              now={now}
              disabled={busy !== null}
              onJump={openThread}
              onFollow={(thread) => void follow(thread)}
            />
          ))}
        </ul>
      )}
      {rows.length > 0 && idleNote ? (
        <Text as="p" size="1" color="gray">
          {idleNote}
        </Text>
      ) : null}
      <WorkState snapshot={snapshot} openThread={openThread} />
    </section>
  );
}

function PresenceItem({
  row,
  now,
  disabled,
  onJump,
  onFollow,
}: {
  row: PresenceRow;
  now: number;
  disabled: boolean;
  onJump: CollaborationProps["openThread"];
  onFollow: (thread: Thread) => void;
}) {
  const { presence, typing, thread } = row;
  const name = presence.actor.name;
  const messageId = presence.message_id ?? "";
  const where = thread
    ? `“${threadLabel(thread)}”`
    : `message ${shortId(messageId)}`;
  const status = typing
    ? `typing in ${where}`
    : messageId
      ? `viewing ${where}`
      : "active in this chat";
  return (
    <li className={styles.row} data-typing={typing || undefined}>
      <Avatar
        name={name}
        kind={presence.actor.kind === "agent" ? "agent" : "person"}
        size="sm"
        decorative
      />
      <div className={styles.rowMain}>
        <Text as="p" size="2" weight="medium" className={styles.rowTitle}>
          {name}
        </Text>
        <div className={styles.meta}>
          {presence.actor.kind === "agent" ? (
            <Tag tone="muted">Agent</Tag>
          ) : null}
          <Text size="1" color={typing ? "accent" : "gray"}>
            {status}
          </Text>
          <Text size="1" color="gray">
            <time dateTime={isoTime(presence.at_ms)}>
              {ago(presence.at_ms, now)}
            </time>
          </Text>
        </div>
      </div>
      <div className={styles.rowActions}>
        {messageId ? (
          <Button
            size="sm"
            variant="soft"
            aria-label={`Jump to thread with ${name}`}
            onClick={() => onJump(messageId)}
          >
            Jump
          </Button>
        ) : null}
        {thread ? (
          <Button
            size="sm"
            variant="ghost"
            aria-label={`${
              thread.following ? "Unfollow" : "Follow"
            } thread with ${name}`}
            disabled={disabled}
            onClick={() => onFollow(thread)}
          >
            {thread.following ? "Unfollow" : "Follow"}
          </Button>
        ) : null}
      </div>
    </li>
  );
}

function WorkState({
  snapshot,
  openThread,
}: {
  snapshot: Snapshot;
  openThread: CollaborationProps["openThread"];
}) {
  const overlaps = useMemo(
    () => fileOverlaps(snapshot.agents),
    [snapshot.agents],
  );
  const overlapPage = usePage(overlaps);
  const names = actorNames(snapshot);
  const threadById = new Map(snapshot.threads.map((t) => [t.id, t]));
  const runs = snapshot.runs.filter(
    (run) => run.status === "running" || run.status === "waiting",
  );
  const agents = useMemo(
    () =>
      [...snapshot.agents].sort(
        (a, b) =>
          Number(isBusyAgent(b.status)) - Number(isBusyAgent(a.status)) ||
          a.name.localeCompare(b.name),
      ),
    [snapshot.agents],
  );
  // Thousands of project agents: one searchable page at a time.
  const directory = useAgentDirectory(agents);

  return (
    <>
      {overlaps.length > 0 ? (
        <section
          aria-label="Overlap warnings"
          className={classNames(styles.section, styles.warning)}
        >
          <div className={styles.sectionHead}>
            <Icon icon={FileWarning} size="sm" tone="warning" />
            <Text as="h4" size="2" weight="medium">
              {`Overlapping files (${overlaps.length})`}
            </Text>
          </div>
          <ul className={styles.list}>
            {overlapPage.shown.map((overlap) => (
              <li key={overlap.path} className={styles.overlap}>
                <code className={styles.path}>{overlap.path}</code>
                <Text size="1" color="orange" className={styles.owners}>
                  {overlap.agents.map((agent) => agent.name).join(", ")}
                </Text>
              </li>
            ))}
          </ul>
          <PageFooter page={overlapPage} noun="files" />
          <Text as="p" size="1" color="gray">
            Agents editing the same file must reread it before overwriting;
            stale writes from managed edit tools are refused. Shell commands and
            external editors are not covered.
          </Text>
        </section>
      ) : null}
      <section aria-label="Agent work" className={styles.section}>
        <div className={styles.sectionHead}>
          <Icon icon={Activity} size="sm" tone="muted" />
          <Text as="h4" size="2" weight="medium">
            Agent work
          </Text>
        </div>
        {runs.length > 0 ? (
          <ul aria-label="Active asks" className={styles.list}>
            {runs.map((run) => {
              const thread = threadById.get(run.thread_id);
              const label = thread ? threadLabel(thread) : "thread";
              const shown = runPresentation(run, snapshot.agents);
              const owner = run.approval
                ? names.get(run.approval.owner_id) ?? "the requester"
                : null;
              return (
                <li key={run.id} className={styles.row}>
                  <StatusDot
                    status={run.approval ? "needs_attention" : "running"}
                    pulse={!run.approval}
                    aria-hidden
                  />
                  <div className={styles.rowMain}>
                    <Text as="p" size="2" className={styles.rowTitle}>
                      {`Ask in “${label}”`}
                    </Text>
                    <Text as="p" size="1" color="gray">
                      {[humanize(run.status), shown.progress, shown.who]
                        .filter((part): part is string => Boolean(part))
                        .join(" · ")}
                    </Text>
                    {owner ? (
                      <Text as="p" size="1" color="orange">
                        {`Waiting for approval from ${owner}`}
                      </Text>
                    ) : null}
                  </div>
                  {thread ? (
                    <div className={styles.rowActions}>
                      <Button
                        size="sm"
                        variant="soft"
                        aria-label={`Open run thread: ${label}`}
                        onClick={() =>
                          openThread(
                            thread.message_id,
                            thread.anchor ?? undefined,
                          )
                        }
                      >
                        Open
                      </Button>
                    </div>
                  ) : null}
                </li>
              );
            })}
          </ul>
        ) : null}
        {agents.length === 0 && runs.length === 0 ? (
          <Text as="p" size="1" color="gray">
            No agent work is visible in this project right now.
          </Text>
        ) : null}
        {agents.length > 0 ? (
          <>
            <AgentSearch directory={directory} label="Search agent work" />
            {directory.page.shown.length > 0 ? (
              <ul aria-label="Agents" className={styles.list}>
                {directory.page.shown.map((agent) => (
                  <AgentRow key={agent.id} agent={agent} />
                ))}
              </ul>
            ) : null}
            <DirectoryFooter directory={directory} />
          </>
        ) : null}
      </section>
    </>
  );
}

function AgentRow({
  agent,
  action,
}: {
  agent: Agent;
  action?: React.ReactNode;
}) {
  const dot = agentDot(agent.status);
  const files = (agent.files ?? []).map(normalizePath).filter(Boolean);
  const shown = files.slice(0, FILE_PREVIEW_LIMIT);
  const more = files.length - shown.length;
  return (
    <li className={styles.row}>
      <StatusDot status={dot} pulse={dot === "running"} aria-hidden />
      <div className={styles.rowMain}>
        <Text as="p" size="2" weight="medium" className={styles.rowTitle}>
          {agent.name}
        </Text>
        <div className={styles.meta}>
          <Text size="1" color="gray">
            {humanize(agent.status)}
          </Text>
        </div>
        {agent.summary ? (
          <Text as="p" size="1" className={styles.detail}>
            {excerpt(agent.summary, 140)}
          </Text>
        ) : null}
        {shown.length > 0 ? (
          <Text as="p" size="1" color="gray" className={styles.files}>
            {`${shown.join(", ")}${more > 0 ? ` +${more} more` : ""}`}
          </Text>
        ) : null}
      </div>
      {action ? <div className={styles.rowActions}>{action}</div> : null}
    </li>
  );
}

// ---------------------------------------------------------------------------
// Expert discovery
// ---------------------------------------------------------------------------

type EvidenceKind = "reply" | "decision" | "assignment" | "directory" | "chat";

interface Evidence {
  key: string;
  kind: EvidenceKind;
  text: string;
  atMs: number | null;
  weight: number;
  target: ThreadTarget | null;
  chatId: string | null;
}

interface Expert {
  actor: Actor;
  agent: Agent | null;
  member: boolean;
  score: number;
  latestMs: number | null;
  evidence: Evidence[];
}

function searchTerms(query: string): string[] {
  const terms = query
    .toLowerCase()
    .split(/[^\p{L}\p{N}_./-]+/u)
    .map((term) => term.replace(/^[./-]+|[./-]+$/gu, ""))
    .filter((term) => term.length >= 2);
  return [...new Set(terms)];
}

function countHits(terms: readonly string[], text: string): number {
  const haystack = text.toLowerCase();
  return terms.filter((term) => haystack.includes(term)).length;
}

function agentText(agent: Agent): string {
  return [agent.name, agent.summary ?? "", ...(agent.files ?? [])].join("\n");
}

function chatTitle(chat: ChatHistoryItem): string {
  if (chat.title) return chat.title;
  if (chat.alias) return chat.alias;
  return "Untitled chat";
}

function parseTime(value: string): number | null {
  const parsed = Date.parse(value);
  return Number.isNaN(parsed) ? null : parsed;
}

function linkedAgents(agents: readonly Agent[], chat: ChatHistoryItem) {
  return agents.filter(
    (agent) =>
      agent.id === chat.id ||
      agent.id === chat.agent_id ||
      (chat.alias !== undefined && agent.name === chat.alias),
  );
}

function rankExperts(experts: Iterable<Expert>): Expert[] {
  return [...experts]
    .sort(
      (a, b) =>
        b.score - a.score ||
        (b.latestMs ?? 0) - (a.latestMs ?? 0) ||
        a.actor.name.localeCompare(b.actor.name),
    )
    .slice(0, EXPERT_LIMIT)
    .map((expert) => ({
      ...expert,
      evidence: [...expert.evidence]
        .sort(
          (x, y) =>
            y.weight - x.weight ||
            (y.atMs ?? 0) - (x.atMs ?? 0) ||
            x.key.localeCompare(y.key),
        )
        .slice(0, EVIDENCE_LIMIT),
    }));
}

/**
 * Ranks members and agents for a topic using only data this member can
 * already see: snapshot threads, decisions and completed assignments, the
 * project agent directory, and titles of chats listed in their own history.
 */
function buildExperts(
  query: string,
  snapshot: Snapshot,
  chats: ChatIndex,
): Expert[] {
  const terms = searchTerms(query);
  if (terms.length === 0) return [];
  const directory = new Map(snapshot.agents.map((agent) => [agent.id, agent]));
  const memberIds = new Set(snapshot.members.map((member) => member.id));
  const experts = new Map<string, Expert>();

  const credit = (actor: Actor, evidence: Evidence) => {
    if (actor.id === snapshot.me.id) return;
    let expert = experts.get(actor.id);
    if (!expert) {
      const agent = directory.get(actor.id) ?? null;
      expert = {
        actor: agent
          ? { id: agent.id, name: agent.name, kind: "agent" }
          : actor,
        agent,
        member: memberIds.has(actor.id),
        score: 0,
        latestMs: null,
        evidence: [],
      };
      experts.set(actor.id, expert);
    }
    if (expert.evidence.some((known) => known.key === evidence.key)) return;
    expert.evidence.push(evidence);
    expert.score += evidence.weight;
    if (
      evidence.atMs !== null &&
      (expert.latestMs === null || evidence.atMs > expert.latestMs)
    )
      expert.latestMs = evidence.atMs;
  };

  for (const thread of snapshot.threads) {
    for (const reply of thread.replies) {
      const hits = countHits(terms, reply.body);
      if (hits === 0) continue;
      credit(reply.author, {
        key: `reply:${reply.id}`,
        kind: "reply",
        text: excerpt(reply.body, 80),
        atMs: reply.created_at_ms,
        weight: hits,
        target: threadTarget(thread),
        chatId: null,
      });
    }
  }
  for (const decision of snapshot.decisions) {
    const hits = countHits(terms, decision.body);
    if (hits === 0) continue;
    credit(decision.author, {
      key: `decision:${decision.id}`,
      kind: "decision",
      text: `${humanize(decision.status)} decision: ${excerpt(
        decision.body,
        70,
      )}`,
      atMs: decision.created_at_ms,
      weight: hits * (decision.status === "accepted" ? 3 : 2),
      target: decisionTarget(snapshot, decision),
      chatId: null,
    });
  }
  for (const item of snapshot.assignments) {
    if (item.status !== "done" && item.status !== "replied") continue;
    const hits = countHits(terms, `${item.body}\n${item.reply ?? ""}`);
    if (hits === 0) continue;
    const verb = item.status === "done" ? "Completed" : "Answered";
    credit(item.assignee, {
      key: `assignment:${item.id}`,
      kind: "assignment",
      text: `${verb} ${item.kind}: ${excerpt(item.body, 70)}`,
      atMs: item.created_at_ms,
      weight: hits * 2,
      target: assignmentTarget(item),
      chatId: null,
    });
  }
  for (const agent of snapshot.agents) {
    const hits = countHits(terms, agentText(agent));
    if (hits === 0) continue;
    const files = (agent.files ?? []).slice(0, FILE_PREVIEW_LIMIT).join(", ");
    credit(
      { id: agent.id, name: agent.name, kind: "agent" },
      {
        key: `directory:${agent.id}`,
        kind: "directory",
        text: agent.summary
          ? `Now: ${excerpt(agent.summary, 80)}`
          : `Working on ${files}`,
        atMs: null,
        weight: hits * 2,
        target: null,
        chatId: null,
      },
    );
  }
  for (const chat of Object.values(chats)) {
    if (chat.id === snapshot.chat_id) continue;
    if (isInternalTraceChatLike(chat) || isBuddyChatLike(chat)) continue;
    const hits = countHits(terms, `${chat.title}\n${chat.alias ?? ""}`);
    if (hits === 0) continue;
    const evidence: Evidence = {
      key: `chat:${chat.id}`,
      kind: "chat",
      text: chatTitle(chat),
      atMs: parseTime(chat.updatedAt),
      weight: hits * 2,
      target: null,
      chatId: chat.id,
    };
    for (const agent of linkedAgents(snapshot.agents, chat))
      credit({ id: agent.id, name: agent.name, kind: "agent" }, evidence);
    for (const author of chat.authors ?? [])
      credit(
        {
          id: author.id,
          name: author.name,
          kind: directory.has(author.id) ? "agent" : "user",
        },
        evidence,
      );
  }
  return rankExperts(experts.values());
}

type RequestTarget =
  | { kind: "agent"; agent: Agent }
  | { kind: "member"; actor: Actor };

function ExpertsView({ snapshot, send, openThread, messageId }: InboxProps) {
  const chats = useChatIndex();
  const now = useNow(LIST_TICK_MS);
  const { openChat, navigating, navigationError } = useJump(
    snapshot,
    openThread,
  );
  const [query, setQuery] = useState("");
  const [target, setTarget] = useState<RequestTarget | null>(null);
  const terms = useMemo(() => searchTerms(query), [query]);
  const experts = useMemo(
    () => buildExperts(query, snapshot, chats),
    [query, snapshot, chats],
  );
  const directory = useMemo(
    () =>
      snapshot.agents
        .filter(
          (agent) =>
            terms.length === 0 || countHits(terms, agentText(agent)) > 0,
        )
        .sort(
          (a, b) =>
            Number(isBusyAgent(b.status)) - Number(isBusyAgent(a.status)) ||
            a.name.localeCompare(b.name),
        ),
    [snapshot.agents, terms],
  );
  // The search above filters the whole directory; one page is mounted.
  const directoryPage = usePage(directory, terms.join(" "));
  const members = new Map(
    snapshot.members.map((member) => [member.id, member]),
  );

  const askButton = (agent: Agent) => (
    <Button
      size="sm"
      variant="soft"
      leftIcon={Send}
      aria-label={`Ask ${agent.name}`}
      onClick={() => setTarget({ kind: "agent", agent })}
    >
      Ask
    </Button>
  );

  const actionFor = (expert: Expert) => {
    const agent = expert.agent;
    if (agent) return askButton(agent);
    const member = members.get(expert.actor.id);
    if (member && member.kind === "user")
      return (
        <Button
          size="sm"
          variant="soft"
          leftIcon={AtSign}
          aria-label={`Mention ${member.name}`}
          onClick={() => setTarget({ kind: "member", actor: member })}
        >
          Mention
        </Button>
      );
    return (
      <Text size="1" color="gray">
        Not in this chat
      </Text>
    );
  };

  const openEvidence = (evidence: Evidence) => {
    if (evidence.chatId) void openChat(evidence.chatId);
    else if (evidence.target) openAt(openThread, evidence.target);
  };

  const targetKey = target
    ? `${target.kind}:${
        target.kind === "agent" ? target.agent.id : target.actor.id
      }`
    : "";

  return (
    <section aria-label="Experts" className={styles.view}>
      <header className={styles.header}>
        <div className={styles.headerTitle}>
          <Icon icon={Sparkles} size="sm" tone="muted" />
          <Text as="h3" size="3" weight="medium">
            Experts
          </Text>
        </div>
      </header>
      <div className={styles.search}>
        <Icon icon={Search} size="sm" tone="muted" />
        <input
          type="search"
          aria-label="Search experts and prior work"
          placeholder="Topic, file or decision"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          className={styles.input}
        />
      </div>
      {target ? (
        <RequestComposer
          key={targetKey}
          target={target}
          snapshot={snapshot}
          chats={chats}
          messageId={messageId}
          initialBody={query.trim()}
          send={send}
          openThread={openThread}
          onClose={() => setTarget(null)}
        />
      ) : null}
      <InlineError message={navigationError} />
      <section aria-label="Expert matches" className={styles.section}>
        <div className={styles.sectionHead}>
          <Icon icon={Users} size="sm" tone="muted" />
          <Text as="h4" size="2" weight="medium">
            Who knows about this
          </Text>
        </div>
        {terms.length === 0 ? (
          <Text as="p" size="1" color="gray">
            Search a topic to rank people and agents by the replies, decisions,
            completed work and prior chats you can already open.
          </Text>
        ) : experts.length === 0 ? (
          <Text as="p" size="1" color="gray">
            {`No visible work matches “${query.trim()}”.`}
          </Text>
        ) : (
          <ul aria-label="Ranked experts" className={styles.list}>
            {experts.map((expert) => (
              <ExpertRow
                key={expert.actor.id}
                expert={expert}
                now={now}
                disabled={navigating}
                action={actionFor(expert)}
                onEvidence={openEvidence}
              />
            ))}
          </ul>
        )}
      </section>
      <section aria-label="Project agents" className={styles.section}>
        <div className={styles.sectionHead}>
          <Icon icon={Bot} size="sm" tone="muted" />
          <Text as="h4" size="2" weight="medium">
            Project agents
          </Text>
          <Tag tone="muted">{String(directory.length)}</Tag>
        </div>
        <Text as="p" size="1" color="gray">
          Finding an agent does not open its chat. A request sends only the
          question you review; the answer returns to this thread.
        </Text>
        {directory.length === 0 ? (
          <Text as="p" size="1" color="gray">
            {terms.length === 0
              ? "No agents are discoverable in this project yet."
              : "No project agent matches this search."}
          </Text>
        ) : (
          <>
            <ul aria-label="Agent directory" className={styles.list}>
              {directoryPage.shown.map((agent) => (
                <AgentRow
                  key={agent.id}
                  agent={agent}
                  action={askButton(agent)}
                />
              ))}
            </ul>
            <PageFooter
              page={directoryPage}
              noun={terms.length > 0 ? "matching agents" : "agents"}
            />
          </>
        )}
      </section>
    </section>
  );
}

function ExpertRow({
  expert,
  now,
  disabled,
  action,
  onEvidence,
}: {
  expert: Expert;
  now: number;
  disabled: boolean;
  action: React.ReactNode;
  onEvidence: (evidence: Evidence) => void;
}) {
  const role = expert.agent
    ? "Agent"
    : expert.member
      ? "Member"
      : "Contributor";
  const freshness =
    expert.latestMs === null
      ? "Current work"
      : `Last relevant activity ${ago(expert.latestMs, now)}`;
  return (
    <li className={styles.expert}>
      <div className={styles.expertHead}>
        <Avatar
          name={expert.actor.name}
          kind={expert.actor.kind === "agent" ? "agent" : "person"}
          size="sm"
          decorative
        />
        <div className={styles.rowMain}>
          <Text as="p" size="2" weight="medium" className={styles.rowTitle}>
            {expert.actor.name}
          </Text>
          <div className={styles.meta}>
            <Tag tone={expert.agent ? "accent" : "default"}>{role}</Tag>
            {expert.agent ? (
              <Text size="1" color="gray">
                {humanize(expert.agent.status)}
              </Text>
            ) : null}
            <Text size="1" color="gray">
              {freshness}
            </Text>
          </div>
        </div>
        <div className={styles.rowActions}>{action}</div>
      </div>
      <ul
        aria-label={`Evidence for ${expert.actor.name}`}
        className={styles.evidence}
      >
        {expert.evidence.map((evidence) => (
          <li key={evidence.key} className={styles.evidenceItem}>
            {evidence.chatId !== null || evidence.target !== null ? (
              <button
                type="button"
                className={styles.link}
                disabled={disabled}
                aria-label={
                  evidence.chatId
                    ? `Open chat: ${evidence.text}`
                    : `Open evidence: ${evidence.text}`
                }
                onClick={() => onEvidence(evidence)}
              >
                {evidence.kind === "chat"
                  ? `Chat: ${evidence.text}`
                  : evidence.text}
              </button>
            ) : (
              <Text size="1">{evidence.text}</Text>
            )}
            {evidence.atMs === null ? null : (
              <Text size="1" color="gray">
                <time dateTime={isoTime(evidence.atMs)}>
                  {ago(evidence.atMs, now)}
                </time>
              </Text>
            )}
          </li>
        ))}
      </ul>
    </li>
  );
}

function RequestComposer({
  target,
  snapshot,
  chats,
  messageId,
  initialBody,
  send,
  openThread,
  onClose,
}: {
  target: RequestTarget;
  snapshot: Snapshot;
  chats: ChatIndex;
  messageId: string;
  initialBody: string;
  send: CollaborationProps["send"];
  openThread: CollaborationProps["openThread"];
  onClose: () => void;
}) {
  const [body, setBody] = useState(initialBody);
  const [stage, setStage] = useState<"compose" | "preview">("compose");
  const { busy, error, run } = useBusy();
  const name = target.kind === "agent" ? target.agent.name : target.actor.name;
  const exact = body.trim();
  // Artifact threads on the selected message. The member picks one
  // explicitly; nothing is attached by default and no thread is guessed.
  const artifactThreads = snapshot.threads.filter(
    (thread) => thread.message_id === messageId && Boolean(thread.anchor),
  );
  const [threadId, setThreadId] = useState("");
  const chosen = artifactThreads.find((thread) => thread.id === threadId);
  const anchor: Anchor | null = chosen?.anchor ?? null;
  const lost = threadId !== "" && !chosen;
  const audience = snapshot.members
    .filter((member) => member.kind === "user")
    .map((member) => member.name);

  const submit = () =>
    run("send", async () => {
      if (target.kind === "agent") {
        await send({
          type: "ask",
          message_id: messageId,
          body: exact,
          agent_id: target.agent.id,
          ...(anchor ? { anchor } : {}),
        });
      } else {
        await send({
          type: "reply",
          message_id: messageId,
          body: exact,
          mentions: [target.actor.id],
          ...(anchor ? { anchor } : {}),
        });
      }
      onClose();
      openAt(openThread, { messageId, anchor });
    });

  const lostNotice = lost ? (
    <Text as="p" size="1" color="red" role="alert">
      The selected artifact thread is no longer available. Pick another context
      before sending.
    </Text>
  ) : null;

  if (stage === "compose")
    return (
      <section aria-label={`Request to ${name}`} className={styles.composer}>
        <Text as="h4" size="2" weight="medium">
          {target.kind === "agent" ? `Ask ${name}` : `Mention ${name}`}
        </Text>
        {messageId ? null : (
          <Text as="p" size="1" color="orange" role="alert">
            Select a message in this chat first. The request is anchored to it
            and the answer returns to its thread.
          </Text>
        )}
        <textarea
          aria-label={`Question for ${name}`}
          className={styles.textarea}
          rows={4}
          value={body}
          placeholder="Write the exact question to send"
          onChange={(event) => setBody(event.target.value)}
        />
        {artifactThreads.length > 0 || lost ? (
          <label className={styles.field}>
            <Text size="1" color="gray">
              Artifact context
            </Text>
            <select
              aria-label="Artifact context"
              className={styles.select}
              value={threadId}
              onChange={(event) => setThreadId(event.target.value)}
            >
              <option value="">None (message only)</option>
              {artifactThreads.map((thread) => (
                <option key={thread.id} value={thread.id}>
                  {thread.anchor ? anchorText(thread.anchor) : thread.id}
                </option>
              ))}
            </select>
          </label>
        ) : null}
        {lostNotice}
        <div className={styles.composerActions}>
          <Button
            size="sm"
            variant="primary"
            disabled={!exact || !messageId || lost}
            onClick={() => setStage("preview")}
          >
            Review request
          </Button>
          <Button size="sm" variant="ghost" onClick={onClose}>
            Cancel request
          </Button>
        </div>
      </section>
    );

  const recipient =
    target.kind === "agent"
      ? `${name} · agent · ${humanize(target.agent.status)}`
      : `${name} · chat member, notified in their inbox`;
  const delivery =
    target.kind === "agent"
      ? "Nothing else is sent: no transcript, thread history, files or attachments."
      : "Posted as a reply in this message's thread with a mention.";
  const visibleTo = audience.length > 0 ? ` (${audience.join(", ")})` : "";

  return (
    <section aria-label="Request preview" className={styles.composer}>
      <Text as="h4" size="2" weight="medium">
        Review before sending
      </Text>
      <dl className={styles.preview}>
        <dt>Recipient</dt>
        <dd>{recipient}</dd>
        <dt>Question</dt>
        <dd>
          <blockquote className={styles.quote}>{exact}</blockquote>
        </dd>
        <dt>Context shared</dt>
        <dd>
          <span className={styles.previewLine}>
            {`Source chat ${sourceChatName(
              chats,
              snapshot.chat_id,
            )} · message ${messageId}`}
          </span>
          <span className={styles.previewLine}>
            {anchor ? `Artifact ${anchorText(anchor)}` : "No artifact attached"}
          </span>
          <span className={styles.previewLine}>{delivery}</span>
        </dd>
        <dt>Answer visible to</dt>
        <dd>{`${
          anchor ? "This artifact thread" : "This message's thread"
        }: everyone with access to this chat${visibleTo}.`}</dd>
      </dl>
      {lostNotice}
      <InlineError message={error} />
      <div className={styles.composerActions}>
        <Button
          size="sm"
          variant="primary"
          leftIcon={Send}
          loading={busy === "send"}
          disabled={busy !== null || lost}
          onClick={() => void submit()}
        >
          {`Send to ${name}`}
        </Button>
        <Button
          size="sm"
          variant="ghost"
          disabled={busy !== null}
          onClick={() => setStage("compose")}
        >
          Edit request
        </Button>
        <Button
          size="sm"
          variant="ghost"
          disabled={busy !== null}
          onClick={onClose}
        >
          Cancel request
        </Button>
      </div>
    </section>
  );
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

const VIEWS: Partial<Record<string, React.FC<InboxProps>>> = {
  inbox: InboxView,
  recap: RecapView,
  presence: PresenceView,
  experts: ExpertsView,
};

function InboxViews(props: InboxProps) {
  const View = VIEWS[props.view];
  if (!View)
    return (
      <EmptyState
        title="Unknown collaboration view"
        description={`“${props.view}” is not an inbox view.`}
      />
    );
  return <View {...props} />;
}

/**
 * Personal collaboration surfaces: the account inbox ("inbox"), catch-up
 * since the member's own cursors ("recap"), live presence with agent work and
 * overlaps ("presence"), and access-filtered expert discovery with previewed
 * requests to existing agents ("experts"). Local state is keyed by account
 * and chat so an identity switch never shows the previous member's drafts.
 */
export function Inbox(props: InboxProps) {
  return (
    <div className={styles.root}>
      <InboxViews
        key={`${props.snapshot.me.id}:${props.snapshot.chat_id}`}
        {...props}
      />
    </div>
  );
}
