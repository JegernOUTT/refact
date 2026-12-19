import { useCallback } from "react";
import {
  isAppManifest,
  isAppRecord,
  useAppCommandMutation,
  type AppManifest,
  type CatalogApp,
} from "../../services/refact/apps";
import { humanizeIdentifier } from "../../utils/displayNames";

/**
 * Host-only authoring commands for the App studio. They travel through the
 * existing `/v1/apps/commands` RTK mutation; `AppCommand` includes this union.
 * Nothing here publishes on its own and nothing grants runtime authority:
 * declarations are reviewed, grants stay with the user and the engine.
 */
export type AppStudioRevisionAction =
  | "validate"
  | "preview"
  | "diff"
  | "export_package"
  | "publish";
export type AppStudioCommand =
  | { action: "templates" }
  | { action: "create"; slug: string; name: string }
  | {
      action: "scaffold";
      app_id: string;
      expected_revision: string;
      template: string;
    }
  | {
      action: AppStudioRevisionAction;
      app_id: string;
      expected_revision: string;
    }
  | {
      action: "import_package";
      app_id: string;
      expected_revision: string;
      package: AppPackage;
    };

export type AppTemplate = { id: string; name: string; description: string };

export type AppStudioRecord = {
  slug: string;
  manifest: AppManifest;
  revision: string;
  active_revision: string | null;
  files: string[];
};

export type DraftProblem = { path?: string; message: string };
export type DraftValidation = {
  valid: boolean;
  revision?: string;
  problems: DraftProblem[];
};

export type DraftFileStatus = "added" | "removed" | "modified";
export type DraftDiffFile = {
  path: string;
  status: DraftFileStatus;
  old_size?: number;
  new_size?: number;
};
export type DraftDeclarationChange = {
  kind: string;
  id: string;
  status: string;
};
export type DraftPermissionChange = {
  scope: string;
  permission: Record<string, unknown>;
};
export type DraftDiff = {
  app_id: string;
  draft_revision: string;
  published_revision: string | null;
  files: DraftDiffFile[];
  manifest_fields: string[];
  declarations: DraftDeclarationChange[];
  permissions: {
    added: DraftPermissionChange[];
    removed: DraftPermissionChange[];
  };
  requires_review: boolean;
};

export type AppPreview = { html: string; revision: string };
export type AppPublishResult = { revision: string };

export const APP_PACKAGE_FORMAT = "refact.app-bundle";
export type AppPackageFile = { text: string } | { base64: string };
export type AppPackage = {
  format: typeof APP_PACKAGE_FORMAT;
  version: 1;
  source_revision: string | null;
  files: Record<string, AppPackageFile>;
};
export type AppPackageSummary = {
  files: number;
  bytes: number;
  sourceRevision: string | null;
};
export type AppPackageParse =
  | { ok: true; package: AppPackage; summary: AppPackageSummary }
  | { ok: false; error: string };

export const APP_PACKAGE_MAX_CHARS = 16 * 1024 * 1024;
const MAX_PACKAGE_FILES = 2048;
const MAX_TEMPLATES = 64;
const MAX_LIST = 2 * MAX_PACKAGE_FILES;
const MAX_TEXT = 2000;
const SLUG_RE = /^[a-z0-9_][a-z0-9_-]{0,79}$/;
const TEMPLATE_ID_RE = /^[A-Za-z0-9_-]{1,80}$/;
const BASE64_RE = /^[A-Za-z0-9+/]*={0,2}$/;
const PACKAGE_KEYS = ["format", "version", "source_revision", "files"];

const text = (value: unknown): value is string => typeof value === "string";
const clip = (value: string, limit = MAX_TEXT) =>
  value.length > limit ? `${value.slice(0, limit)}…` : value;
const size = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;

export function isAppSlug(value: string): boolean {
  return SLUG_RE.test(value);
}

/** Lowercase ASCII slug accepted by the engine; empty when nothing usable remains. */
export function slugFromName(name: string): string {
  return name
    .normalize("NFKD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, "-")
    .replace(/-{2,}/g, "-")
    .replace(/^[-]+/, "")
    .slice(0, 80)
    .replace(/-+$/, "");
}

/** Problems with a proposed name; the engine re-validates and stays the authority. */
export function appNameProblem(name: string): string | undefined {
  if (!name.trim()) return "Enter a name.";
  if (new TextEncoder().encode(name).length > 200)
    return "Use at most 200 bytes for the name.";
  return undefined;
}

export function appSlugProblem(slug: string): string | undefined {
  if (!slug) return "Enter a slug.";
  if (!isAppSlug(slug))
    return "Use 1–80 lowercase letters, digits, '-' or '_' (not starting with '-').";
  return undefined;
}

export function parseTemplates(value: unknown): AppTemplate[] | null {
  if (!isAppRecord(value) || !Array.isArray(value.templates)) return null;
  if (value.templates.length > MAX_TEMPLATES) return null;
  const seen = new Set<string>();
  const templates: AppTemplate[] = [];
  for (const item of value.templates as unknown[]) {
    if (
      !isAppRecord(item) ||
      !text(item.id) ||
      !TEMPLATE_ID_RE.test(item.id) ||
      seen.has(item.id) ||
      !text(item.name) ||
      !item.name.trim() ||
      !text(item.description)
    )
      return null;
    seen.add(item.id);
    templates.push({
      id: item.id,
      name: clip(item.name, 200),
      description: clip(item.description),
    });
  }
  return templates;
}

export function parseStudioRecord(
  value: unknown,
  appId?: string,
): AppStudioRecord | null {
  if (
    !isAppRecord(value) ||
    !text(value.slug) ||
    !isAppManifest(value.manifest) ||
    !text(value.revision) ||
    !value.revision ||
    !(value.active_revision === null || text(value.active_revision)) ||
    !Array.isArray(value.files) ||
    !value.files.every(text) ||
    (appId !== undefined && value.manifest.app_id !== appId)
  )
    return null;
  return {
    slug: value.slug,
    manifest: value.manifest,
    revision: value.revision,
    active_revision: value.active_revision,
    files: value.files,
  };
}

export function catalogAppFromRecord(record: AppStudioRecord): CatalogApp {
  return {
    slug: record.slug,
    manifest: record.manifest,
    revision: record.revision,
    active_revision: record.active_revision,
  };
}

export function parseValidation(
  value: unknown,
  appId: string,
): DraftValidation | null {
  if (
    !isAppRecord(value) ||
    typeof value.valid !== "boolean" ||
    !Array.isArray(value.problems) ||
    value.problems.length > MAX_LIST ||
    (value.app_id !== undefined &&
      value.app_id !== null &&
      value.app_id !== appId) ||
    (value.revision !== undefined &&
      value.revision !== null &&
      !text(value.revision))
  )
    return null;
  const problems: DraftProblem[] = [];
  for (const problem of value.problems as unknown[]) {
    if (
      !isAppRecord(problem) ||
      !text(problem.message) ||
      (problem.path !== undefined &&
        problem.path !== null &&
        !text(problem.path))
    )
      return null;
    problems.push({
      message: clip(problem.message),
      ...(text(problem.path) && { path: clip(problem.path, 512) }),
    });
  }
  return {
    valid: value.valid,
    problems,
    ...(text(value.revision) && { revision: value.revision }),
  };
}

function permissionChanges(value: unknown): DraftPermissionChange[] | null {
  if (!Array.isArray(value) || value.length > MAX_LIST) return null;
  const changes: DraftPermissionChange[] = [];
  for (const item of value as unknown[]) {
    if (
      !isAppRecord(item) ||
      !text(item.scope) ||
      !isAppRecord(item.permission) ||
      !text(item.permission.type)
    )
      return null;
    changes.push({ scope: item.scope, permission: item.permission });
  }
  return changes;
}

export function parseDiff(value: unknown, appId: string): DraftDiff | null {
  if (
    !isAppRecord(value) ||
    value.app_id !== appId ||
    !text(value.draft_revision) ||
    !(
      value.published_revision === undefined ||
      value.published_revision === null ||
      text(value.published_revision)
    ) ||
    !Array.isArray(value.files) ||
    value.files.length > MAX_LIST ||
    !Array.isArray(value.manifest_fields) ||
    !value.manifest_fields.every(text) ||
    !Array.isArray(value.declarations) ||
    value.declarations.length > MAX_LIST ||
    !isAppRecord(value.permissions) ||
    typeof value.requires_review !== "boolean"
  )
    return null;
  const files: DraftDiffFile[] = [];
  for (const file of value.files as unknown[]) {
    if (
      !isAppRecord(file) ||
      !text(file.path) ||
      (file.status !== "added" &&
        file.status !== "removed" &&
        file.status !== "modified") ||
      (file.old_size !== undefined &&
        file.old_size !== null &&
        !size(file.old_size)) ||
      (file.new_size !== undefined &&
        file.new_size !== null &&
        !size(file.new_size))
    )
      return null;
    files.push({
      path: file.path,
      status: file.status,
      ...(size(file.old_size) && { old_size: file.old_size }),
      ...(size(file.new_size) && { new_size: file.new_size }),
    });
  }
  const declarations: DraftDeclarationChange[] = [];
  for (const item of value.declarations as unknown[]) {
    if (
      !isAppRecord(item) ||
      !text(item.kind) ||
      !text(item.id) ||
      !text(item.status)
    )
      return null;
    declarations.push({ kind: item.kind, id: item.id, status: item.status });
  }
  const added = permissionChanges(value.permissions.added);
  const removed = permissionChanges(value.permissions.removed);
  if (!added || !removed) return null;
  return {
    app_id: appId,
    draft_revision: value.draft_revision,
    published_revision: text(value.published_revision)
      ? value.published_revision
      : null,
    files,
    manifest_fields: value.manifest_fields,
    declarations,
    permissions: { added, removed },
    requires_review: value.requires_review,
  };
}

export function parsePreview(value: unknown): AppPreview | null {
  return isAppRecord(value) &&
    text(value.html) &&
    text(value.revision) &&
    value.revision
    ? { html: value.html, revision: value.revision }
    : null;
}

export function parsePublish(
  value: unknown,
  appId: string,
): AppPublishResult | null {
  return isAppRecord(value) &&
    value.app_id === appId &&
    text(value.revision) &&
    value.revision
    ? { revision: value.revision }
    : null;
}

const SAFE_PATH = (path: string) =>
  path.length > 0 &&
  new TextEncoder().encode(path).length <= 512 &&
  (path === "app.json" ||
    path === "README.md" ||
    /^(ui|assets|sources|scripts)\//.test(path)) &&
  !path.includes("\\") &&
  !path.includes(":") &&
  !Array.from(path).some((c) => c.charCodeAt(0) < 32) &&
  path.split("/").every((part) => part !== "" && !part.startsWith("."));

/**
 * Validates a portable package before it is saved or sent. Packages carry app
 * files only: any app state field is refused so private state never travels.
 */
export function parseAppPackage(value: unknown): AppPackageParse {
  if (!isAppRecord(value))
    return { ok: false, error: "The package must be a JSON object." };
  if ("state" in value || "app_state" in value)
    return {
      ok: false,
      error: "The package contains app state. Packages must exclude state.",
    };
  const extra = Object.keys(value).find((key) => !PACKAGE_KEYS.includes(key));
  if (extra !== undefined)
    return {
      ok: false,
      error: `Unsupported package field “${clip(extra, 80)}”.`,
    };
  if (value.format !== APP_PACKAGE_FORMAT || value.version !== 1)
    return {
      ok: false,
      error: `Expected a ${APP_PACKAGE_FORMAT} version 1 package.`,
    };
  if (!(value.source_revision === null || text(value.source_revision)))
    return { ok: false, error: "The package source revision is invalid." };
  if (!isAppRecord(value.files))
    return { ok: false, error: "The package has no file table." };
  const entries = Object.entries(value.files);
  if (entries.length === 0)
    return { ok: false, error: "The package contains no files." };
  if (entries.length > MAX_PACKAGE_FILES)
    return { ok: false, error: "The package contains too many files." };
  const files: Record<string, AppPackageFile> = {};
  let bytes = 0;
  for (const [path, file] of entries) {
    if (!SAFE_PATH(path))
      return {
        ok: false,
        error: `Unsafe file path “${clip(path, 120)}” in package.`,
      };
    if (!isAppRecord(file) || Object.keys(file).length !== 1)
      return { ok: false, error: `Invalid file entry “${clip(path, 120)}”.` };
    if (text(file.text)) {
      files[path] = { text: file.text };
      bytes += new TextEncoder().encode(file.text).length;
    } else if (
      text(file.base64) &&
      file.base64.length % 4 === 0 &&
      BASE64_RE.test(file.base64)
    ) {
      files[path] = { base64: file.base64 };
      bytes += Math.floor((file.base64.length * 3) / 4);
    } else
      return { ok: false, error: `Invalid file entry “${clip(path, 120)}”.` };
  }
  return {
    ok: true,
    package: {
      format: APP_PACKAGE_FORMAT,
      version: 1,
      source_revision: value.source_revision,
      files,
    },
    summary: {
      files: entries.length,
      bytes,
      sourceRevision: value.source_revision,
    },
  };
}

export function parsePackageText(source: string): AppPackageParse {
  if (source.length > APP_PACKAGE_MAX_CHARS)
    return { ok: false, error: "The package is larger than 16 MB." };
  let value: unknown;
  try {
    value = JSON.parse(source);
  } catch {
    return { ok: false, error: "The package is not valid JSON." };
  }
  return parseAppPackage(value);
}

export function serializeAppPackage(pkg: AppPackage): string {
  return `${JSON.stringify(pkg, null, 2)}\n`;
}

const PERMISSION_LABELS: Partial<Record<string, string>> = {
  process: "Run local processes",
  chat_read: "Read chats",
  chat_write: "Write to chats",
};

export function describePermission(
  permission: Record<string, unknown>,
): string {
  const type = text(permission.type) ? permission.type : "unknown";
  if (type === "network")
    return `Network access to ${
      text(permission.origin) ? clip(permission.origin, 200) : "an origin"
    }`;
  if (type === "internal")
    return `Internal topic ${
      text(permission.topic) ? clip(permission.topic, 200) : "(unnamed)"
    }`;
  return PERMISSION_LABELS[type] ?? humanizeIdentifier(type);
}

export function describeScope(scope: string): string {
  if (scope === "app") return "App";
  const [kind, ...rest] = scope.split("/");
  const id = rest.join("/");
  if (kind === "sources" && id) return `Source ${id}`;
  if (kind === "actions" && id) return `Action ${id}`;
  if (kind === "tools" && id) return `Tool ${id}`;
  if (kind === "datasets" && id) return `Dataset ${id}`;
  return clip(scope, 200);
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

export function shortRevision(revision: string): string {
  return revision.length > 12 ? revision.slice(0, 12) : revision;
}

export type AppStudioFailure = { message: string; conflict: boolean };

/** Engine command errors arrive as `{error}` bodies; 409 means a stale revision. */
export function studioFailure(
  error: unknown,
  fallback: string,
): AppStudioFailure {
  const record = isAppRecord(error) ? error : {};
  const status = record.status;
  const data = isAppRecord(record.data) ? record.data : {};
  const detail = text(data.error)
    ? data.error
    : text(data.detail)
      ? data.detail
      : text(record.error)
        ? record.error
        : "";
  const conflict = status === 409 || /conflict/i.test(detail);
  const message = detail.trim() ? clip(detail.trim(), 400) : fallback;
  return { message, conflict };
}

/** Typed wrapper over the shared app command mutation; returns the raw engine result. */
export function useAppStudioCommand(hostChatId?: string) {
  const [mutate] = useAppCommandMutation();
  return useCallback(
    (command: AppStudioCommand) => mutate({ ...command, hostChatId }).unwrap(),
    [mutate, hostChatId],
  );
}
