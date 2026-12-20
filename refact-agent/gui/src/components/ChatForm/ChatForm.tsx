import React, { useCallback, useEffect, useLayoutEffect, useMemo } from "react";
import { useDebounceCallback, useIsMounted } from "usehooks-ts";
import { CircleStop, FilePen } from "lucide-react";
import { BlockAction } from "../Markdown/MarkdownBlock";

import { Button as RadixButton, Flex, Text } from "@radix-ui/themes";
import styles from "./ChatForm.module.css";
import {
  createComposerContext,
  messageNeedsFile,
  attachmentSupportsUpload,
  type DraftAttachment,
  type UploadChoice,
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
  AutoCompactToggleButton,
} from "../Buttons";
import {
  StreamingTokenCounter,
  UsageCounter,
  ProviderUsageIndicator,
} from "../UsageCounter";
import { TrajectoryButton } from "../Trajectory";
import { TextAreaWithChips } from "../TextAreaWithChips";
import { selectHost } from "../../features/Config/configSlice";
import { VoiceButton, VoiceDock } from "../../features/VoiceCall/VoiceDock";
import { VoiceContext } from "../../features/VoiceCall/voiceContext";
import { AutomationDock } from "../../features/Feeds/AutomationDock";
import { ComputerUseButton } from "../../features/Feeds/ComputerUseButton";
import { useComputerUse } from "../../features/Feeds/useComputerUse";
import { usePaneSurfaceFocused } from "../../features/Workspace/PaneHeaderContext";
import { useEventsBusForIDE } from "../../hooks/useEventBusForIDE";
import { Form } from "./Form";
import { ChatPersistenceWarning } from "./ChatPersistenceWarning";
import { PendingSubmissionList } from "../../features/Chat/PendingSubmission";
import { useSendProgress } from "./useSendProgress";
import { useOnPressedEnter } from "../../hooks/useOnPressedEnter";
import { selectEngineNetworkAvailable } from "../../features/Connection";
import { useCapsForToolUse } from "../../hooks/useCapsForToolUse";
import { useAutoFocusOnce } from "../../hooks/useAutoFocusOnce";
import {
  composerWaitsForReceipt,
  useChatActions,
} from "../../hooks/useChatActions";
import { useFirstSendAutoFlip } from "../../hooks/useFirstSendAutoFlip";
import { Callout } from "../Callout";
import { ComboBox } from "../ComboBox";
import { UnifiedAttachmentsTray } from "./UnifiedAttachmentsTray";
import { ChatSettingsDropdown } from "./ChatSettingsDropdown";
import {
  canSubscribe,
  getEventBusAccount,
} from "../../services/refact/eventBus/account";
import { getProjectStorageNamespace } from "../../utils/chatUiPersistence";
import {
  clearDraftMessage,
  type DraftSnapshot,
} from "../../utils/threadStorage";
import { WorktreeControl } from "../../features/Worktrees";
import { addCheckboxValuesToInput } from "./utils";
import { stripUnfilledPlaceholders } from "../ComboBox/argumentPlaceholders";
import { useCommandCompletionAndPreviewFiles } from "./useCommandCompletionAndPreviewFiles";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { retryFreshSend } from "../../features/Chat/Thread/actions";
import { draftConnectionUsable } from "../../features/Chat/Thread/draftSettings";
import {
  clearError,
  getRouteErrorMessage,
} from "../../features/Errors/errorsSlice";
import { useAttachedFiles, useCheckboxes } from "./useCheckBoxes";
import { useInputValue } from "./useInputValue";
import type { ChatQuoteTarget } from "./ChatQuoteContext";
import { appendSelectionQuote } from "../ChatContent/selectionQuote";
import {
  clearInformation,
  getInformationMessage,
} from "../../features/Errors/informationSlice";
import { ErrorCallout, InformationCallout } from "../Callout";
import { PythonApprovalBar } from "./PythonApprovalBar";
import { ToolConfirmation } from "./ToolConfirmation";
import { selectThreadConfirmationById } from "../../features/Chat/Thread";
import { AttachFilesButton } from "../Dropzone";
import { Avatar, Button, Dialog } from "../ui";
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
  selectSubmittedChatId,
  selectThreadImagesById,
  selectThreadTextFilesById,
  selectIsWaitingById,
  selectTurnProgressById,
  selectManualPreviewItemsById,
  removeManualPreviewItem,
  resetThreadImages,
  resetThreadTextFiles,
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
import { AppContextTray } from "./AppContextTray";
import {
  inFlightAppContextKeys,
  planAppContexts,
  runWithArmedAppContexts,
  selectStagedAppContextsById,
} from "./appContext";
import { appContextRemoved } from "../../features/Apps/appsSlice";
import {
  ComposerMentionNotice,
  useCollaborationContext,
} from "../../features/Collaboration/Collaboration";
import { isAnchorLockError } from "../../features/Collaboration/shared";
type ComposerHelpProps = {
  children: React.ReactNode;
};

const ComposerHelp: React.FC<ComposerHelpProps> = ({ children }) => (
  <div className={styles.helpText}>{children}</div>
);

const useAppStore = useStore.withTypes<AppStore>();
const noVoiceSubscription = () => () => undefined;

type PendingFirstSend = {
  owner: ReturnType<typeof getEventBusAccount>;
  project: string | null;
  edited: boolean;
  settle?: (draft: DraftSnapshot, senderId?: string) => void;
};

// A session check can unmount the entire workspace before the first receipt.
// Only keep a handoff for that in-flight Send, never a cache of draft contents.
const firstSends = new WeakMap<AppStore, Map<string, PendingFirstSend>>();

type SendPolicy = "immediate" | "after_flow";

const busyLabels: Partial<Record<TurnProgressStage, string>> = {
  queued: "Message accepted — waiting to start…",
  preparing: "Preparing the request…",
  waiting_for_startup_model: "Waiting for model setup to finish…",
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
  /** The historical message being edited, for lock refusals. */
  messageId?: string;
  value: string;
  onChange: (value: string) => void;
  onSubmit: (choice?: UploadChoice) => void;
  onCancel: () => void;
  onCheckStatus?: () => void;
  onLoadOriginal?: () => void;
  onCancelLoad?: () => void;
  pending: boolean;
  locked: boolean;
  blockReason?: string;
  error?: string;
};

export type ChatFormProps = {
  historyEdit?: ComposerHistoryEdit;
  quoteRef?: React.Ref<ChatQuoteTarget>;
  onSubmit:
    | ((
        str: string,
        sendPolicy?: SendPolicy,
        files?: DraftAttachment[],
        choice?: UploadChoice,
      ) => Promise<boolean | undefined>)
    | ((
        str: string,
        sendPolicy?: SendPolicy,
        files?: DraftAttachment[],
        choice?: UploadChoice,
      ) => void);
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
  quoteRef,
}) => {
  const editingHistory = historyEdit !== undefined;
  const collaboration = useCollaborationContext();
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
  const hasDraftConnection = useAppSelector(draftConnectionUsable);
  const freshSendPending = useAppSelector(
    (state) => selectRuntimeById(state, chatId)?.fresh_send_pending,
  );
  const freshSendUnknown = useAppSelector(
    (state) => selectRuntimeById(state, chatId)?.fresh_send_unknown,
  );
  const resuming = useAppSelector(
    (state) => selectRuntimeById(state, chatId)?.worker_resume_pending,
  );
  const draftSendBlocked = Boolean(
    Boolean(resuming) ||
      Boolean(freshSendUnknown) ||
      Boolean(freshSendPending) ||
      (draft &&
        (!hasDraftConnection || Boolean(draft.creating) || draft.unknown)),
  );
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
  const isOnline = useAppSelector(selectEngineNetworkAvailable);
  const { isContextFull, isWarning } = useContextPressure();
  const hasMessages = useAppSelector((state) =>
    selectHasMessagesById(state, chatId),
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
  const paneFocused = usePaneSurfaceFocused();
  const voice = React.useContext(VoiceContext);
  const callActive = React.useSyncExternalStore(
    voice?.subscribe ?? noVoiceSubscription,
    () => Boolean(voice?.owner() && voice.snapshot().phase !== "disconnected"),
  );
  const computerUse = useComputerUse(chatId);
  const autoFocusOnce = useAutoFocusOnce();
  const autoFocus =
    paneFocused &&
    autoFocusOnce &&
    !document.activeElement?.matches(
      '[aria-label="Workspace toolbar"] :is([role="tab"], [data-pane-tab-overflow])',
    );
  const { abort, regenerate, sendingAccount } = useChatActions(chatId);
  useFirstSendAutoFlip();

  const attachedFiles = useAttachedFiles();
  const microphoneRef = React.useRef<MicrophoneButtonRef>(null);

  const disableSend = useMemo(() => {
    if (!hasMessages) return false;
    if (isContextFull) return true;
    return isWaiting || isStreaming || !isOnline;
  }, [hasMessages, isWaiting, isStreaming, isOnline, isContextFull]);

  const disableMicrophone = useMemo(() => {
    if (callActive || !paneFocused || isContextFull) return true;
    if (!isOnline) return true;
    return false;
  }, [callActive, paneFocused, isContextFull, isOnline]);

  const {
    images: attachedImages,
    processFiles,
    files: localFiles,
    storedFiles,
    attachmentSession,
    setError,
    textFiles,
    resetAllTextFiles,
  } = useAttachedImages();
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

  const [
    value,
    setValue,
    isSendImmediately,
    setIsSendImmediately,
    clearDraft,
    captureDraft,
  ] = useInputValue(() => unCheckAll());

  const composerEdits = React.useRef(0);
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
      const files = Array.from(event.clipboardData.items).flatMap((item) => {
        const file = item.kind === "file" ? item.getAsFile() : null;
        return file ? [file] : [];
      });
      if (files.length) {
        event.preventDefault();
        if (historyEdit?.locked) return;
        composerEdits.current += 1;
        if (
          Array.from(event.clipboardData.items).some(
            (item) => item.type === "text/plain" && item.kind === "string",
          )
        ) {
          const text = event.clipboardData.getData("text/plain");
          if (text) {
            const { value, selectionStart, selectionEnd } = event.currentTarget;
            pastedCaret.current = selectionStart + text.length;
            const nextValue =
              value.slice(0, selectionStart) + text + value.slice(selectionEnd);
            if (historyEdit) historyEdit.onChange(nextValue);
            else setValue(nextValue);
          }
        }
        processFiles(files);
      }
    },
    [historyEdit, isCompanionChat, processFiles, setValue],
  );

  const displayedInputValue =
    historyEdit?.value ??
    (isVoiceActive && liveTranscript
      ? value.trim()
        ? `${value}\n${liveTranscript}`
        : liveTranscript
      : value);
  const historyEditKey = historyEdit?.key;
  const composerPaused = pauseReasonsWithPause.pause;
  const focusAfterQuote = React.useRef(false);
  const canQuote = !editingHistory && !composerPaused && !isVoiceActive;
  React.useImperativeHandle(
    canQuote ? quoteRef : null,
    () => ({
      chatId,
      insert(text: string) {
        const input = editorRef.current?.querySelector("textarea");
        if (!input || input.disabled || input.readOnly) return false;
        focusAfterQuote.current = true;
        setIsSendImmediately(false);
        setValue((draft) => appendSelectionQuote(draft, text));
        return true;
      },
    }),
    [chatId, setIsSendImmediately, setValue],
  );
  useLayoutEffect(() => {
    if (!focusAfterQuote.current) return;
    focusAfterQuote.current = false;
    const input = editorRef.current?.querySelector("textarea");
    if (!canQuote || !input) return;
    input.focus({ preventScroll: true });
    input.setSelectionRange(input.value.length, input.value.length);
  }, [canQuote, value]);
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
  const handleToggleCheckbox = useCallback(
    (name: string) => {
      composerEdits.current += 1;
      onToggleCheckbox(name);
    },
    [onToggleCheckbox],
  );
  const clearInput = useCallback(
    (expected?: DraftSnapshot) => {
      if (!clearDraft(expected)) return;
      setLineSelectionInteracted(false);
      if (outcomeKey) setSupersededOutcome(outcomeKey);
      argumentPlaceholdersRef.current = [];
      setInputResetKey((k) => k + 1);
      unCheckAll();
      attachedFiles.removeAll();
      resetAllTextFiles();
    },
    [
      setLineSelectionInteracted,
      outcomeKey,
      clearDraft,
      unCheckAll,
      attachedFiles,
      resetAllTextFiles,
    ],
  );
  const selectedLines = checkboxes.selected_lines;
  const composer = {
    chatId,
    editingHistory,
    senderId: sendingAccount?.id,
    value,
    textFiles,
    images: attachedImages,
    files: attachedFiles.files,
    selectedSnippet: selectedLines.hide ? undefined : selectedLines.value,
    includesSelectedSnippet: selectedLines.checked && !selectedLines.hide,
    clearInput,
  };
  const latestComposer = React.useRef(composer);
  latestComposer.current = composer;

  const onClearInformation = useCallback(
    () => dispatch(clearInformation()),
    [dispatch],
  );

  const { previewFiles, previewStatus, commands, requestCompletion } =
    useCommandCompletionAndPreviewFiles(
      displayedInputValue,
      checkboxes,
      attachedFiles.addFilesToInput,
      !isCompanionChat &&
        !editingHistory &&
        !composerPaused &&
        !messageNeedsFile(displayedInputValue),
    );

  const ignoreCompletion = useDebounceCallback(() => undefined, 500);

  const [uploadPrompt, setUploadPrompt] = React.useState<{
    model: string;
    session: object;
    filesKey: string;
    policy: SendPolicy;
  }>();
  const imageNames = [...localFiles, ...(storedFiles ?? [])]
    .filter(attachmentSupportsUpload)
    .map((file) =>
      file.edited
        ? `${file.edited.name} (edited from ${file.name})`
        : file.name,
    );
  const filesKey = JSON.stringify([
    localFiles.map((file) => file.id),
    storedFiles,
  ]);
  const uploadModel =
    imageNames.length &&
    !isCompanionChat &&
    isMultimodalitySupportedForCurrentModel &&
    /^[^/]+\/.+/.test(caps.currentModel) &&
    caps.data?.chat_models[caps.currentModel]?.supports_file_upload === true
      ? caps.currentModel
      : undefined;
  const promptCurrent =
    uploadPrompt &&
    uploadPrompt.session === attachmentSession &&
    uploadPrompt.model === uploadModel &&
    uploadPrompt.filesKey === filesKey;
  useEffect(() => {
    if (uploadPrompt && !promptCurrent) setUploadPrompt(undefined);
  }, [uploadPrompt, promptCurrent]);
  const isMounted = useIsMounted();
  const submitInFlight = React.useRef(false);
  const clientDraftId = useAppSelector(
    (state) => selectRuntimeById(state, chatId)?.client_draft_id,
  );
  useLayoutEffect(() => {
    if (!clientDraftId || submitInFlight.current) return;
    const pending = firstSends.get(store)?.get(clientDraftId);
    if (
      !pending ||
      pending.owner !== getEventBusAccount() ||
      pending.project !== getProjectStorageNamespace()
    )
      return;
    const settle = (draft: DraftSnapshot, senderId?: string) => {
      const now = latestComposer.current;
      if (
        !now.editingHistory &&
        now.senderId === senderId &&
        now.chatId === chatId &&
        now.value === draft.content &&
        !now.files.length &&
        !now.includesSelectedSnippet &&
        composerEdits.current === 0
      )
        now.clearInput(draft);
    };
    pending.settle = settle;
    return () => {
      if (composerEdits.current !== 0) pending.edited = true;
      if (pending.settle === settle) pending.settle = undefined;
    };
  }, [clientDraftId, chatId, store]);
  const handleSubmit = useCallback(
    (sendPolicy: SendPolicy = "after_flow", choice?: UploadChoice) => {
      if (
        submitInFlight.current ||
        historyEdit?.locked === true ||
        historyEdit?.blockReason !== undefined
      )
        return;
      if (uploadModel && !choice) {
        setUploadPrompt({
          model: uploadModel,
          session: attachmentSession,
          filesKey,
          policy: sendPolicy,
        });
        return;
      }
      if (historyEdit) {
        historyEdit.onSubmit(choice);
        return;
      }
      if (draftImagesNotSupported) return;
      const currentState = store.getState();
      const runtime = selectRuntimeById(currentState, chatId);
      const currentDraft = runtime?.draft_settings;
      if (
        Boolean(runtime?.worker_resume_pending) ||
        Boolean(runtime?.fresh_send_pending) ||
        Boolean(runtime?.fresh_send_unknown) ||
        (currentDraft &&
          (!draftConnectionUsable(currentState) ||
            Boolean(currentDraft.creating) ||
            currentDraft.unknown))
      )
        return;
      const largeMessage = messageNeedsFile(value);
      const preserveOriginal = value.length >= 1024 || localFiles.length > 0;
      const trimmedValue =
        preserveOriginal && !argumentPlaceholdersRef.current.length
          ? value
          : stripUnfilledPlaceholders(
              value,
              argumentPlaceholdersRef.current,
            ).trim();
      const hasImages = attachedImages.length > 0;
      if (
        currentDraft &&
        hasImages &&
        !isMultimodalitySupportedForCurrentModel
      ) {
        setError(
          "The selected model cannot send images. Remove the images or choose a model that supports them.",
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
          localFiles.length > 0 ||
          hasStagedAppContexts) &&
        isOnline;

      if (canSubmit) {
        const separateContext =
          !isCompanionChat &&
          largeMessage &&
          ((checkboxes.selected_lines.checked &&
            !checkboxes.selected_lines.hide) ||
            attachedFiles.files.length > 0 ||
            textFiles.length > 0);
        const valueWithFiles = attachedFiles.addFilesToInput(
          separateContext ? "" : trimmedValue,
        );
        const valueWithTextFiles = textFiles.reduce((acc, file) => {
          const ext = file.name.split(".").pop() ?? "";
          return `\`\`\`${ext} ${file.name}\n${file.content}\n\`\`\`\n\n${acc}`;
        }, valueWithFiles);
        const valueIncludingChecks = addCheckboxValuesToInput(
          valueWithTextFiles,
          checkboxes,
        );
        const files = separateContext
          ? [...localFiles, createComposerContext(valueIncludingChecks)]
          : localFiles;
        const content =
          separateContext ||
          (preserveOriginal &&
            (!checkboxes.selected_lines.checked ||
              checkboxes.selected_lines.hide) &&
            !attachedFiles.files.length &&
            !textFiles.length)
            ? trimmedValue
            : valueIncludingChecks;
        const capture = latestComposer.current;
        const capturedEdits = composerEdits.current;
        const owner = getEventBusAccount();
        const project = currentDraft ? getProjectStorageNamespace() : null;
        const sentDraft = currentDraft ? captureDraft() : undefined;
        const result = runWithArmedAppContexts(
          chatId,
          appContextPlan.included,
          () =>
            files.length
              ? onSubmit(content, sendPolicy, files, choice)
              : onSubmit(content, sendPolicy),
        );
        if (composerWaitsForReceipt(Boolean(currentDraft), content, files)) {
          submitInFlight.current = true;
          const handoff: PendingFirstSend = { owner, project, edited: false };
          if (currentDraft) {
            const sends =
              firstSends.get(store) ?? new Map<string, PendingFirstSend>();
            sends.set(chatId, handoff);
            firstSends.set(store, sends);
          }
          void Promise.resolve(result)
            .then(
              (accepted) => {
                if (
                  accepted !== true ||
                  owner !== getEventBusAccount() ||
                  (sentDraft && project !== getProjectStorageNamespace())
                )
                  return;
                const state = store.getState();
                const id = selectSubmittedChatId(state, capture.chatId);
                if (!id || selectThreadImagesById(state, id) !== capture.images)
                  return;
                const now = latestComposer.current;
                if (capture.images.length) dispatch(resetThreadImages({ id }));
                if (
                  !isMounted() &&
                  sentDraft &&
                  selectRuntimeById(state, id)?.client_draft_id === chatId &&
                  firstSends.get(store)?.get(chatId) === handoff &&
                  !handoff.edited &&
                  composerEdits.current === capturedEdits &&
                  !now.editingHistory &&
                  now.value === capture.value &&
                  now.files === capture.files &&
                  !capture.includesSelectedSnippet &&
                  selectThreadTextFilesById(state, id) === capture.textFiles &&
                  sentDraft.content === capture.value
                ) {
                  if (handoff.settle) {
                    handoff.settle(sentDraft, capture.senderId);
                  } else if (
                    clearDraftMessage(chatId, sentDraft) &&
                    capture.textFiles.length
                  ) {
                    dispatch(resetThreadTextFiles({ id }));
                  }
                } else if (
                  isMounted() &&
                  !now.editingHistory &&
                  now.senderId === capture.senderId &&
                  now.chatId === id &&
                  now.value === capture.value &&
                  selectThreadTextFilesById(state, id) === capture.textFiles &&
                  now.textFiles === capture.textFiles &&
                  now.images === capture.images &&
                  composerEdits.current === capturedEdits &&
                  ((!capture.includesSelectedSnippet &&
                    !now.includesSelectedSnippet) ||
                    now.selectedSnippet === capture.selectedSnippet) &&
                  now.files === capture.files
                )
                  now.clearInput(sentDraft);
              },
              () => undefined,
            )
            .finally(() => {
              submitInFlight.current = false;
              handoff.settle = undefined;
              const sends = firstSends.get(store);
              if (sends?.get(chatId) === handoff) sends.delete(chatId);
            });
        } else clearInput();
      }
    },
    [
      historyEdit,
      dispatch,
      isMounted,
      draftImagesNotSupported,
      isCompanionChat,
      uploadModel,
      attachmentSession,
      filesKey,
      localFiles,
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
      onSubmit,
      captureDraft,
      clearInput,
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
      composerEdits.current += 1;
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
    localFiles.length > 0 ||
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
        <VoiceDock chatId={chatId} editing={false} />
        <AutomationDock chatId={chatId} />
        <ToolConfirmation pauseReasons={pauseReasonsWithPause.pause_reasons} />
      </div>
    );
  }

  const canShowStatus =
    !editingHistory &&
    !isVoiceActive &&
    !isInterrupted &&
    commands.completions.length === 0;
  const statusLabel =
    outcome ?? (activity !== "working" ? sendLabel : undefined);
  const showStatusInPlaceholder =
    canShowStatus && displayedInputValue.length === 0;
  const progressLabel =
    stage === "waiting_for_startup_model" && busyLabel
      ? busyLabel
      : activity === "working"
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
    showStatusInPlaceholder && !outcome
      ? progressLabel
        ? "working"
        : activity
      : null;

  return (
    <div ref={setComposerNode} className={styles.composerRoot}>
      {notices}
      {promptCurrent && (
        <Dialog
          open
          onOpenChange={(open) => {
            if (!open) setUploadPrompt(undefined);
          }}
        >
          <Dialog.Content maxWidth="480px">
            <Dialog.Title>Upload images to the model provider?</Dialog.Title>
            <Dialog.Description>
              Allow a separate upload to {uploadPrompt.model}? The provider may
              retain a copy. Choose links only to keep these images in this chat
              without sending their bytes to the provider.
            </Dialog.Description>
            <ul>
              {imageNames.map((name, i) => (
                <li key={i}>{name}</li>
              ))}
            </ul>
            <Dialog.Footer>
              <Button type="button" onClick={() => setUploadPrompt(undefined)}>
                Cancel
              </Button>
              <Button
                type="button"
                onClick={() => {
                  setUploadPrompt(undefined);
                  handleSubmit(uploadPrompt.policy, { link_only: true });
                }}
              >
                Send links only
              </Button>
              <Button
                type="button"
                onClick={() => {
                  setUploadPrompt(undefined);
                  handleSubmit(uploadPrompt.policy, {
                    upload_model: uploadPrompt.model,
                  });
                }}
              >
                Upload images and send
              </Button>
            </Dialog.Footer>
          </Dialog.Content>
        </Dialog>
      )}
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
          Connection lost. Check your connection to the Refact engine.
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
      {!editingHistory && freshSendUnknown && (
        <Flex role="status" align="center" gap="2" wrap="wrap" px="3">
          <Text size="1">
            The first Send outcome is unknown. Retry the original message
            without your latest edits.
          </Text>
          <RadixButton
            type="button"
            size="1"
            variant="soft"
            disabled={!hasDraftConnection}
            onClick={() => void retryFreshSend(store, chatId)}
          >
            Retry original Send
          </RadixButton>
        </Flex>
      )}
      {!editingHistory &&
        (Boolean(draft?.creating) ||
          Boolean(draft?.error) ||
          freshSendPending) && (
          <Flex role="status" align="center" gap="2" wrap="wrap" px="3">
            <Text size="1">
              {draft?.error?.detail ??
                (draft?.creating ? "Creating chat…" : "Sending first message…")}
            </Text>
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

      <VoiceDock chatId={chatId} editing={editingHistory} />
      <AutomationDock chatId={chatId} />
      <div className={styles.composerStack}>
        {!editingHistory && helpInfo && <ComposerHelp>{helpInfo}</ComposerHelp>}
        {!editingHistory && !isCompanionChat && (
          <ComposerMentionNotice text={value} onMoved={clearInput} />
        )}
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
              <Flex align="center" gap="1">
                <Text size="2" weight="medium" role="status">
                  Editing a previous message
                </Text>
                {historyEdit.onCancelLoad ? (
                  <BlockAction
                    aria-label="Cancel loading"
                    icon={CircleStop}
                    onClick={historyEdit.onCancelLoad}
                  />
                ) : (
                  historyEdit.onLoadOriginal && (
                    <BlockAction
                      aria-label="Load original text for editing"
                      icon={FilePen}
                      disabled={historyEdit.locked}
                      onClick={historyEdit.onLoadOriginal}
                    />
                  )
                )}
              </Flex>
              <Text size="1" color="gray">
                Submitting replaces this message and the conversation after it.
              </Text>
              {historyEdit.error && (
                <Text size="1" color="red" role="alert">
                  {historyEdit.error}
                  {collaboration &&
                    historyEdit.messageId &&
                    isAnchorLockError(historyEdit.error) && (
                      <RadixButton
                        type="button"
                        size="1"
                        variant="soft"
                        ml="2"
                        onClick={() => {
                          if (historyEdit.messageId)
                            collaboration.branch(historyEdit.messageId);
                          historyEdit.onCancel();
                        }}
                      >
                        Branch from here
                      </RadixButton>
                    )}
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
            onCheckedChange={handleToggleCheckbox}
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
                        [styles.srOnly]:
                          !statusLabel || showStatusInPlaceholder,
                      })}
                    >
                      {statusLabel}
                    </div>
                    <div
                      className={styles.inputField}
                      data-placeholder-overlay={
                        placeholderOverlay ? "true" : undefined
                      }
                    >
                      {!editingHistory && sendingAccount && (
                        <span
                          role="img"
                          className={styles.sendingAs}
                          aria-label={`Sending as ${sendingAccount.username}`}
                          title={`Sending as ${sendingAccount.username}`}
                        >
                          <Avatar
                            decorative
                            kind="person"
                            name={sendingAccount.username}
                            size="xs"
                          />
                        </span>
                      )}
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
                            required={
                              !editingHistory &&
                              !localFiles.length &&
                              !attachedImages.length &&
                              !textFiles.length &&
                              !hasAppContexts
                            }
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
                    id: "worktree",
                    row: "bottom",
                    hidden: isBuddyChat || !canSubscribe("workspace.worktrees"),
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
                    hidden:
                      isCompanionChat || editingHistory || !isComposerExpanded,
                    content: !editingHistory && (
                      <ComposerSkillsControl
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
                    hidden: !canSubscribe("provider.quota"),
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
                    hidden:
                      !isComposerExpanded ||
                      isCompanionChat ||
                      !canSubscribe("browser.status"),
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
                    hidden: isCompanionChat,
                    content: <AttachFilesButton />,
                  },
                  {
                    id: "computerUse",
                    row: "bottom",
                    side: "right",
                    pinned: computerUse.enabled,
                    hidden:
                      !computerUse.visible ||
                      editingHistory ||
                      isCompanionChat ||
                      isBuddyChat,
                    content: <ComputerUseButton computer={computerUse} />,
                  },
                  {
                    id: "voice",
                    row: "bottom",
                    side: "right",
                    hidden:
                      !voice ||
                      callActive ||
                      editingHistory ||
                      isCompanionChat ||
                      isBuddyChat,
                    content: (
                      <VoiceButton
                        chatId={chatId}
                        onOpenChange={handleComposerMenuOpenChange}
                      />
                    ),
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
                              !textFiles.length &&
                              !localFiles.length &&
                              !storedFiles?.length)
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
                          localFiles.length > 0 ||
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
