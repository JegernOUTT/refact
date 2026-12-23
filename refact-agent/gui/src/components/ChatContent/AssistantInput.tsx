import React, { useCallback, useLayoutEffect, useMemo, useRef } from "react";
import { Markdown } from "../Markdown";

import { Box, Flex, Text } from "@radix-ui/themes";
import { Globe2 } from "lucide-react";
import { Link } from "../Link";
import { Icon } from "../ui";
import {
  ChatContextFile,
  DiffChunk,
  ThinkingBlock,
  ToolCall,
  Usage,
  WebSearchCitation,
} from "../../services/refact";
import { ToolContent } from "./ToolsContent";
import type {
  AssistantView,
  ToolJobResultsByToolId,
} from "./ChatContentDisplayItems";
import { fallbackCopying } from "../../utils/fallbackCopying";
import { ReasoningContent } from "./ReasoningContent";
import { MessageFooter, MessageWrapper } from "./MessageFooter";
import { AssistantProse } from "./MessageLayout";
import { AgentDialogBubble, type AgentDialogProps } from "./AgentDialog";
import { ConversationByline } from "./ChatAuthor";
import authorStyles from "./ChatAuthor.module.css";
import { ServerContentBlocks } from "./ServerContentBlocks";
import styles from "./ChatContent.module.css";

type ChatInputProps = {
  message: string | null;
  bodyContent?: React.ReactNode;
  agentName?: string;
  atMs?: number;
  resultDialog?: AgentDialogProps;
  reasoningContent?: string | null;
  thinkingBlocks?: ThinkingBlock[] | null;
  toolCalls?: ToolCall[] | null;
  serverExecutedTools?: ToolCall[] | null;
  serverContentBlocks?: unknown[] | null;
  citations?: WebSearchCitation[] | null;
  messageId?: string;
  onBranch?: (messageId: string) => void;
  onDelete?: (messageId: string) => void;
  contextFilesByToolId?: Record<string, ChatContextFile[]>;
  diffsByToolId?: Record<string, DiffChunk[]>;
  jobResultsByToolId?: ToolJobResultsByToolId;
  usage?: Usage | null;
  isStreaming?: boolean;
  threadId?: string;
  view?: AssistantView;
};

const FULL_VIEW: Omit<AssistantView, "toolCalls"> = {
  reasoning: true,
  prose: true,
  sources: true,
  footer: true,
  serverTools: true,
  activeTools: true,
};

const _AssistantInput: React.FC<ChatInputProps> = ({
  message,
  bodyContent,
  agentName,
  atMs,
  resultDialog,
  reasoningContent,
  thinkingBlocks,
  toolCalls,
  serverExecutedTools,
  serverContentBlocks,
  citations,
  messageId,
  onBranch,
  onDelete,
  contextFilesByToolId,
  diffsByToolId,
  jobResultsByToolId,
  usage,
  isStreaming = false,
  threadId,
  view,
}) => {
  const parts = view ?? FULL_VIEW;
  const visibleToolCalls = view ? view.toolCalls : toolCalls;
  const visibleJobResults = useMemo(() => {
    if (!view || !jobResultsByToolId) return jobResultsByToolId;
    const ids = new Set(view.toolCalls.map((call) => call.id));
    const entries = Object.entries(jobResultsByToolId).filter(([id]) =>
      ids.has(id),
    );
    return entries.length === Object.keys(jobResultsByToolId).length
      ? jobResultsByToolId
      : (Object.fromEntries(entries) as ToolJobResultsByToolId);
  }, [view, jobResultsByToolId]);
  // Get unique server-executed tool names for display
  const serverToolNames = useMemo(() => {
    if (!serverExecutedTools || serverExecutedTools.length === 0) return [];
    const names = serverExecutedTools
      .map((tool) => tool.function.name)
      .filter((name): name is string => !!name);
    return [...new Set(names)];
  }, [serverExecutedTools]);

  const handleCopy = useCallback((text: string) => {
    // eslint-disable-next-line @typescript-eslint/no-unnecessary-condition
    if (window.navigator?.clipboard?.writeText) {
      void window.navigator.clipboard
        .writeText(text)
        .catch(() => {
          // eslint-disable-next-line no-console
          console.log("failed to copy to clipboard");
          fallbackCopying(text);
        })
        .then(() => undefined);
    } else {
      fallbackCopying(text);
    }
  }, []);

  const combinedReasoning = useMemo(() => {
    if (reasoningContent?.trim()) {
      return reasoningContent;
    }
    if (thinkingBlocks && thinkingBlocks.length > 0) {
      const seen = new Set<string>();
      const parts: string[] = [];
      const push = (value: string | null | undefined) => {
        if (typeof value !== "string") return;
        const trimmed = value.trim();
        if (!trimmed) return;
        if (seen.has(trimmed)) return;
        seen.add(trimmed);
        parts.push(value);
      };

      for (const block of thinkingBlocks) {
        push(block.thinking);
        if (block.summary && block.summary.length > 0) {
          for (const entry of block.summary) {
            if (
              entry?.type === "summary_text" &&
              typeof entry.text === "string"
            ) {
              push(entry.text);
            }
          }
        }
      }

      const combined = parts.join("\n\n");
      if (combined) {
        return combined;
      }
    }
    return null;
  }, [reasoningContent, thinkingBlocks]);

  // Keep footer controls stable across text deltas, but copy the latest
  // committed reply (never text from a speculative render).
  const committedMessage = useRef(message);
  useLayoutEffect(() => {
    committedMessage.current = message;
  }, [message]);
  const handleCopyMessage = useCallback(() => {
    if (committedMessage.current) handleCopy(committedMessage.current);
  }, [handleCopy]);

  const hasMessageContent = Boolean(message?.trim());
  const showReasoning = parts.reasoning && Boolean(combinedReasoning);
  const showProse = parts.prose && hasMessageContent;
  const toolsActive = isStreaming && parts.activeTools;
  const actions = parts.footer && (
    <MessageFooter
      messageId={messageId}
      onCopy={hasMessageContent ? handleCopyMessage : undefined}
      onBranch={onBranch}
      onDelete={onDelete}
      usage={usage}
      overlay={!showProse}
    />
  );

  return (
    <MessageWrapper overlaid={parts.footer && !showProse}>
      {showReasoning && combinedReasoning && (
        <Box mb={!showProse ? "3" : undefined} data-assistant-lead="">
          <ReasoningContent
            reasoningContent={combinedReasoning}
            onCopyClick={handleCopy}
            isStreaming={
              isStreaming && !toolCalls?.length && !serverExecutedTools?.length
            }
            hasMessageContent={hasMessageContent}
            stateKey={messageId ? `re:${messageId}` : undefined}
          />
        </Box>
      )}

      {parts.reasoning && !!serverContentBlocks?.length && (
        <Box
          mb={!showProse && !showReasoning ? "3" : undefined}
          data-assistant-lead=""
        >
          <ServerContentBlocks blocks={serverContentBlocks} />
        </Box>
      )}
      {showProse &&
        (resultDialog?.variant === "bubble" ? (
          <AgentDialogBubble {...resultDialog} atMs={atMs} actions={actions} />
        ) : (
          <AssistantProse>
            <ConversationByline
              name={agentName?.trim() ? agentName : "Assistant"}
              atMs={atMs}
              actions={actions}
            />
            <div
              className={authorStyles.body}
              data-assistant-prose=""
              data-streaming={isStreaming && !bodyContent ? "true" : undefined}
            >
              {bodyContent ?? (
                <Markdown
                  canHaveInteractiveElements={true}
                  onCopyClick={handleCopy}
                  isStreaming={isStreaming}
                >
                  {message}
                </Markdown>
              )}
            </div>
          </AssistantProse>
        ))}
      {/* Server-executed tools indicator with citations */}
      {parts.sources &&
        (serverToolNames.length > 0 || (citations && citations.length > 0)) && (
          <div className={styles.serverSourcesCard}>
            <Flex direction="column" gap="2">
              {serverToolNames.length > 0 && (
                <Flex gap="2" align="center">
                  <Icon icon={Globe2} size="sm" tone="muted" />
                  <Text size="2" className={styles.serverSourcesText}>
                    {serverToolNames.join(", ")}
                  </Text>
                </Flex>
              )}
              {citations && citations.length > 0 && (
                <Flex
                  direction="column"
                  gap="1"
                  className={styles.serverSourcesList}
                >
                  <Text
                    size="1"
                    weight="medium"
                    className={styles.serverSourcesText}
                  >
                    Sources:
                  </Text>
                  {citations
                    .filter(
                      (citation, idx, arr) =>
                        arr.findIndex((c) => c.url === citation.url) === idx,
                    )
                    .filter((citation) => {
                      try {
                        const url = new URL(citation.url);
                        return (
                          url.protocol === "http:" || url.protocol === "https:"
                        );
                      } catch {
                        return false;
                      }
                    })
                    .map((citation, idx) => (
                      <Link
                        key={idx}
                        href={citation.url}
                        target="_blank"
                        rel="noopener noreferrer"
                        size="1"
                      >
                        {citation.title}
                      </Link>
                    ))}
                </Flex>
              )}
            </Flex>
          </div>
        )}

      {parts.serverTools &&
        serverExecutedTools &&
        serverExecutedTools.length > 0 && (
          <ToolContent
            toolCalls={serverExecutedTools}
            contextFilesByToolId={contextFilesByToolId}
            diffsByToolId={diffsByToolId}
            isActiveAssistant={toolsActive}
            threadId={threadId}
          />
        )}

      {visibleToolCalls && (!view || visibleToolCalls.length > 0) && (
        <ToolContent
          toolCalls={visibleToolCalls}
          contextFilesByToolId={contextFilesByToolId}
          diffsByToolId={diffsByToolId}
          jobResultsByToolId={visibleJobResults}
          isActiveAssistant={toolsActive}
          threadId={threadId}
        />
      )}
      {!showProse && actions}
    </MessageWrapper>
  );
};

export const AssistantInput = React.memo(_AssistantInput);
