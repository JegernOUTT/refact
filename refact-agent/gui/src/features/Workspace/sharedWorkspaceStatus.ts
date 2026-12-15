import { createAction, createReducer } from "@reduxjs/toolkit";
import type { RootState } from "../../app/store";
import { accountChanged } from "../../services/refact/eventBus/account";
import type { WorkspaceState } from "./workspaceSlice";

export type SyncIssue = "load" | "save" | "conflict" | "denied";
export type WorkspaceSyncStatus = {
  enabled: boolean;
  ready?: boolean;
  savedIds: string[];
  defaultUnavailable?: boolean;
  canSaveCopy?: boolean;
  volatile?: boolean;
  issue?: SyncIssue;
};

const initial: WorkspaceSyncStatus = { enabled: false, savedIds: [] };

export const sharedWorkspacesReceived = createAction<{
  workspace: WorkspaceState;
  chats: { id: string; title?: string }[];
  removed: string[];
  catalogAppKeys?: { id: string; keys: string[] }[];
}>("sharedWorkspaces/received");
export const workspaceSyncChanged = createAction<WorkspaceSyncStatus>(
  "sharedWorkspaces/status",
);
export const workspaceSyncReducer = createReducer(initial, (builder) => {
  builder
    .addCase(accountChanged, () => initial)
    .addCase(workspaceSyncChanged, (_, action) => action.payload);
});

export const selectSharedWorkspaceIds = (state: RootState): readonly string[] =>
  state.workspaceSync.savedIds;
export const selectWorkspaceSyncEnabled = (state: RootState) =>
  state.workspaceSync.enabled;
