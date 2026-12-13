import React, { useEffect, useMemo, useState } from "react";
import { useStoredOpen } from "../useStoredOpen";
import { Zap } from "lucide-react";
import { Icon } from "../../ui";
import { Markdown } from "../../Markdown";
import { useStreamingMarkdown } from "../../Markdown/useStreamingMarkdown";
import {
  addBuddyCrashBreadcrumb,
  setBuddyCrashHotSlot,
} from "../../../features/Buddy/reportBuddyFrontendError";
import { ElapsedTime } from "../TranscriptItem/ElapsedTime";
import { formatCallDuration } from "../TranscriptItem/formatCallDuration";
import { TranscriptClamp, TranscriptItem } from "../TranscriptItem";

// Bold titles glued to the previous sentence ("done.**Next Step**") get a
// paragraph break so Markdown renders each title as its own block.
function fixReasoningParagraphs(text: string): string {
  return text.replace(/(\S)(\*\*[A-Z])/g, "$1\n\n$2");
}

const MARKDOWN_MARKS = /[*_`#>]+/g;
const MAX_HINT_LENGTH = 80;

function plainLine(line: string): string {
  return line.replace(MARKDOWN_MARKS, "").replace(/\s+/g, " ").trim();
}

function meaningfulLines(text: string): string[] {
  return text
    .split("\n")
    .map(plainLine)
    .filter((line) => line.length > 0);
}

function truncate(text: string): string {
  return text.length > MAX_HINT_LENGTH
    ? `${text.slice(0, MAX_HINT_LENGTH - 1)}…`
    : text;
}

function stepCount(text: string): number {
  return (text.match(/(^|\n)\s*\*\*[A-Z][^*\n]*\*\*/g) ?? []).length;
}

type ReasoningContentProps = {
  reasoningContent: string;
  onCopyClick: (text: string) => void;
  isStreaming?: boolean;
  hasMessageContent?: boolean;
  stateKey?: string;
};

function useThinkingTime(active: boolean, stateKey?: string) {
  const [interval, setTimes] = useState<{
    key?: string;
    start: number;
    end?: number;
  }>();
  useEffect(() => {
    if (active) {
      setTimes({ key: stateKey, start: Date.now() });
    } else {
      const end = Date.now();
      setTimes((prev) =>
        prev && prev.key === stateKey && prev.end === undefined
          ? { ...prev, end }
          : prev,
      );
    }
  }, [active, stateKey]);
  if (!interval || interval.key !== stateKey) return null;
  if (interval.end === undefined)
    return <ElapsedTime started={interval.start} />;
  return formatCallDuration(Math.max(0, interval.end - interval.start));
}

export const ReasoningContent: React.FC<ReasoningContentProps> = ({
  reasoningContent,
  onCopyClick,
  isStreaming = false,
  hasMessageContent = false,
  stateKey,
}) => {
  const isActivelyThinking =
    isStreaming && !!reasoningContent && !hasMessageContent;
  const timing = useThinkingTime(isActivelyThinking, stateKey);
  const [open, , setOpen] = useStoredOpen(stateKey, false);

  const formattedContent = useMemo(
    () => fixReasoningParagraphs(reasoningContent),
    [reasoningContent],
  );
  const lines = useMemo(
    () => meaningfulLines(formattedContent),
    [formattedContent],
  );
  const deferredContent = useStreamingMarkdown(
    formattedContent,
    isStreaming && open,
  );

  useEffect(() => {
    if (isStreaming && open) {
      const text = deferredContent ?? formattedContent;
      setBuddyCrashHotSlot("reasoning", text);
      addBuddyCrashBreadcrumb("reasoning", text);
      return;
    }
    setBuddyCrashHotSlot("reasoning", null);
  }, [deferredContent, formattedContent, open, isStreaming]);

  const target = lines.length > 0 ? truncate(lines[0]) : null;
  const steps = stepCount(formattedContent);
  const meta = isActivelyThinking
    ? lines.length > 1
      ? truncate(lines[lines.length - 1])
      : null
    : steps > 1
      ? `${steps} steps`
      : null;

  return (
    <TranscriptItem
      data-testid="reasoning-content"
      thinking={isActivelyThinking}
      icon={<Icon icon={Zap} size="sm" />}
      verb={isActivelyThinking ? "Thinking" : "Thought"}
      target={target}
      meta={meta}
      timing={timing}
      status={isActivelyThinking ? "running" : "done"}
      open={open}
      onOpenChange={setOpen}
      sectionLabels={{ output: "" }}
      output={
        <TranscriptClamp>
          <div data-streaming-thought={isActivelyThinking || undefined}>
            <Markdown
              canHaveInteractiveElements={true}
              onCopyClick={onCopyClick}
              isStreaming={isActivelyThinking}
            >
              {deferredContent ?? formattedContent}
            </Markdown>
          </div>
        </TranscriptClamp>
      }
    />
  );
};
