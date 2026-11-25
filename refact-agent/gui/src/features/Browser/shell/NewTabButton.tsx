import { Plus } from "lucide-react";
import { createPortal } from "react-dom";
import { IconButton } from "../../../components/ui";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import { setInformation } from "../../Errors/informationSlice";
import {
  usePaneHeaderTarget,
  usePaneSurfaceActive,
} from "../../Workspace/PaneHeaderContext";
import { BrowserTabCloseConfirm } from "./BrowserTabMenu";
import { useShellCommand } from "./shellCommands";
import type { ShellTabProps } from "./types";
import {
  browserTabErrorMessage,
  selectBrowserWindowOf,
  useBrowserTabCommands,
  useOpenBrowserTab,
} from "./useBrowserTabCommands";

export type NewTabButtonProps = ShellTabProps;

/** The "+" of a browser window (portaled into the pane header) and the tab and window shortcuts of its surface. */
export function NewTabButton({ tabId }: NewTabButtonProps) {
  const dispatch = useAppDispatch();
  const target = usePaneHeaderTarget();
  const active = usePaneSurfaceActive();
  const commands = useBrowserTabCommands();
  const openTab = useOpenBrowserTab();
  const lastTab = useAppSelector((state) => {
    const tabIds = selectBrowserWindowOf(state, tabId)?.tabIds ?? [];
    return tabIds.length > 0 ? tabIds[tabIds.length - 1] : tabId;
  });
  const report = (error: unknown) =>
    dispatch(setInformation(browserTabErrorMessage(error)));
  const newTab = () => {
    openTab({ beside: lastTab }).catch(report);
  };
  useShellCommand("newTab", newTab, active);
  useShellCommand(
    "newWindow",
    () => {
      openTab({ beside: tabId, window: "new" }).catch(report);
    },
    active,
  );
  useShellCommand("closeTab", () => commands.close(tabId), active);
  useShellCommand(
    "reopenClosedTab",
    () => commands.reopenClosed(tabId),
    active,
  );
  return (
    <>
      {target && active
        ? createPortal(
            <IconButton
              icon={Plus}
              size="sm"
              variant="plain"
              aria-label="New tab"
              title="New tab"
              onClick={newTab}
            />,
            target,
          )
        : null}
      <BrowserTabCloseConfirm commands={commands} />
    </>
  );
}
