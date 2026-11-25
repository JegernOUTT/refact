declare const __REFACT_GUI_BUILD_ID__: string | undefined;

const GUI_BUILD_ID_PROPERTY = "--rf-build-id";

export function normalizeBuildId(value: string): string {
  const trimmed = value.trim();
  const quote = trimmed.charAt(0);
  if (
    trimmed.length >= 2 &&
    (quote === '"' || quote === "'") &&
    trimmed.endsWith(quote)
  ) {
    return trimmed.slice(1, -1).trim();
  }
  return trimmed;
}

export function getBundledBuildId(): string | undefined {
  return typeof __REFACT_GUI_BUILD_ID__ === "undefined"
    ? undefined
    : __REFACT_GUI_BUILD_ID__;
}

export function readStylesheetBuildId(
  root: Element = document.documentElement,
): string {
  return normalizeBuildId(
    getComputedStyle(root).getPropertyValue(GUI_BUILD_ID_PROPERTY),
  );
}

export function isBuildMismatch(
  bundledId: string | undefined,
  stylesheetId: string,
): boolean {
  if (bundledId === undefined) return false;
  return stylesheetId === "" || stylesheetId !== bundledId;
}

export function detectBuildMismatch(): boolean {
  return isBuildMismatch(getBundledBuildId(), readStylesheetBuildId());
}
