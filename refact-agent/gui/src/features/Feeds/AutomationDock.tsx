import { useEffect, useState, type FormEvent } from "react";
import { MonitorCheck, MonitorOff, X } from "lucide-react";
import { kit } from "../../components/ComposerKit";
import { Button, IconButton } from "../../components/ui";
import type { AutomationProgress } from "./automation";
import {
  controlText,
  controlsPatch,
  isControlDirty,
  type ControlDrafts,
} from "./controls";
import { useChatAutomation } from "./useChatAutomation";
import { useVoiceOwnsAutomation } from "./useComputerUse";
import styles from "./Feeds.module.css";

function ControlField({
  name,
  value,
  draft,
  onChange,
}: {
  name: string;
  value: unknown;
  draft: string | boolean | undefined;
  onChange: (value: string | boolean) => void;
}) {
  if (typeof value === "boolean")
    return (
      <label
        className={styles.control}
        data-boolean=""
        data-testid="automation-control"
        data-control-key={name}
      >
        <input
          type="checkbox"
          checked={typeof draft === "boolean" ? draft : value}
          onChange={(event) => onChange(event.currentTarget.checked)}
        />
        <span>{name}</span>
      </label>
    );
  return (
    <label
      className={styles.control}
      data-testid="automation-control"
      data-control-key={name}
    >
      <span>{name}</span>
      <input
        type={typeof value === "number" ? "number" : "text"}
        value={typeof draft === "string" ? draft : controlText(value)}
        onChange={(event) => onChange(event.currentTarget.value)}
      />
    </label>
  );
}

function WorkflowProgress({
  progress,
  busy,
  steer,
}: {
  progress: AutomationProgress;
  busy: boolean;
  steer: (controls: Record<string, unknown>) => Promise<boolean>;
}) {
  const [drafts, setDrafts] = useState<ControlDrafts>({});
  const [invalid, setInvalid] = useState<string | null>(null);
  // Edits belong to one workflow run; a new run starts from its own values.
  useEffect(() => {
    setDrafts({});
    setInvalid(null);
  }, [progress.run_id, progress.label]);
  const keys = Object.keys(progress.controls);
  const { total, done } = progress;
  const percent =
    total === null
      ? null
      : total === 0
        ? 100
        : Math.min(100, Math.max(0, (done / total) * 100));
  const dirty = keys.some((key) =>
    isControlDirty(progress.controls[key], drafts[key]),
  );
  const submit = (event: FormEvent) => {
    event.preventDefault();
    const result = controlsPatch(progress.controls, drafts);
    if ("error" in result) {
      setInvalid(result.error);
      return;
    }
    setInvalid(null);
    if (Object.keys(result.patch).length === 0) return;
    void steer(result.patch).then((ok) => {
      if (ok) setDrafts({});
    });
  };
  return (
    <div className={styles.progress} data-testid="automation-progress-panel">
      <span className={styles.progressLabel} title={progress.label}>
        {progress.label}
      </span>
      <span className={styles.progressCount}>
        {total === null ? `${done} done` : `${done} / ${total}`}
      </span>
      <div
        role="progressbar"
        aria-label={progress.label}
        aria-valuemin={0}
        aria-valuenow={total === null ? undefined : done}
        aria-valuemax={total ?? undefined}
        aria-valuetext={
          total === null ? `${done} done` : `${done} of ${total} done`
        }
        data-testid="automation-progress"
        className={kit.progress}
      >
        <div
          className={kit.progressFill}
          data-indeterminate={percent === null ? "" : undefined}
          style={{ width: `${percent ?? 100}%` }}
        />
      </div>
      {keys.length > 0 && (
        <form
          className={styles.controls}
          aria-label="Workflow controls"
          onSubmit={submit}
        >
          {keys.map((key) => (
            <ControlField
              key={key}
              name={key}
              value={progress.controls[key]}
              draft={drafts[key]}
              onChange={(value) =>
                setDrafts((current) => ({ ...current, [key]: value }))
              }
            />
          ))}
          <Button
            type="submit"
            size="sm"
            variant="soft"
            disabled={busy || !dirty}
          >
            Apply changes
          </Button>
          {invalid && (
            <span role="alert" className={styles.notice} data-tone="danger">
              {invalid}
            </span>
          )}
        </form>
      )}
    </div>
  );
}

/**
 * Computer Use status, workflow progress with steering controls and control
 * failures, docked above the composer next to the voice dock.
 */
export function AutomationDock({ chatId }: { chatId: string }) {
  const automation = useChatAutomation(chatId);
  const voiceOwns = useVoiceOwnsAutomation(chatId);
  const { snapshot, run } = automation;
  const desktopOn = snapshot?.desktop.enabled === true;
  const progress = snapshot?.progress;
  const controlError =
    automation.errorKind === "control" ? automation.error : null;
  if (voiceOwns || (!desktopOn && !progress && !controlError)) return null;
  const runId = progress?.run_id;
  return (
    <div
      className={styles.dock}
      data-testid="automation-dock"
      data-composer-no-expand="true"
    >
      {desktopOn && (
        <div className={styles.status} data-testid="desktop-status">
          <MonitorCheck aria-hidden="true" />
          <span role="status">
            Computer use on
            <span className={styles.muted}>
              {" "}
              · the agent can see and operate this desktop
            </span>
          </span>
          <Button
            size="sm"
            variant="ghost"
            leftIcon={MonitorOff}
            disabled={automation.busy}
            onClick={() => void run("desktop_stop")}
          >
            End computer use
          </Button>
        </div>
      )}
      {progress && (
        <WorkflowProgress
          progress={progress}
          busy={automation.busy}
          steer={(controls) =>
            run("steer", runId ? { run_id: runId, controls } : { controls })
          }
        />
      )}
      {controlError && (
        <div
          className={styles.alert}
          role="alert"
          data-testid="automation-error"
        >
          <span>{controlError}</span>
          <IconButton
            icon={X}
            size="sm"
            variant="ghost"
            aria-label="Dismiss error"
            onClick={automation.dismissError}
          />
        </div>
      )}
    </div>
  );
}
