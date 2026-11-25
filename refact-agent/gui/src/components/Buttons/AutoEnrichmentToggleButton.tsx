import { useCallback } from "react";
import { Layers } from "lucide-react";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useAppSelector } from "../../hooks/useAppSelector";
import {
  selectAutoEnrichmentEnabledById,
  selectMemoryEnrichmentUserTouchedById,
  setAutoEnrichmentEnabled,
  markMemoryEnrichmentUserTouched,
  useThreadId,
} from "../../features/Chat/Thread";
import { ComposerTrigger, KitTooltip } from "../ComposerKit";

type AutoEnrichmentToggleButtonProps = {
  disabled?: boolean;
};

export const AutoEnrichmentToggleButton = ({
  disabled,
}: AutoEnrichmentToggleButtonProps) => {
  const dispatch = useAppDispatch();
  const chatId = useThreadId();
  const isEnabled = useAppSelector((state) =>
    selectAutoEnrichmentEnabledById(state, chatId),
  );
  const userTouched = useAppSelector((state) =>
    selectMemoryEnrichmentUserTouchedById(state, chatId),
  );

  const handleClick = useCallback(() => {
    if (!chatId || disabled) return;
    const next = !isEnabled;
    if (!userTouched) {
      dispatch(markMemoryEnrichmentUserTouched({ chatId }));
    }
    dispatch(setAutoEnrichmentEnabled({ chatId, value: next }));
  }, [chatId, isEnabled, userTouched, disabled, dispatch]);

  const label = isEnabled
    ? "Auto-enrichment ON — click to disable"
    : "Auto-enrichment OFF — click to enable";

  return (
    <KitTooltip
      label="Auto-enrichment"
      state={isEnabled ? "On" : "Off"}
      stateTone={isEnabled ? "accent" : undefined}
    >
      <ComposerTrigger
        iconOnly
        aria-label={label}
        aria-pressed={isEnabled}
        data-testid="auto-enrichment-toggle"
        disabled={disabled}
        icon={Layers}
        onClick={handleClick}
      />
    </KitTooltip>
  );
};

AutoEnrichmentToggleButton.displayName = "AutoEnrichmentToggleButton";
