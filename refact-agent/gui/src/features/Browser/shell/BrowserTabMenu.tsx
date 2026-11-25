import { Check } from "lucide-react";
import { useMemo, useRef } from "react";
import { Button, Dialog, Icon, Menu } from "../../../components/ui";
import { useAppSelector } from "../../../hooks";
import { selectProjectBrowserStatus } from "../browserViews";
import { selectShellTab } from "./browserShellSlice";
import {
  selectBrowserWindowOf,
  type BrowserTabCommands,
} from "./useBrowserTabCommands";

export type BrowserTabMenuTarget = { tabId: string; x: number; y: number };

export type BrowserTabMenuProps = {
  target: BrowserTabMenuTarget | null;
  commands: BrowserTabCommands;
  onClose: () => void;
  /** Where focus goes when the menu closes (there is no trigger element). */
  restoreFocus?: (tabId: string) => void;
};

export function BrowserTabMenu({
  target,
  commands,
  onClose,
  restoreFocus,
}: BrowserTabMenuProps) {
  const tabId = target?.tabId ?? "";
  const lastTabId = useRef(tabId);
  if (target) lastTabId.current = target.tabId;
  const x = target?.x ?? 0;
  const y = target?.y ?? 0;
  const anchor = useMemo(
    () => ({ current: { getBoundingClientRect: () => new DOMRect(x, y) } }),
    [x, y],
  );
  const browserWindow = useAppSelector((state) =>
    tabId ? selectBrowserWindowOf(state, tabId) : undefined,
  );
  const access = useAppSelector((state) => {
    const runtimeId = selectProjectBrowserStatus(state)?.runtime_id;
    return tabId
      ? selectShellTab(state, runtimeId, tabId)?.agent_access
      : undefined;
  });
  const tabs = browserWindow?.tabIds ?? [tabId];
  const index = tabs.indexOf(tabId);
  const run = (action: (id: string) => unknown) => () => {
    if (tabId) action(tabId);
  };
  const accessItem = (value: "shared" | "user_only", label: string) => (
    <Menu.Item
      disabled={!access}
      onSelect={run((id) => commands.setAccess(id, value))}
    >
      {label}
      {access === value && (
        <Icon icon={Check} size="sm" aria-label="Current setting" />
      )}
    </Menu.Item>
  );
  return (
    <Menu
      open={target !== null}
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
    >
      <Menu.Anchor virtualRef={anchor} />
      <Menu.Content
        onCloseAutoFocus={(event) => {
          if (!restoreFocus || !lastTabId.current) return;
          event.preventDefault();
          restoreFocus(lastTabId.current);
        }}
      >
        <Menu.Item onSelect={run(commands.newTabToTheRight)}>
          New tab to the right
        </Menu.Item>
        <Menu.Item onSelect={run(commands.reload)}>Reload</Menu.Item>
        <Menu.Item onSelect={run(commands.duplicate)}>Duplicate</Menu.Item>
        <Menu.Item onSelect={run(commands.copyUrl)}>Copy URL</Menu.Item>
        <Menu.Item
          disabled={tabs.length < 2}
          onSelect={run(commands.moveToNewWindow)}
        >
          Move to new window
        </Menu.Item>
        <Menu.Separator />
        <Menu.Label>Agent access</Menu.Label>
        {accessItem("shared", "Shared")}
        {accessItem("user_only", "Take over")}
        <Menu.Separator />
        <Menu.Item onSelect={run(commands.close)}>Close</Menu.Item>
        <Menu.Item
          disabled={tabs.length < 2}
          onSelect={run(commands.closeOthers)}
        >
          Close others
        </Menu.Item>
        <Menu.Item
          disabled={index < 0 || index === tabs.length - 1}
          onSelect={run(commands.closeToTheRight)}
        >
          Close to the right
        </Menu.Item>
        <Menu.Item onSelect={run(commands.reopenClosed)}>
          Reopen closed tab
        </Menu.Item>
        <Menu.Item onSelect={run(commands.hide)}>Hide from window</Menu.Item>
      </Menu.Content>
    </Menu>
  );
}

export function BrowserTabCloseConfirm({
  commands,
}: {
  commands: BrowserTabCommands;
}) {
  const count = commands.confirming?.length ?? 0;
  return (
    <Dialog
      open={commands.confirming !== null}
      onOpenChange={(open) => {
        if (!open) commands.cancelClose();
      }}
    >
      <Dialog.Content>
        <Dialog.Title>
          {count > 1 ? `Close ${count} tabs?` : "Close this tab?"}
        </Dialog.Title>
        <Dialog.Description>
          The agent used {count > 1 ? "one of these tabs" : "this tab"} in the
          last few seconds. Closing it can interrupt the agent&apos;s work.
        </Dialog.Description>
        <Dialog.Footer>
          <Dialog.Close asChild>
            <Button variant="ghost">Cancel</Button>
          </Dialog.Close>
          <Button variant="danger" onClick={commands.confirmClose}>
            {count > 1 ? "Close tabs" : "Close tab"}
          </Button>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog>
  );
}
