export type AccessKind = "chat" | "task";
export type AccessKey = `chat:${string}` | `task:${string}`;
export type AccessMode = AccessGrant["mode"];

export type AccessGrant =
  | { mode: "everything" }
  | { mode: "all_project" }
  | { mode: "selected"; keys: readonly AccessKey[] };

export interface AccessAccount {
  id: string;
  name: string;
  role: "admin" | "user";
  joined?: string;
  lastActive?: string;
}

export interface AccessChoice {
  key: AccessKey;
  title: string;
  smallName?: string;
  topic?: string;
  ownerAccountId?: string;
}

export interface AccessSaveRequest {
  projectId: string;
  accountId: string;
  grant: AccessGrant;
}

export interface AccessChoiceGroup {
  topic: string;
  choices: AccessChoice[];
  filtered: boolean;
}

const NO_TOPIC = "No topic";

const KIND_WORDS: Record<AccessKind, readonly string[]> = {
  chat: ["chat", "chats"],
  task: ["task", "tasks"],
};

export function accessKind(key: AccessKey): AccessKind {
  return key.startsWith("task:") ? "task" : "chat";
}

export function choiceMatches(choice: AccessChoice, query: string): boolean {
  const term = query.trim().toLowerCase();
  if (term === "") {
    return true;
  }
  return (
    choice.title.toLowerCase().includes(term) ||
    (choice.smallName?.toLowerCase().includes(term) ?? false) ||
    KIND_WORDS[accessKind(choice.key)].includes(term)
  );
}

function topicLabel(topic: string | undefined): string {
  const trimmed = topic?.trim() ?? "";
  return trimmed === "" ? NO_TOPIC : trimmed;
}

export function groupChoices(
  choices: readonly AccessChoice[],
  query: string,
): AccessChoiceGroup[] {
  const groups = new Map<string, AccessChoice[]>();
  const filtered = new Set<string>();
  for (const choice of choices) {
    const topic = topicLabel(choice.topic);
    if (!choiceMatches(choice, query)) {
      filtered.add(topic);
      continue;
    }
    const group = groups.get(topic);
    if (group) {
      group.push(choice);
    } else {
      groups.set(topic, [choice]);
    }
  }
  return Array.from(groups, ([topic, list]) => ({
    topic,
    choices: list,
    filtered: filtered.has(topic),
  }));
}

export function initialKeys(grant: AccessGrant): ReadonlySet<AccessKey> {
  return new Set(grant.mode === "selected" ? grant.keys : []);
}

export function saveRequest(
  projectId: string,
  accountId: string,
  mode: AccessMode,
  keys: ReadonlySet<AccessKey>,
): AccessSaveRequest {
  return {
    projectId,
    accountId,
    grant:
      mode !== "selected" ? { mode } : { mode, keys: Array.from(keys).sort() },
  };
}
