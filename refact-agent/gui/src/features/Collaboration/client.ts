import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { v4 as uuidv4 } from "uuid";
import { useAppSelector } from "../../hooks/useAppSelector";
import {
  buildApiUrl,
  type EngineApiConfig,
} from "../../services/refact/apiUrl";
import {
  accountKey,
  getEventBusAccount,
  watchEventBusAccount,
} from "../../services/refact/eventBus/account";
import { chatActivityIdentity } from "../../services/refact/trajectories";
import { TYPING_TTL_MS, type CollaborationSend } from "./shared";
import { useCollaborationEvents } from "./useCollaborationEvents";
import type {
  Actor,
  Agent,
  Anchor,
  Assignment,
  Decision,
  InboxItem,
  Presence,
  Question,
  Reaction,
  Reply,
  Run,
  Snapshot,
  Thread,
} from "./types";

/** Poll cadence while a run is active or someone is typing. */
export const ACTIVE_POLL_MS = 2_000;
/** Poll cadence for an idle chat until the collaboration bus topic lands. */
export const IDLE_POLL_MS = 8_000;
export const INBOX_POLL_MS = 15_000;
/**
 * Longest a snapshot or inbox read may stay unanswered. A read may outlast
 * every poll interval (a large project's inbox took over 24 s), so this only
 * bounds a hang: the read is aborted and reported as a retryable error.
 */
export const READ_TIMEOUT_MS = 60_000;

export class CollaborationRequestError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.name = "CollaborationRequestError";
    this.status = status;
  }
  /** Access was revoked or the chat is not visible to this account. */
  get revoked(): boolean {
    return this.status === 401 || this.status === 403 || this.status === 404;
  }
}

/** A read that stayed unanswered for {@link READ_TIMEOUT_MS}; retrying is safe. */
export class CollaborationTimeoutError extends Error {
  constructor(what: string, timeoutMs: number) {
    super(`${what} timed out after ${Math.round(timeoutMs / 1000)} s.`);
    this.name = "CollaborationTimeoutError";
  }
}

export type CollaborationConnection = {
  config: EngineApiConfig;
  apiKey?: string | null;
};

export function newRequestId(): string {
  return uuidv4();
}

export function collaborationUrl(config: EngineApiConfig, chatId: string) {
  return buildApiUrl(
    config,
    `/v1/chats/${encodeURIComponent(chatId)}/collaboration`,
  );
}

export function inboxUrl(config: EngineApiConfig) {
  return buildApiUrl(config, "/v1/collaboration/inbox");
}

// ---------------------------------------------------------------------------
// Parsing. Optional fields may be null or absent; a mismatched or malformed
// body must never replace good state.

type Json = Record<string, unknown>;

function isObject(value: unknown): value is Json {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function str(value: unknown, fallback = ""): string {
  return typeof value === "string" ? value : fallback;
}

function num(value: unknown, fallback = 0): number {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

function optStr(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function strings(value: unknown): string[] {
  return Array.isArray(value)
    ? value.filter((item): item is string => typeof item === "string")
    : [];
}

function list<T>(value: unknown, parse: (item: Json) => T | null): T[] {
  if (!Array.isArray(value)) return [];
  const out: T[] = [];
  for (const item of value) {
    if (!isObject(item)) continue;
    const parsed = parse(item);
    if (parsed !== null) out.push(parsed);
  }
  return out;
}

function parseActor(value: unknown): Actor | null {
  if (!isObject(value)) return null;
  const id = str(value.id);
  if (!id) return null;
  return {
    id,
    name: str(value.name, id),
    kind: value.kind === "agent" ? "agent" : "user",
  };
}

function parseAnchor(value: unknown): Anchor | null {
  if (!isObject(value)) return null;
  const kind = str(value.kind);
  if (!kind) return null;
  return {
    kind,
    resource: str(value.resource),
    revision: str(value.revision),
    selection: str(value.selection),
  };
}

function parseReply(item: Json): Reply | null {
  const author = parseActor(item.author);
  const id = str(item.id);
  if (!id || !author) return null;
  return {
    id,
    author,
    body: str(item.body),
    created_at_ms: num(item.created_at_ms),
    mentions: strings(item.mentions),
    ask: typeof item.ask === "boolean" ? item.ask : null,
    run_id: optStr(item.run_id),
  };
}

function parseThread(item: Json): Thread | null {
  const id = str(item.id);
  const messageId = str(item.message_id);
  if (!id || !messageId) return null;
  return {
    id,
    message_id: messageId,
    anchor: parseAnchor(item.anchor),
    replies: list(item.replies, parseReply),
    following: item.following === true,
    unread: num(item.unread),
  };
}

function parseReaction(item: Json): Reaction | null {
  const actor = parseActor(item.actor);
  const messageId = str(item.message_id);
  const emoji = str(item.emoji);
  if (!actor || !messageId || !emoji) return null;
  return { message_id: messageId, emoji, actor };
}

function parseAgent(item: Json): Agent | null {
  const id = str(item.id);
  if (!id) return null;
  return {
    id,
    name: str(item.name, id),
    kind: "agent",
    status: str(item.status),
    summary: optStr(item.summary),
    files: Array.isArray(item.files) ? strings(item.files) : null,
  };
}

const DECISION_STATUSES = new Set(["accepted", "rejected", "superseded"]);

function parseDecision(item: Json): Decision | null {
  const author = parseActor(item.author);
  const id = str(item.id);
  if (!id || !author) return null;
  const status = str(item.status);
  return {
    id,
    message_id: str(item.message_id),
    body: str(item.body),
    author,
    sources: strings(item.sources),
    scope: str(item.scope, "thread"),
    status: DECISION_STATUSES.has(status)
      ? (status as Decision["status"])
      : "proposed",
    created_at_ms: num(item.created_at_ms),
    supersedes: optStr(item.supersedes),
  };
}

function parseVotes(value: unknown): Record<string, number> {
  if (!isObject(value)) return {};
  const out: Record<string, number> = {};
  for (const [key, vote] of Object.entries(value)) {
    if (typeof vote === "number" && Number.isInteger(vote)) out[key] = vote;
  }
  return out;
}

const QUESTION_POLICIES = new Set([
  "assigned",
  "majority",
  "unanimous",
  "advisory",
]);
const QUESTION_STATUSES = new Set([
  "resolved",
  "tie",
  "disagreement",
  "closed",
]);

function parseQuestion(item: Json): Question | null {
  const author = parseActor(item.author);
  const id = str(item.id);
  if (!id || !author) return null;
  const policy = str(item.policy);
  const status = str(item.status);
  return {
    id,
    message_id: str(item.message_id),
    body: str(item.body),
    author,
    options: strings(item.options),
    policy: QUESTION_POLICIES.has(policy)
      ? (policy as Question["policy"])
      : "first",
    voters: strings(item.voters),
    votes: parseVotes(item.votes),
    result: typeof item.result === "number" ? item.result : null,
    status: QUESTION_STATUSES.has(status)
      ? (status as Question["status"])
      : "open",
    created_at_ms: num(item.created_at_ms),
  };
}

function parseAssignment(item: Json): Assignment | null {
  const author = parseActor(item.author);
  const assignee = parseActor(item.assignee);
  const id = str(item.id);
  if (!id || !author || !assignee) return null;
  return {
    id,
    message_id: str(item.message_id),
    anchor: parseAnchor(item.anchor),
    body: str(item.body),
    author,
    assignee,
    kind: str(item.kind, "assignment"),
    status: str(item.status, "pending"),
    created_at_ms: num(item.created_at_ms),
    reply: optStr(item.reply),
  };
}

function parsePresence(item: Json): Presence | null {
  const actor = parseActor(item.actor);
  if (!actor) return null;
  return {
    actor,
    message_id: optStr(item.message_id),
    typing: item.typing === true,
    at_ms: num(item.at_ms),
  };
}

const RUN_STATUSES = new Set([
  "running",
  "waiting",
  "completed",
  "failed",
  "cancelled",
  "limited",
]);

function parseApproval(value: unknown): Run["approval"] {
  if (!isObject(value)) return null;
  const id = str(value.id);
  if (!id) return null;
  return {
    id,
    text: str(value.text),
    owner_id: str(value.owner_id),
    can_take_over: value.can_take_over === true,
  };
}

function parseRun(item: Json): Run | null {
  const id = str(item.id);
  const status = str(item.status);
  if (!id || !RUN_STATUSES.has(status)) return null;
  return {
    id,
    thread_id: str(item.thread_id),
    question_id: str(item.question_id),
    requester_id: str(item.requester_id),
    status: status as Run["status"],
    mode: str(item.mode, "independent"),
    models: strings(item.models),
    turns: num(item.turns),
    turn_cap: num(item.turn_cap),
    detail: optStr(item.detail),
    approval: parseApproval(item.approval),
  };
}

/** Validate a snapshot body; throws when it is not for `chatId`. */
export function parseSnapshot(raw: unknown, chatId: string): Snapshot {
  if (!isObject(raw)) throw new Error("Malformed collaboration snapshot");
  const me = parseActor(raw.me);
  if (str(raw.chat_id) !== chatId || !me || typeof raw.revision !== "number")
    throw new Error("Collaboration snapshot does not match this chat");
  return {
    chat_id: chatId,
    revision: raw.revision,
    me,
    members: list(raw.members, parseActor),
    agents: list(raw.agents, parseAgent),
    threads: list(raw.threads, parseThread),
    reactions: list(raw.reactions, parseReaction),
    decisions: list(raw.decisions, parseDecision),
    questions: list(raw.questions, parseQuestion),
    assignments: list(raw.assignments, parseAssignment),
    presence: list(raw.presence, parsePresence),
    runs: list(raw.runs, parseRun),
  };
}

function parseInboxItem(item: Json): InboxItem | null {
  const id = str(item.id);
  const chatId = str(item.chat_id);
  if (!id || !chatId) return null;
  return {
    id,
    chat_id: chatId,
    message_id: str(item.message_id),
    kind: str(item.kind),
    title: str(item.title),
    created_at_ms: num(item.created_at_ms),
    read: item.read === true,
    thread_id: optStr(item.thread_id),
  };
}

export function parseInbox(raw: unknown): InboxItem[] {
  if (!isObject(raw) || !Array.isArray(raw.items))
    throw new Error("Malformed collaboration inbox");
  return list(raw.items, parseInboxItem);
}

// ---------------------------------------------------------------------------
// Transport.

function headers(apiKey: string | null | undefined, json: boolean) {
  const out: Record<string, string> = {};
  if (json) out["Content-Type"] = "application/json";
  if (apiKey) out.Authorization = `Bearer ${apiKey}`;
  return out;
}

async function failure(response: Response): Promise<CollaborationRequestError> {
  let message = `${response.status} ${response.statusText}`.trim();
  try {
    const body: unknown = await response.json();
    if (isObject(body) && typeof body.error === "string" && body.error)
      message = body.error;
  } catch {
    // A non-JSON error body keeps the HTTP status text.
  }
  return new CollaborationRequestError(response.status, message);
}

export async function fetchCollaboration(
  { config, apiKey }: CollaborationConnection,
  chatId: string,
  signal?: AbortSignal,
): Promise<Snapshot> {
  const response = await fetch(collaborationUrl(config, chatId), {
    method: "GET",
    headers: headers(apiKey, false),
    ...(signal ? { signal } : {}),
  });
  if (!response.ok) throw await failure(response);
  return parseSnapshot(await response.json(), chatId);
}

export type OutgoingCommand = { type: string; [key: string]: unknown };

/** POST one command; a fresh `request_id` is attached unless supplied. */
export async function postCollaborationCommand(
  { config, apiKey }: CollaborationConnection,
  chatId: string,
  command: OutgoingCommand,
): Promise<Snapshot> {
  const requestId =
    typeof command.request_id === "string" && command.request_id
      ? command.request_id
      : newRequestId();
  const response = await fetch(collaborationUrl(config, chatId), {
    method: "POST",
    headers: headers(apiKey, true),
    body: JSON.stringify({ ...command, request_id: requestId }),
  });
  if (!response.ok) throw await failure(response);
  return parseSnapshot(await response.json(), chatId);
}

export async function fetchCollaborationInbox(
  { config, apiKey }: CollaborationConnection,
  signal?: AbortSignal,
): Promise<InboxItem[]> {
  const response = await fetch(inboxUrl(config), {
    method: "GET",
    headers: headers(apiKey, false),
    ...(signal ? { signal } : {}),
  });
  if (!response.ok) throw await failure(response);
  return parseInbox(await response.json());
}

// ---------------------------------------------------------------------------
// Invalidation shared by every mounted hook.

type Listener = (chatId: string | null) => void;
const listeners = new Set<Listener>();
const inboxListeners = new Set<() => void>();

/** Refetch mounted snapshots of `chatId`, or every snapshot when `null`. */
export function invalidateCollaboration(chatId: string | null = null) {
  for (const listener of [...listeners]) listener(chatId);
}

export function invalidateInbox() {
  for (const listener of [...inboxListeners]) listener();
}

function useInvalidation(listener: Listener) {
  const latest = useRef(listener);
  latest.current = listener;
  useEffect(() => {
    const forward: Listener = (chatId) => latest.current(chatId);
    listeners.add(forward);
    return () => {
      listeners.delete(forward);
    };
  }, []);
}

/**
 * Engine connection plus the identity every result is bound to: endpoint,
 * project, connection token and the signed-in account. The account lives
 * outside Redux, so it is watched directly.
 */
export function useCollaborationIdentity() {
  const account = useSyncExternalStore(
    watchEventBusAccount,
    getEventBusAccount,
  );
  const base = useAppSelector(chatActivityIdentity);
  return accountKey(base, account);
}

function useConnection() {
  const config = useAppSelector((state) => state.config);
  const apiKey = useAppSelector((state) => state.config.apiKey);
  const identity = useCollaborationIdentity();
  const busStatus = useAppSelector((state) => state.eventBus.status);
  const connection = useMemo<CollaborationConnection>(
    () => ({ config, apiKey }),
    [config, apiKey],
  );
  return { connection, identity, busStatus };
}

export function useDocumentVisible() {
  const [visible, setVisible] = useState(document.visibilityState !== "hidden");
  useEffect(() => {
    const update = () => setVisible(document.visibilityState !== "hidden");
    document.addEventListener("visibilitychange", update);
    return () => document.removeEventListener("visibilitychange", update);
  }, []);
  return visible;
}

/** Refetch when the event bus reconnects after an outage. */
function useReconnectRefresh(busStatus: string, refresh: () => void) {
  const previous = useRef(busStatus);
  useEffect(() => {
    const before = previous.current;
    previous.current = busStatus;
    if (busStatus === "connected" && before !== "connected") refresh();
  }, [busStatus, refresh]);
}

function isAbort(error: unknown) {
  return error instanceof DOMException && error.name === "AbortError";
}

// ---------------------------------------------------------------------------
// Single-flight reads. A hook never aborts its read for a newer request: a
// read slower than the poll interval would never land and the engine would
// keep computing abandoned answers. Poll ticks meanwhile are duplicates and
// are skipped; any other request may follow a change the read missed, so it
// is owed one follow-up read once the read settles.

type Flight = {
  key: string;
  seq: number;
  controller: AbortController;
  timer: number;
};

type ReadSlot = { flight: Flight | null; owed: boolean };

type ReadOutcome<T> = { ok: true; value: T } | { ok: false; error: unknown };

/** Abort the read in flight and forget its owed follow-up. */
function cancelRead(slot: ReadSlot) {
  const flight = slot.flight;
  slot.flight = null;
  slot.owed = false;
  if (!flight) return;
  window.clearTimeout(flight.timer);
  flight.controller.abort();
}

/**
 * Start read `seq` for `key` in `slot`. `settled` runs once, and only while
 * the read is still the slot's current one: with its answer, or with a
 * {@link CollaborationTimeoutError} after {@link READ_TIMEOUT_MS}, which also
 * aborts it. A cancelled or timed-out read reports nothing later.
 */
function startRead<T>(
  slot: ReadSlot,
  key: string,
  seq: number,
  what: string,
  read: (signal: AbortSignal) => Promise<T>,
  settled: (outcome: ReadOutcome<T>) => void,
) {
  const controller = new AbortController();
  const flight: Flight = { key, seq, controller, timer: 0 };
  const finish = (outcome: ReadOutcome<T>) => {
    if (slot.flight !== flight) return;
    slot.flight = null;
    window.clearTimeout(flight.timer);
    settled(outcome);
  };
  flight.timer = window.setTimeout(() => {
    finish({
      ok: false,
      error: new CollaborationTimeoutError(what, READ_TIMEOUT_MS),
    });
    controller.abort();
  }, READ_TIMEOUT_MS);
  slot.flight = flight;
  read(controller.signal).then(
    (value) => finish({ ok: true, value }),
    (error: unknown) => finish({ ok: false, error }),
  );
}

export function hasActiveWork(snapshot: Snapshot | undefined, now: number) {
  if (!snapshot) return false;
  return (
    snapshot.runs.some(
      (run) => run.status === "running" || run.status === "waiting",
    ) ||
    snapshot.presence.some(
      (entry) =>
        entry.typing &&
        entry.actor.id !== snapshot.me.id &&
        now - entry.at_ms < TYPING_TTL_MS,
    )
  );
}

export type CollaborationState = {
  snapshot?: Snapshot;
  loading: boolean;
  error?: string;
  /** Access was revoked or the chat is not visible to this account. */
  revoked: boolean;
  send: CollaborationSend;
  refresh: () => void;
};

type SnapshotState = {
  key: string;
  snapshot?: Snapshot;
  error?: string;
  revoked: boolean;
  loaded: boolean;
};

function sameSnapshot(previous: SnapshotState, key: string, next: Snapshot) {
  return (
    previous.key === key &&
    previous.loaded &&
    !previous.error &&
    previous.snapshot?.revision === next.revision &&
    JSON.stringify(previous.snapshot) === JSON.stringify(next)
  );
}

/**
 * Chat-scoped collaboration snapshot with request-id commands.
 *
 * Results are bound to the identity (account, endpoint, project) and chat
 * that issued them. Every request takes a sequence number; a fence drops
 * whatever was issued before a key change, a revocation or a reconnect, so a
 * late response can never rehydrate a snapshot the account lost. Fresher
 * revisions win; an equal revision (presence only) keeps the newest request.
 * One read runs at a time (see `startRead`): polls meanwhile are skipped,
 * other refreshes get one follow-up, and a hung read ends in a retryable
 * error instead of loading forever. A disabled hook exposes no snapshot.
 */
export function useCollaboration(
  chatId: string,
  { enabled = true }: { enabled?: boolean } = {},
): CollaborationState {
  const { connection, identity, busStatus } = useConnection();
  const visible = useDocumentVisible();
  const live = enabled && chatId.length > 0;
  const key = `${identity}\u0000${chatId}`;
  const [state, setState] = useState<SnapshotState>({
    key,
    revoked: false,
    loaded: false,
  });
  const current = state.key === key ? state : undefined;
  const keyRef = useRef(key);
  keyRef.current = key;
  const connectionRef = useRef(connection);
  connectionRef.current = connection;
  const seq = useRef(0);
  const fence = useRef(0);
  const applied = useRef({ seq: 0, revision: -1 });
  const reads = useRef<ReadSlot>({ flight: null, owed: false });

  const raiseFence = useCallback(() => {
    fence.current = seq.current;
    applied.current = { seq: seq.current, revision: -1 };
  }, []);
  // Nothing issued for a previous chat or account may land on this one.
  useLayoutEffect(() => {
    raiseFence();
    cancelRead(reads.current);
  }, [key, raiseFence]);

  const accept = useCallback(
    (requestKey: string, requestSeq: number, snapshot: Snapshot) => {
      if (requestKey !== keyRef.current || requestSeq <= fence.current) return;
      const last = applied.current;
      if (
        snapshot.revision < last.revision ||
        (snapshot.revision === last.revision && requestSeq < last.seq)
      )
        return;
      applied.current = { seq: requestSeq, revision: snapshot.revision };
      setState((previous) =>
        sameSnapshot(previous, requestKey, snapshot)
          ? previous
          : { key: requestKey, snapshot, revoked: false, loaded: true },
      );
    },
    [],
  );

  const reject = useCallback(
    (requestKey: string, requestSeq: number, error: unknown) => {
      if (
        requestKey !== keyRef.current ||
        requestSeq <= fence.current ||
        isAbort(error)
      )
        return;
      const revoked =
        error instanceof CollaborationRequestError && error.revoked;
      // Fence every request already in flight, including commands, and owe
      // no follow-up read to an account that lost access.
      if (revoked) {
        raiseFence();
        cancelRead(reads.current);
      }
      const message =
        error instanceof Error ? error.message : "Collaboration request failed";
      setState((previous) => ({
        key: requestKey,
        // A revoked chat must not keep showing what the account lost.
        snapshot:
          revoked || previous.key !== requestKey
            ? undefined
            : previous.snapshot,
        error: message,
        revoked,
        loaded: true,
      }));
    },
    [raiseFence],
  );

  const read = useCallback(
    (poll: boolean) => {
      // A closure kept from another chat or identity never reads into this
      // one; the current surface reads for itself.
      if (!live || key !== keyRef.current) return;
      const slot = reads.current;
      const flight = slot.flight;
      if (flight && flight.key === key && flight.seq > fence.current) {
        if (!poll) slot.owed = true;
        return;
      }
      // Whatever is still in flight was fenced: its answer would be dropped.
      cancelRead(slot);
      const start = () => {
        const requestSeq = ++seq.current;
        startRead(
          slot,
          key,
          requestSeq,
          "Loading collaboration",
          (signal) => fetchCollaboration(connectionRef.current, chatId, signal),
          (outcome) => {
            if (outcome.ok) accept(key, requestSeq, outcome.value);
            else reject(key, requestSeq, outcome.error);
            if (!slot.owed || key !== keyRef.current) return;
            slot.owed = false;
            start();
          },
        );
      };
      start();
    },
    [live, key, chatId, accept, reject],
  );
  const refresh = useCallback(() => read(false), [read]);
  const poll = useCallback(() => read(true), [read]);

  useEffect(() => {
    if (!live) return;
    refresh();
    const slot = reads.current;
    return () => cancelRead(slot);
  }, [live, key, refresh]);

  // A reconnect may follow an engine restart: fence older answers and accept
  // the restarted revision counter afresh.
  const reconnect = useCallback(() => {
    raiseFence();
    refresh();
  }, [raiseFence, refresh]);
  useReconnectRefresh(busStatus, reconnect);
  useCollaborationEvents(live ? chatId : "", refresh);
  useInvalidation((target) => {
    if (target === null || target === chatId) refresh();
  });

  const active = hasActiveWork(current?.snapshot, Date.now());
  const revoked = current?.revoked ?? false;
  useEffect(() => {
    if (!live || !visible || revoked) return;
    const timer = window.setInterval(
      poll,
      active ? ACTIVE_POLL_MS : IDLE_POLL_MS,
    );
    return () => window.clearInterval(timer);
  }, [live, visible, active, revoked, poll]);

  // Catch up as soon as the window is visible again.
  const wasVisible = useRef(visible);
  useEffect(() => {
    if (visible && !wasVisible.current) refresh();
    wasVisible.current = visible;
  }, [visible, refresh]);

  const send = useCallback<CollaborationSend>(
    async (command) => {
      // This callback belongs to one chat and identity; refuse to post for
      // them once the surface has moved on.
      if (!live || key !== keyRef.current)
        throw new Error("This chat is no longer open for collaboration.");
      const requestSeq = ++seq.current;
      try {
        const snapshot = await postCollaborationCommand(
          connectionRef.current,
          chatId,
          command,
        );
        accept(key, requestSeq, snapshot);
        if (command.type === "read_inbox" || command.type === "seen")
          invalidateInbox();
      } catch (error) {
        // Command failures stay with the caller; only lost access clears
        // the shared snapshot.
        if (error instanceof CollaborationRequestError && error.revoked)
          reject(key, requestSeq, error);
        throw error;
      }
    },
    [live, key, chatId, accept, reject],
  );

  return {
    snapshot: live ? current?.snapshot : undefined,
    loading: live && !current?.loaded,
    error: live ? current?.error : undefined,
    revoked: live && revoked,
    send,
    refresh,
  };
}

// ---------------------------------------------------------------------------
// Account inbox.

type InboxState = {
  key: string;
  items: InboxItem[];
  error?: string;
  loaded: boolean;
};

/**
 * Account-scoped inbox across every chat this account can access. `chatId`
 * keys the surface that shows it; filter by `item.chat_id` for a local view.
 * An identity change or revoked access drops every previous item. Reads are
 * single-flight like the snapshot's (see `startRead`): a slow inbox is never
 * restarted by a poll, and a hung one ends in a retryable error.
 */
export function useCollaborationInbox(chatId: string): {
  items: InboxItem[];
  loading: boolean;
  error?: string;
  refresh: () => void;
} {
  const { connection, identity, busStatus } = useConnection();
  const visible = useDocumentVisible();
  const key = `${identity}\u0000${chatId}`;
  const [state, setState] = useState<InboxState>({
    key,
    items: [],
    loaded: false,
  });
  const current = state.key === key ? state : undefined;
  const keyRef = useRef(key);
  keyRef.current = key;
  const connectionRef = useRef(connection);
  connectionRef.current = connection;
  const seq = useRef(0);
  const reads = useRef<ReadSlot>({ flight: null, owed: false });

  const read = useCallback((poll: boolean) => {
    const requestKey = keyRef.current;
    const slot = reads.current;
    if (slot.flight?.key === requestKey) {
      if (!poll) slot.owed = true;
      return;
    }
    cancelRead(slot);
    const start = () => {
      startRead(
        slot,
        requestKey,
        ++seq.current,
        "Loading the inbox",
        (signal) => fetchCollaborationInbox(connectionRef.current, signal),
        (outcome) => {
          if (requestKey !== keyRef.current) return;
          if (outcome.ok) {
            setState({ key: requestKey, items: outcome.value, loaded: true });
          } else if (!isAbort(outcome.error)) {
            const { error } = outcome;
            const revoked =
              error instanceof CollaborationRequestError && error.revoked;
            setState((previous) => ({
              key: requestKey,
              items:
                revoked || previous.key !== requestKey ? [] : previous.items,
              error:
                error instanceof Error ? error.message : "Inbox request failed",
              loaded: true,
            }));
          }
          if (!slot.owed) return;
          slot.owed = false;
          start();
        },
      );
    };
    start();
  }, []);
  const refresh = useCallback(() => read(false), [read]);
  const poll = useCallback(() => read(true), [read]);
  // An outage may have killed the read in flight: start over.
  const reconnect = useCallback(() => {
    cancelRead(reads.current);
    refresh();
  }, [refresh]);

  useEffect(() => {
    refresh();
    const slot = reads.current;
    return () => cancelRead(slot);
  }, [key, refresh]);
  useReconnectRefresh(busStatus, reconnect);
  useEffect(() => {
    inboxListeners.add(refresh);
    return () => {
      inboxListeners.delete(refresh);
    };
  }, [refresh]);
  useInvalidation((target) => {
    if (target === null) refresh();
  });
  useEffect(() => {
    if (!visible) return;
    const timer = window.setInterval(poll, INBOX_POLL_MS);
    return () => window.clearInterval(timer);
  }, [visible, poll]);

  return {
    items: current?.items ?? [],
    loading: !current?.loaded,
    error: current?.error,
    refresh,
  };
}

/**
 * Mark an inbox item read through the chat that owns it, which may differ
 * from the chat on screen. Mounted inboxes and that chat's snapshot refresh.
 */
export function useInboxMarkRead(): (
  chatId: string,
  itemId: string,
) => Promise<void> {
  const { connection } = useConnection();
  const connectionRef = useRef(connection);
  connectionRef.current = connection;
  return useCallback(async (chatId: string, itemId: string) => {
    await postCollaborationCommand(connectionRef.current, chatId, {
      type: "read_inbox",
      item_id: itemId,
    });
    invalidateInbox();
    invalidateCollaboration(chatId);
  }, []);
}
