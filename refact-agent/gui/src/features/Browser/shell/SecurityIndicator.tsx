import { useRef, useState } from "react";
import { Button, Chip, Icon, Popover } from "../../../components/ui";
import { visibleText } from "../../../components/ChatContent/ToolCard/safeText";
import { useAppSelector } from "../../../hooks";
import { useBrowserTabOpMutation } from "../../../services/refact/browserShell/tabs";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import { indicatorLevel, SECURITY } from "./securityStatus";
import { selectShellTab } from "./browserShellSlice";
import { useShellCommand, useShellCommands } from "./shellCommands";
import type { ShellTabProps } from "./types";
import styles from "./SecurityIndicator.module.css";

export type SecurityIndicatorProps = ShellTabProps;

const SOURCE = {
  visible_state: "Browser security state",
  response: "Main document response (transport only)",
  none: "Not reported",
} as const;

export function SecurityIndicator({
  runtimeId,
  tabId,
}: SecurityIndicatorProps) {
  const tab = useAppSelector((state) =>
    selectShellTab(state, runtimeId, tabId),
  );
  const [setAccess, { isLoading }] = useBrowserTabOpMutation();
  const commands = useShellCommands();
  const [error, setError] = useState<string>();
  const [open, setOpen] = useState(false);
  const returnFocus = useRef<() => void>();
  useShellCommand("openSecurity", (focus) => {
    returnFocus.current = focus;
    setOpen(true);
  });
  const level = indicatorLevel(tab?.security);
  const status = SECURITY[level];
  const security = tab?.security;
  const shared = tab?.agent_access === "shared";
  return (
    <Popover
      open={open}
      onOpenChange={(next) => {
        setError(undefined);
        setOpen(next);
      }}
    >
      <Popover.Trigger asChild>
        <button
          type="button"
          aria-label={status.label}
          title={status.label}
          className={styles.trigger}
        >
          <Chip
            className={styles.chip}
            icon={<Icon icon={status.icon} tone={status.tone} size="sm" />}
          >
            {level === "insecure" && (
              <span className={styles.label}>Not secure</span>
            )}
          </Chip>
        </button>
      </Popover.Trigger>
      <Popover.Content
        align="start"
        className={styles.panel}
        onCloseAutoFocus={(event) => {
          const focus = returnFocus.current;
          returnFocus.current = undefined;
          if (focus) {
            event.preventDefault();
            focus();
          }
        }}
      >
        <strong>{status.label}</strong>
        <p>{status.summary}</p>
        {security?.cert_checks === "ignored" && (
          <p>
            Certificate checks are ignored. The browser may accept invalid
            certificates.
          </p>
        )}
        {security?.mixed_content && <p>This page contains mixed content.</p>}
        <p>Source: {SOURCE[security?.source ?? "none"]}</p>
        {tab && (
          <>
            <div className={styles.row}>
              <Button
                size="sm"
                variant="ghost"
                onClick={() => {
                  if (commands.dispatch("openZoom")) setOpen(false);
                }}
              >
                Zoom {Math.round(tab.zoom * 100)}%
              </Button>
            </div>
            <div className={styles.row}>
              <span>Agent access</span>
              <span>{shared ? "Shared" : "User only"}</span>
              <Button
                size="sm"
                variant="ghost"
                disabled={isLoading}
                onClick={() => {
                  setError(undefined);
                  void setAccess({
                    op: "set_access",
                    tab_id: tabId,
                    agent_access: shared ? "user_only" : "shared",
                  })
                    .unwrap()
                    .catch((cause: unknown) =>
                      setError(visibleText(browserShellErrorMessage(cause))),
                    );
                }}
              >
                {shared ? "Take over" : "Share"}
              </Button>
            </div>
          </>
        )}
        {error && <p role="alert">{error}</p>}
      </Popover.Content>
    </Popover>
  );
}
