import { useEffect, useRef, useCallback, useState } from "react";
import { shallowEqual, useStore } from "react-redux";
import { v4 as uuidv4 } from "uuid";
import type { AppStore } from "../app/store";
import {
  confirmSettingsReceipt,
  sameSettingsConnection,
} from "../features/Chat/Thread/versionedSettings";
import { isLocalDraftChatId } from "../features/Chat/Thread/draftSettings";
import { revokePendingSubmissionAuthority } from "../features/Chat/PendingSubmission/state";
import { useAppDispatch } from "./useAppDispatch";
import { useAppSelector } from "./useAppSelector";
import {
  applyChatEvent,
  beginChatSettingsStream,
  clearSseRefreshRequest,
  clearThreadSubscriptionFailure,
  markThreadSseError,
  openChatForSubscription,
} from "../features/Chat/Thread/actions";
import {
  selectCurrentThreadId,
  selectRuntimeById,
  selectSseRefreshRequested,
} from "../features/Chat/Thread/selectors";
import {
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "../services/refact/apiUrl";
import { ChatCommandHttpError } from "../services/refact/chatCommands";
import {
  decodeChatThreadEvent,
  type ChatEventEnvelope,
} from "../services/refact/chatSubscription";
import {
  captureChatOpenReset,
  requestBusTopicReset,
  subscribeToBus,
} from "../services/refact/eventBus/store";
import {
  setSseStatus,
  sseEventReceived,
  removeSseConnection,
  selectVisibleChatMountIds,
  setConnectionSuspended,
} from "../features/Connection";
import { getChatById } from "../features/History/historySlice";
import { processCompleted } from "../features/Notifications";
import {
  captureAgentRosterConnection,
  receiveAgentRosterEvent,
  rejectAgentRosterStream,
} from "../services/refact/backgroundAgents";
import type { AgentRosterSource } from "../features/AgentsPanel/agentsPanelSlice";
import {
  MAX_BUFFERED_STREAM_TEXT_UNITS,
  MAX_MERGED_DELTA_OPS,
  hasVisibleStreamDelta,
  hasAnswerStreamDelta,
  streamDeltaFlushDelayMs,
  streamDeltaTextUnits,
  subchatFlushDelayMs,
  backgroundAgentFlushDelayMs,
  isImmediateBackgroundAgentUpdate,
} from "./chatStreamBatching";

type FlushHandle =
  | { type: "timeout"; id: ReturnType<typeof setTimeout> }
  | { type: "raf"; id: number };

function requestNextFrame(cb: () => void): FlushHandle | null {
  if (typeof globalThis.requestAnimationFrame !== "function") return null;
  return {
    type: "raf",
    id: globalThis.requestAnimationFrame(() => cb()),
  };
}

function cancelScheduledFlush(handle: FlushHandle) {
  if (handle.type === "raf") {
    if (typeof globalThis.cancelAnimationFrame === "function") {
      globalThis.cancelAnimationFrame(handle.id);
    }
    return;
  }
  clearTimeout(handle.id);
}

function isDocumentVisible(): boolean {
  if (typeof document === "undefined") return true;
  return document.visibilityState !== "hidden";
}

type PickDesiredChatSubscriptionsArgs = {
  visibleThreadIds?: string[];
  documentVisible?: boolean;
};

export function pickDesiredChatSubscriptions({
  visibleThreadIds = [],
  documentVisible = true,
}: PickDesiredChatSubscriptionsArgs): string[] {
  if (!documentVisible) return [];

  const ordered: string[] = [];
  const seen = new Set<string>();
  const push = (id: string | null | undefined) => {
    if (!id || isLocalDraftChatId(id) || seen.has(id)) return;
    seen.add(id);
    ordered.push(id);
  };

  for (const id of visibleThreadIds) {
    push(id);
  }

  return ordered;
}

const ACTIVITY_THROTTLE_MS = 500;
const threadInterest = (chat_id: string) =>
  ({ topic: "chat.thread", chat_id }) as const;

export function useAllChatsSubscription() {
  const dispatch = useAppDispatch();
  const store = useStore.withTypes<AppStore>()();
  const connectionScope = useAppSelector(
    (state) =>
      [
        getEngineEndpointIdentity(state.config),
        state.config.apiKey,
        state.current_project.projectRoot,
        state.current_project.name,
        JSON.stringify(state.current_project.workspaceRoots),
        state.config.currentWorkspaceName,
      ] as const,
    shallowEqual,
  );
  const hasEndpoint = useAppSelector((state) =>
    hasUsableEngineEndpoint(state.config),
  );
  const activeChatId = useAppSelector(selectCurrentThreadId);
  const visibleThreadIds = useAppSelector(
    (state) =>
      selectVisibleChatMountIds(state).filter(
        (id) => !state.chat.threads[id]?.draft_settings,
      ),
    shallowEqual,
  );
  const sseRefreshRequested = useAppSelector(selectSseRefreshRequested);
  const [documentVisible, setDocumentVisible] = useState(isDocumentVisible);

  const subscriptionsRef = useRef(
    new Map<string, { stop: () => void; reset: (retry?: boolean) => void }>(),
  );
  const lastActivityDispatchRef = useRef(new Map<string, number>());
  const streamDeltaFlushRef = useRef(new Map<string, FlushHandle>());
  const pendingStreamDeltaRef = useRef(
    new Map<string, Extract<ChatEventEnvelope, { type: "stream_delta" }>>(),
  );
  const subchatFlushRef = useRef(new Map<string, FlushHandle>());
  const pendingSubchatUpdateRef = useRef(
    new Map<string, Extract<ChatEventEnvelope, { type: "subchat_update" }>>(),
  );
  const backgroundAgentFlushRef = useRef(new Map<string, FlushHandle>());
  const pendingBackgroundAgentUpdatesRef = useRef(
    new Map<
      string,
      Map<
        string,
        {
          source: AgentRosterSource;
          envelope: Extract<
            ChatEventEnvelope,
            { type: "background_agent_updated" }
          >;
        }
      >
    >(),
  );
  const streamedBytesRef = useRef(new Map<string, number>());
  const visibleStreamMessageRef = useRef(new Map<string, string>());
  const answerStreamMessageRef = useRef(new Map<string, string>());
  const pendingBytesRef = useRef(new Map<string, number>());

  const clearStreamDeltaFlushForChat = useCallback((chatId: string) => {
    const handle = streamDeltaFlushRef.current.get(chatId);
    if (handle != null) {
      cancelScheduledFlush(handle);
      streamDeltaFlushRef.current.delete(chatId);
    }
  }, []);

  const clearSubchatFlushForChat = useCallback((chatId: string) => {
    const handle = subchatFlushRef.current.get(chatId);
    if (handle != null) {
      cancelScheduledFlush(handle);
      subchatFlushRef.current.delete(chatId);
    }
  }, []);

  const clearBackgroundAgentFlushForChat = useCallback((chatId: string) => {
    const handle = backgroundAgentFlushRef.current.get(chatId);
    if (handle != null) {
      cancelScheduledFlush(handle);
      backgroundAgentFlushRef.current.delete(chatId);
    }
  }, []);

  const flushPendingBackgroundAgentUpdatesForChat = useCallback(
    (chatId: string) => {
      const pending = pendingBackgroundAgentUpdatesRef.current.get(chatId);
      if (!pending) return;
      pendingBackgroundAgentUpdatesRef.current.delete(chatId);
      for (const { source, envelope } of [...pending.values()].sort((a, b) =>
        BigInt(a.envelope.seq) < BigInt(b.envelope.seq) ? -1 : 1,
      )) {
        if (!dispatch(receiveAgentRosterEvent(source, envelope))) continue;
        dispatch(applyChatEvent(envelope));
      }
    },
    [dispatch],
  );

  const flushPendingStreamDeltaForChat = useCallback(
    (chatId: string) => {
      const pending = pendingStreamDeltaRef.current.get(chatId);
      if (!pending) return;
      pendingStreamDeltaRef.current.delete(chatId);
      pendingBytesRef.current.delete(chatId);
      dispatch(applyChatEvent(pending));
    },
    [dispatch],
  );

  const flushPendingSubchatUpdateForChat = useCallback(
    (chatId: string) => {
      const pending = pendingSubchatUpdateRef.current.get(chatId);
      if (!pending) return;
      pendingSubchatUpdateRef.current.delete(chatId);
      dispatch(applyChatEvent(pending));
    },
    [dispatch],
  );

  const getFlushDelayMs = useCallback(
    (chatId: string): number => {
      return streamDeltaFlushDelayMs(
        chatId === activeChatId,
        streamedBytesRef.current.get(chatId) ?? 0,
      );
    },
    [activeChatId],
  );

  const scheduleStreamDeltaFlushForChat = useCallback(
    (chatId: string) => {
      if (streamDeltaFlushRef.current.has(chatId)) return;

      const delayMs = getFlushDelayMs(chatId);

      const flush = () => {
        streamDeltaFlushRef.current.delete(chatId);
        flushPendingStreamDeltaForChat(chatId);
      };

      if (delayMs <= 0) {
        const frameHandle = requestNextFrame(flush);
        if (frameHandle) {
          streamDeltaFlushRef.current.set(chatId, frameHandle);
          return;
        }
      }

      streamDeltaFlushRef.current.set(chatId, {
        type: "timeout",
        id: setTimeout(flush, Math.max(delayMs, 0)),
      });
    },
    [flushPendingStreamDeltaForChat, getFlushDelayMs],
  );

  const scheduleSubchatFlushForChat = useCallback(
    (chatId: string) => {
      if (subchatFlushRef.current.has(chatId)) return;

      const flush = () => {
        subchatFlushRef.current.delete(chatId);
        flushPendingSubchatUpdateForChat(chatId);
      };
      const delayMs = subchatFlushDelayMs(chatId === activeChatId);

      subchatFlushRef.current.set(chatId, {
        type: "timeout",
        id: setTimeout(flush, delayMs),
      });
    },
    [activeChatId, flushPendingSubchatUpdateForChat],
  );

  const scheduleBackgroundAgentFlushForChat = useCallback(
    (chatId: string) => {
      if (backgroundAgentFlushRef.current.has(chatId)) return;
      backgroundAgentFlushRef.current.set(chatId, {
        type: "timeout",
        id: setTimeout(
          () => {
            backgroundAgentFlushRef.current.delete(chatId);
            flushPendingBackgroundAgentUpdatesForChat(chatId);
          },
          backgroundAgentFlushDelayMs(chatId === activeChatId),
        ),
      });
    },
    [activeChatId, flushPendingBackgroundAgentUpdatesForChat],
  );

  const enqueueBackgroundAgentUpdate = useCallback(
    (
      chatId: string,
      envelope: Extract<
        ChatEventEnvelope,
        { type: "background_agent_updated" }
      >,
      source: AgentRosterSource,
    ) => {
      const pending =
        pendingBackgroundAgentUpdatesRef.current.get(chatId) ??
        new Map<
          string,
          {
            source: AgentRosterSource;
            envelope: Extract<
              ChatEventEnvelope,
              { type: "background_agent_updated" }
            >;
          }
        >();
      pending.set(envelope.agent.agent_id, { source, envelope });
      pendingBackgroundAgentUpdatesRef.current.set(chatId, pending);
      if (isImmediateBackgroundAgentUpdate(envelope.agent)) {
        clearBackgroundAgentFlushForChat(chatId);
        flushPendingBackgroundAgentUpdatesForChat(chatId);
      } else {
        scheduleBackgroundAgentFlushForChat(chatId);
      }
    },
    [
      clearBackgroundAgentFlushForChat,
      flushPendingBackgroundAgentUpdatesForChat,
      scheduleBackgroundAgentFlushForChat,
    ],
  );

  const enqueueStreamDelta = useCallback(
    (
      chatId: string,
      envelope: Extract<ChatEventEnvelope, { type: "stream_delta" }>,
    ) => {
      // streamedCharsRef: total chars seen in this stream (never decrements),
      // used only for adaptive flush-tier selection.
      // pendingCharsRef: chars currently sitting in the pending buffer,
      // updated precisely after merge/replace — used for the force-flush cap.
      const deltaTextLen = streamDeltaTextUnits(envelope.ops);
      streamedBytesRef.current.set(
        chatId,
        (streamedBytesRef.current.get(chatId) ?? 0) + deltaTextLen,
      );

      const pending = pendingStreamDeltaRef.current.get(chatId);
      if (pending && pending.message_id === envelope.message_id) {
        const mergedOpsLen = pending.ops.length + envelope.ops.length;
        if (mergedOpsLen <= MAX_MERGED_DELTA_OPS) {
          // Merging: add incoming chars to existing pending buffer
          pending.seq = envelope.seq;
          pending.ops.push(...envelope.ops);
          pendingBytesRef.current.set(
            chatId,
            (pendingBytesRef.current.get(chatId) ?? 0) + deltaTextLen,
          );
        } else {
          // Too many ops: flush existing, start fresh with incoming envelope
          flushPendingStreamDeltaForChat(chatId); // resets pendingBytesRef
          pendingStreamDeltaRef.current.set(chatId, {
            ...envelope,
            ops: [...envelope.ops],
          });
          pendingBytesRef.current.set(chatId, deltaTextLen);
        }
      } else {
        // Different message or no pending: flush existing, start with incoming
        flushPendingStreamDeltaForChat(chatId); // resets pendingBytesRef
        pendingStreamDeltaRef.current.set(chatId, {
          ...envelope,
          ops: [...envelope.ops],
        });
        pendingBytesRef.current.set(chatId, deltaTextLen);
      }

      const firstVisible =
        visibleStreamMessageRef.current.get(chatId) !== envelope.message_id &&
        hasVisibleStreamDelta(envelope.ops);
      if (firstVisible)
        visibleStreamMessageRef.current.set(chatId, envelope.message_id);

      const firstAnswer =
        answerStreamMessageRef.current.get(chatId) !== envelope.message_id &&
        hasAnswerStreamDelta(envelope.ops);
      if (firstAnswer)
        answerStreamMessageRef.current.set(chatId, envelope.message_id);

      const bufferedChars = pendingBytesRef.current.get(chatId) ?? 0;
      if (
        firstVisible ||
        firstAnswer ||
        bufferedChars > MAX_BUFFERED_STREAM_TEXT_UNITS
      ) {
        clearStreamDeltaFlushForChat(chatId);
        flushPendingStreamDeltaForChat(chatId);
        return;
      }

      scheduleStreamDeltaFlushForChat(chatId);
    },
    [
      flushPendingStreamDeltaForChat,
      scheduleStreamDeltaFlushForChat,
      clearStreamDeltaFlushForChat,
    ],
  );

  const enqueueSubchatUpdate = useCallback(
    (
      chatId: string,
      envelope: Extract<ChatEventEnvelope, { type: "subchat_update" }>,
    ) => {
      const pending = pendingSubchatUpdateRef.current.get(chatId);
      if (
        pending &&
        pending.tool_call_id === envelope.tool_call_id &&
        pending.chat_id === envelope.chat_id
      ) {
        pendingSubchatUpdateRef.current.set(chatId, {
          ...pending,
          seq: envelope.seq,
          subchat_id: envelope.subchat_id,
          attached_files: envelope.attached_files ?? pending.attached_files,
        });
      } else {
        flushPendingSubchatUpdateForChat(chatId);
        pendingSubchatUpdateRef.current.set(chatId, envelope);
      }

      scheduleSubchatFlushForChat(chatId);
    },
    [flushPendingSubchatUpdateForChat, scheduleSubchatFlushForChat],
  );

  const discardPending = useCallback(
    (chatId: string) => {
      clearStreamDeltaFlushForChat(chatId);
      clearSubchatFlushForChat(chatId);
      clearBackgroundAgentFlushForChat(chatId);
      pendingStreamDeltaRef.current.delete(chatId);
      pendingSubchatUpdateRef.current.delete(chatId);
      pendingBackgroundAgentUpdatesRef.current.delete(chatId);
      streamedBytesRef.current.delete(chatId);
      visibleStreamMessageRef.current.delete(chatId);
      answerStreamMessageRef.current.delete(chatId);
      pendingBytesRef.current.delete(chatId);
    },
    [
      clearStreamDeltaFlushForChat,
      clearSubchatFlushForChat,
      clearBackgroundAgentFlushForChat,
    ],
  );

  const flushPending = useCallback(
    (chatId: string) => {
      clearBackgroundAgentFlushForChat(chatId);
      flushPendingBackgroundAgentUpdatesForChat(chatId);
      clearSubchatFlushForChat(chatId);
      flushPendingSubchatUpdateForChat(chatId);
      clearStreamDeltaFlushForChat(chatId);
      flushPendingStreamDeltaForChat(chatId);
    },
    [
      clearBackgroundAgentFlushForChat,
      flushPendingBackgroundAgentUpdatesForChat,
      clearSubchatFlushForChat,
      flushPendingSubchatUpdateForChat,
      clearStreamDeltaFlushForChat,
      flushPendingStreamDeltaForChat,
    ],
  );

  const enqueueRef = useRef({
    enqueueStreamDelta,
    enqueueSubchatUpdate,
    enqueueBackgroundAgentUpdate,
  });
  enqueueRef.current = {
    enqueueStreamDelta,
    enqueueSubchatUpdate,
    enqueueBackgroundAgentUpdate,
  };

  const subscribe = useCallback(
    (chatId: string) => {
      const interest = threadInterest(chatId);
      let lastSeq: bigint | null = null;
      let epoch: string | null = null;
      let awaitingReset = false;
      const settingsState = store.getState();
      let active = true;
      let notFound = false;
      let unloaded = false;
      let openFailed = false;
      let attemptedOpen = false;
      let opening = false;
      let denied = false;
      let openCurrent: (() => boolean) | undefined;
      let retryCurrent: (() => boolean) | undefined;
      const loseAuthority = () => {
        lastSeq = null;
        discardPending(chatId);
        dispatch(setSseStatus({ chatId, status: "connecting" }));
      };
      const unavailable = (code: string, detail?: string, status = 0) => {
        awaitingReset = false;
        loseAuthority();
        if (
          code === "not_found" &&
          selectRuntimeById(store.getState(), chatId)?.locally_created
        )
          return;
        const error =
          detail ??
          (code === "unavailable"
            ? "Chat stream unavailable."
            : `Chat stream unavailable (${code}).`);
        const final = [
          "unauthorized",
          "revoked",
          "not_found",
          "invalid_scope",
          "unsupported_topic",
          "open_failed",
          "unavailable",
        ].includes(code);
        // The engine unloads idle chats, and a reopen can fail for a while.
        // Neither says that the reader lost the chat.
        const recoverable =
          code === "unavailable" ||
          (code === "open_failed" && ![401, 403, 404, 410].includes(status));
        dispatch(markThreadSseError({ id: chatId, error, final, recoverable }));
        dispatch(setSseStatus({ chatId, status: "disconnected", error }));
      };
      const open = () => {
        if (opening || denied) return;
        const owner = dispatch(captureChatOpenReset(chatId));
        if (owner?.resuming) return;
        attemptedOpen = true;
        openFailed = false;
        opening = true;
        const isCurrent = owner?.isCurrent;
        openCurrent = isCurrent;
        loseAuthority();
        dispatch(clearThreadSubscriptionFailure({ id: chatId }));
        void openChatForSubscription(store, chatId)
          .catch((error: unknown) => {
            if (
              active &&
              !denied &&
              openCurrent === isCurrent &&
              isCurrent?.() &&
              sameSettingsConnection(settingsState, store.getState())
            ) {
              openFailed = true;
              unavailable(
                "open_failed",
                error instanceof Error ? error.message : "Could not open chat.",
                error instanceof ChatCommandHttpError
                  ? error.status
                  : undefined,
              );
            }
          })
          .finally(() => {
            opening = false;
            const retry = retryCurrent;
            retryCurrent = undefined;
            if (
              active &&
              !denied &&
              notFound &&
              retry?.() &&
              sameSettingsConnection(settingsState, store.getState())
            )
              open();
          });
      };
      const reset = (retry = false) => {
        if (denied) return;
        const resuming = () =>
          dispatch(captureChatOpenReset(chatId))?.resuming === true;
        if (retry && (notFound || openFailed || (unloaded && !resuming()))) {
          open();
          return;
        }
        if (awaitingReset) return;
        awaitingReset = true;
        loseAuthority();
        dispatch(requestBusTopicReset(interest));
      };

      const runtime = selectRuntimeById(settingsState, chatId);
      const history = getChatById(settingsState, chatId);
      const needsOpen =
        !runtime?.locally_created &&
        !runtime?.fresh_settings_revision &&
        !runtime?.settings_revision &&
        !history?.session_state;
      loseAuthority();
      dispatch(clearThreadSubscriptionFailure({ id: chatId }));
      const stop = dispatch(
        subscribeToBus(
          interest,
          (frame) => {
            const state = store.getState();
            if (
              !sameSettingsConnection(settingsState, state) ||
              (runtime !== null && selectRuntimeById(state, chatId) === null)
            )
              return;
            if (frame.type === "unavailable") {
              const { code } = frame.payload as { code: string };
              if (code === "revoked" || code === "unauthorized") {
                denied = true;
                notFound = false;
                retryCurrent = undefined;
                revokePendingSubmissionAuthority(store, chatId);
                unavailable(code);
                return;
              }
              if (denied) return;
              notFound = code === "not_found";
              unloaded = code === "unavailable";
              const current = selectRuntimeById(store.getState(), chatId);
              if (
                notFound &&
                (!attemptedOpen || openCurrent?.() === false) &&
                !current?.locally_created &&
                !current?.fresh_settings_revision &&
                (getChatById(store.getState(), chatId) !== null ||
                  !current?.settings_revision)
              ) {
                if (opening)
                  retryCurrent = dispatch(captureChatOpenReset(chatId))
                    ?.isCurrent;
                else open();
              } else if (!opening || !notFound || lastSeq !== null) {
                unavailable(code);
              }
              return;
            }
            const decoded = decodeChatThreadEvent(
              frame.payload,
              chatId,
              frame.type,
            );
            if (!decoded) {
              reset();
              return;
            }
            let { envelope } = decoded;
            const seq = BigInt(envelope.seq);
            if (envelope.type === "snapshot") {
              denied = false;
              awaitingReset = false;
              notFound = false;
              unloaded = false;
              attemptedOpen = false;
              openFailed = false;
              openCurrent = undefined;
              retryCurrent = undefined;
              epoch = frame.epoch;
              lastSeq = seq;
              discardPending(chatId);
              dispatch(clearThreadSubscriptionFailure({ id: chatId }));
              dispatch(beginChatSettingsStream({ chatId, streamId: uuidv4() }));
            } else {
              if (awaitingReset) return;
              if (
                lastSeq === null ||
                epoch !== frame.epoch ||
                seq > lastSeq + 1n
              ) {
                reset();
                return;
              }
              if (seq <= lastSeq) return;
              lastSeq = seq;
              // The first snapshot can flush a queued edit before chat.settings
              // subscribes. Its checkpoint has no mutation ID; the thread delta does.
              confirmSettingsReceipt(store, chatId, frame);
            }

            const now = Date.now();
            const lastDispatch =
              lastActivityDispatchRef.current.get(chatId) ?? 0;
            if (now - lastDispatch >= ACTIVITY_THROTTLE_MS) {
              lastActivityDispatchRef.current.set(chatId, now);
              dispatch(sseEventReceived({ chatId }));
            }

            if (
              envelope.type === "background_agent_updated" ||
              envelope.type === "snapshot"
            ) {
              const { source, rosterAllowed } = dispatch(
                captureAgentRosterConnection(),
              );
              if (!decoded.rosterValid)
                dispatch(
                  rejectAgentRosterStream(
                    source,
                    new Error("Invalid agent roster schema"),
                  ),
                );
              const allowed = decoded.rosterValid && rosterAllowed;
              if (envelope.type === "background_agent_updated") {
                if (allowed) {
                  clearSubchatFlushForChat(chatId);
                  flushPendingSubchatUpdateForChat(chatId);
                  flushPendingStreamDeltaForChat(chatId);
                  enqueueRef.current.enqueueBackgroundAgentUpdate(
                    chatId,
                    envelope,
                    source,
                  );
                }
                return;
              }
              if (
                !allowed ||
                !dispatch(receiveAgentRosterEvent(source, envelope))
              )
                envelope = { ...envelope, background_agents: [] };
            }
            if (envelope.type === "stream_delta") {
              clearBackgroundAgentFlushForChat(chatId);
              flushPendingBackgroundAgentUpdatesForChat(chatId);
              clearSubchatFlushForChat(chatId);
              flushPendingSubchatUpdateForChat(chatId);
              enqueueRef.current.enqueueStreamDelta(chatId, envelope);
            } else if (envelope.type === "subchat_update") {
              clearBackgroundAgentFlushForChat(chatId);
              flushPendingBackgroundAgentUpdatesForChat(chatId);
              flushPendingStreamDeltaForChat(chatId);
              enqueueRef.current.enqueueSubchatUpdate(chatId, envelope);
            } else {
              flushPending(chatId);
              if (envelope.type === "stream_finished") {
                streamedBytesRef.current.delete(chatId);
                visibleStreamMessageRef.current.delete(chatId);
                answerStreamMessageRef.current.delete(chatId);
              }
              if (
                envelope.type === "process_completed" &&
                envelope.mode !== "foreground"
              )
                dispatch(processCompleted(envelope));
              if (envelope.type === "snapshot")
                dispatch(setSseStatus({ chatId, status: "connected" }));
              dispatch(applyChatEvent(envelope));
            }
          },
          (error) => {
            awaitingReset = false;
            notFound = false;
            unloaded = false;
            openFailed = false;
            retryCurrent = undefined;
            if (error?.status === 403) {
              denied = true;
              revokePendingSubmissionAuthority(store, chatId);
            }
            if (error)
              unavailable(
                error.code ?? "open_failed",
                error.message,
                error.status,
              );
            else loseAuthority();
          },
        ),
      );
      let wasLive = Boolean(history?.session_state);
      let wasInHistory = Boolean(history);
      const watchHistory = store.subscribe(() => {
        const item = getChatById(store.getState(), chatId);
        const live = Boolean(item?.session_state);
        const inHistory = Boolean(item);
        const becameLive = live && !wasLive;
        const enteredHistory = inHistory && !wasInHistory;
        wasLive = live;
        wasInHistory = inHistory;
        if (notFound && becameLive) {
          notFound = false;
          for (const topic of [
            "chat.thread",
            "chat.settings",
            "chat.submission",
          ])
            dispatch(requestBusTopicReset({ topic, chat_id: chatId }));
        } else if (
          notFound &&
          enteredHistory &&
          !attemptedOpen &&
          !selectRuntimeById(store.getState(), chatId)?.locally_created &&
          !selectRuntimeById(store.getState(), chatId)?.fresh_settings_revision
        )
          open();
      });
      subscriptionsRef.current.set(chatId, {
        stop: () => {
          active = false;
          watchHistory();
          stop();
        },
        reset,
      });
      if (needsOpen) open();
    },
    [
      clearBackgroundAgentFlushForChat,
      clearSubchatFlushForChat,
      discardPending,
      dispatch,
      flushPending,
      flushPendingBackgroundAgentUpdatesForChat,
      flushPendingStreamDeltaForChat,
      flushPendingSubchatUpdateForChat,
      store,
    ],
  );

  const unsubscribe = useCallback(
    (chatId: string) => {
      const entry = subscriptionsRef.current.get(chatId);
      if (!entry) return;
      entry.stop();
      subscriptionsRef.current.delete(chatId);
      discardPending(chatId);
      lastActivityDispatchRef.current.delete(chatId);
      dispatch(removeSseConnection({ chatId }));
    },
    [dispatch, discardPending],
  );

  useEffect(
    () => () => {
      for (const id of subscriptionsRef.current.keys()) unsubscribe(id);
    },
    [connectionScope, unsubscribe],
  );

  useEffect(() => {
    const desired = new Set(
      hasEndpoint
        ? pickDesiredChatSubscriptions({ visibleThreadIds, documentVisible })
        : [],
    );
    for (const id of subscriptionsRef.current.keys()) {
      if (!desired.has(id)) unsubscribe(id);
    }
    for (const id of desired) {
      if (!subscriptionsRef.current.has(id)) subscribe(id);
    }
  }, [
    connectionScope,
    documentVisible,
    hasEndpoint,
    subscribe,
    unsubscribe,
    visibleThreadIds,
  ]);

  useEffect(() => {
    if (!sseRefreshRequested) return;
    const chats =
      typeof sseRefreshRequested === "string"
        ? [sseRefreshRequested]
        : sseRefreshRequested;
    for (const id of chats) subscriptionsRef.current.get(id)?.reset(true);
    dispatch(clearSseRefreshRequest());
  }, [dispatch, sseRefreshRequested]);

  useEffect(() => {
    if (typeof document === "undefined") return;
    dispatch(setConnectionSuspended(!isDocumentVisible()));
    const handleVisibilityChange = () => {
      const visible = isDocumentVisible();
      setDocumentVisible(visible);
      dispatch(setConnectionSuspended(!visible));
      if (!visible) {
        for (const id of subscriptionsRef.current.keys()) unsubscribe(id);
      }
    };
    document.addEventListener("visibilitychange", handleVisibilityChange);
    return () =>
      document.removeEventListener("visibilitychange", handleVisibilityChange);
  }, [dispatch, unsubscribe]);
}
