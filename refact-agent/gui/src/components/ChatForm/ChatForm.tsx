import React, { useCallback, useEffect, useLayoutEffect, useMemo } from "react";
import { useDebounceCallback } from "usehooks-ts";

import { Button as RadixButton, Flex, Text } from "@radix-ui/themes";
import styles from "./ChatForm.module.css";
import {
  attachmentFileError,
  isSupportedImageFile,
  isSupportedTextFile,
} from "../../utils/attachmentFiles";

function isEditableElement(element: Element | null): boolean {
  if (!element) return false;
  if (element instanceof HTMLElement && element.isContentEditable) return true;
  return Boolean(
    element.closest(
      'input, textarea, select, button, a, [role="button"], [role="menuitem"], [data-radix-popper-content-wrapper]',
    ),
  );
}

const OVERLAY_SELECTOR =
  '[data-radix-popper-content-wrapper], [role="dialog"], [role="menu"], [role="listbox"]';

function isInsideOverlay(element: Element | null): boolean {
  return Boolean(element?.closest(OVERLAY_SELECTOR));
}

import {
  BackToSideBarButton,
  UnifiedSendButton,
  BrowserToggleButton,
  WandButton,
  AutoEnrichmentToggleButton,
  CodeModeToggleButton,
  AutoCompactToggleButton,
  ThreadInfoButton,
} from "../Buttons";
import {
  StreamingTokenCounter,
  UsageCounter,
  ProviderUsageIndicator,
} from "../UsageCounter";
import { TrajectoryButton } from "../Trajectory";
import { TextAreaWithChips } from "../TextAreaWithChips";
import { selectHost } from "../../features/Config/configSlice";
import { useEventsBusForIDE } from "../../hooks/useEventBusForIDE";
import { Form } from "./Form";
import { ChatPersistenceWarning } from "./ChatPersistenceWarning";
import { PendingSubmissionList } from "../../features/Chat/PendingSubmission";
import { useSendProgress } from "./useSendProgress";
import { useOnPressedEnter } from "../../hooks/useOnPressedEnter";
import { useIsOnline } from "../../hooks/useIsOnline";
import { useConfig } from "../../hooks/useConfig";
import { useCapsForToolUse } from "../../hooks/useCapsForToolUse";
import { useAutoFocusOnce } from "../../hooks/useAutoFocusOnce";
import { useChatActions } from "../../hooks/useChatActions";
import { useFirstSendAutoFlip } from "../../hooks/useFirstSendAutoFlip";
import { Callout } from "../Callout";
import { ComboBox } from "../ComboBox";
import { UnifiedAttachmentsTray } from "./UnifiedAttachmentsTray";
import { ChatSettingsDropdown } from "./ChatSettingsDropdown";
import { ModeSelect } from "./ModeSelect";
import { WorktreeControl } from "../../features/Worktrees";
import { addCheckboxValuesToInput } from "./utils";
import { stripUnfilledPlaceholders } from "../ComboBox/argumentPlaceholders";
import { useCommandCompletionAndPreviewFiles } from "./useCommandCompletionAndPreviewFiles";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import {
  canRetryDraftSend,
  draftConnectionUsable,
  requestDraftSettings,
} from "../../features/Chat/Thread/draftSettings";
import { retryDraftSend } from "../../features/Chat/Thread/actions";
import {
  clearError,
  getRouteErrorMessage,
} from "../../features/Errors/errorsSlice";
import { useAttachedFiles, useCheckboxes } from "./useCheckBoxes";
import { useInputValue } from "./useInputValue";
import {
  clearInformation,
  getInformationMessage,
} from "../../features/Errors/informationSlice";
import { ErrorCallout, InformationCallout } from "../Callout";
import { PythonApprovalBar } from "./PythonApprovalBar";
import { ToolConfirmation } from "./ToolConfirmation";
import { selectThreadConfirmationById } from "../../features/Chat/Thread";
import { AttachImagesButton } from "../Dropzone";
import { Button } from "../ui";
import { MicrophoneButton, MicrophoneButtonRef } from "./MicrophoneButton";
import { useAttachedImages } from "../../hooks/useAttachedImages";
import {
  selectChatErrorById,
  selectContextRebuildMessageById,
  selectContextRebuildRequiredById,
  selectHasMessagesById,
  selectIsStreamingById,
  selectRecoveryById,
  selectRuntimeById,
  selectIsWaitingById,
  selectThreadModeById,
  selectTurnProgressById,
  selectManualPreviewItemsById,
  removeManualPreviewItem,
  setThreadMode,
  DEFAULT_MODE,
  selectIsBuddyChat,
  selectIsCompanionChat,
  useThreadId,
  selectIsInterruptedById,
} from "../../features/Chat/Thread";
import type { TurnProgressStage } from "../../services/refact/chatSubscription";
import { useReportErrorMutation } from "../../services/refact/buddy";

import { useContextPressure } from "../UsageCounter/useUsageCounter";
import { ChatInputTopControls } from "./ChatInputTopControls";
import { InterruptionBanner } from "./InterruptionBanner";
import { ReviewReadinessBanner } from "./ReviewReadinessBanner";

import classNames from "classnames";
import { useComposerActivity } from "./useComposerActivity";
import { ComposerToolbar } from "./ComposerToolbar";
import { ComposerSkillsControl } from "./ComposerSkillsControl";
import { useSkillsStatus } from "../../hooks/useSkillsStatus";
import { AppContextTray } from "./AppContextTray";
import {
  inFlightAppContextKeys,
  planAppContexts,
  runWithArmedAppContexts,
  selectStagedAppContextsById,
} from "./appContext";
import { appContextRemoved } from "../../features/Apps/appsSlice";
type ComposerHelpProps = {
  children: React.ReactNode;
};

const ComposerHelp: React.FC<ComposerHelpProps> = ({ children }) => (
  <div className={styles.helpText}>{children}</div>
);

const useAppStore = useStore.withTypes<AppStore>();

type SendPolicy = "immediate" | "after_flow";

const busyLabels: Partial<Record<TurnProgressStage, string>> = {
  queued: "Message accepted — waiting to start…",
  preparing: "Preparing the request…",
  explicit_context: "Gathering requested context…",
  automatic_enrichment: "Looking up related context…",
  privacy: "Checking privacy settings…",
  hooks: "Running pre-request checks…",
  provider: "Waiting for the model to respond…",
};

const outcomeLabels: Partial<Record<TurnProgressStage, string>> = {
  cancelled: "The request was cancelled.",
  blocked: "The request was blocked.",
};

export type ComposerHistoryEdit = {
  key: number;
  value: string;
  onChange: (value: string) => void;
  onSubmit: () => void;
  onCancel: () => void;
  onCheckStatus?: () => void;
  pending: boolean;
  locked: boolean;
  blockReason?: string;
  error?: string;
};

export type ChatFormProps = {
  historyEdit?: ComposerHistoryEdit;
  onSubmit:
    | ((str: string, sendPolicy?: SendPolicy) => Promise<boolean | undefined>)
    | ((str: string, sendPolicy?: SendPolicy) => void);
  onClose?: () => void;
  className?: string;
  embedded?: boolean;
  onExpandedChange?: (expanded: boolean) => void;
};

export const ChatForm: React.FC<ChatFormProps> = ({
  onSubmit,
  onClose,
  className,
  embedded = false,
  onExpandedChange,
  historyEdit,
}) => {
  const editingHistory = historyEdit !== undefined;
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const chatId = useThreadId();
  const isStreaming = useAppSelector((state) =>
    selectIsStreamingById(state, chatId),
  );
  const isWaiting = useAppSelector((state) =>
    selectIsWaitingById(state, chatId),
  );
  const activity = useComposerActivity(chatId);
  const recoveryActive = useAppSelector((state) => {
    const recovery = selectRecoveryById(state, chatId);
    return recovery?.state === "waiting" || recovery?.state === "attempting";
  });
  const caps = useCapsForToolUse();
  const { isMultimodalitySupportedForCurrentModel, draft } = caps;
  const hasDraftAuthority = useAppSelector(draftConnectionUsable);
  const retryAvailable = useAppSelector((state) =>
    canRetryDraftSend(state, chatId),
  );
  const draftSendBlocked = Boolean(
    draft &&
      (Boolean(draft.sending) ||
        (!draft.admitted &&
          (!hasDraftAuthority ||
            !draft.receipt ||
            Boolean(draft.active) ||
            Boolean(draft.error) ||
            Boolean(draft.unknown) ||
            draft.needsReview))),
  );
  const config = useConfig();
  const host = useAppSelector(selectHost);
  const { queryPathThenOpenFile } = useEventsBusForIDE();
  const globalError = useAppSelector(getRouteErrorMessage);
  const chatError = useAppSelector((state) =>
    selectChatErrorById(state, chatId),
  );
  const lastAppliedSeq = useAppSelector((state) =>
    selectChatErrorById(state, chatId)
      ? selectRuntimeById(state, chatId)?.last_applied_seq
      : undefined,
  );
  const [hiddenChatError, setHiddenChatError] = React.useState<{
    chatId: string;
    error: string | null;
    seq: string | undefined;
  } | null>(null);
  const chatErrorHidden =
    hiddenChatError?.chatId === chatId &&
    hiddenChatError.error === chatError &&
    hiddenChatError.seq === lastAppliedSeq;
  const contextRebuildRequired = useAppSelector((state) =>
    selectContextRebuildRequiredById(state, chatId),
  );
  const contextRebuildMessage = useAppSelector((state) =>
    selectContextRebuildMessageById(state, chatId),
  );
  const isBuddyChat = useAppSelector((state) =>
    selectIsBuddyChat(state, chatId),
  );
  const isCompanionChat = useAppSelector((state) =>
    selectIsCompanionChat(state, chatId),
  );
  const progress = useAppSelector((state) =>
    selectTurnProgressById(state, chatId),
  );
  const stage = progress?.stage;
  const { pending, sendLabel } = useSendProgress(chatId, !isCompanionChat);
  const busyLabel = !isCompanionChat && stage ? busyLabels[stage] : undefined;
  const outcomeLabel =
    !isCompanionChat && stage ? outcomeLabels[stage] : undefined;
  const outcomeKey =
    outcomeLabel && progress
      ? `${chatId}:${progress.turn_id}:${progress.stage}`
      : undefined;
  const [supersededOutcome, setSupersededOutcome] = React.useState<string>();
  const outcome =
    outcomeKey !== supersededOutcome && !pending && activity !== "working"
      ? outcomeLabel
      : undefined;
  const information = useAppSelector(getInformationMessage);
  const pauseReasonsWithPause = useAppSelector((state) =>
    selectThreadConfirmationById(state, chatId),
  );
  const isInterrupted = useAppSelector((state) =>
    selectIsInterruptedById(state, chatId),
  );
  const [reportError] = useReportErrorMutation();
  useEffect(() => {
    if (chatError) {
      void reportError({ error: chatError, chat_id: chatId });
    }
  }, [chatError, chatId, reportError]);
  const [helpInfo, setHelpInfo] = React.useState<React.ReactNode | null>(null);
  const [isVoiceActive, setIsVoiceActive] = React.useState(false);
  const [liveTranscript, setLiveTranscript] = React.useState("");
  const [inputResetKey, setInputResetKey] = React.useState(0);
  const [focusWithin, setFocusWithin] = React.useState(false);
  const [openComposerMenus, setOpenComposerMenus] = React.useState(0);
  const openComposerMenusRef = React.useRef(0);
  const [heldExpanded, setHeldExpanded] = React.useState<boolean | null>(null);
  const heldPopoversRef = React.useRef(0);
  const expandedRef = React.useRef(false);
  const pointerTargetRef = React.useRef<Element | null>(null);
  const syncFocusRef = React.useRef<() => void>();
  const composerRef = React.useRef<HTMLDivElement | null>(null);
  const [composerRoot, setComposerRoot] = React.useState<HTMLDivElement | null>(
    null,
  );
  const setComposerNode = useCallback((node: HTMLDivElement | null) => {
    composerRef.current = node;
    setComposerRoot(node);
  }, []);
  const editorRef = React.useRef<HTMLDivElement>(null);
  const isOnline = useIsOnline();
  const { isContextFull, isWarning } = useContextPressure();
  const hasMessages = useAppSelector((state) =>
    selectHasMessagesById(state, chatId),
  );
  const threadMode = useAppSelector((state) =>
    selectThreadModeById(state, chatId),
  );
  const manualPreviewItems = useAppSelector((state) =>
    selectManualPreviewItemsById(state, chatId),
  );
  const stagedAppContexts = useAppSelector((state) =>
    selectStagedAppContextsById(state, chatId),
  );
  const stagedAppContextsRef = React.useRef(stagedAppContexts);
  stagedAppContextsRef.current = stagedAppContexts;
  const hasAppContexts = useMemo(
    () => planAppContexts(stagedAppContexts).included.length > 0,
    [stagedAppContexts],
  );
  const { activeSkill } = useSkillsStatus(chatId);
  const autoFocusOnce = useAutoFocusOnce();
  const autoFocus =
    autoFocusOnce &&
    !document.activeElement?.matches(
      '[aria-label="Workspace toolbar"] :is([role="tab"], [data-pane-tab-overflow])',
    );
  const { abort, regenerate } = useChatActions(chatId);
  useFirstSendAutoFlip();

  const onSetMode = useCallback(
    (
      modeId: string,
      threadDefaults?: Parameters<typeof setThreadMode>[0]["threadDefaults"],
    ) => {
      if (chatId) {
        dispatch(setThreadMode({ chatId, mode: modeId, threadDefaults }));
      }
    },
    [dispatch, chatId],
  );

  const isModeDisabled = useMemo(() => isStreaming, [isStreaming]);
  const attachedFiles = useAttachedFiles();
  const microphoneRef = React.useRef<MicrophoneButtonRef>(null);

  const disableSend = useMemo(() => {
    if (!hasMessages) return false;
    if (isContextFull) return true;
    return isWaiting || isStreaming || !isOnline;
  }, [hasMessages, isWaiting, isStreaming, isOnline, isContextFull]);

  const disableMicrophone = useMemo(() => {
    if (isContextFull) return true;
    if (!isOnline) return true;
    return false;
  }, [isContextFull, isOnline]);

  const {
    images: attachedImages,
    processAndInsertImages,
    processAndInsertTextFiles,
    setError,
    textFiles,
    resetAllTextFiles,
  } = useAttachedImages();
  const pastedCaret = React.useRef<number>();
  const handlePastingFile = useCallback(
    (event: React.ClipboardEvent<HTMLTextAreaElement>) => {
      if (isCompanionChat) {
        const hasFile = Array.from(event.clipboardData.items).some(
          (item) => item.kind === "file",
        );
        if (hasFile) event.preventDefault();
        return;
      }
      const imageFiles: File[] = [];
      const textFilesList: File[] = [];
      const items = event.clipboardData.items;
      let handledFile = false;

      for (const item of items) {
        if (item.kind === "file") {
          const file = item.getAsFile();
          if (file) {
            handledFile = true;
            const validationError = attachmentFileError(file);
            if (validationError) {
              setError(validationError);
            } else if (isSupportedImageFile(file)) {
              if (isMultimodalitySupportedForCurrentModel) {
                imageFiles.push(file);
              } else {
                setError("Current model does not support images");
              }
            } else if (isSupportedTextFile(file)) {
              textFilesList.push(file);
            }
          }
        }
      }

      if (handledFile) {
        event.preventDefault();
        if (historyEdit) {
          if (historyEdit.locked) return;
          const pastedText = event.clipboardData.getData("text/plain");
          if (pastedText) {
            const { value, selectionStart, selectionEnd } = event.currentTarget;
            pastedCaret.current = selectionStart + pastedText.length;
            historyEdit.onChange(
              value.slice(0, selectionStart) +
                pastedText +
                value.slice(selectionEnd),
            );
          }
        }
        if (imageFiles.length > 0) {
          processAndInsertImages(imageFiles);
        }
        if (textFilesList.length > 0) {
          processAndInsertTextFiles(textFilesList);
        }
      }
    },
    [
      isCompanionChat,
      historyEdit,
      processAndInsertImages,
      processAndInsertTextFiles,
      isMultimodalitySupportedForCurrentModel,
      setError,
    ],
  );

  const visibleError =
    (isInterrupted || chatErrorHidden ? null : chatError) ?? globalError;
  const showsChatError =
    Boolean(chatError) && !isInterrupted && !chatErrorHidden;
  const clearVisibleError = useCallback(() => {
    if (showsChatError) {
      setHiddenChatError({ chatId, error: chatError, seq: lastAppliedSeq });
    } else {
      dispatch(clearError());
    }
  }, [showsChatError, chatId, chatError, lastAppliedSeq, dispatch]);

  const {
    checkboxes,
    onToggleCheckbox,
    unCheckAll,
    setLineSelectionInteracted,
  } = useCheckboxes();

  const [value, setValue, isSendImmediately, setIsSendImmediately] =
    useInputValue(() => unCheckAll());

  const displayedInputValue =
    historyEdit?.value ??
    (isVoiceActive && liveTranscript
      ? value.trim()
        ? `${value}\n${liveTranscript}`
        : liveTranscript
      : value);
  const historyEditKey = historyEdit?.key;
  const composerPaused = pauseReasonsWithPause.pause;
  useLayoutEffect(() => {
    if (historyEditKey === undefined || composerPaused) return;
    composerRef.current?.querySelector("textarea")?.focus();
  }, [historyEditKey, composerPaused]);
  useLayoutEffect(() => {
    if (pastedCaret.current === undefined) return;
    composerRef.current
      ?.querySelector("textarea")
      ?.setSelectionRange(pastedCaret.current, pastedCaret.current);
    pastedCaret.current = undefined;
  });
  const draftImagesNotSupported =
    !editingHistory &&
    !isCompanionChat &&
    attachedImages.length > 0 &&
    !isMultimodalitySupportedForCurrentModel;

  const argumentPlaceholdersRef = React.useRef<string[]>([]);
  const latestComposer = React.useRef({
    chatId,
    value,
    textFiles,
    attachedFiles,
    checkboxes,
  });
  latestComposer.current = {
    chatId,
    value,
    textFiles,
    attachedFiles,
    checkboxes,
  };

  const onClearInformation = useCallback(
    () => dispatch(clearInformation()),
    [dispatch],
  );

  const { previewFiles, previewStatus, commands, requestCompletion } =
    useCommandCompletionAndPreviewFiles(
      displayedInputValue,
      checkboxes,
      attachedFiles.addFilesToInput,
      !isCompanionChat && !editingHistory && !composerPaused,
    );

  const ignoreCompletion = useDebounceCallback(() => undefined, 500);

  const handleSubmit = useCallback(
    (sendPolicy: SendPolicy = "after_flow", inputValue = value) => {
      if (historyEdit) {
        historyEdit.onSubmit();
        return;
      }
      if (draftImagesNotSupported) return;
      const currentState = store.getState();
      const currentDraft = selectRuntimeById(currentState, chatId)
        ?.draft_settings;
      if (
        currentDraft &&
        (Boolean(currentDraft.sending) ||
          (!currentDraft.admitted &&
            (!draftConnectionUsable(currentState) ||
              !currentDraft.receipt ||
              Boolean(currentDraft.active) ||
              Boolean(currentDraft.error) ||
              Boolean(currentDraft.unknown) ||
              currentDraft.needsReview)))
      )
        return;
      const trimmedValue = stripUnfilledPlaceholders(
        inputValue,
        argumentPlaceholdersRef.current,
      ).trim();
      const hasImages = attachedImages.length > 0;
      if (
        currentDraft &&
        !currentDraft.admitted &&
        hasImages &&
        !isMultimodalitySupportedForCurrentModel
      ) {
        setError(
          "The confirmed model cannot send images. Remove the images or choose a model that supports them.",
        );
        return;
      }
      const hasTextFiles = textFiles.length > 0;
      const appContextPlan = planAppContexts(
        stagedAppContextsRef.current,
        inFlightAppContextKeys(),
        chatId,
      );
      const hasStagedAppContexts = appContextPlan.included.length > 0;
      const canSubmit =
        (trimmedValue.length > 0 ||
          hasImages ||
          hasTextFiles ||
          hasStagedAppContexts) &&
        isOnline;

      if (canSubmit) {
        const valueWithFiles = attachedFiles.addFilesToInput(trimmedValue);
        const valueWithTextFiles = textFiles.reduce((acc, file) => {
          const ext = file.name.split(".").pop() ?? "";
          return `\`\`\`${ext} ${file.name}\n${file.content}\n\`\`\`\n\n${acc}`;
        }, valueWithFiles);
        const valueIncludingChecks = addCheckboxValuesToInput(
          valueWithTextFiles,
          checkboxes,
        );
        const clearInput = () => {
          setLineSelectionInteracted(false);
          if (outcomeKey) setSupersededOutcome(outcomeKey);
          argumentPlaceholdersRef.current = [];
          setValue("");
          setInputResetKey((k) => k + 1);
          unCheckAll();
          attachedFiles.removeAll();
          resetAllTextFiles();
        };
        const capture = latestComposer.current;
        const result = runWithArmedAppContexts(
          chatId,
          appContextPlan.included,
          () => onSubmit(valueIncludingChecks, sendPolicy),
        );
        if (currentDraft && !currentDraft.admitted) {
          void Promise.resolve(result).then(
            (accepted) => {
              const now = latestComposer.current;
              if (
                accepted === true &&
                now.chatId === capture.chatId &&
                now.value === capture.value &&
                now.textFiles === capture.textFiles &&
                now.checkboxes === capture.checkboxes &&
                now.attachedFiles.files === capture.attachedFiles.files
              )
                clearInput();
            },
            () => undefined,
          );
        } else clearInput();
      }
    },
    [
      historyEdit,
      draftImagesNotSupported,
      store,
      isMultimodalitySupportedForCurrentModel,
      setError,
      value,
      chatId,
      isOnline,
      attachedImages,
      textFiles,
      attachedFiles,
      checkboxes,
      setLineSelectionInteracted,
      resetAllTextFiles,
      outcomeKey,
      onSubmit,
      setValue,
      unCheckAll,
    ],
  );

  const handleSendImmediately = useCallback(() => {
    handleSubmit("immediate");
  }, [handleSubmit]);

  const handleEnter = useOnPressedEnter((event) => {
    if (event.nativeEvent.isComposing) return;
    if (historyEdit) event.preventDefault();
    handleSubmit("after_flow");
  });

  const handleHelpInfo = useCallback((info: React.ReactNode | null) => {
    setHelpInfo(info);
  }, []);

  const helpText = () => (
    <Flex direction="column">
      <Text size="2" weight="bold">
        Quick help for @-commands:
      </Text>
      <Text size="2">
        @definition &lt;class_or_function_name&gt; — find the definition and
        attach it.
      </Text>
      <Text size="2">
        @references &lt;class_or_function_name&gt; — find all references and
        attach them.
      </Text>
      <Text size="2">
        @file &lt;dir/filename.ext&gt; — attaches a single file to the chat.
      </Text>
      <Text size="2">@tree — workspace directory and files tree.</Text>
      <Text size="2">@web &lt;url&gt; — attach a webpage to the chat.</Text>
    </Flex>
  );

  const handleHelpCommand = useCallback(() => {
    setHelpInfo(helpText());
  }, []);

  const handleDraftChange = useCallback(
    (command: string) => {
      setValue(command);
      const trimmedCommand = command.trim();
      if (!trimmedCommand) {
        setLineSelectionInteracted(false);
      } else {
        setLineSelectionInteracted(true);
      }

      if (trimmedCommand === "@help") {
        handleHelpInfo(helpText());
      } else {
        handleHelpInfo(null);
      }
    },
    [handleHelpInfo, setValue, setLineSelectionInteracted],
  );

  useEffect(() => {
    if (editingHistory) return;
    if (isSendImmediately && draft?.unknown) {
      setIsSendImmediately(false);
      return;
    }
    if (isSendImmediately && !isWaiting && !isStreaming && !draftSendBlocked) {
      handleSubmit();
      setIsSendImmediately(false);
    }
  }, [
    editingHistory,
    isSendImmediately,
    isWaiting,
    isStreaming,
    draftSendBlocked,
    draft?.unknown,
    handleSubmit,
    setIsSendImmediately,
  ]);

  const handleLiveTranscript = useCallback((text: string) => {
    setLiveTranscript(text);
  }, []);

  const handleRecordingChange = useCallback(
    (isRecording: boolean, isFinishing: boolean) => {
      setIsVoiceActive(isRecording || isFinishing);
      if (!isRecording && !isFinishing) {
        setLiveTranscript("");
      }
    },
    [],
  );

  const focusComposerInput = useCallback(() => {
    window.requestAnimationFrame(() => {
      composerRef.current?.querySelector("textarea")?.focus();
    });
  }, []);

  const handleComposerMenuOpenChange = useCallback((open: boolean) => {
    openComposerMenusRef.current = Math.max(
      0,
      openComposerMenusRef.current + (open ? 1 : -1),
    );
    setOpenComposerMenus(openComposerMenusRef.current);
    if (!open) syncFocusRef.current?.();
  }, []);

  const handleComposerPopoverHold = useCallback((open: boolean) => {
    const previous = heldPopoversRef.current;
    heldPopoversRef.current = Math.max(0, previous + (open ? 1 : -1));
    if (previous === 0 && heldPopoversRef.current > 0) {
      setHeldExpanded(expandedRef.current);
    } else if (previous > 0 && heldPopoversRef.current === 0) {
      setHeldExpanded(null);
      syncFocusRef.current?.();
    }
  }, []);

  useEffect(() => {
    const root = composerRoot;
    if (!root) return;
    const surface =
      root.closest<HTMLElement>("[data-composer-surface]") ?? root;
    let frame: number | undefined;
    let pointerPending = false;
    const isControlledFromSurface = (node: Element) => {
      if (!isInsideOverlay(node)) return false;
      const controlled = new Set(
        Array.from(surface.querySelectorAll("[aria-controls]")).flatMap(
          (trigger) =>
            (trigger.getAttribute("aria-controls") ?? "").split(/\s+/),
        ),
      );
      for (
        let current: Element | null = node;
        current;
        current = current.parentElement
      ) {
        if (current.id && controlled.has(current.id)) return true;
      }
      return false;
    };
    const isInside = (node: Element) =>
      surface.contains(node) ||
      Boolean(node.closest("[data-composer-overlay]")) ||
      isControlledFromSurface(node) ||
      ((openComposerMenusRef.current > 0 || heldPopoversRef.current > 0) &&
        isInsideOverlay(node));
    const sync = () => {
      frame = undefined;
      if (pointerPending) return;
      if (openComposerMenusRef.current > 0 || heldPopoversRef.current > 0)
        return;
      const active = document.activeElement;
      const pointerTarget = pointerTargetRef.current;
      const inside =
        active && active !== document.body
          ? isInside(active)
          : Boolean(pointerTarget?.isConnected && isInside(pointerTarget));
      if (!inside) setFocusWithin(false);
    };
    const schedule = () => {
      if (frame !== undefined) cancelAnimationFrame(frame);
      frame = requestAnimationFrame(sync);
    };
    const settlePointer = () => {
      if (!pointerPending) return;
      pointerPending = false;
      schedule();
    };
    const handleFocusIn = (event: FocusEvent) => {
      if (frame !== undefined) cancelAnimationFrame(frame);
      frame = undefined;
      const target = event.target;
      if (target instanceof Node && editorRef.current?.contains(target)) {
        setFocusWithin(true);
      }
    };
    const handlePointerDown = (event: PointerEvent) => {
      const target = event.target;
      const element = target instanceof Element ? target : null;
      pointerTargetRef.current = element;
      pointerPending =
        event.button === 0 && !event.ctrlKey && !(element && isInside(element));
      if (target instanceof Node && editorRef.current?.contains(target)) {
        if (frame !== undefined) cancelAnimationFrame(frame);
        frame = undefined;
        setFocusWithin(true);
      }
    };
    syncFocusRef.current = schedule;
    surface.addEventListener("focusin", handleFocusIn);
    surface.addEventListener("focusout", schedule);
    document.addEventListener("pointerdown", handlePointerDown, true);
    document.addEventListener("pointerup", settlePointer, true);
    document.addEventListener("pointercancel", settlePointer, true);
    document.addEventListener("contextmenu", settlePointer, true);
    document.addEventListener("keydown", settlePointer, true);
    window.addEventListener("blur", settlePointer);
    return () => {
      syncFocusRef.current = undefined;
      surface.removeEventListener("focusin", handleFocusIn);
      surface.removeEventListener("focusout", schedule);
      document.removeEventListener("pointerdown", handlePointerDown, true);
      document.removeEventListener("pointerup", settlePointer, true);
      document.removeEventListener("pointercancel", settlePointer, true);
      document.removeEventListener("contextmenu", settlePointer, true);
      document.removeEventListener("keydown", settlePointer, true);
      window.removeEventListener("blur", settlePointer);
      if (frame !== undefined) cancelAnimationFrame(frame);
    };
  }, [composerRoot]);

  const hasComposerContent =
    value.trim().length > 0 ||
    attachedImages.length > 0 ||
    textFiles.length > 0 ||
    attachedFiles.files.length > 0 ||
    manualPreviewItems.length > 0 ||
    stagedAppContexts.length > 0;
  const isComposerExpanded =
    editingHistory ||
    (heldExpanded ??
      (focusWithin ||
        openComposerMenus > 0 ||
        hasComposerContent ||
        isVoiceActive));
  expandedRef.current = isComposerExpanded;

  useEffect(() => {
    onExpandedChange?.(isComposerExpanded);
  }, [isComposerExpanded, onExpandedChange]);

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      const active = document.activeElement;
      const root = composerRef.current;
      if (
        !root?.contains(active) &&
        active instanceof Element &&
        active.closest('[role="dialog"], form')
      )
        return;
      if (
        !editingHistory &&
        event.ctrlKey &&
        event.shiftKey &&
        event.code === "Space"
      ) {
        event.preventDefault();
        if (
          (!isCompanionChat || isVoiceActive) &&
          !disableMicrophone &&
          microphoneRef.current
        ) {
          void microphoneRef.current.toggleRecording();
        }
      }

      if (
        !isCompanionChat &&
        event.key === "Enter" &&
        !event.ctrlKey &&
        !event.metaKey &&
        !event.altKey
      ) {
        const target = event.target;
        if (target instanceof Element) {
          if (isEditableElement(target)) return;
          if (isInsideOverlay(target)) return;
        }
        event.preventDefault();
        focusComposerInput();
      }
    };

    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [
    disableMicrophone,
    editingHistory,
    focusComposerInput,
    isCompanionChat,
    isVoiceActive,
  ]);

  const notices = (
    <div className={styles.composerNotices} data-composer-no-expand="true">
      {embedded && (
        <ChatPersistenceWarning key={`persistence:${chatId}`} chatId={chatId} />
      )}
      {!isCompanionChat && (
        <PendingSubmissionList key={`delivery:${chatId}`} chatId={chatId} />
      )}
    </div>
  );
  if (composerPaused && !historyEdit) {
    return (
      <div className={styles.composerRoot}>
        {notices}
        <ToolConfirmation pauseReasons={pauseReasonsWithPause.pause_reasons} />
      </div>
    );
  }

  const canShowStatus =
    !editingHistory &&
    !isVoiceActive &&
    !isInterrupted &&
    commands.completions.length === 0;
  const showOutcomeInPlaceholder =
    !!outcome && canShowStatus && displayedInputValue.length === 0;
  const progressLabel =
    activity === "working"
      ? `${busyLabel ?? "Agent is working…"} type to queue a message`
      : sendLabel;
  const placeholder = editingHistory
    ? "Edit message"
    : isVoiceActive
      ? "Listening..."
      : isInterrupted
        ? "This chat will not resume; restart it from the owning planner"
        : !canShowStatus
          ? ""
          : outcome ?? progressLabel ?? "Type @ or / for commands";
  const placeholderOverlay =
    canShowStatus && displayedInputValue.length === 0 && !outcome
      ? progressLabel
        ? "working"
        : activity
      : null;

  return (
    <div ref={setComposerNode} className={styles.composerRoot}>
      {notices}
      <PythonApprovalBar chatId={chatId} />
      <InterruptionBanner chatId={chatId} />
      <ReviewReadinessBanner chatId={chatId} />
      {visibleError && (
        <ErrorCallout
          timeout={showsChatError ? null : 3000}
          onClick={clearVisibleError}
          preventRetry
          dismissLabel={
            showsChatError
              ? "Hide — reappears on the next runtime update"
              : undefined
          }
        >
          {visibleError}
        </ErrorCallout>
      )}
      {!globalError && !chatError && information && (
        <InformationCallout onClick={onClearInformation} timeout={2000}>
          {information}
        </InformationCallout>
      )}
      {!isOnline && (
        <Callout type="info">
          Oops, seems that connection was lost... Check your internet connection
        </Callout>
      )}
      {composerPaused && (
        <ToolConfirmation pauseReasons={pauseReasonsWithPause.pause_reasons} />
      )}
      {draftImagesNotSupported && (
        <Callout type="info">
          Remove the draft images or select a model that supports them before
          sending.
        </Callout>
      )}
      {!editingHistory &&
        draft &&
        !draft.admitted &&
        (Boolean(draft.sending) ||
          Boolean(draft.error) ||
          !draft.receipt ||
          draft.active) && (
          <Flex role="status" align="center" gap="2" wrap="wrap" px="3">
            {draft.sending ? (
              <Text size="1">Sending with confirmed settings…</Text>
            ) : draft.unknown ? (
              <>
                <Text size="1">
                  The first Send outcome is unknown. Your current draft is kept.
                  {draft.retry
                    ? " Retry the original message without your latest edits."
                    : " Check whether the original message arrived before copying your draft into a new chat."}
                </Text>
                {draft.retry && (
                  <RadixButton
                    size="1"
                    variant="soft"
                    type="button"
                    disabled={!retryAvailable}
                    onClick={() => {
                      setIsSendImmediately(false);
                      void retryDraftSend(store, chatId);
                    }}
                  >
                    Retry original Send
                  </RadixButton>
                )}
                {draft.retry && !retryAvailable && (
                  <Text size="1">
                    Waiting for the original engine connection.
                  </Text>
                )}
              </>
            ) : draft.error ? (
              <>
                <Text size="1">{draft.error.detail}</Text>
                {!draft.denied && (
                  <RadixButton
                    size="1"
                    variant="soft"
                    type="button"
                    disabled={!hasDraftAuthority}
                    onClick={() =>
                      requestDraftSettings(store, chatId, undefined, true)
                    }
                  >
                    {draft.needsReview
                      ? "Review draft settings"
                      : "Retry draft settings"}
                  </RadixButton>
                )}
              </>
            ) : !draft.receipt || draft.active ? (
              <Text size="1">
                {draft.receipt
                  ? "Confirming settings change…"
                  : "Resolving chat settings…"}
              </Text>
            ) : null}
          </Flex>
        )}
      {contextRebuildRequired && (
        <Flex
          role="status"
          align="center"
          justify="between"
          gap="2"
          wrap="wrap"
          px="3"
          py="2"
          data-composer-no-expand="true"
        >
          <Text size="2">
            {contextRebuildMessage ??
              "Rebuild the context to continue generating."}
          </Text>
          <TrajectoryButton
            label="Rebuild context"
            initialTab="llm-compress"
            chatId={chatId}
            disabled={isBuddyChat}
          />
        </Flex>
      )}

      <div className={styles.composerStack}>
        {!editingHistory && helpInfo && <ComposerHelp>{helpInfo}</ComposerHelp>}
        <Form
          disabled={disableSend}
          className={classNames(
            styles.chatForm,
            styles.chatForm__form,
            styles.chatFormMain,
            isComposerExpanded
              ? styles.chatFormExpanded
              : styles.chatFormCollapsed,
            { [styles.chatFormEmbedded]: embedded },
            className,
          )}
          onSubmit={() => handleSubmit("after_flow")}
        >
          {historyEdit && (
            <div className={styles.historyEditNotice}>
              <Text size="2" weight="medium" role="status">
                Editing a previous message
              </Text>
              <Text size="1" color="gray">
                Submitting replaces this message and the conversation after it.
              </Text>
              {historyEdit.error && (
                <Text size="1" color="red" role="alert">
                  {historyEdit.error}
                </Text>
              )}
              {!historyEdit.pending && historyEdit.blockReason && (
                <Text size="1" color="gray" role="status">
                  {historyEdit.blockReason}
                </Text>
              )}
            </div>
          )}
          <ChatInputTopControls
            checkboxes={checkboxes}
            onCheckedChange={onToggleCheckbox}
            attachedFiles={attachedFiles}
            disabled={isBuddyChat}
            onDialogOpenChange={handleComposerMenuOpenChange}
            renderControls={(permissions, dangerous) => (
              <ComposerToolbar
                expanded={isComposerExpanded}
                menuCount={openComposerMenus}
                editor={
                  <div ref={editorRef} className={styles.textareaWrapper}>
                    <div className={styles.inputHeader}>
                      <UnifiedAttachmentsTray
                        attachedFiles={
                          editingHistory ? undefined : attachedFiles
                        }
                        attachmentsLocked={historyEdit?.locked}
                        previewFiles={previewFiles}
                        manualPreviewItems={
                          editingHistory ? undefined : manualPreviewItems
                        }
                        onRemoveManualPreviewItem={
                          chatId
                            ? (index) =>
                                dispatch(
                                  removeManualPreviewItem({ chatId, index }),
                                )
                            : undefined
                        }
                        onOpenFile={queryPathThenOpenFile}
                      />
                      {previewStatus === "failed" && (
                        <Text as="span" size="1" color="gray" role="status">
                          Couldn’t load the context preview.
                        </Text>
                      )}
                      {!editingHistory && (
                        <AppContextTray
                          staged={stagedAppContexts}
                          onRemove={(id) =>
                            dispatch(appContextRemoved({ chatId, id }))
                          }
                        />
                      )}
                    </div>

                    <div
                      role="status"
                      className={classNames(styles.requestOutcome, {
                        [styles.srOnly]: !outcome || showOutcomeInPlaceholder,
                      })}
                    >
                      {outcome ??
                        (activity !== "working" ? sendLabel : undefined)}
                    </div>
                    <div
                      className={styles.inputField}
                      data-placeholder-overlay={
                        placeholderOverlay ? "true" : undefined
                      }
                    >
                      <ComboBox
                        resetVersion={inputResetKey}
                        onHelpClick={handleHelpCommand}
                        commands={commands}
                        requestCommandsCompletion={
                          isCompanionChat || editingHistory
                            ? ignoreCompletion
                            : requestCompletion
                        }
                        value={displayedInputValue}
                        onChange={historyEdit?.onChange ?? handleDraftChange}
                        onSubmit={(event) => {
                          handleEnter(event);
                        }}
                        onArgumentPlaceholdersChange={(placeholders) => {
                          argumentPlaceholdersRef.current = placeholders;
                        }}
                        placeholder={placeholder}
                        render={({
                          onKeyDown: onComboBoxKeyDown,
                          ...props
                        }) => (
                          <TextAreaWithChips
                            key={inputResetKey}
                            data-testid="chat-form-textarea"
                            required={!editingHistory}
                            {...props}
                            host={host}
                            onOpenFile={queryPathThenOpenFile}
                            autoFocus={autoFocus && !editingHistory}
                            readOnly={historyEdit?.locked ?? isVoiceActive}
                            aria-label={
                              editingHistory
                                ? "Edit previous message"
                                : undefined
                            }
                            onKeyDown={(event) => {
                              if (
                                historyEdit &&
                                event.key === "Escape" &&
                                !event.nativeEvent.isComposing &&
                                openComposerMenusRef.current === 0 &&
                                !event.defaultPrevented
                              ) {
                                if (!historyEdit.locked) {
                                  event.preventDefault();
                                  event.stopPropagation();
                                  historyEdit.onCancel();
                                }
                                return;
                              }
                              onComboBoxKeyDown?.(event);
                            }}
                            onPaste={handlePastingFile}
                          />
                        )}
                      />
                      {placeholderOverlay === "working" ? (
                        <span
                          aria-hidden="true"
                          className={classNames(
                            styles.placeholderOverlay,
                            "rf-text-shimmer",
                          )}
                        >
                          {placeholder}
                        </span>
                      ) : null}
                      {placeholderOverlay === "loading" ? (
                        <span
                          aria-hidden="true"
                          className={styles.placeholderOverlay}
                          data-testid="composer-loading"
                        >
                          <span
                            className={classNames(
                              styles.placeholderSkeleton,
                              "rf-shimmer",
                            )}
                          />
                        </span>
                      ) : null}
                    </div>
                  </div>
                }
                items={[
                  ...Object.entries(permissions).map(([id, content]) => {
                    const pinnedDanger =
                      id === "dangerousApproval" && dangerous;
                    return {
                      id,
                      content:
                        draft &&
                        (id === "editApproval" ||
                          id === "dangerousApproval") ? (
                          <span title="Approval preferences are available after the chat has started.">
                            <fieldset
                              disabled
                              style={{ border: 0, padding: 0, margin: 0 }}
                            >
                              {content}
                            </fieldset>
                          </span>
                        ) : (
                          content
                        ),
                      row: isComposerExpanded
                        ? ("top" as const)
                        : ("bottom" as const),
                      side: isComposerExpanded
                        ? ("left" as const)
                        : ("right" as const),
                      pinned: pinnedDanger,
                      hidden:
                        isBuddyChat ||
                        (editingHistory &&
                          (id === "selectedLines" || id === "activeFile")) ||
                        (!isComposerExpanded && !pinnedDanger),
                    };
                  }),
                  {
                    id: "model",
                    row: "bottom",
                    squeezable: true,
                    hidden: isBuddyChat,
                    content: (
                      <ChatSettingsDropdown
                        disabled={isBuddyChat}
                        onOpenChange={handleComposerMenuOpenChange}
                      />
                    ),
                  },
                  {
                    id: "mode",
                    row: "bottom",
                    hidden: isBuddyChat,
                    content: (
                      <ModeSelect
                        selectedMode={threadMode ?? DEFAULT_MODE}
                        onModeChange={onSetMode}
                        disabled={isBuddyChat || isModeDisabled}
                        onOpenChange={handleComposerMenuOpenChange}
                      />
                    ),
                  },
                  {
                    id: "worktree",
                    row: "bottom",
                    hidden: isBuddyChat,
                    content: (
                      <WorktreeControl
                        disabled={isBuddyChat || Boolean(draft)}
                        onOpenChange={handleComposerMenuOpenChange}
                      />
                    ),
                  },
                  {
                    id: "skills",
                    row: "bottom",
                    side: "right",
                    pinned: activeSkill !== null,
                    hidden:
                      isCompanionChat ||
                      (!isComposerExpanded && activeSkill === null),
                    content: (
                      <ComposerSkillsControl
                        chatId={chatId}
                        disabled={isBuddyChat}
                        onOpenChange={handleComposerMenuOpenChange}
                      />
                    ),
                  },
                  {
                    id: "streaming",
                    row: isComposerExpanded ? "top" : "bottom",
                    side: "right",
                    content: <StreamingTokenCounter />,
                  },
                  {
                    id: "quota",
                    row: isComposerExpanded ? "top" : "bottom",
                    side: "right",
                    content: (
                      <ProviderUsageIndicator
                        onHoldChange={handleComposerPopoverHold}
                      />
                    ),
                  },
                  {
                    id: "context",
                    row: isComposerExpanded ? "top" : "bottom",
                    side: "right",
                    pinned: isWarning,
                    content: (
                      <UsageCounter onHoldChange={handleComposerPopoverHold} />
                    ),
                  },
                  {
                    id: "trajectory",
                    row: "top",
                    side: "right",
                    hidden: !isComposerExpanded || isCompanionChat,
                    content: (
                      <TrajectoryButton
                        disabled={isBuddyChat}
                        onOpenChange={handleComposerMenuOpenChange}
                      />
                    ),
                  },
                  {
                    id: "browser",
                    row: "bottom",
                    side: "right",
                    hidden: !isComposerExpanded || isCompanionChat,
                    content: (
                      <BrowserToggleButton
                        chatId={chatId}
                        disabled={isBuddyChat}
                      />
                    ),
                  },
                  {
                    id: "enrichment",
                    row: "bottom",
                    side: "right",
                    hidden: !isComposerExpanded || isCompanionChat,
                    content: (
                      <AutoEnrichmentToggleButton
                        disabled={isStreaming || isWaiting}
                      />
                    ),
                  },
                  {
                    id: "codeMode",
                    row: "bottom",
                    side: "right",
                    hidden: !isComposerExpanded || isCompanionChat,
                    content: (
                      <CodeModeToggleButton
                        disabled={isStreaming || isWaiting}
                      />
                    ),
                  },
                  {
                    id: "autoCompact",
                    row: "bottom",
                    side: "right",
                    hidden: !isComposerExpanded || isCompanionChat,
                    content: <AutoCompactToggleButton disabled={isStreaming} />,
                  },
                  {
                    id: "wand",
                    row: "bottom",
                    side: "right",
                    hidden:
                      editingHistory || !isComposerExpanded || isCompanionChat,
                    content: (
                      <WandButton
                        currentText={value}
                        disabled={isStreaming || isWaiting}
                        onUpdateText={handleDraftChange}
                      />
                    ),
                  },
                  {
                    id: "image",
                    row: "bottom",
                    side: "right",
                    hidden:
                      !isComposerExpanded ||
                      isCompanionChat ||
                      config.features?.images === false ||
                      !isMultimodalitySupportedForCurrentModel,
                    content: <AttachImagesButton />,
                  },
                  {
                    id: "mic",
                    row: "bottom",
                    side: "right",
                    pinned: isVoiceActive,
                    hidden:
                      editingHistory ||
                      (!isVoiceActive &&
                        (!isComposerExpanded || isCompanionChat)),
                    content: (
                      <MicrophoneButton
                        ref={microphoneRef}
                        onTranscript={(text) =>
                          setValue((prev) =>
                            prev.trim() ? `${prev}\n${text}` : text,
                          )
                        }
                        onLiveTranscript={handleLiveTranscript}
                        onRecordingChange={handleRecordingChange}
                        disabled={
                          !isVoiceActive &&
                          (disableMicrophone || isCompanionChat)
                        }
                      />
                    ),
                  },
                  {
                    id: "threadInfo",
                    row: "bottom",
                    side: "right",
                    hidden: !isComposerExpanded || isCompanionChat,
                    content: (
                      <ThreadInfoButton
                        chatId={chatId}
                        onOpenChange={handleComposerMenuOpenChange}
                      />
                    ),
                  },
                  {
                    id: "sidebar",
                    row: "bottom",
                    side: "right",
                    hidden: !isComposerExpanded || !onClose,
                    content: (
                      <BackToSideBarButton
                        disabled={isStreaming}
                        onClick={onClose}
                      />
                    ),
                  },
                  {
                    id: "send",
                    row: "bottom",
                    side: "right",
                    pinned: true,
                    content: historyEdit ? (
                      <Flex gap="2" align="center">
                        <Button
                          type="button"
                          size="sm"
                          variant="ghost"
                          disabled={historyEdit.locked}
                          onClick={historyEdit.onCancel}
                        >
                          Cancel
                        </Button>
                        {historyEdit.onCheckStatus && (
                          <Button
                            type="button"
                            size="sm"
                            variant="soft"
                            disabled={!isOnline}
                            onClick={historyEdit.onCheckStatus}
                          >
                            Check status
                          </Button>
                        )}
                        <Button
                          type="submit"
                          size="sm"
                          variant="primary"
                          disabled={
                            historyEdit.locked ||
                            !!historyEdit.blockReason ||
                            (!historyEdit.value.trim() &&
                              !attachedImages.length &&
                              !textFiles.length)
                          }
                        >
                          {historyEdit.pending ? "Submitting…" : "Submit"}
                        </Button>
                      </Flex>
                    ) : (
                      <UnifiedSendButton
                        disabled={
                          isVoiceActive ||
                          !isOnline ||
                          draftImagesNotSupported ||
                          draftSendBlocked
                        }
                        isStreaming={isStreaming || isWaiting || recoveryActive}
                        hasText={
                          value.trim().length > 0 ||
                          attachedImages.length > 0 ||
                          textFiles.length > 0 ||
                          hasAppContexts
                        }
                        hasMessages={hasMessages && !isCompanionChat}
                        onSend={() => handleSubmit("after_flow")}
                        onSendImmediately={handleSendImmediately}
                        onStop={() => void abort()}
                        onResend={() => void regenerate()}
                      />
                    ),
                  },
                ]}
              />
            )}
          />
        </Form>
      </div>
    </div>
  );
};
