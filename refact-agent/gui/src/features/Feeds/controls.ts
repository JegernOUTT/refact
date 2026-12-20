export type ControlDrafts = Record<string, string | boolean>;

/** How a control value is edited as text. */
export function controlText(value: unknown): string {
  if (typeof value === "string") return value;
  if (typeof value === "number") return String(value);
  // Control values arrive as JSON; only a missing value has no JSON text.
  if (value === undefined) return "";
  return JSON.stringify(value);
}

export function isControlDirty(
  value: unknown,
  draft: string | boolean | undefined,
): boolean {
  if (draft === undefined) return false;
  if (typeof draft === "boolean") return draft !== value;
  return draft !== controlText(value);
}

/**
 * Converts edited drafts into typed control values, keeping each control's
 * original JSON type. Only changed controls are returned.
 */
export function controlsPatch(
  controls: Record<string, unknown>,
  drafts: ControlDrafts,
): { patch: Record<string, unknown> } | { error: string } {
  const patch: Record<string, unknown> = {};
  for (const [key, draft] of Object.entries(drafts)) {
    if (!Object.prototype.hasOwnProperty.call(controls, key)) continue;
    const value = controls[key];
    if (!isControlDirty(value, draft)) continue;
    if (typeof value === "boolean") {
      if (typeof draft === "boolean") patch[key] = draft;
      continue;
    }
    if (typeof draft !== "string") continue;
    if (typeof value === "number") {
      const parsed = Number(draft);
      if (draft.trim() === "" || !Number.isFinite(parsed))
        return { error: `${key} must be a number.` };
      if (parsed !== value) patch[key] = parsed;
      continue;
    }
    if (typeof value === "string") {
      patch[key] = draft;
      continue;
    }
    try {
      const parsed: unknown = JSON.parse(draft);
      if (JSON.stringify(parsed) !== JSON.stringify(value)) patch[key] = parsed;
    } catch {
      return { error: `${key} must be valid JSON.` };
    }
  }
  return { patch };
}
