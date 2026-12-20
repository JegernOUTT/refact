import { useCallback, useRef, useState } from "react";
import { useAppSelector } from "../../hooks/useAppSelector";
import { abortGeneration } from "../../services/refact/chatCommands";
import {
  selectIsStreamingById,
  selectIsWaitingById,
} from "../Chat/Thread/selectors";
import {
  isTerminalFeedState,
  useChatAutomation,
  type AutomationFeed,
  type AutomationOp,
  type AutomationProgress,
  type FeedModelMode,
} from "../Feeds";

export const AGENT_MODES: { value: FeedModelMode; label: string }[] = [
  { value: "wake", label: "Wake" },
  { value: "next", label: "Next" },
  { value: "off", label: "Off" },
];

export type ControlEdit = string | boolean;

export type VoiceAutomation = {
  progress?: AutomationProgress;
  feeds: AutomationFeed[];
  desktop: boolean;
  running: boolean;
  available: boolean;
  active: boolean;
  busy: boolean;
  stopping: boolean;
  stale: boolean;
  error?: string;
  dismiss: () => void;
  run: (op: AutomationOp, args?: Record<string, unknown>) => Promise<boolean>;
  stopTask: () => void;
};

const STOP_ERROR = "Could not stop the task. Use Stop in the composer.";

// A reply code. The engine answers with this chat's counts read at reply time:
// workflow done/total, running and paused watches, computer use on or off.
export const AUTOMATION_STATUS = "automation_status";

export const isPaused = (feed: AutomationFeed) => feed.state === "paused";
export const isEnding = (feed: AutomationFeed) => feed.state === "ending";

/**
 * The watches the engine counts when it speaks this chat's status: shown in
 * chat and arming, running or paused. Keep in step with `automation_status`.
 */
export function countedWatch(feed: Pick<AutomationFeed, "state" | "chat">) {
  return (
    feed.chat !== "off" &&
    (feed.state === "arming" ||
      feed.state === "running" ||
      feed.state === "paused")
  );
}

/** Paused watches among `feeds`, counted as given. */
export function pausedWatches(feeds: AutomationFeed[]) {
  return feeds.filter(isPaused).length;
}

/** Wake must show what woke the agent: the engine refuses it with chat off. */
export function agentModes(feed: Pick<AutomationFeed, "chat">) {
  return feed.chat === "off"
    ? AGENT_MODES.filter((mode) => mode.value !== "wake")
    : AGENT_MODES;
}

function knownTotal({ total }: AutomationProgress) {
  return total !== null && total > 0 ? total : undefined;
}

export function progressCount(progress: AutomationProgress) {
  const total = knownTotal(progress);
  return total === undefined
    ? `${progress.done} done`
    : `${progress.done}/${total}`;
}

export function progressText(progress: AutomationProgress) {
  const total = knownTotal(progress);
  return total === undefined
    ? `${progress.done} done`
    : `${progress.done} of ${total}`;
}

export function progressPercent(progress: AutomationProgress) {
  const total = knownTotal(progress);
  return total === undefined
    ? undefined
    : Math.max(0, Math.min(100, (progress.done / total) * 100));
}

export function taskLabel(progress: AutomationProgress) {
  return progress.label.trim() || "Task";
}

/**
 * Counts `feeds` as given. The strip lists every watch that has not ended,
 * shown in chat or not; only the spoken status narrows to `countedWatch`.
 */
export function watchesLabel(feeds: AutomationFeed[]) {
  return feeds.length === 1 ? "1 watch" : `${feeds.length} watches`;
}

export function automationSummary({
  progress,
  feeds,
  desktop,
}: Pick<VoiceAutomation, "progress" | "feeds" | "desktop">) {
  const parts: string[] = [];
  if (progress) parts.push(`${taskLabel(progress)} ${progressCount(progress)}`);
  // Parity with `automation_status`: only the watches the engine speaks about.
  const counted = feeds.filter(countedWatch);
  if (counted.length > 0) {
    const paused = pausedWatches(counted);
    parts.push(
      paused
        ? `${watchesLabel(counted)} (${paused} paused)`
        : watchesLabel(counted),
    );
  }
  if (desktop) parts.push("computer use on");
  return parts.length ? parts.join(" · ") : undefined;
}

// Only values the task declared can change, and each keeps its JSON type.
export function steering(
  controls: Record<string, unknown>,
  edits: Record<string, ControlEdit>,
) {
  const changes: Record<string, unknown> = {};
  let invalid = false;
  for (const [key, edit] of Object.entries(edits)) {
    if (!Object.prototype.hasOwnProperty.call(controls, key)) continue;
    const current = controls[key];
    let next: unknown;
    if (typeof current === typeof edit) next = edit;
    else if (typeof current === "number" && typeof edit === "string") {
      const value = Number(edit.trim());
      if (edit.trim() && Number.isFinite(value)) next = value;
    }
    if (next === undefined) invalid = true;
    else if (!Object.is(next, current)) changes[key] = next;
  }
  return { changes, invalid };
}

export function useVoiceAutomation(chatId: string): VoiceAutomation {
  const automation = useChatAutomation(chatId);
  const running = useAppSelector(
    (state) =>
      selectIsStreamingById(state, chatId) ||
      selectIsWaitingById(state, chatId),
  );
  const config = useAppSelector((state) => state.config);
  const [stopFailure, setStopFailure] = useState<string>();
  const [stopping, setStopping] = useState<string>();
  const pending = useRef(false);
  const stopTask = useCallback(() => {
    if (pending.current) return;
    pending.current = true;
    setStopFailure(undefined);
    setStopping(chatId);
    abortGeneration(chatId, config, config.apiKey ?? undefined)
      .catch(() => setStopFailure(chatId))
      .finally(() => {
        pending.current = false;
        setStopping(undefined);
      });
  }, [chatId, config]);
  const { dismissError } = automation;
  const dismiss = useCallback(() => {
    setStopFailure(undefined);
    dismissError();
  }, [dismissError]);
  const current = automation.unavailable ? null : automation.snapshot;
  const progress = current?.progress;
  const feeds = (current?.feeds ?? []).filter(
    (feed) => !isTerminalFeedState(feed.state),
  );
  const desktop = current?.desktop.enabled === true;
  const control = automation.errorKind === "control" ? automation.error : null;
  return {
    progress,
    feeds,
    desktop,
    running,
    available: current !== null,
    active: Boolean(progress) || feeds.length > 0 || desktop,
    busy: automation.busy,
    stopping: stopping === chatId,
    stale: automation.stale && automation.errorKind === "load",
    error: stopFailure === chatId ? STOP_ERROR : control ?? undefined,
    dismiss,
    run: automation.run,
    stopTask,
  };
}
