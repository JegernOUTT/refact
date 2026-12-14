import type {
  AccessChoice,
  AccessGrant,
  AccessKey,
  AccessKind,
  AccessMode,
} from "../AccessSheet";
import type { UserRole } from "../UsersPanel";

export type InviteAuthority = "owner" | "admin";
export type InviteUses = 1 | 10;
export type InviteExpiry = "1d" | "7d" | "never";

interface InviteRequestBase {
  projectId: string;
  uses: InviteUses;
  expiry: InviteExpiry;
}

export type CreateInviteRequest =
  | (InviteRequestBase & { role: "admin" })
  | (InviteRequestBase & { role: "user"; access: AccessGrant });

export interface CreatedInvite {
  id: string;
  url: string;
}

export interface InviteDraft {
  role: UserRole;
  access: AccessMode;
  keys: ReadonlySet<AccessKey>;
  uses: InviteUses;
  expiry: InviteExpiry;
}

export interface InviteChoiceGroup {
  topic: string;
  choices: AccessChoice[];
}

export const ROLE_LABEL: Record<UserRole, string> = {
  user: "User",
  admin: "Admin",
};

export const USES_LABEL: Record<InviteUses, string> = {
  1: "One person",
  10: "Up to 10 people",
};

export const EXPIRY_LABEL: Record<InviteExpiry, string> = {
  "1d": "Expires in 1 day",
  "7d": "Expires in 7 days",
  never: "Never expires",
};

const NO_TOPIC = "No topic";

const KIND_WORDS: Record<AccessKind, readonly string[]> = {
  chat: ["chat", "chats"],
  task: ["task", "tasks"],
};

export function isInviteAuthority(value: unknown): value is InviteAuthority {
  return value === "owner" || value === "admin";
}

export function choiceKind(key: AccessKey): AccessKind {
  return key.startsWith("task:") ? "task" : "chat";
}

function matches(choice: AccessChoice, term: string): boolean {
  return (
    choice.title.toLowerCase().includes(term) ||
    (choice.smallName?.toLowerCase().includes(term) ?? false) ||
    KIND_WORDS[choiceKind(choice.key)].includes(term)
  );
}

export function visibleGroups(
  choices: readonly AccessChoice[],
  query: string,
): InviteChoiceGroup[] {
  const term = query.trim().toLowerCase();
  const groups = new Map<string, AccessChoice[]>();
  for (const choice of choices) {
    if (term !== "" && !matches(choice, term)) {
      continue;
    }
    const trimmed = choice.topic?.trim() ?? "";
    const topic = trimmed === "" ? NO_TOPIC : trimmed;
    const group = groups.get(topic);
    if (group) {
      group.push(choice);
    } else {
      groups.set(topic, [choice]);
    }
  }
  return Array.from(groups, ([topic, list]) => ({ topic, choices: list }));
}

export function inviteRequest(
  projectId: string,
  draft: InviteDraft,
): CreateInviteRequest {
  const base = { projectId, uses: draft.uses, expiry: draft.expiry };
  if (draft.role === "admin") {
    return { ...base, role: "admin" };
  }
  return {
    ...base,
    role: "user",
    access:
      draft.access !== "selected"
        ? { mode: draft.access }
        : { mode: "selected", keys: Array.from(draft.keys).sort() },
  };
}

function plural(count: number, noun: string): string {
  return `${count} ${noun}${count === 1 ? "" : "s"}`;
}

export function inviteAccessLabel(request: CreateInviteRequest): string {
  if (request.role === "admin" || request.access.mode === "all_project") {
    return "Everything";
  }
  if (request.access.mode === "everything") return "With a recorded creator";
  const chats = request.access.keys.filter(
    (key) => choiceKind(key) === "chat",
  ).length;
  const tasks = request.access.keys.length - chats;
  const parts: string[] = [];
  if (chats > 0) parts.push(plural(chats, "chat"));
  if (tasks > 0) parts.push(plural(tasks, "task"));
  return parts.length ? parts.join(", ") : "Nothing yet";
}
