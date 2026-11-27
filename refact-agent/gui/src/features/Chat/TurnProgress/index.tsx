import type {
  TurnProgress,
  TurnProgressStage,
} from "../../../services/refact/chatSubscription";
import styles from "./TurnProgress.module.css";

const terminalLabels: Partial<Record<TurnProgressStage, string>> = {
  failed: "The request failed.",
  cancelled: "The request was cancelled.",
  blocked: "The request was blocked.",
};

export function TurnProgressStatus({
  progress,
}: {
  progress?: TurnProgress | null;
}) {
  const label = progress ? terminalLabels[progress.stage] : undefined;
  if (!label) return null;
  return (
    <p className={styles.status} role="status">
      {label}
    </p>
  );
}
