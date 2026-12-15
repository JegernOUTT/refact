import { createAction } from "@reduxjs/toolkit";
import { parseRefactLink } from "../contexts/internalLinkUtils";
import type { AppDispatch, RootState } from "../app/store";
import { parseAuthRoute } from "../features/Auth/authRoute";
import {
  push,
  selectCurrentPage,
  type Page,
} from "../features/Pages/pagesSlice";
import {
  createWorkspace,
  DEFAULT_WORKSPACE_ID,
  selectActiveWorkspaceId,
  switchWorkspace,
} from "../features/Workspace/namedWorkspaces";
import {
  selectSharedWorkspaceIds,
  selectWorkspaceSyncEnabled,
} from "../features/Workspace/sharedWorkspaceStatus";
import { selectFocusedWorkspaceSurfaceKey } from "../features/Workspace/workspaceSlice";

export type ContentRoute =
  | { type: "chat"; id: string }
  | { type: "task"; id: string; cardId?: string }
  | { type: "workspace"; id: string }
  | { type: "app"; id: string }
  | { type: "file"; path: string }
  | { type: "page"; path: string };

const pages: Record<string, Page> = {
  dashboard: { name: "history" },
  tasks: { name: "tasks list" },
  knowledge: { name: "knowledge graph" },
  "code-intel": { name: "code intel" },
  statistics: { name: "stats dashboard" },
  performance: { name: "performance" },
  daemon: { name: "refact daemon" },
  "bug-report": { name: "bug report" },
  "settings/general": { name: "general settings" },
  "settings/privacy": { name: "privacy settings" },
  "settings/shell": { name: "shell settings" },
  "settings/indexing": { name: "indexing settings" },
  "settings/web-search": { name: "web search settings" },
  "settings/browser": { name: "browser settings" },
  "settings/limits": { name: "limits settings" },
  "settings/providers": { name: "providers page" },
  "settings/models": { name: "default models" },
  "settings/integrations": { name: "integrations page" },
  "settings/customization": { name: "customization" },
  extensions: { name: "extensions" },
  marketplace: { name: "marketplace hub" },
  scheduler: { name: "scheduler" },
  buddy: { name: "buddy" },
};
export const contentRoutePage = (path: string): Page | undefined =>
  Object.prototype.hasOwnProperty.call(pages, path) ? pages[path] : undefined;
const validId = (id: string) => /^[A-Za-z0-9_-]{1,128}$/u.test(id);
const workspaceMount = /^\/(?:p\/[A-Za-z0-9_-]+\/)?$/u;
const validPath = (path: string) =>
  path.length > 0 &&
  path.length <= 8192 &&
  ![...path].some(
    (char) => char.charCodeAt(0) < 32 || char.charCodeAt(0) === 127,
  );

export function parseContentRoute(hash: string): ContentRoute | null {
  if (!hash.startsWith("#/")) return null;
  const path = hash.slice(2);
  if (Object.prototype.hasOwnProperty.call(pages, path))
    return { type: "page", path };
  const parts = path.split("/");
  try {
    if (parts[0] === "file" && parts.length === 2) {
      const filePath = decodeURIComponent(parts[1]);
      return validPath(filePath) ? { type: "file", path: filePath } : null;
    }
    const id = decodeURIComponent(parts[1] ?? "");
    if (
      !validId(id) ||
      (parts[0] === "workspace" && id === DEFAULT_WORKSPACE_ID)
    )
      return null;
    if (
      parts.length === 2 &&
      (parts[0] === "chat" || parts[0] === "app" || parts[0] === "workspace")
    )
      return { type: parts[0], id };
    if (parts[0] === "task") {
      if (parts.length === 2) return { type: "task", id };
      const cardId = decodeURIComponent(parts[3] ?? "");
      if (parts.length === 4 && parts[2] === "card" && validId(cardId))
        return { type: "task", id, cardId };
    }
  } catch {
    return null;
  }
  return null;
}

export function buildContentRoute(route: ContentRoute): string {
  let hash: string;
  if (route.type === "page") hash = `#/${route.path}`;
  else if (route.type === "file")
    hash = `#/file/${encodeURIComponent(route.path)}`;
  else
    hash = `#/${route.type}/${encodeURIComponent(route.id)}${
      route.type === "task" && route.cardId
        ? `/card/${encodeURIComponent(route.cardId)}`
        : ""
    }`;
  return parseContentRoute(hash) ? hash : "";
}

export function contentRouteHref(
  route: ContentRoute,
  pathname = window.location.pathname,
): string {
  if (route.type === "workspace" && !workspaceMount.test(pathname)) return "";
  const hash = buildContentRoute(route);
  return hash ? `${pathname}${hash}` : "";
}

export const isReservedContentHash = (hash: string) =>
  parseAuthRoute(hash).type !== "none" ||
  /^#\/share(?:$|[^a-z0-9_-])/iu.test(hash);

export function routeFromContentLink(href: string): ContentRoute | null {
  if (href.startsWith("refact://")) {
    const target = parseRefactLink(href);
    return target && target.type !== "worktree" ? target : null;
  }
  if (href.startsWith("#/")) {
    const route = parseContentRoute(href);
    return route?.type === "workspace" && !contentRouteHref(route)
      ? null
      : route;
  }
  try {
    const url = new URL(href, window.location.href);
    if (
      url.origin !== window.location.origin ||
      url.pathname !== window.location.pathname ||
      url.search ||
      url.username ||
      url.password
    )
      return null;
    const route = parseContentRoute(url.hash);
    return route?.type === "workspace" && !workspaceMount.test(url.pathname)
      ? null
      : route;
  } catch {
    return null;
  }
}

export function selectContentRoute(state: RootState): ContentRoute | null {
  const page = state.pages.at(-1);
  if (!page || page.name === "login page") return null;
  if (page.name === "task workspace")
    return { type: "task", id: page.taskId, cardId: page.cardId };
  if (page.name === "chat") {
    const closed = state.workspaceSync.closedResource;
    if (closed) return { type: closed.kind, id: closed.id };
    const surface = selectFocusedWorkspaceSurfaceKey(state);
    if (surface?.startsWith("chat:")) return contentRouteForSurface(surface);
    if (surface?.startsWith("task:")) {
      const taskId = surface.slice(5);
      const cardId = state.workspace.contentCardByTask?.[taskId] ?? undefined;
      const activeChat = state.tasksUI.openTasks.find(
        (task) => task.id === taskId,
      )?.activeChat;
      if (
        !cardId &&
        state.workspace.contentTaskView?.[taskId] === "chat" &&
        activeChat &&
        validId(activeChat.chatId)
      )
        return { type: "chat", id: activeChat.chatId };
      return { type: "task", id: taskId, cardId };
    }
    if (surface?.startsWith("file:"))
      return { type: "file", path: surface.slice(5) };
    if (surface === "buddy:home") return { type: "page", path: "buddy" };
    return null;
  }
  const path = Object.keys(pages).find((key) => pages[key].name === page.name);
  return path ? { type: "page", path } : null;
}

export const isPrimaryContentClick = (event: {
  button: number;
  metaKey: boolean;
  ctrlKey: boolean;
  shiftKey: boolean;
  altKey: boolean;
  defaultPrevented: boolean;
}) =>
  !event.defaultPrevented &&
  event.button === 0 &&
  !event.metaKey &&
  !event.ctrlKey &&
  !event.shiftKey &&
  !event.altKey;

export function contentRouteForSurface(surface: string): ContentRoute | null {
  if (surface.startsWith("chat:")) {
    const id = surface.slice(5);
    return validId(id) ? { type: "chat", id } : null;
  }
  if (surface.startsWith("task:"))
    return { type: "task", id: surface.slice(5) };
  if (surface.startsWith("file:"))
    return { type: "file", path: surface.slice(5) };
  if (surface === "buddy:home") return { type: "page", path: "buddy" };
  return null;
}

export function selectWorkspaceRouteId(state: RootState): string | null {
  if (
    state.config.host !== "web" ||
    selectCurrentPage(state)?.name !== "chat" ||
    !selectWorkspaceSyncEnabled(state)
  )
    return null;
  const id = selectActiveWorkspaceId(state);
  return validId(id) && selectSharedWorkspaceIds(state).includes(id)
    ? id
    : null;
}

export const workspaceRouteSelected = createAction<string>(
  "contentRoutes/workspaceSelected",
);

export const openLocalWorkspace =
  (workspace: string | ReturnType<typeof createWorkspace>) =>
  (dispatch: AppDispatch, getState: () => RootState) => {
    const id = typeof workspace === "string" ? workspace : workspace.payload.id;
    dispatch(
      typeof workspace === "string" ? switchWorkspace(workspace) : workspace,
    );
    const state = getState();
    if (selectActiveWorkspaceId(state) !== id) return;
    if (selectCurrentPage(state)?.name !== "chat")
      dispatch(push({ name: "chat" }));
    dispatch(workspaceRouteSelected(id));
  };
