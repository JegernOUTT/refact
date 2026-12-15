import { v4 as uuidv4 } from "uuid";
import {
  isChatOnlyEffort,
  type LspChatMode,
  type ReasoningEffort,
} from "../features/Chat/Thread/types";
import {
  accountKey,
  getEventBusAccount,
} from "../services/refact/eventBus/account";
import { SystemPrompts } from "../services/refact/prompts";

const MODE_PARAMS_KEY_PREFIX = "refact_mode_params_";
const DRAFT_MESSAGES_KEY = "refact_draft_messages";
const MAX_DRAFT_MESSAGES = 50;

export interface PersistedModeParams {
  model?: string;
  boost_reasoning?: boolean;
  reasoning_effort?: ReasoningEffort;
  thinking_budget?: number;
  temperature?: number;
  frequency_penalty?: number;
  max_tokens?: number;
  parallel_tool_calls?: boolean;
  increase_max_tokens?: boolean;
  include_project_info?: boolean;
  system_prompt?: SystemPrompts;
  follow_ups_enabled?: boolean;
}

export interface PersistedThreadParams extends PersistedModeParams {
  mode?: LspChatMode;
}

type StoredDraft = {
  content: string;
  timestamp: number;
  generation?: string;
};
type DraftMessagesStorage = Partial<Record<string, StoredDraft>>;

// Entries written before generations were added still have a timestamp.
function draftGeneration(draft?: StoredDraft) {
  return draft?.generation ?? draft?.timestamp ?? null;
}

export type DraftSnapshot = {
  content: string;
  generation: ReturnType<typeof draftGeneration>;
};

function getModeKey(mode: LspChatMode): string {
  return accountKey(`${MODE_PARAMS_KEY_PREFIX}${mode}`);
}

export function saveModeParams(
  mode: LspChatMode,
  params: Partial<PersistedModeParams>,
): void {
  try {
    if (typeof localStorage === "undefined") return;
    const existing = getModeParams(mode);
    const merged = { ...existing, ...params };
    if (isChatOnlyEffort(merged.reasoning_effort)) {
      merged.reasoning_effort = existing.reasoning_effort;
    }
    localStorage.setItem(getModeKey(mode), JSON.stringify(merged));
  } catch {
    // Silent fail
  }
}

export function getModeParams(mode: LspChatMode): Partial<PersistedModeParams> {
  try {
    if (typeof localStorage === "undefined") return {};
    const stored = localStorage.getItem(getModeKey(mode));
    if (!stored) return {};
    const { checkpoints_enabled: _removed, ...params } = JSON.parse(
      stored,
    ) as Partial<PersistedModeParams> & { checkpoints_enabled?: unknown };
    if (isChatOnlyEffort(params.reasoning_effort))
      delete params.reasoning_effort;
    return params;
  } catch {
    return {};
  }
}

export function getLastThreadParams(
  mode?: LspChatMode,
): Partial<PersistedThreadParams> {
  const defaultMode = mode ?? "agent";
  const modeParams = getModeParams(defaultMode);
  return { ...modeParams, mode: defaultMode };
}

export function saveLastThreadParams(
  params: Partial<PersistedThreadParams>,
): void {
  const mode = params.mode ?? "agent";
  const { mode: _, ...modeParams } = params;
  saveModeParams(mode, modeParams);
}

function readDraftMessages(owner = getEventBusAccount()) {
  try {
    return localStorage.getItem(accountKey(DRAFT_MESSAGES_KEY, owner));
  } catch {
    return null;
  }
}

function loadDraftMessagesStorage(
  stored = readDraftMessages(),
): DraftMessagesStorage {
  try {
    if (!stored) return {};
    return (JSON.parse(stored) as DraftMessagesStorage | null) ?? {};
  } catch {
    return {};
  }
}

function saveDraftMessagesStorage(
  storage: DraftMessagesStorage,
  owner = getEventBusAccount(),
): boolean {
  try {
    if (typeof localStorage === "undefined") return false;
    const entries = Object.entries(storage).filter(
      (entry): entry is [string, StoredDraft] => entry[1] !== undefined,
    );
    if (entries.length > MAX_DRAFT_MESSAGES) {
      // A just-inserted draft must survive a tie at the eviction cutoff.
      const sorted = entries.sort((a, b) => a[1].timestamp - b[1].timestamp);
      const pruned = Object.fromEntries(sorted.slice(-MAX_DRAFT_MESSAGES));
      localStorage.setItem(
        accountKey(DRAFT_MESSAGES_KEY, owner),
        JSON.stringify(pruned),
      );
    } else {
      localStorage.setItem(
        accountKey(DRAFT_MESSAGES_KEY, owner),
        JSON.stringify(storage),
      );
    }
    return true;
  } catch {
    return false;
  }
}

// Only the pending debounce holds this observation. Defer parsing until the
// actual write, and compare just this draft if another thread changed too.
export function prepareDraftSave(threadId: string, content: string) {
  const owner = getEventBusAccount();
  const observed = readDraftMessages(owner);
  return () => saveDraftMessage(threadId, content, owner, observed);
}

export function saveDraftMessage(
  threadId: string,
  content: string,
  owner = getEventBusAccount(),
  observed?: string | null,
): string | null {
  try {
    if (!threadId) return null;
    const current = readDraftMessages(owner);
    const storage = loadDraftMessagesStorage(current);
    if (
      observed !== undefined &&
      observed !== current &&
      storage[threadId] !== undefined &&
      draftGeneration(loadDraftMessagesStorage(observed)[threadId]) !==
        draftGeneration(storage[threadId])
    )
      return null;
    if (!content.trim()) {
      const { [threadId]: _, ...rest } = storage;
      saveDraftMessagesStorage(rest, owner);
      return null;
    }
    const generation = uuidv4();
    storage[threadId] = { content, timestamp: Date.now(), generation };
    return saveDraftMessagesStorage(storage, owner) ? generation : null;
  } catch {
    return null;
  }
}

export function getDraftSnapshot(threadId: string): DraftSnapshot {
  const draft = threadId ? loadDraftMessagesStorage()[threadId] : undefined;
  return { content: draft?.content ?? "", generation: draftGeneration(draft) };
}

export function getDraftMessage(threadId: string): string {
  return getDraftSnapshot(threadId).content;
}

export function clearDraftMessage(
  threadId: string,
  expected?: DraftSnapshot,
): boolean {
  try {
    if (!threadId) return false;
    const storage = loadDraftMessagesStorage();
    const stored = storage[threadId];
    if (
      expected &&
      (draftGeneration(stored) !== expected.generation ||
        (stored && stored.content !== expected.content))
    )
      return false;
    if (!stored) return true;
    const { [threadId]: _, ...rest } = storage;
    return saveDraftMessagesStorage(rest);
  } catch {
    return false;
  }
}

export function clearAllDraftMessages(): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.removeItem(accountKey(DRAFT_MESSAGES_KEY));
  } catch {
    // Silent fail
  }
}

export function pruneStaleDraftMessages(): void {
  try {
    const storage = loadDraftMessagesStorage();
    const sevenDaysAgo = Date.now() - 7 * 24 * 60 * 60 * 1000;
    const pruned: DraftMessagesStorage = {};
    let didPrune = false;
    for (const [threadId, draft] of Object.entries(storage)) {
      if (!draft) {
        didPrune = true;
        continue;
      }
      if (draft.timestamp > sevenDaysAgo) {
        pruned[threadId] = draft;
      } else {
        didPrune = true;
      }
    }
    if (didPrune) {
      saveDraftMessagesStorage(pruned);
    }
  } catch {
    // Silent fail
  }
}
