import { Card, Flex, HoverCard, Text } from "../LongTailPrimitives";
import { Popover } from "../ui";
import {
  ComposerTrigger,
  KitHeader,
  KitKeyValue,
  KitPanel,
  KitProgress,
  KitSection,
  KitTabs,
  kit,
} from "../ComposerKit";
import classNames from "classnames";
import React, { useState } from "react";
import { shallowEqual } from "react-redux";

import {
  calculateUsageInputTokens,
  getCacheCreationTokens,
  getCacheReadTokens,
} from "../../utils/calculateUsageInputTokens";
import { ScrollArea } from "../ScrollArea";
import { useUsageCounter } from "./useUsageCounter";
import { useHoverPopover } from "./useHoverPopover";

import {
  selectThreadCurrentMessageTokensById,
  selectThreadImagesById,
  selectEffectiveMaxContextTokensById,
  selectThreadTotalUsageById,
  useThreadId,
} from "../../features/Chat/Thread";
import { TokensMapContent } from "./TokensMapContent";
import { useTokenMap } from "./useTokenMap";
import { formatNumberToFixed } from "../../utils/formatNumberToFixed";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useEffectOnce } from "../../hooks/useEffectOnce";
import {
  useTotalTokenMeteringForChat,
  useTotalUsdForChat,
} from "../../hooks/useTotalCostForChat";
import { formatUsd } from "../../utils/getMetering";

import styles from "./UsageCounter.module.css";

type CircularProgressProps = {
  value: number;
  max: number;
  size?: number;
  strokeWidth?: number;
};

const CircularProgress: React.FC<CircularProgressProps> = ({
  value,
  max,
  size = 20,
  strokeWidth = 3,
}) => {
  const percentage = max > 0 ? Math.min((value / max) * 100, 100) : 0;
  const radius = (size - strokeWidth) / 2;
  const circumference = 2 * Math.PI * radius;
  const strokeDashoffset = circumference - (percentage / 100) * circumference;

  const isWarning = percentage >= 70 && percentage < 90;
  const isOverflown = percentage >= 90;

  return (
    <svg
      width={size}
      height={size}
      viewBox={`0 0 ${size} ${size}`}
      className={styles.circularProgress}
    >
      <circle
        className={styles.circularProgressBg}
        cx={size / 2}
        cy={size / 2}
        r={radius}
        strokeWidth={strokeWidth}
      />
      <circle
        className={
          isOverflown
            ? styles.circularProgressFillOverflown
            : isWarning
              ? styles.circularProgressFillWarning
              : styles.circularProgressFill
        }
        cx={size / 2}
        cy={size / 2}
        r={radius}
        strokeWidth={strokeWidth}
        strokeDasharray={circumference}
        strokeDashoffset={strokeDashoffset}
        strokeLinecap="round"
      />
    </svg>
  );
};

type UsageCounterProps = { onHoldChange?: (held: boolean) => void } & (
  | {
      isInline?: boolean;
      isMessageEmpty?: boolean;
    }
  | {
      isInline: true;
      isMessageEmpty: boolean;
    }
);

const TokenDisplay: React.FC<{ label: string; value: number }> = ({
  label,
  value,
}) => (
  <Flex align="center" justify="between" width="100%" gap="4">
    <Text size="1" weight="bold">
      {label}
    </Text>
    <Text size="1">{formatNumberToFixed(value)}</Text>
  </Flex>
);

const InlineHoverCard: React.FC<{ messageTokens: number }> = ({
  messageTokens,
}) => {
  const chatId = useThreadId();
  const maximumThreadContextTokens = useAppSelector((state) =>
    selectEffectiveMaxContextTokensById(state, chatId),
  );

  return (
    <Flex direction="column" align="start" gap="2">
      {/* TODO: upsale logic might be implemented here to extend maximum context size */}
      {maximumThreadContextTokens && (
        <TokenDisplay
          label="Thread maximum context tokens amount"
          value={maximumThreadContextTokens}
        />
      )}
      <TokenDisplay
        label="Potential tokens amount for current message"
        value={messageTokens}
      />
    </Flex>
  );
};

const InlineHoverTriggerContent: React.FC<{ messageTokens: number }> = ({
  messageTokens,
}) => {
  return (
    <Flex align="center" gap="6px">
      <Text size="1" color="gray" wrap="nowrap">
        {formatNumberToFixed(messageTokens)}{" "}
        {messageTokens === 1 ? "token" : "tokens"}
      </Text>
    </Flex>
  );
};

function contextTone(percentage: number): "warning" | "danger" | undefined {
  if (percentage >= 90) return "danger";
  if (percentage >= 70) return "warning";
  return undefined;
}

// Radix mounts the active panel on demand. Closed popovers and the
// summary tab do not subscribe to the transcript for the token breakdown.
function TokenBreakdown() {
  const tokenMap = useTokenMap();
  return <TokensMapContent tokenMap={tokenMap} />;
}

function ContextSummary({
  currentSessionTokens,
  maxContextTokens,
}: {
  currentSessionTokens: number;
  maxContextTokens: number;
}) {
  const chatId = useThreadId();
  const { usageInput, usageOutput, usageCacheRead, usageCacheCreation } =
    useAppSelector((state) => {
      const usage = selectThreadTotalUsageById(state, chatId);
      return {
        usageInput: calculateUsageInputTokens({
          usage,
          keys: [
            "prompt_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
          ],
        }),
        usageOutput: usage?.completion_tokens ?? 0,
        usageCacheRead: getCacheReadTokens(usage),
        usageCacheCreation: getCacheCreationTokens(usage),
      };
    }, shallowEqual);
  const meteringTokens = useTotalTokenMeteringForChat();
  const usdCost = useTotalUsdForChat();
  const inputTokens = meteringTokens
    ? meteringTokens.metering_prompt_tokens_n +
      meteringTokens.metering_cache_creation_tokens_n +
      meteringTokens.metering_cache_read_tokens_n
    : usageInput;
  const outputTokens =
    meteringTokens?.metering_generated_tokens_n ?? usageOutput;
  const cacheReadTokens =
    meteringTokens?.metering_cache_read_tokens_n ?? usageCacheRead;
  const cacheCreationTokens =
    meteringTokens?.metering_cache_creation_tokens_n ?? usageCacheCreation;
  const totalUsd = usdCost?.total_usd;
  const {
    prompt_usd: usdPrompt,
    generated_usd: usdGenerated,
    cache_read_usd: usdCacheRead,
    cache_creation_usd: usdCacheCreation,
  } = usdCost ?? {};

  const usdRows = [
    ["Prompt", usdPrompt],
    ["Completion", usdGenerated],
    ["Cache read", usdCacheRead],
    ["Cache creation", usdCacheCreation],
  ] as const;
  return (
    <>
      <KitKeyValue
        label="Current"
        value={formatNumberToFixed(currentSessionTokens)}
      />
      <KitKeyValue
        label="Maximum"
        value={
          maxContextTokens > 0
            ? formatNumberToFixed(maxContextTokens)
            : "Unknown"
        }
      />
      {inputTokens > 0 || outputTokens > 0 ? (
        <>
          <KitSection>Total tokens</KitSection>
          {inputTokens > 0 ? (
            <KitKeyValue
              label="Input"
              value={formatNumberToFixed(inputTokens)}
            />
          ) : null}
          {cacheReadTokens > 0 ? (
            <KitKeyValue
              label="Cache read"
              value={formatNumberToFixed(cacheReadTokens)}
            />
          ) : null}
          {cacheCreationTokens > 0 ? (
            <KitKeyValue
              label="Cache creation"
              value={formatNumberToFixed(cacheCreationTokens)}
            />
          ) : null}
          {outputTokens > 0 ? (
            <KitKeyValue
              label="Output"
              value={formatNumberToFixed(outputTokens)}
            />
          ) : null}
        </>
      ) : null}
      {totalUsd !== undefined && totalUsd > 0 ? (
        <>
          <KitSection>Cost</KitSection>
          <KitKeyValue label="Total" value={formatUsd(totalUsd)} />
          {usdRows.map(([label, value]) =>
            value !== undefined && value > 0 ? (
              <KitKeyValue key={label} label={label} value={formatUsd(value)} />
            ) : null,
          )}
        </>
      ) : null}
    </>
  );
}

const DefaultHoverTriggerContent: React.FC<{
  currentSessionTokens: number;
  maxContextTokens: number;
  onHoldChange?: (held: boolean) => void;
}> = ({ onHoldChange, ...summary }) => {
  const [tab, setTab] = useState("summary");
  const hover = useHoverPopover(onHoldChange);
  const { currentSessionTokens, maxContextTokens } = summary;
  const percentage =
    maxContextTokens > 0
      ? Math.round((currentSessionTokens / maxContextTokens) * 100)
      : 0;

  return (
    <Popover
      responsive={false}
      open={hover.open}
      onOpenChange={hover.onOpenChange}
    >
      <Popover.Trigger asChild {...hover.triggerProps}>
        <ComposerTrigger aria-label="Context usage details">
          <CircularProgress
            value={maxContextTokens > 0 ? currentSessionTokens : 0}
            max={maxContextTokens > 0 ? maxContextTokens : 1}
            size={18}
            strokeWidth={2.5}
          />
          <span className={styles.contextTokenLabel}>
            {formatNumberToFixed(currentSessionTokens)}
          </span>
        </ComposerTrigger>
      </Popover.Trigger>
      <Popover.Content
        className={kit.popover}
        side="top"
        align="end"
        maxWidth="300px"
        maxHeight="min(520px, calc(100dvh - var(--rf-space-5)))"
        {...hover.contentProps}
      >
        <KitPanel>
          <KitHeader
            title="Context usage"
            meta={maxContextTokens > 0 ? `${percentage}%` : undefined}
            metaStrong
          />
          <KitProgress
            value={percentage}
            tone={contextTone(percentage)}
            label="Context usage"
          />
          <KitTabs
            value={tab}
            onValueChange={setTab}
            label="Context details"
            tabs={[
              {
                value: "summary",
                label: "Summary",
                content: <ContextSummary {...summary} />,
              },
              {
                value: "map",
                label: "Breakdown",
                content: <TokenBreakdown />,
              },
            ]}
          />
        </KitPanel>
      </Popover.Content>
    </Popover>
  );
};

export const UsageCounter = React.memo(function UsageCounter({
  isInline = false,
  isMessageEmpty,
  onHoldChange,
}: UsageCounterProps) {
  const [open, setOpen] = useState(false);
  const chatId = useThreadId();
  const { isOverflown, isWarning, currentSessionTokens, maxContextTokens } =
    useUsageCounter();
  const messageTokens = useAppSelector((state) => {
    if (!isInline) return 0;
    if (isMessageEmpty && selectThreadImagesById(state, chatId).length === 0)
      return 0;
    return selectThreadCurrentMessageTokensById(state, chatId) ?? 0;
  });

  useEffectOnce(() => {
    const handleScroll = (event: WheelEvent) => {
      // Checking if the event target is not in the ChatContent
      const chatContent = document.querySelector(
        "[data-element='ChatContent']",
      );
      if (chatContent && chatContent.contains(event.target as Node)) {
        setOpen(false);
      }
    };
    window.addEventListener("wheel", handleScroll);
    return () => {
      window.removeEventListener("wheel", handleScroll);
    };
  });

  // For non-inline (panel) usage, render borderless with individual hovercards
  if (!isInline) {
    return (
      <Flex
        align="center"
        className={classNames(
          styles.usageCounterContainer,
          styles.usageCounterBorderless,
          {
            [styles.isWarning]: isWarning,
            [styles.isOverflown]: isOverflown,
          },
        )}
      >
        <DefaultHoverTriggerContent
          currentSessionTokens={currentSessionTokens}
          maxContextTokens={maxContextTokens}
          onHoldChange={onHoldChange}
        />
      </Flex>
    );
  }

  // For inline usage (chat form), keep the HoverCard with detailed info
  return (
    <HoverCard.Root open={open} onOpenChange={setOpen}>
      <HoverCard.Trigger asChild>
        <Card
          className={classNames(styles.usageCounterContainer, {
            [styles.usageCounterContainerInline]: isInline,
            [styles.isWarning]: isWarning,
            [styles.isOverflown]: isOverflown,
          })}
        >
          <InlineHoverTriggerContent messageTokens={messageTokens} />
        </Card>
      </HoverCard.Trigger>
      <ScrollArea scrollbars="both" asChild>
        <HoverCard.Content
          size="1"
          maxHeight="50vh"
          maxWidth="90vw"
          minWidth="300px"
          avoidCollisions
          align="center"
          side="top"
          hideWhenDetached
        >
          <InlineHoverCard messageTokens={messageTokens} />
        </HoverCard.Content>
      </ScrollArea>
    </HoverCard.Root>
  );
});
