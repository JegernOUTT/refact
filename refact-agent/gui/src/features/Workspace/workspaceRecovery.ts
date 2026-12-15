import { z } from "zod";
import {
  getProjectStorageNamespace,
  isProjectStorageNamespaceTrusted,
} from "../../utils/chatUiPersistence";
import {
  savedRecord,
  validWorkspace,
  workspaceRecord,
} from "./sharedWorkspaceApi";
import { DEFAULT_WORKSPACE_ID } from "./namedWorkspaces";
import type { SavedWorkspace, SharedWorkspace } from "./sharedLayout";

const pendingEdit = z
  .object({
    base: savedRecord.nullable(),
    local: workspaceRecord.refine(validWorkspace).nullable(),
    blocked: z.enum(["conflict", "denied"]).optional(),
    detached: z.boolean().optional(),
    personal: z.literal(true).optional(),
  })
  .strict();
export type PendingEdit = {
  base: SavedWorkspace | null;
  local: SharedWorkspace | null;
  blocked?: "conflict" | "denied";
};

export function workspaceRecovery(scope: string) {
  const namespace = isProjectStorageNamespaceTrusted()
    ? getProjectStorageNamespace()
    : null;
  const key = `refact:workspace-edits:v1:${JSON.stringify([namespace, scope])}`;
  const edits = new Map<string, PendingEdit>();
  const detached = new Set<PendingEdit>();
  if (namespace) {
    try {
      const raw = sessionStorage.getItem(key);
      if (raw) {
        const rows: unknown = JSON.parse(raw);
        if (Array.isArray(rows))
          for (const row of rows) {
            const parsed = pendingEdit.safeParse(row);
            if (!parsed.success) continue;
            const { base, local } = parsed.data;
            const id = base?.id ?? local?.id;
            if (
              !id ||
              (local !== null && local.id !== id) ||
              (!local && id === DEFAULT_WORKSPACE_ID)
            )
              continue;
            if (id === DEFAULT_WORKSPACE_ID && !parsed.data.personal)
              detached.add({
                ...parsed.data,
                blocked: parsed.data.blocked ?? "conflict",
              });
            else if (parsed.data.detached && parsed.data.blocked)
              detached.add(parsed.data);
            else edits.set(id, parsed.data);
          }
      }
    } catch (error) {
      if (!(error instanceof SyntaxError || error instanceof DOMException))
        throw error;
    }
  }
  function persist(initializer?: PendingEdit) {
    const pending = [...edits].filter(([, edit]) => edit !== initializer);
    if (!namespace) return pending.length === 0 && detached.size === 0;
    try {
      if (pending.length || detached.size)
        sessionStorage.setItem(
          key,
          JSON.stringify([
            ...pending.map(([id, edit]) =>
              id === DEFAULT_WORKSPACE_ID ? { ...edit, personal: true } : edit,
            ),
            ...[...detached].map((edit) => ({ ...edit, detached: true })),
          ]),
        );
      else sessionStorage.removeItem(key);
      return true;
    } catch (error) {
      if (!(error instanceof DOMException)) throw error;
      return false;
    }
  }
  return { edits, detached, persist };
}
