import type { ProviderBootstrapStatus } from "../../hooks/useProvidersQuery";
import type { RefactConnectionIssue } from "../Config/configSlice";

export type StartupTone = "progress" | "attention" | "error" | "ready";

export type StartupCopy = {
  tone: StartupTone;
  title: string;
  detail: string;
};

function startupFailureDescription(
  stage: RefactConnectionIssue["stage"],
): string {
  switch (stage) {
    case "engine_resolution":
      return "Refact could not locate or install the local engine.";
    case "daemon_start":
      return "Refact could not start or reach the local daemon.";
    case "project_open":
      return "The local daemon could not open this workspace.";
    case "lsp_attach":
      return "Refact could not connect the IDE to the workspace engine.";
    case "health_check":
      return "The workspace engine did not become ready.";
    default:
      return "The local Refact engine could not start.";
  }
}

export function startupCopy(
  status: ProviderBootstrapStatus,
  issue?: RefactConnectionIssue | null,
): StartupCopy {
  switch (status) {
    case "engine_start_failed":
      return {
        tone: "error",
        title: "Refact engine could not start",
        detail: `${startupFailureDescription(
          issue?.stage,
        )} Open daemon diagnostics or check your IDE logs for details.`,
      };
    case "workspace_required":
      return {
        tone: "attention",
        title: "Open a folder to use Refact",
        detail: "Open a folder in your IDE.",
      };
    case "workspace_busy":
      return {
        tone: "attention",
        title: "Another Refact engine is using this folder",
        detail:
          "Use the IDE running that engine, or close that engine yourself to let this plugin connect.",
      };
    case "backend_connecting":
      return {
        tone: "progress",
        title: "Connecting to Refact",
        detail: "Waiting for the local Refact engine.",
      };
    case "backend_installing":
      return {
        tone: "progress",
        title: "Setting up Refact",
        detail: "Downloading the local engine (first run only)…",
      };
    case "backend_offline":
      return {
        tone: "error",
        title: "Connection Problem",
        detail:
          "The local Refact engine is not reachable. Open daemon diagnostics to check its state.",
      };
    case "provider_loading":
      return {
        tone: "progress",
        title: "Loading Providers",
        detail: "Checking provider and model availability.",
      };
    case "provider_error":
      return {
        tone: "error",
        title: "Unable to Load Providers",
        detail:
          "Check that the local Refact engine is running and the UI is using the correct port.",
      };
    case "ready":
      return {
        tone: "ready",
        title: "Providers Ready",
        detail: "At least one provider is active and ready for chat.",
      };
    case "setup_required":
      return {
        tone: "attention",
        title: "Set Up Providers",
        detail:
          "Configure at least one BYOK provider or local runtime, enable a model, then continue.",
      };
  }
}
