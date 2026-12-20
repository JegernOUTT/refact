import React, { useRef, useState } from "react";
import { Flex, Text } from "@radix-ui/themes";
import {
  BarChart3,
  Bot,
  Copy,
  Ellipsis,
  GitBranch,
  MessageSquareReply,
  Pencil,
  SmilePlus,
  Trash2,
  X,
  type LucideIcon,
} from "lucide-react";
import { Usage } from "../../services/refact";
import { formatNumberToFixed } from "../../utils/formatNumberToFixed";
import {
  calculateUsageInputTokens,
  getCacheCreationTokens,
  getCacheReadTokens,
} from "../../utils/calculateUsageInputTokens";
import { formatUsd } from "../../utils/getMetering";
import { ChatThreadContext } from "../../features/Chat/Thread/ChatThreadContext";
import { PublicLinkButton } from "../../features/Sharing/PublicLinkDialog/PublicLinkButton";
import { Button, Icon, IconButton, Popover, Tooltip } from "../ui";
import {
  ReactionPicker,
  useMessageCollaboration,
  type MessageCollaboration,
} from "../../features/Collaboration/Collaboration";
import styles from "./MessageFooter.module.css";

type MessageFooterProps = {
  messageId?: string;
  onCopy?: () => void;
  onEdit?: () => void;
  onBranch?: (messageId: string) => void;
  onDelete?: (messageId: string) => void;
  usage?: Usage | null;
  overlay?: boolean;
};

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

const UsdDisplay: React.FC<{ label: string; value: number | undefined }> = ({
  label,
  value,
}) => (
  <Flex align="center" justify="between" width="100%" gap="4">
    <Text size="1" weight="bold">
      {label}
    </Text>
    <Text size="1">{formatUsd(value)}</Text>
  </Flex>
);

function Action({
  label,
  icon,
  onClick,
}: {
  label: string;
  icon: LucideIcon;
  onClick?: () => void;
}) {
  return (
    <Tooltip content={label} delayDuration={150}>
      <Popover.Close asChild>
        <IconButton
          aria-label={label}
          icon={icon}
          variant="plain"
          size="sm"
          className={icon === Trash2 ? styles.danger : styles.action}
          onClick={onClick}
        />
      </Popover.Close>
    </Tooltip>
  );
}

function reactionFailure(error: unknown) {
  return error instanceof Error ? error.message : "The reaction was not saved.";
}

/**
 * Reply and react without opening Message actions. A closed thread may return
 * focus to the Reply trigger (`data-collab-reply`); its visible label shows
 * only while the message has no discussion and the lane has room.
 */
function DirectActions({
  messageId,
  collaboration,
  labelled,
}: {
  messageId: string;
  collaboration: MessageCollaboration;
  labelled: boolean;
}) {
  const [picking, setPicking] = useState(false);
  const [failure, setFailure] = useState<string>();
  return (
    <>
      <Tooltip content="Reply in thread" delayDuration={150}>
        <Button
          aria-label="Reply in thread"
          leftIcon={MessageSquareReply}
          size="sm"
          variant="plain"
          className={styles.reply}
          data-collab-trigger=""
          data-collab-reply={messageId}
          data-labelled={labelled ? "" : undefined}
          onClick={() => collaboration.openThread()}
        >
          {labelled && (
            <span className={styles.replyLabel}>Reply in thread</span>
          )}
        </Button>
      </Tooltip>
      <Popover
        responsive={false}
        open={picking && collaboration.ready}
        onOpenChange={(open) => {
          setPicking(open);
          setFailure(undefined);
        }}
      >
        <Tooltip content="Add reaction" delayDuration={150}>
          <Popover.Trigger asChild>
            <IconButton
              aria-label="Add reaction"
              icon={SmilePlus}
              size="sm"
              variant="plain"
              className={styles.direct}
              disabled={!collaboration.ready}
              data-collab-react={messageId}
            />
          </Popover.Trigger>
        </Tooltip>
        <Popover.Content align="end" sideOffset={4} maxWidth="280px">
          <ReactionPicker
            mine={collaboration.mine}
            onPick={(emoji) => {
              setFailure(undefined);
              collaboration.react(emoji).then(
                // Closing returns focus to the trigger; the chip shows below.
                () => setPicking(false),
                (error: unknown) => setFailure(reactionFailure(error)),
              );
            }}
          />
          {failure && (
            <Text
              as="p"
              size="1"
              color="red"
              role="alert"
              className={styles.reactionAlert}
            >
              {failure}
            </Text>
          )}
        </Popover.Content>
      </Popover>
    </>
  );
}

export const MessageFooter = React.memo(function MessageFooter({
  messageId,
  onCopy,
  onEdit,
  onBranch,
  onDelete,
  usage,
  overlay = false,
}: MessageFooterProps) {
  const chatId = React.useContext(ChatThreadContext);
  const collaboration = useMessageCollaboration(messageId);
  const [picking, setPicking] = useState(false);
  const [reactionError, setReactionError] = useState<string>();
  const editing = useRef(false);
  const pointerActivation = useRef(false);
  const outputTokens = calculateUsageInputTokens({
    usage,
    keys: ["completion_tokens"],
  });

  const meteringUsd = usage?.metering_usd;
  const hasUsd = meteringUsd !== undefined && meteringUsd.total_usd > 0;

  const contextTokens = calculateUsageInputTokens({
    usage,
    keys: [
      "prompt_tokens",
      "cache_creation_input_tokens",
      "cache_read_input_tokens",
    ],
  });
  const cacheReadTokens = getCacheReadTokens(usage);
  const cacheCreationTokens = getCacheCreationTokens(usage);
  const hasUsageInfo = Boolean(usage && contextTokens > 0) || hasUsd;

  const hasActions = Boolean(
    onCopy ?? onEdit ?? collaboration ?? (messageId && (onBranch ?? onDelete)),
  );
  if (!hasActions && !hasUsageInfo) return null;

  return (
    <div
      className={overlay ? styles.footerLaneOverlay : styles.footerLane}
      data-testid="message-footer"
      data-message-footer=""
      data-overlay={overlay}
      data-collab-direct={collaboration ? "" : undefined}
    >
      {collaboration && messageId && (
        <DirectActions
          messageId={messageId}
          collaboration={collaboration}
          labelled={!overlay && !collaboration.locked}
        />
      )}
      <Popover
        responsive={false}
        onOpenChange={(open) => {
          if (!open) {
            setPicking(false);
            setReactionError(undefined);
          }
        }}
      >
        <Tooltip content="Message actions">
          <Popover.Trigger asChild>
            <IconButton
              aria-label="Message actions"
              icon={Ellipsis}
              size="sm"
              variant="plain"
              className={styles.trigger}
              onClick={(event) => {
                // Keyboard and assistive activations have no click count.
                pointerActivation.current = event.detail > 0;
              }}
            />
          </Popover.Trigger>
        </Tooltip>
        <Popover.Content
          align="end"
          sideOffset={4}
          maxWidth={hasUsageInfo ? "260px" : "220px"}
          onOpenAutoFocus={(event) => {
            // Focus the popover, not the first tooltip trigger, on click or tap.
            if (
              pointerActivation.current &&
              event.currentTarget instanceof HTMLElement
            ) {
              event.preventDefault();
              event.currentTarget.focus({ preventScroll: true });
            }
          }}
          onCloseAutoFocus={(event) => {
            // The composer takes focus when editing a historical message.
            if (editing.current) event.preventDefault();
            editing.current = false;
          }}
        >
          <div
            className={styles.actions}
            role="group"
            aria-label="Message actions"
          >
            {onCopy && (
              <Action label="Copy message" icon={Copy} onClick={onCopy} />
            )}
            {messageId && chatId && onCopy && (
              <PublicLinkButton
                className={styles.action}
                target={{ kind: "message", id: messageId, chatId }}
              />
            )}
            {collaboration && (
              <>
                <Action
                  label="Reply in thread"
                  icon={MessageSquareReply}
                  onClick={collaboration.openThread}
                />
                <Action
                  label="Ask agent"
                  icon={Bot}
                  onClick={collaboration.ask}
                />
                <Tooltip content="Add reaction" delayDuration={150}>
                  <IconButton
                    aria-label="Add reaction"
                    aria-expanded={picking}
                    icon={SmilePlus}
                    variant="plain"
                    size="sm"
                    className={styles.action}
                    disabled={!collaboration.ready}
                    onClick={() => setPicking((open) => !open)}
                  />
                </Tooltip>
              </>
            )}
            {onEdit && (
              <Action
                label="Edit message"
                icon={Pencil}
                onClick={() => {
                  editing.current = true;
                  onEdit();
                }}
              />
            )}
            {messageId && onBranch && (
              <Action
                label="Branch from here"
                icon={GitBranch}
                onClick={() => onBranch(messageId)}
              />
            )}
            {messageId && onDelete && (
              <Action
                label="Delete message"
                icon={Trash2}
                onClick={() => onDelete(messageId)}
              />
            )}
            <Action label="Close message actions" icon={X} />
          </div>
          {collaboration?.ready && picking && (
            <div className={styles.reactions}>
              <ReactionPicker
                mine={collaboration.mine}
                onPick={(emoji) => {
                  setReactionError(undefined);
                  collaboration
                    .react(emoji)
                    .catch((error: unknown) =>
                      setReactionError(reactionFailure(error)),
                    );
                }}
              />
              {reactionError && (
                <Text size="1" color="red" role="alert">
                  {reactionError}
                </Text>
              )}
            </div>
          )}
          {collaboration?.locked && (
            <Text as="p" size="1" className={styles.lockNote} role="note">
              Anchors a discussion — editing or deleting it is locked.
              {onBranch ? " Use Branch from here to continue elsewhere." : ""}
            </Text>
          )}
          {hasUsageInfo && (
            <Flex direction="column" gap="2" className={styles.usage}>
              <Flex align="center" gap="1">
                <Icon icon={BarChart3} size="sm" tone="muted" />
                <Text size="2" weight="bold">
                  This Message
                </Text>
              </Flex>
              {usage && (
                <>
                  <TokenDisplay label="Context size" value={contextTokens} />
                  {cacheReadTokens > 0 && (
                    <TokenDisplay label="Cache read" value={cacheReadTokens} />
                  )}
                  {cacheCreationTokens > 0 && (
                    <TokenDisplay
                      label="Cache creation"
                      value={cacheCreationTokens}
                    />
                  )}
                  <TokenDisplay label="Output tokens" value={outputTokens} />
                  {usage.completion_tokens_details?.reasoning_tokens != null &&
                    usage.completion_tokens_details.reasoning_tokens > 0 && (
                      <TokenDisplay
                        label="Reasoning tokens"
                        value={usage.completion_tokens_details.reasoning_tokens}
                      />
                    )}
                </>
              )}

              {hasUsd && (
                <>
                  <div className={styles.usageSeparator} />
                  <Flex align="center" justify="between" width="100%" mb="1">
                    <Text size="2" weight="bold">
                      Cost
                    </Text>
                    <Text size="2">{formatUsd(meteringUsd.total_usd)}</Text>
                  </Flex>
                  <UsdDisplay label="Prompt" value={meteringUsd.prompt_usd} />
                  <UsdDisplay
                    label="Completion"
                    value={meteringUsd.generated_usd}
                  />
                  {meteringUsd.cache_read_usd !== undefined &&
                    meteringUsd.cache_read_usd > 0 && (
                      <UsdDisplay
                        label="Cache read"
                        value={meteringUsd.cache_read_usd}
                      />
                    )}
                  {meteringUsd.cache_creation_usd !== undefined &&
                    meteringUsd.cache_creation_usd > 0 && (
                      <UsdDisplay
                        label="Cache creation"
                        value={meteringUsd.cache_creation_usd}
                      />
                    )}
                </>
              )}
            </Flex>
          )}
        </Popover.Content>
      </Popover>
    </div>
  );
});

export const MessageWrapper: React.FC<{ children: React.ReactNode }> = ({
  children,
}) => {
  return (
    <div className={`${styles.messageWrapper} rf-enter-rise`}>{children}</div>
  );
};
