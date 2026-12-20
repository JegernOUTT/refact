import { useId } from "react";
import { Monitor, MonitorCheck } from "lucide-react";
import { ComposerTrigger, KitTooltip } from "../../components/ComposerKit";
import type { ComputerUse } from "./useComputerUse";
import styles from "./Feeds.module.css";

/**
 * Composer toggle for this chat's Computer Use session. It shows the
 * composer's own `useComputerUse` result, so a draft asks the engine once.
 */
export function ComputerUseButton({ computer }: { computer: ComputerUse }) {
  const reasonId = useId();
  if (!computer.visible) return null;
  const label = computer.enabled ? "Stop desktop" : "Start desktop";
  const unavailable = computer.reason !== null;
  return (
    <>
      <KitTooltip
        label="Computer use"
        state={
          computer.enabled ? "On" : unavailable ? "Unavailable" : undefined
        }
        stateTone={computer.enabled ? "accent" : "warning"}
        hint={
          computer.reason ??
          (computer.enabled
            ? "The agent can see and operate this desktop. Click to stop."
            : "Let the agent see and operate this desktop in this chat.")
        }
      >
        <ComposerTrigger
          iconOnly
          icon={computer.enabled ? MonitorCheck : Monitor}
          aria-label={label}
          aria-pressed={computer.enabled}
          aria-disabled={unavailable || undefined}
          aria-describedby={unavailable ? reasonId : undefined}
          aria-busy={computer.busy || undefined}
          disabled={computer.busy}
          className={computer.enabled ? styles.toggleOn : undefined}
          data-testid="computer-use-toggle"
          data-desktop-enabled={String(computer.enabled)}
          onClick={() => {
            if (!unavailable) void computer.toggle();
          }}
        />
      </KitTooltip>
      {unavailable && (
        <span
          id={reasonId}
          className={styles.srOnly}
          data-testid="desktop-unavailable"
        >
          {computer.reason}
        </span>
      )}
    </>
  );
}
