import { isAppRecord, type CatalogApp } from "../../services/refact/apps";
import { humanizeIdentifier } from "../../utils/displayNames";
import {
  describePermission,
  describeScope,
  parseAppPackage,
  shortRevision,
  type AppPackage,
  type AppPackageFile,
  type AppPackageSummary,
  type AppTemplate,
} from "./appStudioCommands";

/**
 * Local App marketplace: published apps of this project and the engine's
 * built-in templates. Nothing here contacts a registry, publishes, grants or
 * runs anything; cloning reuses the draft-only `export_package` and
 * `import_package` studio commands into a freshly created draft.
 */
export const CAPABILITY_KINDS = [
  "permissions",
  "sources",
  "actions",
  "tools",
  "datasets",
  "recipes",
] as const;
export type CapabilityKind = (typeof CAPABILITY_KINDS)[number];
export type CapabilityEntry = { key: string; label: string; detail?: string };
export type CapabilitySection = { entries: CapabilityEntry[]; total: number };
export type AppCapabilitySummary = Record<CapabilityKind, CapabilitySection>;

export const CAPABILITY_TEXT: Record<
  CapabilityKind,
  { title: string; one: string; many: string; empty: string }
> = {
  permissions: {
    title: "Permissions requested",
    one: "permission",
    many: "permissions",
    empty: "No permissions declared.",
  },
  sources: {
    title: "Sources",
    one: "source",
    many: "sources",
    empty: "No sources declared.",
  },
  actions: {
    title: "Actions",
    one: "action",
    many: "actions",
    empty: "No actions declared.",
  },
  tools: {
    title: "Tools",
    one: "tool",
    many: "tools",
    empty: "No tools declared.",
  },
  datasets: {
    title: "Datasets",
    one: "dataset",
    many: "datasets",
    empty: "No datasets declared.",
  },
  recipes: {
    title: "Recipes",
    one: "recipe",
    many: "recipes",
    empty: "No recipes referenced.",
  },
};

const MAX_ENTRIES = 100;
const MAX_TEXT = 300;
const MAX_SLUG = 80;

const clip = (value: string, limit = MAX_TEXT) =>
  value.length > limit ? `${value.slice(0, limit)}…` : value;
const textOf = (value: unknown, limit = MAX_TEXT) =>
  typeof value === "string" && value.trim()
    ? clip(value.trim(), limit)
    : undefined;
/** Every array item counts; malformed items stay visible as unnamed entries. */
const records = (value: unknown): Record<string, unknown>[] =>
  Array.isArray(value)
    ? (value as unknown[]).map((item) => (isAppRecord(item) ? item : {}))
    : [];
const operationType = (value: unknown) =>
  isAppRecord(value) && typeof value.type === "string" ? value.type : "";
const joined = (...parts: (string | undefined)[]) =>
  parts.filter((part): part is string => Boolean(part)).join(" · ") ||
  undefined;

/** Declared capabilities of a manifest object. Declarations are requests, never grants. */
export function summarizeCapabilities(manifest: unknown): AppCapabilitySummary {
  const root = isAppRecord(manifest) ? manifest : {};
  const summary = Object.fromEntries(
    CAPABILITY_KINDS.map((kind) => [kind, { entries: [], total: 0 }]),
  ) as unknown as AppCapabilitySummary;
  const push = (kind: CapabilityKind, entry: Omit<CapabilityEntry, "key">) => {
    const section = summary[kind];
    section.total += 1;
    if (section.entries.length < MAX_ENTRIES)
      section.entries.push({ key: `${kind}:${section.total}`, ...entry });
  };
  const request = (scope: string, list: unknown) => {
    for (const permission of records(list))
      push("permissions", {
        label: describePermission(permission),
        detail: describeScope(scope),
      });
  };
  request("app", root.permissions);
  for (const source of records(root.sources)) {
    const id = textOf(source.source_id, 120);
    const driver = operationType(source.driver);
    const channel = textOf(source.channel, 120);
    push("sources", {
      label: id ?? "Unnamed source",
      detail: joined(
        driver && humanizeIdentifier(driver),
        channel && `channel ${channel}`,
      ),
    });
    request(id ? `sources/${id}` : "sources/(unnamed)", source.permissions);
  }
  for (const action of records(root.actions)) {
    const id = textOf(action.action_id, 120);
    const operation = operationType(action.operation);
    push("actions", {
      label: id ?? "Unnamed action",
      detail: joined(
        operation && humanizeIdentifier(operation),
        textOf(action.description),
      ),
    });
    request(id ? `actions/${id}` : "actions/(unnamed)", action.permissions);
  }
  for (const tool of records(root.tools)) {
    const id = textOf(tool.tool_id, 120);
    const operation = isAppRecord(tool.operation) ? tool.operation : {};
    const type = operationType(operation);
    push("tools", {
      label: id ?? "Unnamed tool",
      detail: joined(
        type && humanizeIdentifier(type),
        textOf(tool.description),
      ),
    });
    if (type === "recipe") {
      const output = textOf(operation.output_tool, 120);
      push("recipes", {
        label: textOf(operation.recipe_id, 128) ?? "Unnamed recipe",
        detail: joined(
          `proposed by tool ${id ?? "(unnamed)"}`,
          output && `rows feed ${output}`,
        ),
      });
    }
  }
  for (const dataset of records(root.datasets))
    push("datasets", {
      label: textOf(dataset.dataset_id, 120) ?? "Unnamed dataset",
      detail: textOf(dataset.description),
    });
  return summary;
}

export function describeCapabilityCounts(
  summary: AppCapabilitySummary,
): string {
  const parts = CAPABILITY_KINDS.flatMap((kind) => {
    const { total } = summary[kind];
    const text = CAPABILITY_TEXT[kind];
    return total ? [`${total} ${total === 1 ? text.one : text.many}`] : [];
  });
  return parts.length ? parts.join(" · ") : "No declared capabilities";
}

function fileText(file: AppPackageFile): string | null {
  if ("text" in file) return file.text;
  try {
    const binary = atob(file.base64);
    const bytes = Uint8Array.from(binary, (char) => char.charCodeAt(0));
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return null;
  }
}

export type PackageManifest =
  | { ok: true; manifest: Record<string, unknown> }
  | { ok: false; error: string };

/** The manifest object inside a package's app.json, read leniently like the engine. */
export function manifestFromPackage(pkg: AppPackage): PackageManifest {
  const file = pkg.files["app.json"] as AppPackageFile | undefined;
  if (!file) return { ok: false, error: "The package has no app.json." };
  const source = fileText(file);
  if (source === null)
    return { ok: false, error: "The package app.json is not UTF-8 text." };
  let value: unknown;
  try {
    value = JSON.parse(source);
  } catch {
    return { ok: false, error: "The package app.json is not valid JSON." };
  }
  return isAppRecord(value)
    ? { ok: true, manifest: value }
    : { ok: false, error: "The package app.json is not a JSON object." };
}

/** Copy of a package whose app.json carries `name`; every other file is unchanged. */
export function renamePackage(
  pkg: AppPackage,
  name: string,
): AppPackage | null {
  const read = manifestFromPackage(pkg);
  if (!read.ok) return null;
  return {
    ...pkg,
    files: {
      ...pkg.files,
      "app.json": {
        text: `${JSON.stringify({ ...read.manifest, name }, null, 2)}\n`,
      },
    },
  };
}

/** An exported package pinned to the reviewed published revision of its source app. */
export type ReviewedPackage = {
  package: AppPackage;
  summary: AppPackageSummary;
  capabilities: AppCapabilitySummary;
  sourceAppId: string;
  sourceName: string;
  sourceRevision: string;
};

/** True when the engine's draft-only export would copy exactly the published revision. */
export function isReviewedApp(app: CatalogApp): boolean {
  return app.active_revision !== null && app.active_revision === app.revision;
}

export function reviewExportedPackage(
  app: CatalogApp,
  value: unknown,
): { ok: true; review: ReviewedPackage } | { ok: false; error: string } {
  if (!isReviewedApp(app))
    return {
      ok: false,
      error:
        "Only a draft identical to the published revision can be cloned; this draft has unpublished changes.",
    };
  const parsed = parseAppPackage(value);
  if (!parsed.ok)
    return { ok: false, error: `Export refused: ${parsed.error}` };
  if (parsed.package.source_revision !== app.revision)
    return {
      ok: false,
      error: `The engine exported revision ${
        parsed.package.source_revision === null
          ? "(unknown)"
          : shortRevision(parsed.package.source_revision)
      }, but this review is pinned to ${shortRevision(
        app.revision,
      )}. Refresh the catalog and review again.`,
    };
  const read = manifestFromPackage(parsed.package);
  if (!read.ok) return { ok: false, error: read.error };
  if (read.manifest.app_id !== app.manifest.app_id)
    return {
      ok: false,
      error:
        "The package app.json names a different app than the one reviewed; it was not used.",
    };
  return {
    ok: true,
    review: {
      package: parsed.package,
      summary: parsed.summary,
      capabilities: summarizeCapabilities(read.manifest),
      sourceAppId: app.manifest.app_id,
      sourceName: app.manifest.name,
      sourceRevision: app.revision,
    },
  };
}

export type MarketplaceFilter = "all" | "apps" | "templates";
export type MarketplaceEntry =
  | {
      kind: "app";
      key: string;
      name: string;
      description: string;
      app: CatalogApp;
      reviewed: boolean;
      capabilities: AppCapabilitySummary;
    }
  | {
      kind: "template";
      key: string;
      name: string;
      description: string;
      template: AppTemplate;
    };

/** Published apps (by name), then built-in templates in engine order. Drafts never appear. */
export function marketplaceEntries(
  apps: CatalogApp[],
  templates: AppTemplate[] = [],
): MarketplaceEntry[] {
  const published: MarketplaceEntry[] = apps
    .filter((app) => app.active_revision !== null)
    .map((app) => ({
      kind: "app" as const,
      key: `app:${app.manifest.app_id}`,
      name: app.manifest.name,
      description: app.manifest.description,
      app,
      reviewed: isReviewedApp(app),
      capabilities: summarizeCapabilities(app.manifest),
    }))
    .sort((a, b) => a.name.localeCompare(b.name));
  return [
    ...published,
    ...templates.map((template) => ({
      kind: "template" as const,
      key: `template:${template.id}`,
      name: template.name,
      description: template.description,
      template,
    })),
  ];
}

function haystack(entry: MarketplaceEntry): string {
  const parts =
    entry.kind === "app"
      ? [
          entry.app.slug,
          ...CAPABILITY_KINDS.flatMap((kind) =>
            entry.capabilities[kind].entries.flatMap((item) => [
              item.label,
              item.detail ?? "",
            ]),
          ),
        ]
      : [entry.template.id, "template built-in"];
  return [entry.name, entry.description, ...parts].join("\n").toLowerCase();
}

/** Entries matching every whitespace-separated term of `query` and the source filter. */
export function searchMarketplace(
  entries: MarketplaceEntry[],
  query: string,
  filter: MarketplaceFilter,
): MarketplaceEntry[] {
  const terms = query.toLowerCase().split(/\s+/).filter(Boolean);
  return entries.filter(
    (entry) =>
      (filter === "all" || (filter === "apps") === (entry.kind === "app")) &&
      (terms.length === 0 ||
        terms.every((term) => haystack(entry).includes(term))),
  );
}

export function cloneName(name: string): string {
  return `${name} copy`;
}

/** `slug`, or the first `slug-N` no other app uses; empty stays empty. */
export function availableSlug(
  slug: string,
  taken: ReadonlySet<string>,
): string {
  if (!slug || !taken.has(slug)) return slug;
  for (let index = 2; index < 1000; index += 1) {
    const suffix = `-${index}`;
    const candidate = `${slug
      .slice(0, MAX_SLUG - suffix.length)
      .replace(/-+$/, "")}${suffix}`;
    if (!taken.has(candidate)) return candidate;
  }
  return slug;
}
