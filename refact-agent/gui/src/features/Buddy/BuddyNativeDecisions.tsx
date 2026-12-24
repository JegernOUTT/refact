import { useEffect, useId, useMemo, useRef, useState } from "react";
import { CircleHelp, RefreshCw } from "lucide-react";
import { Button, IconButton, Text } from "../../components/ui";
import { useAppSelector } from "../../hooks";
import { v4 as uuidv4 } from "uuid";
import { buddyOperatorIdentity } from "../../services/refact/buddyOperator";
import {
  useAnswerBuddyNativeQuestionMutation,
  type NativeQuestionView,
} from "../../services/refact/buddyDecisions";
import { useBuddyNativeDecisions, useBuddyNativeWork } from "./bus/native";
import type {
  PendingQuestionAnswer,
  QuestionResponse,
} from "../../services/refact/types";
import { QuestionResponseForm } from "../../components/ChatContent/ToolCard/QuestionResponseForm";
import type { QuestionDraft } from "../../utils/questionResponses";
import {
  clearAskQuestionsDraft,
  loadAskQuestionsDraft,
  saveAskQuestionsDraft,
} from "../../utils/chatUiPersistence";
import {
  BUDDY_TERMS,
  BuddyDisclosure,
  BuddyErrorCallout,
  BuddySection,
  BuddyTimestamp,
  humanizeBuddyIdentifier,
} from "./ui";
import styles from "./BuddyNativeDecisions.module.css";

const RETAINED_QUESTION_LIMIT = 20;
const RENDERED_QUESTION_LIMIT = 100;
const COMPACT_VISIBLE_QUESTIONS = 3;
const PREVIEW_CHARS = 400;

function unemphasize(text: string): string {
  return text
    .replace(/\*\*([^\s*](?:[^*]*[^\s*])?)\*\*/g, "$1")
    .replace(/(^|[^\w*])\*([^\s*](?:[^*]*[^\s*])?)\*(?![\w*])/g, "$1$2");
}

const BLOCK_MARKER = /^\s{0,3}(?:#{1,6}|>|[-*+]|\d+\.)(?:\s+|$)/;

function prose(text: string, startsLine: boolean): string {
  return text
    .split(/\r\n?|\n/)
    .map((line, index) =>
      index === 0 && !startsLine ? line : line.replace(BLOCK_MARKER, ""),
    )
    .join("\n")
    .replace(/!?\[([^\]]*)\]\((?:[^()]|\([^()]*\))*\)/g, "$1")
    .split(/(`[^`]*`)/)
    .map((part, index) =>
      index % 2 === 1 ? part.slice(1, -1) : unemphasize(part),
    )
    .join("");
}

function questionPreview(text: string): string {
  // Prose, and then for each code block its fence, its text and the prose behind it.
  return text
    .split(/(`{3,})(?:[\w-]+\n)?([\s\S]*?)\1/)
    .map((part, index) => {
      if (index % 3 === 1) return "";
      return index % 3 === 2 ? ` ${part} ` : prose(part, index === 0);
    })
    .join("")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, PREVIEW_CHARS);
}

function chatTitleKey(projectRoot: string, chatId: string): string {
  return JSON.stringify([projectRoot, chatId]);
}

function questionKey(row: NativeQuestionView): string {
  return JSON.stringify([
    row.project_root,
    row.chat_id,
    row.question.tool_call_id,
    row.question.asked_at_ms,
  ]);
}

function mergeNativeQuestions(
  previous: NativeQuestionView[],
  current: NativeQuestionView[],
): NativeQuestionView[] {
  const listed = new Set(current.map(questionKey));
  const carried = previous
    .filter((row) => !listed.has(questionKey(row)))
    .slice(0, RETAINED_QUESTION_LIMIT);
  const merged = [...current, ...carried].slice(0, RENDERED_QUESTION_LIMIT);
  const unchanged =
    merged.length === previous.length &&
    merged.every(
      (row, index) => JSON.stringify(row) === JSON.stringify(previous[index]),
    );
  return unchanged ? previous : merged;
}

function QuestionForm({
  initial,
  identity,
  chatTitle,
  current,
  resolution,
  refreshing,
  refresh,
  snapshotToken,
  compact,
}: {
  current: NativeQuestionView | undefined;
  resolution: "answered" | "cancelled" | null;
  refreshing: boolean;
  refresh: () => void;
  snapshotToken: object | undefined;
  initial: NativeQuestionView;
  identity: string;
  chatTitle?: string;
  compact: boolean;
}) {
  const [answerQuestion] = useAnswerBuddyNativeQuestionMutation();
  const [open, setOpen] = useState(!compact);
  const bodyId = useId();
  const titleId = useId();
  const draftKey = JSON.stringify([identity, questionKey(initial)]);
  const [answers, setAnswers] = useState<Record<string, string | string[]>>({});
  const [drafts, setDrafts] = useState<Partial<Record<string, QuestionDraft>>>(
    () => loadAskQuestionsDraft(draftKey)?.responses ?? {},
  );
  const [comments, setComments] = useState(
    () => loadAskQuestionsDraft(draftKey)?.additionalText ?? "",
  );
  const retry = useRef<{ id: string; payload: string } | null>(null);
  const [sent, setSent] = useState(false);
  const [sending, setSending] = useState(false);
  const [error, setError] = useState(false);
  const [recheck, setRecheck] = useState<object>();
  const lock = useRef(false);
  const question = current?.question;
  const pending =
    question?.asked_at_ms === initial.question.asked_at_ms && !resolution;
  const sameQuestions =
    JSON.stringify(question?.questions) ===
    JSON.stringify(initial.question.questions);
  useEffect(() => {
    if (
      recheck !== undefined &&
      !refreshing &&
      snapshotToken !== undefined &&
      snapshotToken !== recheck
    ) {
      setRecheck(undefined);
      if (pending && sameQuestions) {
        setSent(false);
        setError(false);
      }
    }
  }, [recheck, refreshing, snapshotToken, pending, sameQuestions]);
  const complete = initial.question.questions.every((q) => {
    const answer = answers[q.id];
    return (
      q.type === "multi_select" ||
      (typeof answer === "string" && answer.trim().length > 0)
    );
  });
  const fieldsDisabled = !pending || !sameQuestions || sent || sending;
  useEffect(() => {
    if (initial.question.response_protocol_version !== 2) return;
    if (resolution) clearAskQuestionsDraft(draftKey);
    else saveAskQuestionsDraft(draftKey, {}, comments, drafts);
  }, [
    comments,
    draftKey,
    drafts,
    initial.question.response_protocol_version,
    resolution,
  ]);
  const submit = async () => {
    if (
      lock.current ||
      !pending ||
      !sameQuestions ||
      !complete ||
      sent ||
      refreshing
    )
      return;
    lock.current = true;
    setSending(true);
    setError(false);
    const payload: PendingQuestionAnswer[] = initial.question.questions.map(
      (q) => ({
        id: q.id,
        answer:
          q.type === "yes_no"
            ? answers[q.id] === "Yes"
            : q.type === "multi_select"
              ? Array.isArray(answers[q.id])
                ? answers[q.id]
                : []
              : answers[q.id],
      }),
    );
    try {
      await answerQuestion({
        chat_id: initial.chat_id,
        tool_call_id: initial.question.tool_call_id,
        project_root: initial.project_root,
        asked_at_ms: initial.question.asked_at_ms,
        endpoint_identity: identity,
        client_request_id: uuidv4(),
        answers: payload,
      }).unwrap();
      setSent(true);
    } catch {
      setError(true);
    } finally {
      lock.current = false;
      setSending(false);
    }
  };
  const submitResponse = async (response: QuestionResponse) => {
    if (lock.current || fieldsDisabled || refreshing) return;
    lock.current = true;
    setSending(true);
    setError(false);
    const payload = JSON.stringify(response);
    if (retry.current?.payload !== payload)
      retry.current = { id: uuidv4(), payload };
    try {
      await answerQuestion({
        chat_id: initial.chat_id,
        tool_call_id: initial.question.tool_call_id,
        project_root: initial.project_root,
        asked_at_ms: initial.question.asked_at_ms,
        endpoint_identity: identity,
        client_request_id: retry.current.id,
        response,
      }).unwrap();
      setSent(true);
    } catch {
      setError(true);
    } finally {
      lock.current = false;
      setSending(false);
    }
  };
  const chatLabel = humanizeBuddyIdentifier(initial.chat_id);
  const heading = (
    <>
      <Text as="h3" size="2" weight="medium" className={styles.questionTitle}>
        {chatTitle ?? "Question from an untitled chat"}
      </Text>
      {!chatTitle && (
        <Text
          as="p"
          size="1"
          className={styles.questionMeta}
          title={chatLabel.full}
        >
          {`Chat ${chatLabel.label}`}
        </Text>
      )}
    </>
  );
  const askedCount = initial.question.questions.length;
  const preview = compact
    ? questionPreview(initial.question.questions[0]?.text ?? "")
    : "";
  const compactMeta = [
    chatTitle ? null : `Chat ${chatLabel.label}`,
    askedCount > 1 ? `${askedCount} parts` : null,
  ].filter((part): part is string => part !== null);
  const form = (
    <>
      {initial.question.response_protocol_version === 2 ? (
        <QuestionResponseForm
          questions={initial.question.questions}
          instance={questionKey(initial)}
          drafts={drafts}
          comments={comments}
          onDrafts={setDrafts}
          onComments={setComments}
          disabled={fieldsDisabled || refreshing}
          approval={initial.question.tool_call_id.startsWith("agent-approval:")}
          onSubmit={(response) => void submitResponse(response)}
        />
      ) : (
        initial.question.questions.map((q) => {
          const group = `${initial.chat_id}:${initial.question.tool_call_id}:${q.id}`;
          return (
            <div
              key={q.id}
              role="group"
              aria-labelledby={`${group}:label`}
              className={styles.answerGroup}
              data-disabled={fieldsDisabled ? "true" : undefined}
            >
              <Text
                as="p"
                size="1"
                id={`${group}:label`}
                className={styles.answerLabel}
              >
                {q.text}
              </Text>
              {q.type === "free_text" ? (
                <textarea
                  className={styles.answerInput}
                  aria-label={q.text}
                  disabled={fieldsDisabled}
                  value={typeof answers[q.id] === "string" ? answers[q.id] : ""}
                  onChange={(event) =>
                    setAnswers((a) => ({ ...a, [q.id]: event.target.value }))
                  }
                />
              ) : (
                (q.type === "yes_no" ? ["Yes", "No"] : q.options ?? []).map(
                  (option) => (
                    <label key={option} className={styles.choice}>
                      <input
                        type={q.type === "multi_select" ? "checkbox" : "radio"}
                        name={group}
                        disabled={fieldsDisabled}
                        checked={
                          q.type === "multi_select"
                            ? Array.isArray(answers[q.id]) &&
                              answers[q.id].includes(option)
                            : answers[q.id] === option
                        }
                        onChange={(event) =>
                          setAnswers((a) => {
                            const value = a[q.id];
                            const selected = Array.isArray(value) ? value : [];
                            return {
                              ...a,
                              [q.id]:
                                q.type !== "multi_select"
                                  ? option
                                  : event.target.checked
                                    ? [...selected, option]
                                    : selected.filter(
                                        (value) => value !== option,
                                      ),
                            };
                          })
                        }
                      />
                      {option}
                    </label>
                  ),
                )
              )}
            </div>
          );
        })
      )}
      <div className={styles.actions}>
        {initial.question.response_protocol_version !== 2 && (
          <Button
            size="sm"
            disabled={
              !pending ||
              !sameQuestions ||
              !complete ||
              sent ||
              sending ||
              refreshing
            }
            onClick={() => void submit()}
          >
            {sending ? "Submitting answer…" : "Submit answer"}
          </Button>
        )}
        {sent && !resolution && (
          <Button
            size="sm"
            variant="ghost"
            disabled={refreshing || recheck !== undefined}
            onClick={() => {
              setRecheck(snapshotToken);
              refresh();
            }}
          >
            Recheck before answering again
          </Button>
        )}
        <Button size="sm" variant="ghost" onClick={refresh}>
          Refresh decision status
        </Button>
      </div>
    </>
  );
  const notes = (
    <>
      {sent && !resolution && (
        <Text as="p" size="1" role="status" className={styles.note}>
          Answer queued. Waiting for the chat to confirm; this is not yet
          resolved.
        </Text>
      )}
      {resolution === "answered" && (
        <Text as="p" size="1" role="status" className={styles.note}>
          Answered — confirmed by the chat.
        </Text>
      )}
      {resolution === "cancelled" && (
        <Text as="p" size="1" role="status" className={styles.note}>
          Cancelled in the chat. No answer will be applied.
        </Text>
      )}
      {question &&
        (!sameQuestions ||
          question.asked_at_ms !== initial.question.asked_at_ms) && (
          <Text as="p" size="1" role="alert" className={styles.alert}>
            This question changed. Refresh the question list before answering.
          </Text>
        )}
      {error && (
        <Text as="p" size="1" role="alert" className={styles.alert}>
          The chat hasn&apos;t confirmed this answer. Refresh status before
          retrying.
        </Text>
      )}
    </>
  );
  if (!compact)
    return (
      <li className={styles.question} aria-label="Question">
        {heading}
        {form}
        {notes}
      </li>
    );
  return (
    <li className={styles.question} aria-label="Question">
      <div className={styles.summary}>
        <div className={styles.summaryText}>
          <Text
            as="h3"
            size="2"
            weight="medium"
            id={titleId}
            className={styles.questionTitle}
            title={chatTitle ? undefined : chatLabel.full}
          >
            {chatTitle ?? "Untitled chat"}
          </Text>
          {preview && !open && (
            <Text as="p" size="1" className={styles.preview}>
              {preview}
            </Text>
          )}
          <Text as="p" size="1" className={styles.questionMeta}>
            {compactMeta.map((part) => `${part} · `)}
            <BuddyTimestamp
              value={initial.question.asked_at_ms}
              prefix="Asked"
            />
          </Text>
        </div>
        <Button
          size="sm"
          className={styles.answerToggle}
          variant={open || resolution !== null ? "ghost" : "soft"}
          aria-expanded={open}
          aria-controls={bodyId}
          aria-describedby={titleId}
          onClick={() => setOpen((value) => !value)}
        >
          {open ? "Hide" : resolution !== null ? "Details" : "Answer"}
        </Button>
      </div>
      <div id={bodyId} className={styles.answerBody} hidden={!open}>
        {form}
      </div>
      {notes}
    </li>
  );
}

function Decisions({
  identity,
  hideError,
  compact,
}: {
  identity: string;
  hideError: boolean;
  compact: boolean;
}) {
  const query = useBuddyNativeDecisions();
  const work = useBuddyNativeWork();
  const nativeWork = work.currentData?.body;
  const chatTitles = useMemo(() => {
    const titles = new Map<string, string>();
    if (!nativeWork) return titles;
    for (const session of nativeWork.sessions) {
      const label = session.title.trim();
      if (label.length > 0)
        titles.set(
          chatTitleKey(nativeWork.project_root, session.chat_id),
          label,
        );
    }
    return titles;
  }, [nativeWork]);
  const refetch = query.refetch;
  const [rendered, setRendered] = useState<NativeQuestionView[]>([]);
  const snapshot = query.currentData?.body;
  const failed = Boolean(query.error);
  useEffect(() => {
    if (!snapshot) return;
    setRendered((previous) =>
      mergeNativeQuestions(
        previous.filter((row) => row.project_root === snapshot.project_root),
        snapshot.questions,
      ),
    );
  }, [snapshot]);
  const questions = rendered.filter(
    (question) => !snapshot || question.project_root === snapshot.project_root,
  );
  const truncated = !failed && Boolean(snapshot?.truncated);
  if (!failed && !truncated && questions.length === 0) return null;
  const visibleQuestions = failed || !snapshot ? [] : questions;
  const shown = compact ? COMPACT_VISIBLE_QUESTIONS : 1;
  const head = visibleQuestions.slice(0, shown);
  const rest = visibleQuestions.slice(shown);
  const renderQuestion = (question: NativeQuestionView) => (
    <QuestionForm
      key={`${questionKey(question)}:${JSON.stringify(
        question.question.questions,
      )}`}
      initial={question}
      current={snapshot?.questions.find(
        (row) =>
          row.chat_id === question.chat_id &&
          row.question.tool_call_id === question.question.tool_call_id,
      )}
      resolution={
        snapshot?.recent.find(
          (row) =>
            row.durable &&
            row.chat_id === question.chat_id &&
            row.tool_call_id === question.question.tool_call_id &&
            row.asked_at_ms === question.question.asked_at_ms,
        )?.status ?? null
      }
      refresh={refetch}
      refreshing={query.isFetching}
      snapshotToken={query.currentData}
      identity={identity}
      chatTitle={chatTitles.get(
        chatTitleKey(question.project_root, question.chat_id),
      )}
      compact={compact}
    />
  );
  if (failed && hideError) return null;
  return (
    <BuddySection
      title={BUDDY_TERMS.questions}
      icon={CircleHelp}
      count={visibleQuestions.length > 0 ? visibleQuestions.length : undefined}
      testId="buddy-home-questions"
      action={
        <IconButton
          size="sm"
          variant="ghost"
          icon={RefreshCw}
          aria-label="Refresh questions"
          onClick={refetch}
        />
      }
    >
      {failed && (
        <BuddyErrorCallout
          compact
          thing="questions"
          error={query.error}
          retrying={query.isFetching}
          onRetry={refetch}
        />
      )}
      {truncated && (
        <Text as="p" size="1" className={styles.note}>
          Some chats weren&apos;t checked. Open the remaining chats to see their
          questions.
        </Text>
      )}
      {head.length > 0 && (
        <ul className={styles.questionList}>{head.map(renderQuestion)}</ul>
      )}
      {rest.length > 0 && (
        <BuddyDisclosure
          label={`${rest.length} more question${rest.length === 1 ? "" : "s"}`}
          persistKey="buddy.home.moreQuestions"
        >
          <ul className={styles.questionList}>{rest.map(renderQuestion)}</ul>
        </BuddyDisclosure>
      )}
    </BuddySection>
  );
}

export function BuddyNativeDecisions({
  hideError = false,
  compact = false,
}: {
  hideError?: boolean;
  compact?: boolean;
}) {
  const identity = useAppSelector(buddyOperatorIdentity);
  return (
    <Decisions
      key={identity}
      identity={identity}
      hideError={hideError}
      compact={compact}
    />
  );
}
