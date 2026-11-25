import { ArrowLeft, ArrowRight, RotateCw, X } from "lucide-react";
import { IconButton } from "../../../components/ui";
import { useAppSelector } from "../../../hooks";
import {
  browserApi,
  type ProjectBrowserNavigateRequest,
} from "../../../services/refact/browser";
import styles from "./NavControls.module.css";
import { selectShellTab } from "./browserShellSlice";
import { useShellCommand } from "./shellCommands";
import type { ShellNavigationRunner, ShellTabProps } from "./types";

export type NavControlsProps = ShellTabProps & {
  disabled: boolean;
  run: ShellNavigationRunner;
};
type Operation = Extract<ProjectBrowserNavigateRequest, { op: string }>["op"];

export function NavControls({
  runtimeId,
  tabId,
  disabled,
  run,
}: NavControlsProps) {
  const tab = useAppSelector((state) =>
    selectShellTab(state, runtimeId, tabId),
  );
  const [navigate] = browserApi.useProjectBrowserNavigateMutation();
  const loading = tab?.loading ?? false;
  const back = !disabled && (tab?.can_go_back ?? true);
  const forward = !disabled && (tab?.can_go_forward ?? true);
  const perform = (op: Operation, hard = false) => {
    const body: ProjectBrowserNavigateRequest =
      op === "reload" && hard
        ? { op, tab_id: tabId, ignore_cache: true }
        : { op, tab_id: tabId };
    void run(() => navigate(body).unwrap());
  };
  useShellCommand("back", () => perform("back"), back);
  useShellCommand("forward", () => perform("forward"), forward);
  useShellCommand("reload", () => perform("reload"), !disabled);
  useShellCommand("hardReload", () => perform("reload", true), !disabled);
  useShellCommand("stop", () => perform("stop"), !disabled && loading);
  return (
    <>
      <IconButton
        type="button"
        size="sm"
        variant="ghost"
        aria-label="Back"
        title="Back"
        icon={ArrowLeft}
        disabled={!back}
        onClick={() => perform("back")}
      />
      <IconButton
        type="button"
        size="sm"
        variant="ghost"
        className={styles.forward}
        aria-label="Forward"
        title="Forward"
        icon={ArrowRight}
        disabled={!forward}
        onClick={() => perform("forward")}
      />
      <IconButton
        type="button"
        size="sm"
        variant="ghost"
        aria-label={loading ? "Stop" : "Reload"}
        title={loading ? "Stop" : "Reload (Shift+click to bypass cache)"}
        icon={loading ? X : RotateCw}
        disabled={disabled}
        onClick={(event) =>
          perform(loading ? "stop" : "reload", event.shiftKey)
        }
      />
    </>
  );
}
