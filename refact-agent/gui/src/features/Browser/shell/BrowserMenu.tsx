import { useLayoutEffect, useRef, useState } from "react";
import { Check, EllipsisVertical } from "lucide-react";
import { Icon, IconButton, Menu } from "../../../components/ui";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import { push } from "../../Pages/pagesSlice";
import { selectShellDownloads } from "./browserShellSlice";
import {
  useShellCommand,
  useShellCommands,
  type ShellCommand,
} from "./shellCommands";
import { useSecurityLabel } from "./securityStatus";
import { useFollowWindow } from "./useFollowAgent";
import type { ShellTabProps } from "./types";

export type BrowserMenuProps = ShellTabProps & { disabled: boolean };

type OverlayCommand = "find" | "openDownloads" | "openSecurity" | "openZoom";

function opensOverlay(command: ShellCommand): command is OverlayCommand {
  return (
    command === "find" ||
    command === "openDownloads" ||
    command === "openSecurity" ||
    command === "openZoom"
  );
}

export function BrowserMenu({ runtimeId, tabId, disabled }: BrowserMenuProps) {
  const commands = useShellCommands();
  const dispatch = useAppDispatch();
  const hasDownloads = useAppSelector(
    (state) => selectShellDownloads(state, runtimeId).length > 0,
  );
  const [open, setOpen] = useState(false);
  const pendingOverlay = useRef<OverlayCommand>();
  const trigger = useRef<HTMLButtonElement>(null);
  const follow = useFollowWindow({ runtimeId, tabId });
  const security = useSecurityLabel({ runtimeId, tabId });
  const [overflow, setOverflow] = useState({ forward: false, security: false });
  useLayoutEffect(() => {
    const button = trigger.current;
    const toolbar = button?.closest('[role="toolbar"]');
    if (!open || !button || !toolbar) return;
    const update = () => {
      const style = getComputedStyle(toolbar);
      const forward =
        style.getPropertyValue("--rf-browser-forward-overflow").trim() === "1";
      const security =
        style.getPropertyValue("--rf-browser-security-overflow").trim() === "1";
      setOverflow((previous) =>
        previous.forward === forward && previous.security === security
          ? previous
          : { forward, security },
      );
    };
    update();
    const observer = new ResizeObserver(update);
    observer.observe(toolbar);
    return () => observer.disconnect();
  }, [open]);
  useShellCommand("openMenu", () => setOpen(true));
  const item = (
    name: string,
    command: Exclude<ShellCommand, "contextMenu">,
  ) => (
    <Menu.Item
      disabled={disabled || !commands.handles(command)}
      onSelect={() => {
        if (opensOverlay(command)) pendingOverlay.current = command;
        else commands.dispatch(command);
      }}
    >
      <span className="rf-truncate">{name}</span>
    </Menu.Item>
  );
  return (
    <Menu open={open} onOpenChange={setOpen}>
      <Menu.Trigger asChild>
        <IconButton
          ref={trigger}
          type="button"
          aria-label="Browser menu"
          title="Browser menu"
          variant="ghost"
          size="sm"
          icon={EllipsisVertical}
        />
      </Menu.Trigger>
      <Menu.Content
        align="end"
        onCloseAutoFocus={(event) => {
          const command = pendingOverlay.current;
          pendingOverlay.current = undefined;
          if (
            command &&
            commands.dispatch(
              command,
              () => trigger.current?.focus({ preventScroll: true }),
            )
          ) {
            event.preventDefault();
          }
        }}
      >
        {item("New tab", "newTab")}
        {item("Reopen closed tab", "reopenClosedTab")}
        {item("Find…", "find")}
        {overflow.forward && item("Forward", "forward")}
        {overflow.security &&
          item(`Site security: ${security}`, "openSecurity")}
        <Menu.Separator />
        <Menu.Label>Zoom</Menu.Label>
        {item("Zoom out", "zoomOut")}
        {item("Zoom in", "zoomIn")}
        {item("Reset zoom", "zoomReset")}
        <Menu.Separator />
        {hasDownloads && item("Downloads", "openDownloads")}
        {follow.browserWindow && (
          <Menu.Item
            role="menuitemcheckbox"
            aria-checked={follow.enabled}
            onSelect={() => follow.setEnabled(!follow.enabled)}
          >
            {follow.enabled && <Icon icon={Check} size="sm" />}
            Follow agent
          </Menu.Item>
        )}
        <Menu.Item
          onSelect={() => dispatch(push({ name: "browser settings" }))}
        >
          Settings
        </Menu.Item>
      </Menu.Content>
    </Menu>
  );
}
