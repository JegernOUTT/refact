import { canSubscribe } from "../../services/refact/eventBus/account";
import type { Capabilities, Config } from "../Config/configSlice";

type WorkspacePanelCapabilities = Pick<
  Capabilities,
  "filesPanel" | "gitPanel" | "terminalPanel"
>;

export type WorkspaceDockAvailability = {
  dock: boolean;
  apps: boolean;
  files: boolean;
  git: boolean;
  activity: boolean;
  terminal: boolean;
};

export type WorkspaceDockSectionId =
  | "files"
  | "git"
  | "python"
  | "agents"
  | "activity"
  | "apps"
  | "browser";

export function isDockSectionAvailable(
  section: WorkspaceDockSectionId,
  availability: WorkspaceDockAvailability,
): boolean {
  if (section === "browser") return canSubscribe("browser.status");
  return section === "python" || section === "agents" || availability[section];
}

export function resolveWorkspaceDockAvailability(
  host: Config["host"],
  capabilities: WorkspacePanelCapabilities,
  panelsForced: boolean,
): WorkspaceDockAvailability {
  const capabilitiesEnabled = host === "web";
  const files =
    panelsForced || (capabilitiesEnabled && capabilities.filesPanel);
  const git = panelsForced || (capabilitiesEnabled && capabilities.gitPanel);
  const dock = files || git;

  return {
    dock,
    apps: canSubscribe("apps.catalog"),
    files,
    git,
    activity: dock,
    terminal:
      canSubscribe("exec.list") &&
      (panelsForced || (capabilitiesEnabled && capabilities.terminalPanel)),
  };
}
