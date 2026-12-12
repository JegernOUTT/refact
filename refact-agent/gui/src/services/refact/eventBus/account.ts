import { createAction } from "@reduxjs/toolkit";
import type { WhoamiAccount } from "../authApi";
import type { Topic } from "./protocol";

type Account = Readonly<Pick<WhoamiAccount, "id" | "role">>;
let account: Account | null = null;
const listeners = new Set<() => void>();

export function setEventBusAccount(next: Account | null) {
  if (account?.id === next?.id && account?.role === next?.role) return;
  account = next && { id: next.id, role: next.role };
  for (const listener of [...listeners]) listener();
}

export function getEventBusAccount() {
  return account;
}

export function accountKey(
  key: string,
  owner: Account | null = account,
): string {
  return owner
    ? `account:${owner.role}:${encodeURIComponent(owner.id)}:${key}`
    : key;
}

export function watchEventBusAccount(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export const accountChanged = createAction("eventBus/accountChanged");
export const taskAccessDenied = createAction<{ id: string }>(
  "eventBus/taskAccessDenied",
);
export const chatAccessDenied = createAction<{ id: string }>(
  "eventBus/chatAccessDenied",
);

export const accountScopedTopics: ReadonlySet<Topic> = new Set<Topic>([
  "history.list",
  "chat.activity",
  "notifications",
  "agents.status",
  "tasks.list",
  "workspace.files",
  "workspace.git",
  "codeintel.status",
]);

// Mirror refact-runtime-api's topic_access; new topics are private by default.
const memberTopics: ReadonlySet<Topic> = new Set<Topic>([
  ...accountScopedTopics,
  "catalog.caps",
  "catalog.modes",
  "catalog.models",
  "catalog.tools",
  "catalog.commands",
  "voice.status",
  "chat.thread",
  "chat.settings",
  "chat.submission",
  "chat.persistence",
  "chat.skills",
  "jobs.status",
  "python.workspace",
  "task.detail",
  "task.board",
  "task.documents",
  "task.memories",
  "task.goal",
  "workspace.indexing",
  "workspace.roots",
]);

const hostTopics: ReadonlySet<Topic> = new Set<Topic>([
  "daemon.update",
  "daemon.runtime",
  "daemon.settings",
  "exec.list",
  "exec.process",
  "browser.status",
  "browser.frame",
  "browser.selection",
]);

export function canSubscribe(topic: Topic) {
  if (!account) return true;
  return account.role === "admin"
    ? !hostTopics.has(topic)
    : memberTopics.has(topic);
}
