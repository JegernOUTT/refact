import type {
  ChatMessages,
  AssistantMessage,
} from "../../services/refact/types";
import type { RecoveryRecord } from "../../services/refact/chatSubscription";
import {
  partitionTranscriptErrors,
  retryableErrorIndex,
} from "../../services/refact/recoveryPresentation";
import {
  buildDisplayItems,
  tryIncrementalDisplayItemsUpdate,
  type DisplayItem,
} from "./ChatContentDisplayItems";
import {
  groupToolRuns,
  readingBoundaryKeys,
  type TranscriptDisplayItem,
} from "./toolRunGroups";

type Projection = {
  messages: ChatMessages;
  display: DisplayItem[];
  rows: TranscriptDisplayItem[];
  structure: ReturnType<typeof transcriptStructure>;
};

function transcriptStructure(
  messages: ChatMessages,
  display: DisplayItem[],
  recovery: RecoveryRecord | null | undefined,
  older: boolean,
) {
  const {
    episode: episodeErrors,
    boundary,
    live,
  } = partitionTranscriptErrors(messages, recovery, older);
  const liveRecovery = live ? recovery : null;
  const errors = display.filter((item) => item.type === "error");
  const latest = liveRecovery ? episodeErrors.at(-1) : undefined;
  const liveHost = latest
    ? errors.find((item) => item.errors.includes(latest))
    : undefined;
  const retryErrorIndex = liveRecovery
    ? -1
    : retryableErrorIndex(errors, boundary, episodeErrors);
  return {
    messages,
    display,
    recovery,
    episodeErrors,
    liveRecovery,
    liveHost,
    retryErrorIndex,
  };
}

function sameExceptText(before: AssistantMessage, after: AssistantMessage) {
  if (!before.content?.trim() || !after.content?.trim()) return false;
  const keys = Object.keys(before) as (keyof AssistantMessage)[];
  return (
    keys.length === Object.keys(after).length &&
    keys.every(
      (key) =>
        key === "content" ||
        (Object.prototype.hasOwnProperty.call(after, key) &&
          before[key] === after[key]),
    )
  );
}

// Only a whole, already-visible reply can be replaced without changing which
// messages are grouped. Check the immutable prefix, not just length or IDs.
function patchReply(
  previous: Projection,
  messages: ChatMessages,
): Projection | null {
  const last = previous.display.at(-1);
  const after = messages.at(-1);
  if (
    (last?.type !== "assistant" && last?.type !== "trace") ||
    !last.isStreaming ||
    last !== previous.rows.at(-1) ||
    last.messageIndex !== messages.length - 1 ||
    messages.length !== previous.messages.length ||
    after?.role !== "assistant" ||
    last.message.role !== "assistant" ||
    last.message !== previous.messages[last.messageIndex] ||
    !sameExceptText(last.message, after)
  )
    return null;
  for (let i = 0; i < last.messageIndex; i++)
    if (messages[i] !== previous.messages[i]) return null;
  const next: DisplayItem = { ...last, message: after };
  const display = previous.display.slice();
  display[display.length - 1] = next;
  const rows =
    previous.rows === previous.display ? display : previous.rows.slice();
  rows[rows.length - 1] = next;
  return { messages, display, rows, structure: previous.structure };
}

export function createTranscriptProjection(
  trace: boolean,
  historyStart: number,
) {
  let owner: string | undefined;
  let previous: Projection | undefined;
  let held: Set<string> | undefined;
  return (
    chatId: string,
    messages: ChatMessages,
    streaming: boolean,
    following = true,
    recovery?: RecoveryRecord | null,
  ): Projection => {
    if (chatId !== owner) {
      owner = chatId;
      previous = undefined;
      held = undefined;
    }
    const release = following && !!held;
    if (following) held = undefined;
    else if (!trace && previous && !held) {
      // Keep existing reading boundaries; a new final reply can otherwise
      // swallow the previous one into a collapsed group under the reader.
      held = readingBoundaryKeys(previous.rows);
    }
    if (
      previous &&
      streaming &&
      !release &&
      recovery === previous.structure.recovery
    ) {
      const next = patchReply(previous, messages);
      if (next) {
        previous = next;
        return next;
      }
    }
    const display =
      (!trace && previous
        ? tryIncrementalDisplayItemsUpdate(
            previous.messages,
            messages,
            previous.display,
            streaming,
          )
        : null) ?? buildDisplayItems(messages, streaming, trace);
    const structure = transcriptStructure(
      messages,
      display,
      recovery,
      historyStart > 0,
    );
    const rows = trace
      ? display
      : groupToolRuns(display, previous?.rows, historyStart + display.length, {
          held,
          actionIndex:
            structure.liveHost?.messageIndex ?? structure.retryErrorIndex,
        });
    previous = { messages, display, rows, structure };
    return previous;
  };
}
