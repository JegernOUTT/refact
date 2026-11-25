import { useCallback, useState } from "react";
import { useStore } from "react-redux";
import { Code } from "lucide-react";
import { v4 as uuidv4 } from "uuid";
import type { AppStore } from "../../app/store";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useAppSelector } from "../../hooks/useAppSelector";
import {
  selectCodeModeEnabledById,
  selectCodeModeStatusById,
  selectRuntimeById,
  setCodeModeEnabled,
  useThreadId,
} from "../../features/Chat/Thread";
import { updateVersionedChatSettings } from "../../services/refact/chatCommands";
import { stageOrdinarySettings } from "../../features/Chat/Thread/versionedSettings";
import { selectConfig, selectApiKey } from "../../features/Config/configSlice";
import { setError } from "../../features/Errors/errorsSlice";
import { ComposerTrigger, KitTooltip } from "../ComposerKit";

const useAppStore = useStore.withTypes<AppStore>();

type CodeModeToggleButtonProps = {
  disabled?: boolean;
};

export const CodeModeToggleButton = ({
  disabled,
}: CodeModeToggleButtonProps) => {
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const [isPending, setIsPending] = useState(false);
  const chatId = useThreadId();
  const isEnabled = useAppSelector((state) =>
    selectCodeModeEnabledById(state, chatId),
  );
  const status = useAppSelector((state) =>
    selectCodeModeStatusById(state, chatId),
  );
  const config = useAppSelector(selectConfig);
  const apiKey = useAppSelector(selectApiKey);
  const runtime = useAppSelector((state) => selectRuntimeById(state, chatId));
  const isUnavailable = isEnabled && status?.active === false;
  const isDisabled =
    disabled === true ||
    isUnavailable ||
    isPending ||
    Boolean(
      runtime?.settings_intent?.active ?? runtime?.settings_intent?.failure,
    );

  const handleClick = useCallback(() => {
    if (!chatId || isDisabled) return;
    const next = !isEnabled;
    const revision = runtime?.settings_revision;
    if (!revision) {
      if (runtime?.settings_last_observed_revision) return;
      dispatch(setCodeModeEnabled({ chatId, value: next }));
      stageOrdinarySettings(store, chatId, { code_mode_enabled: next });
      return;
    }
    setIsPending(true);
    dispatch(setCodeModeEnabled({ chatId, value: next }));
    void updateVersionedChatSettings(
      chatId,
      {
        expected_revision: revision,
        mutation_id: uuidv4(),
        patch: { code_mode_enabled: next },
      },
      config,
      apiKey ?? undefined,
    )
      .catch(() => {
        if (selectCodeModeEnabledById(store.getState(), chatId) === next) {
          dispatch(setCodeModeEnabled({ chatId, value: isEnabled }));
        }
        dispatch(setError("Couldn't update Code mode. Try again."));
      })
      .finally(() => setIsPending(false));
  }, [chatId, isEnabled, isDisabled, config, apiKey, dispatch, store, runtime]);

  const unavailableLabel = status?.reason
    ? `Code mode unavailable: ${status.reason}`
    : "Code mode unavailable";
  const label = isUnavailable
    ? `Code mode ON — ${unavailableLabel}`
    : isEnabled
      ? "Code mode ON — click to disable"
      : "Code mode OFF — click to enable";
  const tooltip = isUnavailable
    ? unavailableLabel
    : isEnabled
      ? "Code mode: tools are called from Python, so far fewer tool definitions are sent to the model"
      : "Code mode off: every tool definition is sent to the model";

  const button = (
    <ComposerTrigger
      iconOnly
      aria-label={label}
      aria-pressed={isEnabled}
      data-testid="code-mode-toggle"
      disabled={isDisabled}
      icon={Code}
      onClick={handleClick}
    />
  );

  return (
    <KitTooltip label={tooltip}>
      {isUnavailable ? <span tabIndex={0}>{button}</span> : button}
    </KitTooltip>
  );
};

CodeModeToggleButton.displayName = "CodeModeToggleButton";
