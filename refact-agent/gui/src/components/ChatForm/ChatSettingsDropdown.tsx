import React, { useCallback, useMemo, useState, useEffect } from "react";
import { Flex, Text, Skeleton } from "@radix-ui/themes";
import {
  Brain,
  Gauge,
  Images,
  LifeBuoy,
  MousePointer2,
  Rocket,
  Wrench,
  X,
} from "lucide-react";
import classNames from "classnames";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useCapsForToolUse } from "../../hooks/useCapsForToolUse";
import { useGetCapsQuery } from "../../hooks/useGetCapsQuery";
import type { CapCost } from "../../services/refact/caps";
import {
  selectModelById,
  selectHasMessagesById,
  selectIsStreamingById,
  selectIsWaitingById,
  selectThreadBoostReasoningById,
  selectIsOrdinaryRootById,
  selectReasoningEffortById,
  isChatOnlyEffort,
  selectThinkingBudgetById,
  selectMaxTokensById,
  selectGenerationBaselineById,
  selectAutoCompressionCapById,
  selectContextTokensCapById,
  setReasoningEffort,
  setThinkingBudget,
  setTemperature,
  setMaxTokens,
  setAutoCompressionCap,
  setContextTokensCap,
  useThreadId,
} from "../../features/Chat/Thread";
import type { ReasoningEffort } from "../../features/Chat/Thread/types";
import { enrichAndGroupModels } from "../../utils/enrichModels";
import { useThinking } from "../../hooks/useThinking";
import { formatContextWindow } from "../../features/Providers/ProviderForm/ProviderModelsList/utils/groupModelsWithPricing";
import { ReasoningIcon } from "../../features/Providers/ProviderForm/ProviderModelsList/components/CapabilityIcons";
import type { ModelCapabilities } from "../../features/Providers/ProviderForm/ProviderModelsList/utils/groupModelsWithPricing";
import {
  Icon,
  ModelSelector as KitModelSelector,
  Popover as KitPopover,
  Slider,
} from "../ui";
import type { ModelOption, ModelSelectorBadge } from "../ui";
import {
  ComposerTrigger,
  KitChevron,
  KitDivider,
  KitHeader,
  KitKeyValue,
  KitNote,
  KitRow,
  KitToggleRow,
  kit,
} from "../ComposerKit";
import styles from "./ChatSettingsDropdown.module.css";
import { RecoveryPolicySettings } from "./RecoveryPolicySettings";
import {
  DEFAULT_AUTO_COMPRESSION_CAP_PERCENT,
  UNKNOWN_MODEL_MAX_OUTPUT_TOKENS,
  defaultAutoCompressionCap,
  defaultOutputTokens,
} from "../../utils/tokenDefaults";

const MIN_OUTPUT_TOKENS = 1024;
const MIN_COMPRESSION_TOKENS = 1024;
const MIN_REQUEST_CONTEXT_TOKENS = 1024;

const modeDescriptions = {
  persistent:
    "Persistent can work for hours and use more tokens. Its 24h window can refresh after 12h of active work.",
  ultra:
    "Ultra can automatically delegate independent work to subagents when allowed, which may use more tokens.",
};

function formatTokens(tokens: number): string {
  if (tokens >= 1000000) {
    return `${(tokens / 1000000).toFixed(tokens % 1000000 === 0 ? 0 : 1)}M`;
  }
  return `${Math.round(tokens / 1000)}K`;
}

function formatUsdPrice(price: number | undefined): string {
  if (typeof price !== "number" || !Number.isFinite(price)) return "–";
  if (price >= 100) {
    return `$${price.toFixed(0)}`;
  }
  if (price >= 10) {
    return `$${price.toFixed(1)}`;
  }
  return `$${price.toFixed(2)}`;
}

function formatPricingDetailed(cost: CapCost): {
  prompt: string;
  output: string;
} {
  return {
    prompt: formatUsdPrice(cost.prompt),
    output: formatUsdPrice(cost.generated),
  };
}

function modelBadges(model: {
  isDefault?: boolean;
  isThinking?: boolean;
  isLight?: boolean;
  isBuddy?: boolean;
  isTaskPlannerAgent?: boolean;
  isChat2?: boolean;
}): ModelSelectorBadge[] {
  return [
    model.isDefault ? "default" : null,
    model.isThinking ? "reasoning" : null,
    model.isLight ? "light" : null,
    model.isBuddy ? "buddy" : null,
    model.isTaskPlannerAgent ? "task-agent" : null,
    model.isChat2 ? "chat2" : null,
  ].filter((badge): badge is ModelSelectorBadge => badge !== null);
}

function CapabilityIcons({
  capabilities,
}: {
  capabilities?: ModelCapabilities;
}) {
  if (!capabilities) return null;

  return (
    <span className={styles.capabilityIcons}>
      {capabilities.supportsTools && (
        <Icon
          icon={Wrench}
          size="sm"
          tone="muted"
          aria-label="Supports tools"
        />
      )}
      {capabilities.supportsMultimodality && (
        <Icon
          icon={Images}
          size="sm"
          tone="muted"
          aria-label="Supports images"
        />
      )}
      {capabilities.supportsClicks && (
        <Icon
          icon={MousePointer2}
          size="sm"
          tone="muted"
          aria-label="Computer use"
        />
      )}
      {capabilities.supportsAgent && (
        <Icon
          icon={Rocket}
          size="sm"
          tone="muted"
          aria-label="Agent-capable model"
        />
      )}
      {(!!capabilities.reasoningEffortOptions?.length ||
        !!capabilities.supportsThinkingBudget ||
        !!capabilities.supportsAdaptiveThinkingBudget) && (
        <Icon icon={Brain} size="sm" tone="accent" aria-label="Reasoning" />
      )}
    </span>
  );
}

type ChatSettingsDropdownProps = {
  disabled?: boolean;
  compact?: boolean;
  onOpenChange?: (open: boolean) => void;
};

export const ChatSettingsDropdown: React.FC<ChatSettingsDropdownProps> = ({
  disabled,
  compact = false,
  onOpenChange,
}) => {
  const dispatch = useAppDispatch();
  const chatId = useThreadId();
  const isStreaming = useAppSelector((state) =>
    selectIsStreamingById(state, chatId),
  );
  const isWaiting = useAppSelector((state) =>
    selectIsWaitingById(state, chatId),
  );
  const threadModel = useAppSelector((state) => selectModelById(state, chatId));
  const isStartedChat = useAppSelector((state) =>
    selectHasMessagesById(state, chatId),
  );
  const boostReasoning = useAppSelector((state) =>
    selectThreadBoostReasoningById(state, chatId),
  );
  const isOrdinaryRoot = useAppSelector((state) =>
    selectIsOrdinaryRootById(state, chatId),
  );
  const threadMaxTokens = useAppSelector((state) =>
    selectMaxTokensById(state, chatId),
  );
  const generationBaseline = useAppSelector((state) =>
    selectGenerationBaselineById(state, chatId),
  );
  const threadAutoCompressionCap = useAppSelector((state) =>
    selectAutoCompressionCapById(state, chatId),
  );
  const contextTokensCap = useAppSelector((state) =>
    selectContextTokensCapById(state, chatId),
  );
  const threadReasoningEffort = useAppSelector((state) =>
    selectReasoningEffortById(state, chatId),
  );
  const threadThinkingBudget = useAppSelector((state) =>
    selectThinkingBudgetById(state, chatId),
  );

  const caps = useCapsForToolUse();
  const capsQuery = useGetCapsQuery(undefined);

  const {
    handleReasoningChange,
    shouldBeDisabled: thinkingDisabled,
    supportsBoostReasoning,
    areCapsInitialized,
  } = useThinking();

  const freshSendPending = useAppSelector(
    (state) => state.chat.threads[chatId]?.fresh_send_pending,
  );
  const isDraftSettingsPending = Boolean(
    Boolean(caps.draft?.creating) || freshSendPending,
  );
  const isInteractionDisabled =
    (disabled ?? false) ||
    isStreaming ||
    isWaiting ||
    isDraftSettingsPending ||
    Boolean(caps.draft?.unknown);
  const isStreamingDisabled = (disabled ?? false) || isStreaming;

  // Model data
  const currentModelName = caps.currentModel || "Select model";
  const providerSeparator = currentModelName.lastIndexOf("/");
  const modelProvider =
    providerSeparator > 0
      ? currentModelName.slice(0, providerSeparator + 1)
      : "";
  const modelShortName = currentModelName.slice(modelProvider.length);
  const [isOpen, setIsOpen] = useState(false);
  const [page, setPage] = useState<"main" | "limits" | "recovery">("main");
  const handleOpenChange = useCallback(
    (open: boolean) => {
      setIsOpen(open);
      if (!open) setPage("main");
      onOpenChange?.(open);
    },
    [onOpenChange],
  );
  const groupedModels = useMemo(() => {
    return enrichAndGroupModels(caps.usableModelsForPlan, caps.data);
  }, [caps.usableModelsForPlan, caps.data]);

  const modelSelectorGroups = useMemo(
    () =>
      groupedModels.map((group) => ({
        id: group.provider,
        label: group.displayName,
      })),
    [groupedModels],
  );

  const modelSelectorOptions = useMemo<ModelOption[]>(() => {
    return groupedModels.flatMap((group) =>
      group.models.map((model) => ({
        value: model.value,
        displayName: model.value,
        group: group.provider,
        disabled: model.disabled || isInteractionDisabled,
        badges: modelBadges(model),
        pricing: model.pricing
          ? formatPricingDetailed(model.pricing)
          : undefined,
        contextWindow: model.nCtx ? formatContextWindow(model.nCtx) : undefined,
        capabilities: <CapabilityIcons capabilities={model.capabilities} />,
      })),
    );
  }, [groupedModels, isInteractionDisabled]);

  const selectedModelDetail = useMemo(() => {
    if (!caps.currentModel) return null;
    const data = capsQuery.data;
    if (!data?.chat_models) return null;
    const modelData = data.chat_models[caps.currentModel] as
      | {
          n_ctx: number;
          default_max_tokens?: number;
          max_output_tokens?: number;
          reasoning_effort_options?: string[] | null;
          supports_thinking_budget?: boolean;
          supports_adaptive_thinking_budget?: boolean;
          pricing?: CapCost;
        }
      | undefined;
    if (!modelData) return null;
    return {
      nCtx: modelData.n_ctx,
      defaultMaxTokens: modelData.default_max_tokens,
      maxOutputTokens: modelData.max_output_tokens,
      reasoningEffortOptions: modelData.reasoning_effort_options?.filter(
        (level) => isOrdinaryRoot || !isChatOnlyEffort(level),
      ),
      supportsThinkingBudget: modelData.supports_thinking_budget,
      supportsAdaptiveThinkingBudget:
        modelData.supports_adaptive_thinking_budget,
      pricing: modelData.pricing
        ? formatPricingDetailed(modelData.pricing)
        : null,
    };
  }, [caps.currentModel, capsQuery.data, isOrdinaryRoot]);

  const effortOptions = selectedModelDetail?.reasoningEffortOptions ?? [];
  const activeMode =
    isChatOnlyEffort(threadReasoningEffort) &&
    effortOptions.includes(threadReasoningEffort)
      ? threadReasoningEffort
      : undefined;
  const isBoostReasoningEnabled =
    boostReasoning === true ||
    activeMode != null ||
    (threadReasoningEffort === "max" && effortOptions.includes("max"));

  const maxTokens = useMemo(() => {
    const chatModels = capsQuery.data?.chat_models;
    if (!chatModels || !threadModel) return 0;
    if (!Object.prototype.hasOwnProperty.call(chatModels, threadModel))
      return 0;
    return chatModels[threadModel].n_ctx;
  }, [capsQuery.data, threadModel]);

  const [localThinkingBudget, setLocalThinkingBudget] = useState<number | null>(
    null,
  );
  const [localMaxTokens, setLocalMaxTokens] = useState<number | null>(null);
  const [localContextTokensCap, setLocalContextTokensCap] = useState<
    number | null
  >(null);
  const [localAutoCompressionCap, setLocalAutoCompressionCap] = useState<
    number | null
  >(null);
  const displayThinkingBudget = localThinkingBudget ?? threadThinkingBudget;
  const displayMaxTokens = localMaxTokens ?? threadMaxTokens;
  const modelContextTokens =
    selectedModelDetail?.nCtx ?? MIN_COMPRESSION_TOKENS;
  const displayContextTokensCap = localContextTokensCap ?? contextTokensCap;
  const clampedContextTokensCap = Math.min(
    Math.max(
      displayContextTokensCap ?? modelContextTokens,
      MIN_REQUEST_CONTEXT_TOKENS,
    ),
    modelContextTokens,
  );
  const effectiveContextTokens =
    contextTokensCap != null && contextTokensCap > 0
      ? Math.min(modelContextTokens, contextTokensCap)
      : modelContextTokens;
  const defaultMaxTokens =
    generationBaseline?.max_tokens ??
    defaultOutputTokens({
      defaultMaxTokens: selectedModelDetail?.defaultMaxTokens,
      maxOutputTokens: selectedModelDetail?.maxOutputTokens,
      contextWindow: selectedModelDetail ? effectiveContextTokens : undefined,
    });
  const maxOutputTokens = Math.max(
    selectedModelDetail?.maxOutputTokens ??
      Math.max(UNKNOWN_MODEL_MAX_OUTPUT_TOKENS, defaultMaxTokens),
    MIN_OUTPUT_TOKENS,
  );
  const maxTokensOverridden = caps.draft
    ? caps.draft.seed.max_tokens != null
    : threadMaxTokens != null;
  const effectiveMaxTokens = displayMaxTokens ?? defaultMaxTokens;
  const clampedMaxTokens = Math.min(
    Math.max(effectiveMaxTokens, MIN_OUTPUT_TOKENS),
    maxOutputTokens,
  );
  const defaultCompressionCap = defaultAutoCompressionCap(
    effectiveContextTokens,
  );
  const maxCompressionTokens = effectiveContextTokens;
  const minCompressionTokens = Math.min(
    MIN_COMPRESSION_TOKENS,
    maxCompressionTokens,
  );
  const displayAutoCompressionCap =
    localAutoCompressionCap ?? threadAutoCompressionCap;
  const clampedAutoCompressionCap = Math.min(
    Math.max(
      displayAutoCompressionCap ?? defaultCompressionCap,
      minCompressionTokens,
    ),
    maxCompressionTokens,
  );

  useEffect(() => {
    setLocalThinkingBudget(null);
    setLocalMaxTokens(null);
    setLocalContextTokensCap(null);
    setLocalAutoCompressionCap(null);
  }, [chatId]);

  useEffect(() => {
    if (!isOpen) {
      setLocalThinkingBudget(null);
      setLocalMaxTokens(null);
      setLocalContextTokensCap(null);
      setLocalAutoCompressionCap(null);
    }
  }, [isOpen]);

  // Handlers
  const handleModelSelect = useCallback(
    (modelValue: string) => {
      if (!modelValue) return;
      caps.setCapModel(modelValue);
    },
    [caps],
  );

  const noop = useCallback(() => {
    /* intentionally empty */
  }, []);
  const handleEffortSelect = (level: string) => {
    if (isChatOnlyEffort(level) && caps.draft && !caps.draft.seed.model) {
      // Bind consent to the displayed model even if the default later changes.
      caps.setCapModel(caps.currentModel);
    }
    dispatch(setReasoningEffort({ chatId, value: level as ReasoningEffort }));
  };
  const handleThinkingToggle = useCallback(
    (checked: boolean) => {
      handleReasoningChange(
        {
          preventDefault: noop,
          stopPropagation: noop,
        } as unknown as React.MouseEvent<HTMLButtonElement>,
        checked,
      );

      if (checked) {
        // Reasoning requires temperature to be unset (None).
        // Dispatch explicitly so the setTemperature middleware + persistence
        // listeners fire, keeping Redux, backend, and localStorage in sync.
        dispatch(setTemperature({ chatId, value: null }));
      } else {
        // Ensure "Reasoning" toggle truly controls reasoning.
        // Backend treats `reasoning_effort` / `thinking_budget` as enabling reasoning
        // even if `boost_reasoning` is turned off.
        dispatch(setReasoningEffort({ chatId, value: null }));
        dispatch(setThinkingBudget({ chatId, value: null }));
      }
    },
    [handleReasoningChange, noop, dispatch, chatId],
  );

  const handleMaxTokensReset = useCallback(() => {
    dispatch(setMaxTokens({ chatId, value: null }));
    setLocalMaxTokens(null);
  }, [dispatch, chatId]);

  const handleAutoCompressionCapReset = useCallback(() => {
    dispatch(setAutoCompressionCap({ chatId, value: defaultCompressionCap }));
    setLocalAutoCompressionCap(null);
  }, [dispatch, chatId, defaultCompressionCap]);

  // Loading state
  if (caps.loading || !areCapsInitialized) {
    return (
      <Skeleton>
        <ComposerTrigger strong chevron disabled label="Loading..." />
      </Skeleton>
    );
  }

  // Trigger display
  const triggerContent = (
    <Flex align="center" gap="1" className={styles.triggerContent}>
      <Text size="1" className={styles.modelName}>
        <span data-shrink-at={modelProvider !== "" ? "1" : undefined}>
          {currentModelName}
        </span>
        {modelProvider !== "" && <span data-show-at="1">{modelShortName}</span>}
      </Text>
      {!compact && maxTokens > 0 && (
        <>
          <Text size="1" color="gray" data-shrink-at="2">
            ·
          </Text>
          <Text size="1" color="gray" data-shrink-at="2">
            {formatTokens(maxTokens)}
          </Text>
        </>
      )}
      {!compact && supportsBoostReasoning && isBoostReasoningEnabled && (
        <>
          <Text size="1" color="gray" data-shrink-at="2">
            ·
          </Text>
          <Text size="1" data-shrink-at="2">
            <ReasoningIcon />
          </Text>
        </>
      )}
    </Flex>
  );

  return (
    <KitPopover open={isOpen} onOpenChange={handleOpenChange}>
      <KitPopover.Trigger asChild>
        <ComposerTrigger
          strong
          chevron
          className={classNames(compact && styles.compactTrigger)}
          disabled={isStreamingDisabled}
          title={currentModelName}
        >
          {triggerContent}
        </ComposerTrigger>
      </KitPopover.Trigger>

      <KitPopover.Content
        align="end"
        className={classNames(kit.popover, styles.content)}
        maxHeight="min(640px, calc(100dvh - 2 * var(--rf-space-5)))"
        maxWidth="min(380px, calc(100vw - var(--rf-space-4)))"
        scrollable={false}
        side="top"
        sideOffset={8}
      >
        {page === "main" ? (
          <div className={styles.settingsLayout}>
            <div className={styles.modelSection}>
              <KitModelSelector
                disabled={isInteractionDisabled}
                groups={modelSelectorGroups}
                models={modelSelectorOptions}
                value={caps.currentModel}
                variant="inline"
                onSelect={handleModelSelect}
              />
            </div>
            <div className={styles.settingsFooter}>
              <KitDivider />
              {supportsBoostReasoning && (
                <>
                  <KitToggleRow
                    icon={<ReasoningIcon />}
                    label="Reasoning"
                    checked={isBoostReasoningEnabled}
                    onCheckedChange={handleThinkingToggle}
                    disabled={
                      thinkingDisabled ||
                      isDraftSettingsPending ||
                      isInteractionDisabled
                    }
                  />
                  {isStartedChat && (
                    <KitNote>
                      Changing reasoning mid-chat may break prompt caching (if
                      enabled) and make the next turn much more expensive.
                    </KitNote>
                  )}
                  {isBoostReasoningEnabled && selectedModelDetail && (
                    <>
                      {effortOptions.length > 0 && (
                        <div className={styles.effortRow}>
                          <span className={styles.effortLabel}>Effort</span>
                          <div
                            className={kit.segmented}
                            role="group"
                            aria-label="Reasoning effort"
                          >
                            {effortOptions.map((level) => (
                              <button
                                key={level}
                                type="button"
                                className={kit.segment}
                                aria-pressed={
                                  (threadReasoningEffort ?? "medium") === level
                                }
                                title={
                                  isChatOnlyEffort(level)
                                    ? modeDescriptions[level]
                                    : undefined
                                }
                                onClick={() => handleEffortSelect(level)}
                                disabled={
                                  isInteractionDisabled ||
                                  isDraftSettingsPending
                                }
                              >
                                {isChatOnlyEffort(level)
                                  ? level.charAt(0).toUpperCase() +
                                    level.slice(1)
                                  : level}
                              </button>
                            ))}
                          </div>
                        </div>
                      )}
                      {activeMode && (
                        <KitNote>{modeDescriptions[activeMode]}</KitNote>
                      )}
                      {selectedModelDetail.supportsThinkingBudget && (
                        <div className={styles.budgetSection}>
                          <KitKeyValue
                            label="Thinking tokens"
                            value={displayThinkingBudget ?? 16384}
                          />
                          <div className={styles.sliderTrack}>
                            <span className={styles.sliderBound}>1K</span>
                            <Slider
                              min={1024}
                              max={32768}
                              step={1024}
                              value={[displayThinkingBudget ?? 16384]}
                              onValueChange={(values) =>
                                setLocalThinkingBudget(values[0])
                              }
                              onValueCommit={(values) => {
                                dispatch(
                                  setThinkingBudget({
                                    chatId,
                                    value: values[0],
                                  }),
                                );
                                setLocalThinkingBudget(null);
                              }}
                              disabled={
                                isInteractionDisabled || isDraftSettingsPending
                              }
                              aria-label="Thinking tokens"
                            />
                            <span className={styles.sliderBound}>32K</span>
                          </div>
                        </div>
                      )}
                    </>
                  )}
                </>
              )}
              {selectedModelDetail && (
                <KitRow
                  icon={<Gauge aria-hidden="true" />}
                  label="Token limits"
                  trailing={<KitChevron />}
                  onClick={() => setPage("limits")}
                />
              )}
              {!caps.draft && (
                <KitRow
                  icon={<LifeBuoy aria-hidden="true" />}
                  label="Recovery policy"
                  trailing={<KitChevron />}
                  onClick={() => setPage("recovery")}
                />
              )}
            </div>
          </div>
        ) : page === "limits" && selectedModelDetail ? (
          <div className={styles.subPage}>
            <KitHeader
              title="Token limits"
              onBack={() => setPage("main")}
              backLabel="Back to models"
            />
            <div className={styles.tokenLimitsBody}>
              <div className={styles.section}>
                <div className={styles.settingsRow}>
                  <Text size="1" color="gray">
                    Model capacity
                  </Text>
                  <Text size="1" weight="medium">
                    {formatTokens(modelContextTokens)}
                  </Text>
                </div>
                <div className={styles.settingsRow}>
                  <Text
                    size="1"
                    color="gray"
                    weight="medium"
                    className={styles.sectionHeader}
                  >
                    Request context limit
                  </Text>
                  <Text size="1" weight="medium">
                    {displayContextTokensCap != null &&
                    displayContextTokensCap > 0
                      ? displayContextTokensCap
                      : `${formatTokens(modelContextTokens)} (model maximum)`}
                  </Text>
                </div>
                <Text size="1" color="gray" className={styles.helperText}>
                  Optional request limit, bounded by model capacity. Reset uses
                  the selected model maximum without changing auto-compression.
                </Text>
                <div
                  className={classNames(
                    styles.sliderContainer,
                    styles.sliderTrack,
                    contextTokensCap != null && styles.sliderTrackWithReset,
                  )}
                >
                  <Text size="1" color="gray">
                    1K
                  </Text>
                  <Slider
                    min={Math.min(
                      MIN_REQUEST_CONTEXT_TOKENS,
                      modelContextTokens,
                    )}
                    max={modelContextTokens}
                    step={1}
                    value={[clampedContextTokensCap]}
                    onValueChange={(values) =>
                      setLocalContextTokensCap(values[0])
                    }
                    onValueCommit={(values) => {
                      dispatch(
                        setContextTokensCap({
                          chatId,
                          value: values[0],
                        }),
                      );
                      setLocalContextTokensCap(null);
                    }}
                    disabled={isStreamingDisabled}
                    className={styles.slider}
                    aria-label="Request context limit"
                  />
                  <Text size="1" color="gray">
                    {formatTokens(modelContextTokens)}
                  </Text>
                  {contextTokensCap != null && (
                    <button
                      type="button"
                      className={styles.resetButton}
                      onClick={() => {
                        dispatch(setContextTokensCap({ chatId, value: null }));
                        setLocalContextTokensCap(null);
                      }}
                      disabled={isStreamingDisabled}
                      aria-label="Reset request context limit"
                    >
                      <Icon icon={X} size="md" />
                    </button>
                  )}
                </div>
              </div>
              <KitDivider />
              <div className={styles.section}>
                <div className={styles.settingsRow}>
                  <Text
                    size="1"
                    color="gray"
                    weight="medium"
                    className={styles.sectionHeader}
                  >
                    Max output tokens
                  </Text>
                  <Text size="1" weight="medium">
                    {localMaxTokens ??
                      (maxTokensOverridden
                        ? displayMaxTokens
                        : `${displayMaxTokens ?? defaultMaxTokens} (default)`)}
                  </Text>
                </div>
                <div
                  className={classNames(
                    styles.sliderContainer,
                    styles.sliderTrack,
                    maxTokensOverridden && styles.sliderTrackWithReset,
                  )}
                >
                  <Text size="1" color="gray">
                    1K
                  </Text>
                  <Slider
                    min={MIN_OUTPUT_TOKENS}
                    max={maxOutputTokens}
                    step={MIN_OUTPUT_TOKENS}
                    value={[clampedMaxTokens]}
                    onValueChange={(values) => setLocalMaxTokens(values[0])}
                    onValueCommit={(values) => {
                      dispatch(setMaxTokens({ chatId, value: values[0] }));
                      setLocalMaxTokens(null);
                    }}
                    disabled={isInteractionDisabled || isDraftSettingsPending}
                    className={styles.slider}
                    aria-label="Max output tokens"
                  />
                  <Text size="1" color="gray">
                    {formatTokens(maxOutputTokens)}
                  </Text>
                  {maxTokensOverridden && (
                    <button
                      type="button"
                      className={styles.resetButton}
                      onClick={handleMaxTokensReset}
                      disabled={isInteractionDisabled || isDraftSettingsPending}
                      aria-label="Reset max tokens"
                    >
                      <Icon icon={X} size="md" />
                    </button>
                  )}
                </div>
              </div>
              <KitDivider />
              <div className={styles.section}>
                <div className={styles.settingsRow}>
                  <Text
                    size="1"
                    color="gray"
                    weight="medium"
                    className={styles.sectionHeader}
                  >
                    Auto-compression cap
                  </Text>
                  <Text size="1" weight="medium">
                    {displayAutoCompressionCap ??
                      `${formatTokens(defaultCompressionCap)} (default)`}
                  </Text>
                </div>
                <Text size="1" color="gray" className={styles.helperText}>
                  New chats, Reset and unset caps use{" "}
                  {DEFAULT_AUTO_COMPRESSION_CAP_PERCENT}% of the effective
                  model/request context window (
                  {formatTokens(defaultCompressionCap)}). Existing caps are
                  retained.
                </Text>
                <div
                  className={classNames(
                    styles.sliderContainer,
                    styles.sliderTrack,
                    threadAutoCompressionCap !== defaultCompressionCap &&
                      styles.sliderTrackWithReset,
                  )}
                >
                  <Text size="1" color="gray">
                    {minCompressionTokens < 1000 ? minCompressionTokens : "1K"}
                  </Text>
                  <Slider
                    min={minCompressionTokens}
                    max={maxCompressionTokens}
                    step={MIN_COMPRESSION_TOKENS}
                    value={[clampedAutoCompressionCap]}
                    onValueChange={(values) =>
                      setLocalAutoCompressionCap(values[0])
                    }
                    onValueCommit={(values) => {
                      dispatch(
                        setAutoCompressionCap({
                          chatId,
                          value: values[0],
                        }),
                      );
                      setLocalAutoCompressionCap(null);
                    }}
                    disabled={isStreamingDisabled}
                    className={styles.slider}
                    aria-label="Auto-compression cap"
                  />
                  <Text size="1" color="gray">
                    {formatTokens(maxCompressionTokens)}
                  </Text>
                  {threadAutoCompressionCap !== defaultCompressionCap && (
                    <button
                      type="button"
                      className={styles.resetButton}
                      onClick={handleAutoCompressionCapReset}
                      disabled={isStreamingDisabled}
                      aria-label="Reset auto-compression cap"
                    >
                      <Icon icon={X} size="md" />
                    </button>
                  )}
                </div>
              </div>
            </div>
          </div>
        ) : (
          <div className={styles.subPage}>
            <KitHeader
              title="Recovery policy"
              onBack={() => setPage("main")}
              backLabel="Back to models"
            />
            <RecoveryPolicySettings chatId={chatId} embedded />
          </div>
        )}
      </KitPopover.Content>
    </KitPopover>
  );
};

ChatSettingsDropdown.displayName = "ChatSettingsDropdown";
