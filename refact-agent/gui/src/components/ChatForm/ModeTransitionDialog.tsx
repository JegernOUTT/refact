import React, { useCallback, useState } from "react";
import { LoaderCircle } from "lucide-react";
import {
  KitButton,
  KitDialog,
  KitDialogCancel,
  KitKeyValue,
  KitStaticRow,
} from "../ComposerKit";
import { useApplyModeTransitionMutation } from "../../services/refact/trajectory";
import { useChatHandoff, TRANSITION_PHASES } from "../../hooks/useChatHandoff";
import { dialogNonInteractiveCloseHandlers } from "../../utils/dialogPointerClose";
import { humanizeIdentifier } from "../../utils/displayNames";
import styles from "./ModeTransitionDialog.module.css";

type ModeTransitionDialogProps = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  chatId: string;
  currentMode: string;
  currentModeTitle?: string;
  targetMode: string;
  targetModeTitle: string;
  targetModeDescription: string;
};

function isSelfSwitch(currentMode: string, targetMode: string): boolean {
  return currentMode === targetMode;
}

export const ModeTransitionDialog: React.FC<ModeTransitionDialogProps> = ({
  open,
  onOpenChange,
  chatId,
  currentMode,
  currentModeTitle,
  targetMode,
  targetModeTitle,
  targetModeDescription,
}) => {
  const { run, phase, isStreaming, error, setError } = useChatHandoff(
    chatId,
    "Failed to start assistant after mode switch",
  );
  const [activeTransition, setActiveTransition] = useState<{
    currentMode: string;
    currentModeTitle?: string;
    targetMode: string;
    targetModeTitle: string;
    isSelf: boolean;
  } | null>(null);

  const [applyMutation, { isLoading: isApplying }] =
    useApplyModeTransitionMutation();
  const isBusy = isApplying || phase !== null;

  const handleApply = useCallback(async () => {
    if (isBusy || isStreaming) return;
    const transition = {
      currentMode,
      currentModeTitle,
      targetMode,
      targetModeTitle,
      isSelf: isSelfSwitch(currentMode, targetMode),
    };
    setActiveTransition(transition);
    await run(
      async () => ({
        ...(await applyMutation({
          chatId,
          targetMode,
          targetModeDescription,
        }).unwrap()),
        mode: targetMode,
      }),
      () => onOpenChange(false),
    );
    setActiveTransition(null);
  }, [
    isBusy,
    isStreaming,
    currentMode,
    currentModeTitle,
    chatId,
    targetMode,
    targetModeTitle,
    targetModeDescription,
    applyMutation,
    onOpenChange,
    run,
  ]);

  const handleOpenChange = useCallback(
    (newOpen: boolean) => {
      if (!newOpen && isBusy) {
        return;
      }
      if (!newOpen) {
        setError(null);
        setActiveTransition(null);
      }
      onOpenChange(newOpen);
    },
    [onOpenChange, isBusy, setError],
  );

  const isSelf =
    activeTransition?.isSelf ?? isSelfSwitch(currentMode, targetMode);
  const displayCurrentMode = activeTransition?.currentMode ?? currentMode;
  const displayCurrentModeTitle =
    (activeTransition ? activeTransition.currentModeTitle : currentModeTitle) ??
    humanizeIdentifier(displayCurrentMode);
  const displayTargetMode = activeTransition?.targetMode ?? targetMode;
  const displayTargetModeTitle =
    activeTransition?.targetModeTitle ?? targetModeTitle;
  const phaseInfo = phase ? TRANSITION_PHASES[phase] : null;

  const actionLabel = isSelf ? "Restart Mode" : "Switch Mode";
  const targetLabel = displayTargetModeTitle || displayTargetMode;

  return (
    <KitDialog
      open={open}
      onOpenChange={handleOpenChange}
      title={actionLabel}
      description={
        isSelf
          ? "The assistant will analyze your conversation and create a fresh start with preserved context."
          : "The assistant will analyze your conversation and preserve relevant context for the new mode."
      }
      width="480px"
      bodyProps={dialogNonInteractiveCloseHandlers(() =>
        handleOpenChange(false),
      )}
      footer={
        <>
          <KitDialogCancel disabled={isBusy} />
          <KitButton
            variant="primary"
            onClick={() => void handleApply()}
            disabled={isBusy || isStreaming}
          >
            {isBusy ? (isSelf ? "Restarting..." : "Switching...") : actionLabel}
          </KitButton>
        </>
      }
    >
      {isSelf ? (
        <KitKeyValue label="Mode" value={targetLabel} />
      ) : (
        <>
          <KitKeyValue label="From" value={displayCurrentModeTitle} />
          <KitKeyValue label="To" value={targetLabel} />
        </>
      )}
      {error ? (
        <p className={styles.error} role="alert">
          {error}
        </p>
      ) : null}
      {phaseInfo ? (
        <KitStaticRow
          tone="muted"
          icon={<LoaderCircle aria-hidden="true" className={styles.spinner} />}
          label={
            <span role="status" aria-live="polite">
              {phaseInfo.label}
            </span>
          }
        />
      ) : null}
    </KitDialog>
  );
};

ModeTransitionDialog.displayName = "ModeTransitionDialog";
