import React, {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { Bot, MessageSquare, Users } from "lucide-react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import type { ChatMessage } from "../../services/refact/types";
import { useAppSelector } from "../../hooks/useAppSelector";
import {
  selectChatHistoryById,
  selectThreadTitleById,
} from "../Chat/Thread/selectors";
import { usePaneSurfaceActive } from "../Workspace/PaneHeaderContext";
import {
  Avatar,
  Badge,
  Button,
  Dialog,
  ErrorState,
  LoadingState,
  Menu,
  Tooltip,
} from "../../components/ui";
import { Markdown } from "../../components/Markdown";
import {
  useCollaboration,
  useCollaborationIdentity,
  useDocumentVisible,
} from "./client";
import {
  PRESENCE_HEARTBEAT_MS,
  REACTION_CHOICES,
  TEAM_VIEW_LABELS,
  TYPING_HEARTBEAT_MS,
  agentRequestPreview,
  defaultAnchor,
  isActiveRun,
  lockedMessageIds,
  messageThreads,
  liveMentions,
  reactionGroups,
  reactionLabel,
  referencedParticipants,
  threadKey,
  type AgentRequestPreview,
  type CollaborationProps,
  type CollaborationSend,
  type MentionCandidate,
  type TeamView,
} from "./shared";
import type { Anchor, Snapshot, Thread } from "./types";
import { ThreadPane } from "./ThreadPane";
import { Team } from "./Team";
import { useInboxJumpConsumer } from "./Inbox";
import { AnchorScope, AnchorSummary } from "./Anchors";
import styles from "./Collaboration.module.css";

export type PanelState =
  | {
      kind: "thread";
      messageId: string;
      anchor: Anchor | null;
      ask: boolean;
    }
  | {
      kind: "team";
      view: TeamView;
      messageId: string;
      anchor: Anchor | null;
      sources?: string[];
    };

export type ThreadDraft = {
  text: string;
  mentions: MentionCandidate[];
  /** Anchor text the author saw when the draft began (re-review guard). */
  baseline?: string | null;
};

/** In-memory per-thread drafts and scroll offsets; never persisted. */
export type DraftStore = {
  get: (key: string) => ThreadDraft;
  set: (key: string, draft: ThreadDraft) => void;
  scroll: Map<string, number>;
};

export type AgentRequestInput = {
  recipient: MentionCandidate;
  question: string;
  messageId: string;
  anchor: Anchor | null;
  mentions: string[];
};

export type OpenThreadOptions = { ask?: boolean; draft?: ThreadDraft };

const FIRST_CONTRIBUTIONS = new Set([
  "reply",
  "ask",
  "propose",
  "question",
  "assign",
]);

export type CollaborationContextValue = {
  chatId: string;
  chatAlias: string;
  snapshot?: Snapshot;
  loading: boolean;
  error?: string;
  revoked: boolean;
  send: CollaborationSend;
  refresh: () => void;
  panel: PanelState | null;
  openThread: (
    messageId: string,
    anchor?: Anchor | null,
    options?: OpenThreadOptions,
  ) => void;
  openTeam: (
    view?: TeamView,
    options?: { messageId?: string; sources?: string[] },
  ) => void;
  close: () => void;
  quote: (text: string) => void;
  canQuote: boolean;
  /** Committed main-conversation message ids in transcript order. */
  committed: readonly string[];
  archived: ReadonlyMap<string, ChatMessage>;
  isCommitted: (messageId: string) => boolean;
  setCommitted: (
    ids: readonly string[],
    archived: ReadonlyMap<string, ChatMessage>,
  ) => void;
  /** Main messages anchoring a persisted contribution. */
  locked: ReadonlySet<string>;
  defaultMessageId?: string;
  drafts: DraftStore;
  requestAgent: (request: AgentRequestInput) => Promise<boolean>;
  notePresence: (messageId: string | null, typing: boolean) => void;
  /** Branch from a message (registered by the transcript). */
  branch: (messageId: string) => void;
  setBranchHandler: (handler: ((messageId: string) => void) | null) => void;
  /** Element containing the transcript, for return-to-anchor. */
  shell: React.MutableRefObject<HTMLElement | null>;
  /** Why the last inbox jump could not open its thread. */
  notice: string | null;
};

const CollaborationContext = createContext<CollaborationContextValue | null>(
  null,
);

/** `null` outside a collaborative chat surface (public, companion, tests). */
// eslint-disable-next-line react-refresh/only-export-components
export function useCollaborationContext() {
  return useContext(CollaborationContext);
}

const EMPTY_DRAFT: ThreadDraft = { text: "", mentions: [] };

function useDraftStore(reset: unknown): DraftStore {
  const store = useRef<{
    drafts: Map<string, ThreadDraft>;
    scroll: Map<string, number>;
  }>();
  const owner = useRef(reset);
  if (!store.current || owner.current !== reset) {
    owner.current = reset;
    store.current = { drafts: new Map(), scroll: new Map() };
  }
  const current = store.current;
  return useMemo(
    () => ({
      get: (key) => current.drafts.get(key) ?? EMPTY_DRAFT,
      set: (key, draft) => {
        if (!draft.text && draft.mentions.length === 0)
          current.drafts.delete(key);
        else current.drafts.set(key, draft);
      },
      scroll: current.scroll,
    }),
    [current],
  );
}

function sameIds(a: readonly string[], b: readonly string[]) {
  return a.length === b.length && a.every((id, index) => id === b[index]);
}

export type CollaborationProviderProps = {
  chatId: string;
  /** False for drafts, companion chats and public views. */
  enabled: boolean;
  /** Insert into the main draft without sending; false when unavailable. */
  quote: (text: string) => boolean;
  canQuote: boolean;
  children: React.ReactNode;
};

type PendingRequest = {
  input: AgentRequestInput;
  preview: AgentRequestPreview;
  resolve: (sent: boolean) => void;
  /** Identity and chat the preview was confirmed for. */
  owner: string;
};

function anchorSelector(messageId: string) {
  return `[data-collab-anchor="${CSS.escape(messageId)}"]`;
}

/** Bring the anchor row back into view and focus its thread control. */
function returnToAnchor(shell: HTMLElement | null, messageId: string) {
  window.requestAnimationFrame(() => {
    const row = (shell ?? document).querySelector<HTMLElement>(
      anchorSelector(messageId),
    );
    const target =
      row?.querySelector<HTMLElement>("[data-collab-trigger]") ??
      (shell ?? document).querySelector<HTMLElement>(
        `[data-collab-reply="${CSS.escape(messageId)}"]`,
      ) ??
      row;
    if (!target) return;
    target.scrollIntoView({ block: "nearest" });
    target.focus({ preventScroll: true });
  });
}

function InboxJump({
  snapshot,
  openThread,
  onFailure,
}: {
  snapshot: Snapshot;
  openThread: (messageId: string, anchor?: Anchor) => void;
  onFailure: (failure: string | null) => void;
}) {
  // Anchored inbox items reopen their exact thread, anchor included.
  const failure = useInboxJumpConsumer(
    snapshot.chat_id,
    snapshot.me.id,
    openThread,
    snapshot,
  );
  useEffect(() => onFailure(failure), [failure, onFailure]);
  return null;
}

export function CollaborationProvider({
  chatId,
  enabled,
  quote,
  canQuote,
  children,
}: CollaborationProviderProps) {
  const { snapshot, loading, error, revoked, send, refresh } = useCollaboration(
    chatId,
    { enabled },
  );
  const title = useAppSelector((state) => selectThreadTitleById(state, chatId));
  const chatAlias = title?.trim() ? title.trim() : chatId;
  const [panel, setPanel] = useState<PanelState | null>(null);
  const [committed, setCommittedIds] = useState<readonly string[]>([]);
  const [archived, setArchived] =
    useState<ReadonlyMap<string, ChatMessage>>(EMPTY_ARCHIVE);
  const [generation, setGeneration] = useState(0);
  const [pending, setPending] = useState<PendingRequest | null>(null);
  const shell = useRef<HTMLElement | null>(null);
  const branchHandler = useRef<((messageId: string) => void) | null>(null);

  // Lost access drops open surfaces, drafts and any pending request.
  useEffect(() => {
    if (!revoked) return;
    setPanel(null);
    setGeneration((value) => value + 1);
    setPending((request) => {
      request?.resolve(false);
      return null;
    });
  }, [revoked]);
  // Drafts never outlive the chat, the signed-in identity or lost access.
  const identity = useCollaborationIdentity();
  const drafts = useDraftStore(`${identity}\u0000${chatId}\u0000${generation}`);

  // A pending agent preview never survives an identity, endpoint or chat
  // change; a Confirm rendered for the old owner is refused.
  const owner = `${identity}\u0000${chatId}`;
  const ownerRef = useRef(owner);
  ownerRef.current = owner;
  useEffect(
    () => () =>
      setPending((request) => {
        request?.resolve(false);
        return null;
      }),
    [owner],
  );
  const [jumpFailure, setJumpFailure] = useState<string | null>(null);

  const setCommitted = useCallback(
    (ids: readonly string[], loaded: ReadonlyMap<string, ChatMessage>) => {
      setCommittedIds((previous) => (sameIds(previous, ids) ? previous : ids));
      setArchived((previous) => {
        if (previous === loaded || previous.size !== loaded.size) return loaded;
        for (const [id, message] of loaded) {
          if (previous.get(id) !== message) return loaded;
        }
        return previous;
      });
    },
    [],
  );

  const committedSet = useMemo(() => new Set(committed), [committed]);
  const isCommitted = useCallback(
    (messageId: string) =>
      committedSet.has(messageId) || archived.has(messageId),
    [committedSet, archived],
  );

  const lockedKey = [...lockedMessageIds(snapshot)].sort().join("\n");
  const locked = useMemo<ReadonlySet<string>>(
    () => new Set(lockedKey ? lockedKey.split("\n") : []),
    [lockedKey],
  );
  const defaultMessageId = defaultAnchor(committed, panel?.messageId);

  const openThread = useCallback(
    (
      messageId: string,
      anchor?: Anchor | null,
      options?: OpenThreadOptions,
    ) => {
      if (options?.draft)
        drafts.set(threadKey(messageId, anchor ?? null), options.draft);
      setPanel({
        kind: "thread",
        messageId,
        anchor: anchor ?? null,
        ask: options?.ask ?? false,
      });
    },
    [drafts],
  );
  const openTeam = useCallback(
    (
      view: TeamView = "home",
      options?: { messageId?: string; sources?: string[] },
    ) => {
      setPanel((previous) => {
        const messageId =
          options?.messageId ?? previous?.messageId ?? defaultMessageId ?? "";
        return {
          kind: "team",
          view,
          messageId,
          anchor: previous?.messageId === messageId ? previous.anchor : null,
          sources: options?.sources,
        };
      });
    },
    [defaultMessageId],
  );
  const panelRef = useRef(panel);
  panelRef.current = panel;
  const close = useCallback(() => {
    const previous = panelRef.current;
    setPanel(null);
    if (previous?.messageId) returnToAnchor(shell.current, previous.messageId);
  }, []);
  const quoteText = useCallback(
    (text: string) => {
      quote(text);
    },
    [quote],
  );

  const requestAgent = useCallback(
    (input: AgentRequestInput) =>
      new Promise<boolean>((resolve) => {
        const preview = agentRequestPreview({
          recipient: input.recipient,
          question: input.question,
          chatAlias,
          messageId: input.messageId,
          anchor: input.anchor,
          members: snapshot?.members ?? [],
        });
        const requestOwner = ownerRef.current;
        setPending((previous) => {
          previous?.resolve(false);
          return { input, preview, resolve, owner: requestOwner };
        });
      }),
    [chatAlias, snapshot?.members],
  );

  // Presence heartbeats stay below the store TTL while this surface is
  // visible; typing is refreshed while keys arrive and cleared when idle.
  const surfaceActive = usePaneSurfaceActive();
  const visible = useDocumentVisible();
  const hasSnapshot = snapshot !== undefined;
  const typing = useRef<{
    messageId: string | null;
    at: number;
    timer?: number;
  }>({ messageId: null, at: 0 });
  const sendPresence = useCallback(
    (messageId: string | null, isTyping: boolean) => {
      send({
        type: "presence",
        typing: isTyping,
        ...(messageId ? { message_id: messageId } : {}),
      }).catch(refresh);
    },
    [send, refresh],
  );
  const viewing = panel?.kind === "thread" ? panel.messageId : null;
  const viewingRef = useRef(viewing);
  viewingRef.current = viewing;
  useEffect(() => {
    if (!enabled || !hasSnapshot || !surfaceActive || !visible || revoked)
      return;
    const beat = () => {
      if (Date.now() - typing.current.at < TYPING_HEARTBEAT_MS) return;
      sendPresence(viewingRef.current, false);
    };
    beat();
    const timer = window.setInterval(beat, PRESENCE_HEARTBEAT_MS);
    return () => window.clearInterval(timer);
  }, [
    enabled,
    hasSnapshot,
    surfaceActive,
    visible,
    revoked,
    viewing,
    sendPresence,
  ]);

  const notePresence = useCallback(
    (messageId: string | null, isTyping: boolean) => {
      const state = typing.current;
      window.clearTimeout(state.timer);
      state.timer = undefined;
      if (isTyping) {
        const now = Date.now();
        if (
          state.messageId !== messageId ||
          now - state.at >= TYPING_HEARTBEAT_MS
        ) {
          state.messageId = messageId;
          state.at = now;
          sendPresence(messageId, true);
        }
        state.timer = window.setTimeout(() => {
          state.at = 0;
          state.messageId = null;
          sendPresence(messageId, false);
        }, TYPING_HEARTBEAT_MS);
      } else if (state.at) {
        state.at = 0;
        state.messageId = null;
        sendPresence(messageId, false);
      }
    },
    [sendPresence],
  );
  useEffect(() => {
    const state = typing.current;
    return () => window.clearTimeout(state.timer);
  }, []);

  // A first contribution carries the history revision this surface shows, so
  // the engine can refuse a post raced by an edit, delete or rewind.
  const store = useStore.withTypes<AppStore>()();
  const sendWithRevision = useCallback<CollaborationSend>(
    (command) => {
      const revision = FIRST_CONTRIBUTIONS.has(command.type)
        ? selectChatHistoryById(store.getState(), chatId)?.revision
        : undefined;
      return send(
        revision ? { ...command, history_revision: revision } : command,
      );
    },
    [send, store, chatId],
  );

  const branch = useCallback((messageId: string) => {
    branchHandler.current?.(messageId);
  }, []);
  const setBranchHandler = useCallback(
    (handler: ((messageId: string) => void) | null) => {
      branchHandler.current = handler;
    },
    [],
  );

  const value = useMemo<CollaborationContextValue>(
    () => ({
      chatId,
      chatAlias,
      snapshot,
      loading,
      error,
      revoked,
      send: sendWithRevision,
      refresh,
      panel,
      openThread,
      openTeam,
      close,
      quote: quoteText,
      canQuote,
      committed,
      archived,
      isCommitted,
      setCommitted,
      locked,
      defaultMessageId,
      drafts,
      requestAgent,
      notePresence,
      branch,
      setBranchHandler,
      shell,
      notice: jumpFailure,
    }),
    [
      chatId,
      chatAlias,
      snapshot,
      loading,
      error,
      revoked,
      sendWithRevision,
      refresh,
      panel,
      openThread,
      openTeam,
      close,
      quoteText,
      canQuote,
      committed,
      archived,
      isCommitted,
      setCommitted,
      locked,
      defaultMessageId,
      drafts,
      requestAgent,
      notePresence,
      branch,
      setBranchHandler,
      jumpFailure,
    ],
  );

  return (
    <CollaborationContext.Provider value={enabled ? value : null}>
      {children}
      {snapshot && (
        <InboxJump
          snapshot={snapshot}
          openThread={openThread}
          onFailure={setJumpFailure}
        />
      )}
      {pending && (
        <AgentRequestDialog
          preview={pending.preview}
          onCancel={() => {
            pending.resolve(false);
            setPending(null);
          }}
          onConfirm={async () => {
            const { input } = pending;
            // The previewed request belongs to one account, endpoint and
            // chat; never send it on behalf of whoever is signed in now.
            if (pending.owner !== ownerRef.current) {
              pending.resolve(false);
              setPending(null);
              throw new Error(
                "The account or chat changed; the request was not sent.",
              );
            }
            await sendWithRevision({
              type: "ask",
              message_id: input.messageId,
              body: pending.preview.question,
              agent_id: input.recipient.id,
              mentions: input.mentions,
              ...(input.anchor ? { anchor: input.anchor } : {}),
            });
            pending.resolve(true);
            setPending(null);
          }}
        />
      )}
    </CollaborationContext.Provider>
  );
}

function AgentRequestDialog({
  preview,
  onCancel,
  onConfirm,
}: {
  preview: AgentRequestPreview;
  onCancel: () => void;
  onConfirm: () => Promise<void>;
}) {
  const [sending, setSending] = useState(false);
  const [failure, setFailure] = useState<string>();
  const empty = !preview.question;
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open && !sending) onCancel();
      }}
    >
      <Dialog.Content maxWidth="480px">
        <Dialog.Title>Send request to {preview.recipient.name}</Dialog.Title>
        <Dialog.Description>
          Only what is listed here leaves this chat. The agent answers in the
          thread; it gets no other history and no authority over this chat.
        </Dialog.Description>
        <dl className={styles.preview}>
          <dt>Recipient</dt>
          <dd>
            <span className={styles.previewActor}>
              <Avatar
                decorative
                kind={preview.recipient.kind === "agent" ? "agent" : "person"}
                name={preview.recipient.name}
                size="xs"
              />
              {preview.recipient.name}
            </span>
          </dd>
          <dt>Question</dt>
          <dd className={styles.previewQuestion}>
            {empty ? (
              <span className={styles.muted}>Write a question first.</span>
            ) : (
              <Markdown canHaveInteractiveElements={false}>
                {preview.question}
              </Markdown>
            )}
          </dd>
          <dt>Source</dt>
          <dd>
            {preview.sourceChat} · message{" "}
            <code>{preview.sourceMessageId}</code>
          </dd>
          {preview.anchor && (
            <>
              <dt>Anchor</dt>
              <dd>
                <AnchorSummary anchor={preview.anchor} />
              </dd>
            </>
          )}
          <dt>Returns to</dt>
          <dd>{preview.returnAudience}</dd>
        </dl>
        {failure && (
          <p role="alert" className={styles.alert}>
            {failure}
          </p>
        )}
        <Dialog.Footer>
          <Button type="button" disabled={sending} onClick={onCancel}>
            Cancel
          </Button>
          <Button
            type="button"
            variant="primary"
            loading={sending}
            disabled={empty || sending}
            onClick={() => {
              setSending(true);
              setFailure(undefined);
              onConfirm().catch((error: unknown) => {
                setSending(false);
                setFailure(
                  error instanceof Error
                    ? error.message
                    : "The request could not be sent.",
                );
              });
            }}
          >
            Send request
          </Button>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog>
  );
}

// ---------------------------------------------------------------------------
// Panel: side by side when the chat is wide, a take-over pane when narrow.

/** Shell width that leaves a readable transcript beside the thread pane. */
const SIDE_BY_SIDE_MIN_PX = 760;

export function CollaborationPanel({
  chatRoot,
}: {
  chatRoot?: React.RefObject<HTMLElement>;
}) {
  const ctx = useCollaborationContext();
  const ref = useRef<HTMLDivElement>(null);
  const [wide, setWide] = useState(true);
  const open = Boolean(ctx?.panel);
  const shell = ctx?.shell;
  useLayoutEffect(() => {
    const parent = ref.current?.parentElement;
    if (!open || !parent || !shell) return;
    shell.current = parent;
    const measure = () => setWide(parent.clientWidth >= SIDE_BY_SIDE_MIN_PX);
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(parent);
    return () => observer.disconnect();
  }, [open, shell]);
  useLayoutEffect(() => {
    const covered = chatRoot?.current;
    if (!open || wide || !covered || covered.inert) return;
    if (covered.contains(document.activeElement)) {
      ref.current
        ?.querySelector<HTMLElement>(
          "textarea:not(:disabled), h2[tabindex], [data-loading-close]",
        )
        ?.focus({ preventScroll: true });
    }
    covered.inert = true;
    return () => {
      covered.inert = false;
    };
  }, [chatRoot, open, wide]);
  if (!ctx?.panel) return null;
  const { panel, snapshot } = ctx;
  let body: React.ReactNode;
  if (!snapshot) {
    body = (
      <section
        className={styles.pending}
        aria-label={panel.kind === "thread" ? "Thread" : "Team"}
        onKeyDown={(event) => {
          if (event.key === "Escape") ctx.close();
        }}
      >
        <Button
          size="sm"
          variant="ghost"
          data-loading-close=""
          onClick={ctx.close}
        >
          {panel.kind === "thread" ? "Close thread" : "Close team panel"}
        </Button>
        {ctx.error ? (
          <ErrorState
            variant="compact"
            title={
              ctx.revoked
                ? "You no longer have access to this discussion"
                : "Collaboration is unavailable"
            }
            description={ctx.error}
            retry={
              <Button size="sm" onClick={ctx.refresh}>
                Retry
              </Button>
            }
          />
        ) : (
          <LoadingState variant="compact" label="Loading discussion…" />
        )}
      </section>
    );
  } else if (panel.kind === "thread") {
    body = (
      <ThreadPane
        key={threadKey(panel.messageId, panel.anchor)}
        messageId={panel.messageId}
        anchor={panel.anchor}
        initialAsk={panel.ask}
        wide={wide}
      />
    );
  } else {
    const props: CollaborationProps = {
      snapshot,
      send: ctx.send,
      openThread: (messageId, anchor) => ctx.openThread(messageId, anchor),
      quote: ctx.quote,
      messageId: panel.messageId,
      close: ctx.close,
    };
    body = (
      <Team
        key={`${panel.view}:${threadKey(panel.messageId, panel.anchor)}`}
        {...props}
        view={panel.view}
        anchor={panel.anchor}
        sources={panel.sources}
      />
    );
  }
  return (
    <div
      ref={ref}
      className={wide ? styles.side : styles.takeover}
      data-collab-panel={wide ? "side" : "takeover"}
    >
      {body}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Team navigation entry (chat header).

const NAV_VIEWS: readonly TeamView[] = [
  "home",
  "inbox",
  "recap",
  "decisions",
  "propose",
  "questions",
  "question",
  "work",
  "assign",
  "presence",
  "artifacts",
  "experts",
];

export function TeamEntry() {
  const ctx = useCollaborationContext();
  const openingPanel = useRef(false);
  if (!ctx) return null;
  const unread =
    ctx.snapshot?.threads.reduce(
      (total, thread) => total + (thread.following ? thread.unread : 0),
      0,
    ) ?? 0;
  const ready = ctx.snapshot !== undefined;
  return (
    <Menu modal={false}>
      <Tooltip
        content={
          ctx.notice
            ? ctx.notice
            : ready
              ? unread > 0
                ? `${unread} unread in followed threads`
                : "Team"
              : ctx.error ?? "Loading collaboration…"
        }
      >
        <Menu.Trigger asChild>
          <Button
            variant="plain"
            size="sm"
            leftIcon={Users}
            aria-label="Team"
            disabled={ctx.revoked}
            className={styles.teamEntry}
          >
            <span className={styles.teamLabel}>Team</span>
            {unread > 0 && (
              <Badge size="xs" tone="accent" aria-hidden="true">
                {unread}
              </Badge>
            )}
          </Button>
        </Menu.Trigger>
      </Tooltip>
      <Menu.Content
        align="end"
        onCloseAutoFocus={(event) => {
          if (openingPanel.current) event.preventDefault();
          openingPanel.current = false;
        }}
      >
        {NAV_VIEWS.map((view) => (
          <Menu.Item
            key={view}
            onSelect={() => {
              openingPanel.current = true;
              ctx.openTeam(view, { messageId: ctx.defaultMessageId });
            }}
          >
            {TEAM_VIEW_LABELS[view]}
          </Menu.Item>
        ))}
      </Menu.Content>
      {ctx.notice && (
        <span role="alert" className={styles.notice} title={ctx.notice}>
          {ctx.notice}
        </span>
      )}
    </Menu>
  );
}

// ---------------------------------------------------------------------------
// Transcript integration.

const EMPTY_SNAPSHOT_FIELDS = {
  revision: -1,
  me: { id: "", name: "", kind: "user" as const },
  members: [],
  agents: [],
  threads: [],
  reactions: [],
  decisions: [],
  questions: [],
  assignments: [],
  presence: [],
  runs: [],
};

/**
 * Stable wrapper for committed transcript rows. The element structure never
 * changes when a row commits or the snapshot arrives, so rows do not remount;
 * artifact selection is only active for committed rows with a snapshot.
 */
export function CommittedAnchor({
  messageId,
  archived = false,
  children,
}: {
  messageId?: string;
  /** Rows from the archived history window are committed by definition. */
  archived?: boolean;
  children: React.ReactNode;
}) {
  const ctx = useCollaborationContext();
  const chatId = ctx?.chatId ?? "";
  const empty = useMemo<Snapshot>(
    () => ({ chat_id: chatId, ...EMPTY_SNAPSHOT_FIELDS }),
    [chatId],
  );
  if (!ctx || !messageId) return <>{children}</>;
  const active =
    ctx.snapshot !== undefined && (archived || ctx.isCommitted(messageId));
  return (
    <AnchorScope
      messageId={messageId}
      snapshot={ctx.snapshot ?? empty}
      openThread={ctx.openThread}
      active={active}
    >
      {children}
    </AnchorScope>
  );
}

const EMPTY_ARCHIVE: ReadonlyMap<string, ChatMessage> = new Map();

/** Publish committed message ids and the currently loaded history window. */
// eslint-disable-next-line react-refresh/only-export-components
export function usePublishCommitted(
  ids: readonly string[],
  archived: ReadonlyMap<string, ChatMessage> = EMPTY_ARCHIVE,
) {
  const setCommitted = useCollaborationContext()?.setCommitted;
  useLayoutEffect(() => {
    setCommitted?.(ids, archived);
  }, [setCommitted, ids, archived]);
  useLayoutEffect(
    () => () => setCommitted?.([], EMPTY_ARCHIVE),
    [setCommitted],
  );
}

export type MessageCollaboration = {
  ready: boolean;
  /** The message anchors a persisted discussion: edits are locked. */
  locked: boolean;
  openThread: () => void;
  ask: () => void;
  react: (emoji: string) => Promise<void>;
  mine: ReadonlySet<string>;
};

/** Collaboration actions for one committed main message, else `null`. */
// eslint-disable-next-line react-refresh/only-export-components
export function useMessageCollaboration(
  messageId: string | undefined,
): MessageCollaboration | null {
  const ctx = useCollaborationContext();
  const snapshot = ctx?.snapshot;
  const available =
    ctx !== null &&
    !ctx.revoked &&
    messageId !== undefined &&
    ctx.isCommitted(messageId);
  const meId = snapshot?.me.id;
  const reactions = snapshot?.reactions;
  const mine = useMemo(
    () =>
      new Set(
        (reactions ?? [])
          .filter(
            (reaction) =>
              reaction.message_id === messageId && reaction.actor.id === meId,
          )
          .map((reaction) => reaction.emoji),
      ),
    [reactions, messageId, meId],
  );
  if (!available) return null;
  return {
    ready: snapshot !== undefined,
    locked: ctx.locked.has(messageId),
    openThread: () => ctx.openThread(messageId),
    ask: () => ctx.openThread(messageId, null, { ask: true }),
    react: (emoji) =>
      ctx.send({
        type: "react",
        message_id: messageId,
        emoji,
        add: !mine.has(emoji),
      }),
    mine,
  };
}

export function ReactionPicker({
  mine,
  onPick,
}: {
  mine: ReadonlySet<string>;
  onPick: (emoji: string) => void;
}) {
  return (
    <div role="group" aria-label="Reactions" className={styles.picker}>
      {REACTION_CHOICES.map((emoji) => (
        <button
          key={emoji}
          type="button"
          className={styles.pickerEmoji}
          aria-label={emoji}
          aria-pressed={mine.has(emoji)}
          onClick={() => onPick(emoji)}
        >
          {emoji}
        </button>
      ))}
    </div>
  );
}

function ThreadChip({
  messageId,
  thread,
  snapshot,
  open,
}: {
  messageId: string;
  thread: Thread;
  snapshot: Snapshot;
  open: (messageId: string, anchor: Anchor | null) => void;
}) {
  const describedBy = React.useId();
  const count = thread.replies.length;
  const working = snapshot.runs.some(
    (run) => run.thread_id === thread.id && isActiveRun(run),
  );
  const authors = [
    ...new Map(
      thread.replies.map((reply) => [reply.author.id, reply.author]),
    ).values(),
  ].slice(0, 3);
  const details = [
    thread.unread > 0 ? `${thread.unread} unread` : null,
    working ? "agent working" : null,
    thread.anchor ? `on ${thread.anchor.kind}` : null,
  ].filter((detail): detail is string => detail !== null);
  return (
    <>
      <button
        type="button"
        className={styles.threadChip}
        data-collab-trigger=""
        data-unread={thread.unread > 0 ? "" : undefined}
        aria-describedby={details.length ? describedBy : undefined}
        onClick={() => open(messageId, thread.anchor ?? null)}
      >
        <span className={styles.avatars} aria-hidden="true">
          {authors.map((author) => (
            <Avatar
              key={author.id}
              decorative
              kind={author.kind === "agent" ? "agent" : "person"}
              name={author.name}
              size="xs"
            />
          ))}
        </span>
        <span>{count === 1 ? "1 reply" : `${count} replies`}</span>
        {working && (
          <span aria-hidden="true" className={styles.working}>
            ⏳
          </span>
        )}
        {thread.unread > 0 && (
          <span aria-hidden="true" className={styles.unreadDot} />
        )}
      </button>
      {details.length > 0 && (
        <span id={describedBy} hidden>
          {details.join(", ")}
        </span>
      )}
    </>
  );
}

export function ReactionChips({
  targetId,
  snapshot,
  send,
}: {
  targetId: string;
  snapshot: Snapshot;
  send: CollaborationSend;
}) {
  const [failure, setFailure] = useState<string>();
  const groups = reactionGroups(snapshot.reactions, targetId, snapshot.me.id);
  if (groups.length === 0 && !failure) return null;
  return (
    <>
      {groups.map((group) => (
        <button
          key={group.emoji}
          type="button"
          className={styles.reactionChip}
          aria-pressed={group.mine}
          aria-label={`${group.emoji} ${group.count}`}
          title={reactionLabel(group)}
          onClick={() => {
            setFailure(undefined);
            send({
              type: "react",
              message_id: targetId,
              emoji: group.emoji,
              add: !group.mine,
            }).catch((error: unknown) =>
              setFailure(
                error instanceof Error
                  ? error.message
                  : "The reaction was not saved.",
              ),
            );
          }}
        >
          <span aria-hidden="true">{group.emoji}</span>
          <span aria-hidden="true">{group.count}</span>
        </button>
      ))}
      {failure && (
        <span role="alert" className={styles.inlineAlert}>
          {failure}
        </span>
      )}
    </>
  );
}

/** Thread summaries and reaction counts under a committed main message. */
export function MessageCollaborationBar({
  messageId,
  align = "start",
  archived = false,
}: {
  messageId?: string;
  align?: "start" | "end";
  /** Rows from the archived history window are committed by definition. */
  archived?: boolean;
}) {
  const ctx = useCollaborationContext();
  if (!ctx || !messageId || !(archived || ctx.isCommitted(messageId)))
    return null;
  const { snapshot } = ctx;
  const threads = snapshot
    ? messageThreads(snapshot, messageId).filter(
        (thread) => thread.replies.length > 0,
      )
    : [];
  return (
    <div
      className={styles.bar}
      data-align={align}
      data-collab-anchor={messageId}
    >
      {snapshot &&
        threads.map((thread) => (
          <ThreadChip
            key={thread.id}
            messageId={messageId}
            thread={thread}
            snapshot={snapshot}
            open={ctx.openThread}
          />
        ))}
      {snapshot && (
        <ReactionChips
          targetId={messageId}
          snapshot={snapshot}
          send={ctx.send}
        />
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Main composer: @mentions there are references only. Offer an explicit,
// previewed request instead of routing the main message anywhere.

export type ComposerMentions = {
  participants: MentionCandidate[];
  /** Preview and send `text` to an existing agent on the default anchor. */
  request: (agent: MentionCandidate, text: string) => Promise<boolean>;
  /** Continue `text` in the default anchor's thread. */
  discuss: (text: string, mentions: MentionCandidate[]) => void;
};

// eslint-disable-next-line react-refresh/only-export-components
export function useComposerMentions(text: string): ComposerMentions | null {
  const ctx = useCollaborationContext();
  const snapshot = ctx?.snapshot;
  const participants = useMemo(
    () => referencedParticipants(text, snapshot),
    [text, snapshot],
  );
  if (!ctx || !snapshot || !ctx.defaultMessageId || participants.length === 0)
    return null;
  const messageId = ctx.defaultMessageId;
  return {
    participants,
    request: (agent, body) =>
      ctx.requestAgent({
        recipient: agent,
        question: body,
        messageId,
        anchor: null,
        mentions: liveMentions(body, participants)
          .filter((candidate) => candidate.kind === "user")
          .map((candidate) => candidate.id),
      }),
    discuss: (body, mentions) =>
      ctx.openThread(messageId, null, { draft: { text: body, mentions } }),
  };
}

/**
 * Notice under the main composer when the draft names a participant. Main
 * messages never notify or start anyone; the user can explicitly move the
 * draft into a previewed agent request or into the anchor's thread.
 */
export function ComposerMentionNotice({
  text,
  onMoved,
}: {
  text: string;
  /** The draft left the main composer; clear it. */
  onMoved: () => void;
}) {
  const mentions = useComposerMentions(text);
  const [failure, setFailure] = useState<string>();
  if (!mentions) return null;
  const names = mentions.participants.map((entry) => `@${entry.name}`);
  const agents = mentions.participants.filter(
    (entry) => entry.kind === "agent",
  );
  return (
    <div
      role="note"
      aria-label="Mentions"
      className={styles.mentionNotice}
      data-composer-no-expand="true"
    >
      <span>
        {names.join(", ")} won’t receive this — mentions in the main chat are
        references only.
      </span>
      {agents.map((agent) => (
        <Button
          key={agent.id}
          type="button"
          size="sm"
          variant="soft"
          leftIcon={Bot}
          onClick={() => {
            setFailure(undefined);
            mentions.request(agent, text).then(
              (sent) => {
                if (sent) onMoved();
              },
              (error: unknown) =>
                setFailure(
                  error instanceof Error
                    ? error.message
                    : "The request was not sent.",
                ),
            );
          }}
        >
          Request {agent.name}…
        </Button>
      ))}
      <Button
        type="button"
        size="sm"
        variant="soft"
        leftIcon={MessageSquare}
        onClick={() => {
          mentions.discuss(text, mentions.participants);
          onMoved();
        }}
      >
        Discuss in thread
      </Button>
      {failure && (
        <span role="alert" className={styles.inlineAlert}>
          {failure}
        </span>
      )}
    </div>
  );
}

/** Register the transcript's Branch action for lock refusals elsewhere. */
// eslint-disable-next-line react-refresh/only-export-components
export function useRegisterBranch(handler: (messageId: string) => void) {
  const register = useCollaborationContext()?.setBranchHandler;
  useEffect(() => {
    if (!register) return;
    register(handler);
    return () => register(null);
  }, [register, handler]);
}
