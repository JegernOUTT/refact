import { createSlice, PayloadAction } from "@reduxjs/toolkit";
import type { RootState } from "../../app/store";

export type BackendStatus = "unknown" | "online" | "offline";
export type SseStatus = "disconnected" | "connecting" | "connected";

export type SseConnectionInfo = {
  status: SseStatus;
  lastEventAt: number | null;
  retryCount: number;
  error: string | null;
};

export type ConnectionState = {
  browserOnline: boolean;
  backendStatus: BackendStatus;
  backendLastOkAt: number | null;
  backendError: string | null;
  sseConnections: Partial<Record<string, SseConnectionInfo>>;
  visibleChatMounts?: Partial<Record<string, number>>;
  suspended?: boolean;
};

const initialState: ConnectionState = {
  browserOnline: typeof navigator !== "undefined" ? navigator.onLine : true,
  backendStatus: "unknown",
  backendLastOkAt: null,
  backendError: null,
  sseConnections: {},
  visibleChatMounts: {},
  suspended: false,
};

export const connectionSlice = createSlice({
  name: "connection",
  initialState,
  reducers: {
    setBrowserOnline: (state, action: PayloadAction<boolean>) => {
      state.browserOnline = action.payload;
    },

    setBackendStatus: (
      state,
      action: PayloadAction<{
        status: BackendStatus;
        error?: string | null;
      }>,
    ) => {
      state.backendStatus = action.payload.status;
      if (action.payload.status === "online") {
        state.backendLastOkAt = Date.now();
        state.backendError = null;
      } else if (action.payload.error) {
        state.backendError = action.payload.error;
      }
    },

    setSseStatus: (
      state,
      action: PayloadAction<{
        chatId: string;
        status: SseStatus;
        error?: string | null;
      }>,
    ) => {
      const { chatId, status, error } = action.payload;
      const existing = state.sseConnections[chatId];

      if (!existing) {
        state.sseConnections[chatId] = {
          status,
          lastEventAt: status === "connected" ? Date.now() : null,
          retryCount: status === "disconnected" ? 1 : 0,
          error: error ?? null,
        };
      } else {
        existing.status = status;
        if (status === "connected") {
          existing.lastEventAt = Date.now();
          existing.retryCount = 0;
          existing.error = null;
        } else if (status === "disconnected") {
          existing.retryCount += 1;
          if (error) {
            existing.error = error;
          }
        }
      }
    },

    sseEventReceived: (state, action: PayloadAction<{ chatId: string }>) => {
      const conn = state.sseConnections[action.payload.chatId];
      if (conn) {
        conn.lastEventAt = Date.now();
      }
    },

    resetSseRetryCount: (state, action: PayloadAction<{ chatId: string }>) => {
      const conn = state.sseConnections[action.payload.chatId];
      if (conn) {
        conn.retryCount = 0;
      }
    },

    removeSseConnection: (state, action: PayloadAction<{ chatId: string }>) => {
      // eslint-disable-next-line @typescript-eslint/no-dynamic-delete
      delete state.sseConnections[action.payload.chatId];
    },

    clearAllSseConnections: (state) => {
      state.sseConnections = {};
    },

    registerVisibleChatMount: (
      state,
      action: PayloadAction<{ chatId: string }>,
    ) => {
      const mounts = (state.visibleChatMounts ??= {});
      const count = mounts[action.payload.chatId] ?? 0;
      mounts[action.payload.chatId] = count + 1;
    },

    unregisterVisibleChatMount: (
      state,
      action: PayloadAction<{ chatId: string }>,
    ) => {
      const mounts = state.visibleChatMounts;
      if (!mounts) return;
      const count = mounts[action.payload.chatId] ?? 0;
      if (count <= 1) {
        // eslint-disable-next-line @typescript-eslint/no-dynamic-delete
        delete mounts[action.payload.chatId];
        return;
      }
      mounts[action.payload.chatId] = count - 1;
    },

    setConnectionSuspended: (state, action: PayloadAction<boolean>) => {
      state.suspended = action.payload;
    },
  },
});

export const {
  setBrowserOnline,
  setBackendStatus,
  setSseStatus,
  sseEventReceived,
  resetSseRetryCount,
  removeSseConnection,
  clearAllSseConnections,
  registerVisibleChatMount,
  unregisterVisibleChatMount,
  setConnectionSuspended,
} = connectionSlice.actions;

export const selectBrowserOnline = (state: RootState) =>
  state.connection.browserOnline;

// navigator.onLine describes general connectivity, not the authenticated
// daemon serving this document. Keep it unchanged for all other bindings.
export const selectEngineNetworkAvailable = (state: RootState) =>
  state.eventBus.localDaemon
    ? state.eventBus.status === "connected" &&
      state.connection.backendStatus === "online"
    : selectBrowserOnline(state);

export const selectBackendStatus = (state: RootState) =>
  state.connection.backendStatus;

export const selectBackendLastOkAt = (state: RootState) =>
  state.connection.backendLastOkAt;

export const selectSseConnections = (state: RootState) =>
  state.connection.sseConnections;

export const selectVisibleChatMountIds = (state: RootState): string[] =>
  Object.entries(state.connection.visibleChatMounts ?? {})
    .filter(([, count]) => (count ?? 0) > 0)
    .map(([chatId]) => chatId);

const isChatMounted = (state: RootState, chatId: string): boolean =>
  (state.connection.visibleChatMounts?.[chatId] ?? 0) > 0;

export const selectSseConnectionForChat = (state: RootState, chatId: string) =>
  state.connection.sseConnections[chatId];

export const selectSseStatusForChat = (state: RootState, chatId: string) =>
  state.connection.sseConnections[chatId]?.status ?? null;

export const selectCurrentChatSseStatus = (
  state: RootState,
): SseStatus | null => {
  if (state.connection.suspended) return null;
  const currentId = state.chat.current_thread_id;
  if (!currentId) return null;
  if (!isChatMounted(state, currentId)) return null;
  const conn = state.connection.sseConnections[currentId];
  return conn?.status ?? "connecting";
};

export const selectGlobalSseStatus = (state: RootState): SseStatus => {
  const connections = Object.values(state.connection.sseConnections).filter(
    (c): c is SseConnectionInfo => c !== undefined,
  );
  if (connections.length === 0) return "disconnected";
  if (connections.some((c) => c.status === "connecting")) return "connecting";
  if (connections.every((c) => c.status === "connected")) return "connected";
  return "disconnected";
};

export const selectIsFullyConnected = (state: RootState): boolean => {
  if (!selectEngineNetworkAvailable(state)) return false;
  if (state.connection.backendStatus !== "online") return false;
  const sseStatus = selectCurrentChatSseStatus(state);
  if (sseStatus === null) return true;
  return sseStatus === "connected";
};

export const selectConnectionProblem = (state: RootState): string | null => {
  if (!state.eventBus.localDaemon && !selectBrowserOnline(state)) {
    return "Browser is offline";
  }
  if (state.connection.backendStatus === "offline") {
    return "Backend server unreachable";
  }
  if (
    state.connection.backendStatus === "unknown" ||
    !selectEngineNetworkAvailable(state)
  ) {
    return "Connecting to backend...";
  }
  const currentSseStatus = selectCurrentChatSseStatus(state);
  if (currentSseStatus === null) {
    return null;
  }
  if (currentSseStatus === "disconnected") {
    return "Real-time connection lost";
  }
  if (currentSseStatus === "connecting") {
    return "Connecting...";
  }
  return null;
};

export const selectMaxRetryCount = (state: RootState): number => {
  const connections = Object.values(state.connection.sseConnections).filter(
    (c): c is SseConnectionInfo => c !== undefined,
  );
  if (connections.length === 0) return 0;
  return Math.max(...connections.map((c) => c.retryCount));
};

export default connectionSlice.reducer;
