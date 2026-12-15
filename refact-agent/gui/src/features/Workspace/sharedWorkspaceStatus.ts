import { createAction, createReducer, createSelector } from "@reduxjs/toolkit";
import type { RootState } from "../../app/store";
import {
  accountChanged,
  chatAccessDenied,
  taskAccessDenied,
} from "../../services/refact/eventBus/account";
import { DEFAULT_WORKSPACE_ID } from "./namedWorkspaces";
import type { WorkspaceState } from "./workspaceSlice";

export type SyncIssue = "load" | "save" | "conflict" | "denied";
export type ClosedResource = {
  kind: "chat" | "task";
  id: string;
  denied: boolean;
};

export const resourceInterest = ({
  kind,
  id,
}: Pick<ClosedResource, "kind" | "id">) =>
  kind === "chat"
    ? { topic: "chat.thread", chat_id: id }
    : { topic: "task.detail", resource_id: id };

export type WorkspaceSyncStatus = {
  closedResource?: ClosedResource;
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
  closedResource?: ClosedResource;
  clearRemovedChats?: boolean;
  catalogAppKeys?: { id: string; keys: string[] }[];
}>("sharedWorkspaces/received");
export const workspaceSyncChanged = createAction<WorkspaceSyncStatus>(
  "sharedWorkspaces/status",
);
export const dismissClosedResource = createAction(
  "sharedWorkspaces/dismissClosedResource",
);
export const workspaceSyncReducer = createReducer(initial, (builder) => {
  builder
    .addCase(accountChanged, () => initial)
    .addCase(sharedWorkspacesReceived, (state, { payload }) => {
      state.closedResource = payload.closedResource;
    })
    .addCase(dismissClosedResource, (state) => {
      delete state.closedResource;
    })
    .addCase(chatAccessDenied, ({ closedResource }, { payload }) => {
      if (closedResource?.kind === "chat" && closedResource.id === payload.id)
        closedResource.denied = true;
    })
    .addCase(taskAccessDenied, ({ closedResource }, { payload }) => {
      if (closedResource?.kind === "task" && closedResource.id === payload.id)
        closedResource.denied = true;
    })
    .addCase(workspaceSyncChanged, (_, action) => action.payload);
});

export const selectSharedWorkspaceIds = createSelector(
  (state: RootState) => state.workspaceSync.savedIds,
  (ids) => ids.filter((id) => id !== DEFAULT_WORKSPACE_ID),
);
export const selectWorkspaceSyncEnabled = (state: RootState) =>
  state.workspaceSync.enabled;
