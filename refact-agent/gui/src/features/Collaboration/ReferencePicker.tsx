import React, {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from "react";
import { Link2 } from "lucide-react";
import type { RootState } from "../../app/store";
import { IconButton, Tooltip } from "../../components/ui";
import { useAppSelector } from "../../hooks/useAppSelector";
import { usePythonWorkspace } from "../../services/refact/pythonWorkspace";
import { artifactFileName } from "../../utils/artifactLinks";
import {
  selectGoalById,
  selectIsStreamingById,
  selectMessagesById,
} from "../Chat/Thread/selectors";
import {
  isBuddyChatLike,
  isInternalTraceChatLike,
  isSubagenticChatLike,
  isTaskChatLike,
  type ChatHistoryItem,
} from "../History/historySlice";
import type { Snapshot } from "./types";
import {
  REFERENCE_KIND_LABELS,
  artifactHref,
  artifactLinksInMessages,
  chatHref,
  committedMessages,
  messagePreview,
  type Reference,
  type ReferenceKind,
} from "./referenceMarkdown";
import styles from "./ReferencePicker.module.css";

export type { Reference, ReferenceKind } from "./referenceMarkdown";

export type ReferencePickerProps = {
  snapshot: Snapshot;
  chatId: string;
  /** Currently selected main-conversation anchor. */
  messageId: string;
  /**
   * Called with the picked reference. Members and agents are typed mentions
   * for the owner to record (an existing agent still needs a confirmed
   * request); other kinds are inserted with `referenceMarkdown`. Picking
   * never sends anything by itself.
   */
  onPick: (ref: Reference) => void;
  disabled?: boolean;
};

type Candidate = {
  key: string;
  ref: Reference;
  /** Private preview for the person picking; never inserted. */
  detail?: string;
  search: string;
};

type Group = { kind: ReferenceKind; items: Candidate[]; hidden: number };

const GROUP_ORDER: readonly ReferenceKind[] = [
  "member",
  "agent",
  "message",
  "decision",
  "goal",
  "chat",
  "artifact",
];
const GROUP_TITLES: Record<ReferenceKind, string> = {
  member: "People",
  agent: "Agents",
  message: "Messages",
  decision: "Decisions",
  goal: "Goals",
  chat: "Chats",
  artifact: "Artifacts",
};
const BROWSE_LIMIT = 6;
const SEARCH_LIMIT = 25;
const SOURCE_LIMIT = 200;

const NO_MESSAGES: ReturnType<typeof selectMessagesById> = [];
const NO_CHATS: Record<string, ChatHistoryItem> = {};
const NO_THREADS: RootState["chat"]["threads"] = {};

function candidate(
  ref: Reference,
  detail?: string | null,
  extra = "",
): Candidate {
  const text = detail ?? undefined;
  return {
    key: `${ref.kind}\u0000${ref.chatId ?? ""}\u0000${ref.id}`,
    ref,
    detail: text,
    search: [REFERENCE_KIND_LABELS[ref.kind], ref.label, text ?? "", extra]
      .join(" ")
      .toLowerCase(),
  };
}

function shortChat(chat: Pick<ChatHistoryItem, "id" | "alias">): string {
  const alias = chat.alias?.trim();
  return alias ? alias : chat.id.slice(0, 8);
}

/** Account-scoped chats this person can open, excluding the current one. */
function accessibleChats(
  chats: Record<string, ChatHistoryItem>,
  currentChatId: string,
): ChatHistoryItem[] {
  return Object.values(chats)
    .filter(
      (chat) =>
        chat.id !== currentChatId &&
        !chat.persistence_pending &&
        chatHref(chat.id) !== null &&
        !isTaskChatLike(chat) &&
        !isBuddyChatLike(chat) &&
        !isInternalTraceChatLike(chat) &&
        !isSubagenticChatLike(chat),
    )
    .sort((a, b) => b.updatedAt.localeCompare(a.updatedAt))
    .slice(0, SOURCE_LIMIT);
}

export function ReferencePicker({
  snapshot,
  chatId,
  messageId,
  onPick,
  disabled = false,
}: ReferencePickerProps): JSX.Element {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const rootRef = useRef<HTMLDivElement>(null);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const baseId = useId();
  const dialogId = `${baseId}-dialog`;
  const listId = `${baseId}-list`;

  // Sources are only read while the picker is open, so a closed picker does
  // not re-render on every streamed token or subscribe to artifact lists.
  const messages = useAppSelector((state) =>
    open ? selectMessagesById(state, chatId) : NO_MESSAGES,
  );
  const streaming = useAppSelector(
    (state) => open && selectIsStreamingById(state, chatId),
  );
  const goal = useAppSelector((state) =>
    open ? selectGoalById(state, chatId) : null,
  );
  const chats = useAppSelector((state) =>
    open ? state.history.chats : NO_CHATS,
  );
  const threads = useAppSelector((state) =>
    open ? state.chat.threads : NO_THREADS,
  );
  const workspace = usePythonWorkspace(open ? chatId : null);

  const candidates = useMemo<Candidate[]>(() => {
    if (!open) return [];
    const out: Candidate[] = [];
    // Snapshot rows only count when they belong to this chat and account.
    const current = snapshot.chat_id === chatId ? snapshot : null;
    const seenActors = new Set<string>();
    if (current) {
      seenActors.add(current.me.id);
      for (const member of current.members) {
        if (seenActors.has(member.id)) continue;
        seenActors.add(member.id);
        out.push(
          candidate({
            kind: member.kind === "agent" ? "agent" : "member",
            id: member.id,
            label: member.name,
          }),
        );
      }
      for (const agent of current.agents) {
        if (seenActors.has(agent.id)) continue;
        seenActors.add(agent.id);
        out.push(
          candidate(
            { kind: "agent", id: agent.id, label: agent.name },
            agent.summary ?? agent.status,
          ),
        );
      }
    }

    const committed = committedMessages(messages, streaming);
    for (const message of [...committed].reverse().slice(0, SOURCE_LIMIT)) {
      const anchor = message.id === messageId ? "Thread anchor · " : "";
      out.push(
        candidate(
          {
            kind: "message",
            id: message.id,
            chatId,
            label: `Message ${message.position} (${message.role})`,
          },
          `${anchor}${message.preview}`,
        ),
      );
    }

    if (current) {
      const decisions = [...current.decisions].sort(
        (a, b) => b.created_at_ms - a.created_at_ms,
      );
      for (const decision of decisions) {
        out.push(
          candidate(
            {
              kind: "decision",
              id: decision.id,
              chatId,
              label: `Decision by ${decision.author.name} (${decision.status})`,
            },
            messagePreview(decision.body),
            decision.scope,
          ),
        );
      }
    }

    const others = accessibleChats(chats, chatId);
    if (goal?.content && chatHref(chatId)) {
      out.push(
        candidate(
          {
            kind: "goal",
            id: chatId,
            chatId,
            label: `Goal (${goal.status})`,
          },
          `This chat · ${messagePreview(goal.content)}`,
        ),
      );
    }
    for (const chat of others) {
      const otherGoal = threads[chat.id]?.thread.goal ?? chat.goal;
      if (!otherGoal?.content) continue;
      out.push(
        candidate(
          {
            kind: "goal",
            id: chat.id,
            chatId: chat.id,
            label: `Goal of chat ${shortChat(chat)}`,
          },
          `${chat.title || chat.id} · ${messagePreview(otherGoal.content)}`,
        ),
      );
    }
    for (const chat of others) {
      out.push(
        candidate(
          { kind: "chat", id: chat.id, label: `Chat ${shortChat(chat)}` },
          chat.title || chat.id,
        ),
      );
    }

    const seenArtifacts = new Set<string>();
    const addArtifact = (owner: string, relPath: string) => {
      const href = artifactHref(owner, relPath);
      if (!href || seenArtifacts.has(href)) return;
      seenArtifacts.add(href);
      out.push(
        candidate(
          {
            kind: "artifact",
            id: relPath,
            chatId: owner,
            label: artifactFileName(relPath),
          },
          relPath,
        ),
      );
    };
    const workspaceArtifacts =
      workspace.currentData?.chat_id === chatId
        ? workspace.currentData.artifacts
        : [];
    for (const artifact of [...workspaceArtifacts]
      .sort((a, b) => b.modified_at_ms - a.modified_at_ms)
      .slice(0, SOURCE_LIMIT))
      addArtifact(chatId, artifact.rel_path);
    const committedIds = new Set(committed.map((message) => message.id));
    for (const link of artifactLinksInMessages(messages, committedIds).slice(
      0,
      SOURCE_LIMIT,
    ))
      addArtifact(link.owner, link.relPath);
    return out;
  }, [
    open,
    snapshot,
    chatId,
    messageId,
    messages,
    streaming,
    goal,
    chats,
    threads,
    workspace.currentData,
  ]);

  const { groups, options, hidden } = useMemo(() => {
    const terms = query.toLowerCase().split(/\s+/u).filter(Boolean);
    const limit = terms.length > 0 ? SEARCH_LIMIT : BROWSE_LIMIT;
    const byKind = new Map<ReferenceKind, Candidate[]>();
    for (const item of candidates) {
      if (!terms.every((term) => item.search.includes(term))) continue;
      const list = byKind.get(item.ref.kind) ?? [];
      list.push(item);
      byKind.set(item.ref.kind, list);
    }
    const result: Group[] = [];
    let skipped = 0;
    for (const kind of GROUP_ORDER) {
      const list = byKind.get(kind);
      if (!list?.length) continue;
      skipped += Math.max(0, list.length - limit);
      result.push({
        kind,
        items: list.slice(0, limit),
        hidden: Math.max(0, list.length - limit),
      });
    }
    return {
      groups: result,
      options: result.flatMap((group) => group.items),
      hidden: skipped,
    };
  }, [candidates, query]);

  const optionId = useCallback(
    (index: number) => `${baseId}-option-${index}`,
    [baseId],
  );
  const activeIndex = options.length
    ? Math.min(active, options.length - 1)
    : -1;

  const close = useCallback((restoreFocus: boolean) => {
    setOpen(false);
    setQuery("");
    setActive(0);
    if (restoreFocus) buttonRef.current?.focus();
  }, []);

  const pick = useCallback(
    (item: Candidate) => {
      close(true);
      onPick(item.ref);
    },
    [close, onPick],
  );

  useEffect(() => {
    if (open) inputRef.current?.focus();
  }, [open]);

  useEffect(() => {
    if (disabled && open) close(false);
  }, [disabled, open, close]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: PointerEvent | MouseEvent) => {
      const root = rootRef.current;
      if (root && event.target instanceof Node && root.contains(event.target))
        return;
      close(false);
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("mousedown", onPointerDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("mousedown", onPointerDown);
    };
  }, [open, close]);

  useEffect(() => {
    if (activeIndex < 0) return;
    const element = document.getElementById(optionId(activeIndex));
    if (typeof element?.scrollIntoView === "function")
      element.scrollIntoView({ block: "nearest" });
  }, [activeIndex, optionId]);

  const onKeyDown = (event: React.KeyboardEvent<HTMLInputElement>) => {
    if (event.nativeEvent.isComposing) return;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      if (options.length)
        setActive(Math.min(activeIndex + 1, options.length - 1));
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      if (options.length) setActive(Math.max(activeIndex - 1, 0));
    } else if (event.key === "Enter") {
      event.preventDefault();
      if (activeIndex >= 0) pick(options[activeIndex]);
    }
  };

  // Escape closes only the picker, wherever focus sits inside it.
  const onRootKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (!open || event.key !== "Escape") return;
    event.preventDefault();
    event.stopPropagation();
    close(true);
  };

  const onBlur = (event: React.FocusEvent<HTMLDivElement>) => {
    const next = event.relatedTarget;
    if (
      next instanceof Node &&
      rootRef.current &&
      !rootRef.current.contains(next)
    )
      close(false);
  };

  let index = -1;
  return (
    <div
      className={styles.root}
      ref={rootRef}
      onBlur={onBlur}
      onKeyDown={onRootKeyDown}
    >
      <Tooltip
        content="Insert reference"
        delayDuration={150}
        open={open ? false : undefined}
      >
        <IconButton
          ref={buttonRef}
          variant="ghost"
          size="sm"
          icon={Link2}
          aria-label="Insert reference"
          aria-haspopup="dialog"
          aria-expanded={open}
          aria-controls={open ? dialogId : undefined}
          disabled={disabled}
          title={disabled ? "Insert reference" : undefined}
          className={styles.trigger}
          onClick={() => (open ? close(false) : setOpen(true))}
        />
      </Tooltip>
      {open && (
        <div
          id={dialogId}
          role="dialog"
          aria-label="Insert reference"
          className={styles.popover}
          onMouseDown={(event) => {
            // Clicks on notes or padding keep focus in the search field.
            if (event.target !== inputRef.current) event.preventDefault();
          }}
        >
          <input
            ref={inputRef}
            className={styles.search}
            type="text"
            role="combobox"
            aria-label="Search references"
            aria-expanded="true"
            aria-controls={listId}
            aria-autocomplete="list"
            aria-activedescendant={
              activeIndex >= 0 ? optionId(activeIndex) : undefined
            }
            placeholder="People, agents, messages, decisions, chats…"
            autoComplete="off"
            spellCheck={false}
            value={query}
            onChange={(event) => {
              setQuery(event.target.value);
              setActive(0);
            }}
            onKeyDown={onKeyDown}
          />
          <div
            id={listId}
            role="listbox"
            aria-label="References"
            className={styles.list}
          >
            {groups.map((group) => {
              const labelId = `${baseId}-group-${group.kind}`;
              return (
                <div
                  key={group.kind}
                  role="group"
                  aria-labelledby={labelId}
                  className={styles.group}
                >
                  <div
                    id={labelId}
                    role="presentation"
                    className={styles.groupLabel}
                  >
                    {GROUP_TITLES[group.kind]}
                  </div>
                  {group.items.map((item) => {
                    index += 1;
                    const position = index;
                    const selected = position === activeIndex;
                    return (
                      <div
                        key={item.key}
                        id={optionId(position)}
                        role="option"
                        aria-selected={selected}
                        className={
                          selected
                            ? `${styles.option} ${styles.active}`
                            : styles.option
                        }
                        onMouseDown={(event) => event.preventDefault()}
                        onMouseEnter={() => setActive(position)}
                        onClick={() => pick(item)}
                      >
                        <span className={styles.optionLabel}>
                          {item.ref.label}
                        </span>
                        {item.detail && (
                          <span className={styles.optionDetail}>
                            {item.detail}
                          </span>
                        )}
                      </div>
                    );
                  })}
                </div>
              );
            })}
          </div>
          {options.length === 0 && (
            <p className={styles.note} role="status">
              {query.trim()
                ? "No references match."
                : "Nothing to reference yet."}
            </p>
          )}
          {hidden > 0 && (
            <p className={styles.note}>
              {hidden} more not shown — type to narrow the list.
            </p>
          )}
          {workspace.isLoading && (
            <p className={styles.note} role="status">
              Loading artifacts…
            </p>
          )}
          {workspace.isError && (
            <p className={styles.note}>Artifacts are unavailable right now.</p>
          )}
          <p className={styles.note}>
            Inserts a link into your draft. Nothing is sent, and readers still
            need access to open it.
          </p>
        </div>
      )}
    </div>
  );
}
