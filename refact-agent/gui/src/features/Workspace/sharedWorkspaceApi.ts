import { z } from "zod";
import { normalizePersistedWorkspaceGroup } from "../../utils/chatUiPersistence";
import { collectTabIds } from "../ChatPanes/panesTree";
import {
  DEFAULT_WORKSPACE_ID,
  DEFAULT_WORKSPACE_NAME,
} from "./namedWorkspaces";
import {
  shareableSurface,
  type SavedWorkspace,
  type SharedWorkspace,
} from "./sharedLayout";

const workspaceId = z.string().regex(/^[A-Za-z0-9_-]{1,128}$/u);
const surface = z.string().refine(shareableSurface);
const group = z.unknown().transform((value, ctx) => {
  const parsed = normalizePersistedWorkspaceGroup(value, "shared");
  if (!parsed || !collectTabIds(parsed.root).every(shareableSurface)) {
    ctx.addIssue({
      code: z.ZodIssueCode.custom,
      message: "Invalid workspace panes",
    });
    return z.NEVER;
  }
  return parsed;
});
export const workspaceRecord = z
  .object({
    id: workspaceId,
    name: z.string().trim().min(1).max(64),
    layout: z
      .object({
        tabs: z.array(surface).max(4096),
        activeTabId: surface.nullable(),
        groups: z.record(surface, group),
      })
      .strict(),
  })
  .strict();

export function validWorkspace({
  id,
  name,
  layout,
}: z.infer<typeof workspaceRecord>) {
  if (
    (id === DEFAULT_WORKSPACE_ID) !==
      (name.toLowerCase() === DEFAULT_WORKSPACE_NAME.toLowerCase()) ||
    (id === DEFAULT_WORKSPACE_ID && name !== DEFAULT_WORKSPACE_NAME)
  )
    return false;
  const { tabs, activeTabId, groups } = layout;
  if (activeTabId === null ? tabs.length > 0 : !tabs.includes(activeTabId))
    return false;
  if (Object.keys(groups).some((key) => !tabs.includes(key))) return false;
  const seen = new Set<string>();
  for (const key of tabs) {
    const keys = key in groups ? collectTabIds(groups[key].root) : [key];
    if (!keys.includes(key)) return false;
    for (const child of keys) {
      if (seen.has(child) || seen.size >= 4096) return false;
      seen.add(child);
    }
  }
  return true;
}

export const savedRecord = workspaceRecord
  .extend({
    revision: z.number().int().safe().positive(),
    projection: z
      .string()
      .regex(/^[a-f0-9]{64}$/u)
      .optional(),
  })
  .refine(validWorkspace);
const catalog = z
  .object({
    workspaces: z.array(savedRecord),
    defaultUnavailable: z.boolean().optional(),
  })
  .refine(
    ({ workspaces, defaultUnavailable }) =>
      !(
        defaultUnavailable &&
        workspaces.some((item) => item.id === DEFAULT_WORKSPACE_ID)
      ) &&
      new Set(workspaces.map((item) => item.id)).size === workspaces.length &&
      new Set(workspaces.map((item) => item.name.toLowerCase())).size ===
        workspaces.length,
  );

export class WorkspaceRequestError extends Error {
  constructor(readonly status: number) {
    super(`Workspace request failed (${status})`);
  }
}

export function sharedWorkspaceApi(
  mount: string,
  signal: AbortSignal,
  caller: string,
) {
  const root = new URL("v1/workspaces", window.location.origin + mount).href;
  const request = async (path: string, init: RequestInit) => {
    if (
      signal.aborted ||
      window.location.pathname !== mount ||
      !/^\/(?:p\/[A-Za-z0-9_-]+\/)?$/u.test(mount)
    )
      throw new WorkspaceRequestError(0);
    const controller = new AbortController();
    const abort = () => controller.abort();
    signal.addEventListener("abort", abort, { once: true });
    const timer = window.setTimeout(abort, 15000);
    try {
      const response = await fetch(root + path, {
        ...init,
        headers: { ...init.headers, "x-refact-workspace-caller": caller },
        mode: "same-origin",
        credentials: "same-origin",
        cache: "no-store",
        redirect: "error",
        signal: controller.signal,
      });
      if (!response.ok && response.status !== 304)
        throw new WorkspaceRequestError(response.status);
      const data: unknown =
        response.status === 204 || response.status === 304
          ? null
          : await response.json();
      return {
        status: response.status,
        etag: response.headers.get("ETag"),
        data,
      };
    } finally {
      window.clearTimeout(timer);
      signal.removeEventListener("abort", abort);
    }
  };
  return {
    async list(etag?: string): Promise<{
      workspaces: SavedWorkspace[];
      defaultUnavailable?: boolean;
      etag?: string;
    } | null> {
      const response = await request("", {
        method: "GET",
        headers: etag ? { "If-None-Match": etag } : undefined,
      });
      if (response.status === 304 && etag) return null;
      return {
        ...catalog.parse(response.data),
        etag: response.etag ?? undefined,
      };
    },
    async save(
      { id, name, layout }: SharedWorkspace,
      revision: number,
      projection?: string,
    ): Promise<SavedWorkspace> {
      const { data } = await request(`/${workspaceId.parse(id)}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ revision, name, layout, projection }),
      });
      const saved = savedRecord.parse(data);
      if (saved.id !== id || saved.revision <= revision)
        throw new WorkspaceRequestError(0);
      return saved;
    },
    async remove(id: string, revision: number, projection?: string) {
      const params = new URLSearchParams({ revision: String(revision) });
      if (projection) params.set("projection", projection);
      const response = await request(
        `/${workspaceId.parse(id)}?${params.toString()}`,
        { method: "DELETE" },
      );
      if (response.status !== 204)
        throw new WorkspaceRequestError(response.status);
    },
  };
}

export type WorkspaceApi = ReturnType<typeof sharedWorkspaceApi>;
