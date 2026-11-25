import classNames from "classnames";
import { Bot, Hand } from "lucide-react";
import { useEffect, useState } from "react";
import {
  shortText,
  visibleText,
} from "../../../components/ChatContent/ToolCard/safeText";
import { Button, Icon, StatusDot } from "../../../components/ui";
import { useAppSelector } from "../../../hooks";
import {
  useBrowserTabOpMutation,
  type BrowserTabAccess,
} from "../../../services/refact/browserShell/tabs";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import type { ShellAgentStep } from "../../../services/refact/browserShellEvents";
import { browserTabTitle } from "../browserTabTitle";
import { selectShellTab } from "./browserShellSlice";
import type { ShellTabProps } from "./types";
import { selectAgentTargets, useFollowWindow } from "./useFollowAgent";
import styles from "./AgentActivityBanner.module.css";

export type AgentActivityBannerProps = ShellTabProps;

const IDLE_STEP = "working on this tab";

function stepLine(step: ShellAgentStep | null | undefined) {
  const raw = step ? step.summary.trim() || step.action.trim() : "";
  const { shown, full } = shortText(raw || IDLE_STEP);
  return {
    shown: shown.endsWith("…") ? shown : `${shown}…`,
    full,
  };
}

export function AgentActivityBanner({
  runtimeId,
  tabId,
}: AgentActivityBannerProps) {
  const tab = useAppSelector((state) =>
    selectShellTab(state, runtimeId, tabId),
  );
  const acting = useAppSelector((state) =>
    selectAgentTargets(state, runtimeId).find(
      (target) => target.tab_id === tabId,
    ),
  );
  const { browserWindow, enabled, jumpTarget, setEnabled, jump } =
    useFollowWindow({ runtimeId, tabId });
  const jumpTab = useAppSelector((state) =>
    jumpTarget
      ? selectShellTab(state, runtimeId, jumpTarget.tab_id)
      : undefined,
  );
  const [changeAccess, { isLoading }] = useBrowserTabOpMutation();
  const [error, setError] = useState<string>();
  const takenOver = tab?.agent_access === "user_only";
  const batchId = acting?.batch_id;
  useEffect(() => {
    setError(undefined);
  }, [takenOver, batchId]);

  const setAccess = (access: BrowserTabAccess) => {
    setError(undefined);
    void changeAccess({
      op: "set_access",
      tab_id: tabId,
      agent_access: access,
    })
      .unwrap()
      .catch((cause: unknown) =>
        setError(visibleText(browserShellErrorMessage(cause))),
      );
  };

  const line = stepLine(acting?.step ?? tab?.agent?.step);
  const moved = jumpTab
    ? shortText(
        browserTabTitle({
          name: jumpTab.owner.name,
          title: jumpTab.title,
          url: jumpTab.url,
        }),
      )
    : undefined;

  return (
    <>
      {takenOver ? (
        <div className={styles.bar} role="group" aria-label="Agent access">
          <Icon icon={Hand} size="sm" tone="muted" />
          <span className={classNames("rf-truncate", styles.text)}>
            You took over this tab. The agent cannot use it.
          </span>
          <div className={styles.actions}>
            <Button
              size="sm"
              variant="ghost"
              disabled={isLoading}
              onClick={() => setAccess("shared")}
            >
              Give back
            </Button>
          </div>
          {error && (
            <span role="alert" className={styles.error}>
              {error}
            </span>
          )}
        </div>
      ) : (
        acting && (
          <div className={styles.bar} role="group" aria-label="Agent activity">
            <StatusDot status="running" pulse aria-hidden="true" />
            <span
              className={classNames("rf-truncate", styles.text)}
              title={line.full}
            >
              {`Agent: ${line.shown}`}
            </span>
            <div className={styles.actions}>
              {browserWindow && enabled && (
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => setEnabled(false)}
                >
                  Stop following
                </Button>
              )}
              <Button
                size="sm"
                variant="ghost"
                disabled={isLoading}
                onClick={() => setAccess("user_only")}
              >
                Take over
              </Button>
            </div>
            {error && (
              <span role="alert" className={styles.error}>
                {error}
              </span>
            )}
          </div>
        )
      )}
      {jumpTarget && moved && (
        <div className={styles.bar} role="status">
          <Icon icon={Bot} size="sm" tone="muted" />
          <span
            className={classNames("rf-truncate", styles.text)}
            title={moved.full}
          >
            {`Agent moved to ${moved.shown}`}
          </span>
          <div className={styles.actions}>
            <Button size="sm" variant="ghost" onClick={jump}>
              Jump
            </Button>
          </div>
        </div>
      )}
    </>
  );
}
