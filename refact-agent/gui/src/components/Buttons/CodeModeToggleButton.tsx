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
  setCodeModeEnabled,
  useThreadId,
} from "../../features/Chat/Thread";
import { sendChatCommand } from "../../services/refact/chatCommands";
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
  const isUnavailable = isEnabled && status?.active === false;
  const isDisabled = disabled === true || isUnavailable || isPending;

  const handleClick = useCallback(() => {
    if (!chatId || isDisabled) return;
    const next = !isEnabled;
    setIsPending(true);
    dispatch(setCodeModeEnabled({ chatId, value: next }));
    void sendChatCommand(
      chatId,
      config,
      apiKey ?? undefined,
      { type: "set_params", patch: { code_mode_enabled: next } },
      undefined,
      uuidv4(),
    )
      .catch(() => {
        if (selectCodeModeEnabledById(store.getState(), chatId) === next) {
          dispatch(setCodeModeEnabled({ chatId, value: isEnabled }));
        }
        dispatch(setError("Couldn't update Code mode. Try again."));
      })
      .finally(() => setIsPending(false));
  }, [chatId, isEnabled, isDisabled, config, apiKey, dispatch, store]);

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
