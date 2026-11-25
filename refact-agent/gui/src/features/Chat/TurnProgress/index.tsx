import type {
  TurnProgress,
  TurnProgressStage,
} from "../../../services/refact/chatSubscription";
import styles from "./TurnProgress.module.css";

const labels: Record<TurnProgressStage, string | null> = {
  queued: "Message accepted — waiting to start…",
  preparing: "Preparing the request…",
  explicit_context: "Gathering requested context…",
  automatic_enrichment: "Looking up related context…",
  privacy: "Checking privacy settings…",
  hooks: "Running pre-request checks…",
  provider: "Waiting for the model to respond…",
  first_output: null,
  completed: null,
  failed: "The request failed.",
  cancelled: "The request was cancelled.",
  blocked: "The request was blocked.",
};

export function TurnProgressStatus({
  progress,
}: {
  progress?: TurnProgress | null;
}) {
  const label = progress ? labels[progress.stage] : null;
  if (!label) return null;
  return (
    <p className={styles.status} role="status">
      {label}
    </p>
  );
}
