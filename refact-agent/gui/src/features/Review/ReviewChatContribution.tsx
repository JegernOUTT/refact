import { useLayoutEffect, useRef, type ReactNode } from "react";
import { Button } from "../../components/ui";
import {
  useGetReviewQuery,
  useGetReviewStackByChatQuery,
  type Review,
} from "../../services/refact/review";
import {
  ReviewDocumentState,
  ReviewRichBlocks,
  RichNavigationContext,
  RichFileNavigationContext,
} from "./ReviewRichBlocks";
import { revealReview } from "./reviewNavigation";
import { useBusConnection } from "../../services/refact/eventBus/store";
import {
  ReviewAuthorityContext,
  ReviewCacheOwnerContext,
  ReviewReadOnlyContext,
  usePinReviewCut,
  useReviewCacheOwner,
  useReviewNativeTargetBlocked,
} from "./readOnly";

type ReviewReference = {
  id: string;
  thread_id: string;
  contribution_id: string;
};
function reference(extra: unknown): ReviewReference | null {
  if (!extra || typeof extra !== "object" || !("review" in extra)) return null;
  const value = extra.review;
  if (
    !value ||
    typeof value !== "object" ||
    !("id" in value) ||
    !("thread_id" in value) ||
    !("contribution_id" in value) ||
    !("blocks" in value)
  )
    return null;
  if (
    typeof value.id !== "string" ||
    !value.id ||
    typeof value.thread_id !== "string" ||
    !value.thread_id ||
    typeof value.contribution_id !== "string" ||
    !value.contribution_id ||
    !Array.isArray(value.blocks) ||
    !value.blocks.length
  )
    return null;
  return {
    id: value.id,
    thread_id: value.thread_id,
    contribution_id: value.contribution_id,
  };
}

// eslint-disable-next-line react-refresh/only-export-components
export function isRichReviewContribution(extra: unknown): boolean {
  return reference(extra) !== null;
}

export function ReviewChatContribution({
  extra,
  chatId,
  fallback,
  onOpenDiscussion,
}: {
  extra: unknown;
  chatId?: string;
  fallback: ReactNode;
  onOpenDiscussion?: (threadId: string) => void;
}) {
  const ref = reference(extra);
  const { status } = useBusConnection();
  const targetBlocked = useReviewNativeTargetBlocked();
  const owner = chatId ?? "";
  const stack = useGetReviewStackByChatQuery(
    { chatId: owner },
    { skip: !ref || !owner || targetBlocked },
  );
  const manifest =
    !stack.isError &&
    (stack.data === null || stack.data?.owner_chat_id === owner)
      ? stack.data
      : undefined;
  const members =
    manifest?.members.filter((member) => member.review_id === ref?.id) ?? [];
  const member = members.at(0);
  const binding =
    ref &&
    manifest !== undefined &&
    members.length <= 1 &&
    (!member ||
      (member.state === "ready" &&
        (manifest?.scope_choice.scope === "whole" ||
          manifest?.scope_choice.selected_member_id === member.id)))
      ? JSON.stringify([
          owner,
          ref.id,
          ref.thread_id,
          ref.contribution_id,
          manifest?.id,
          member?.id,
        ])
      : undefined;
  const admitted = useRef<{ binding: string; review: Review }>();
  const fresh = status === "connected" && !stack.isFetching;
  const observeReview =
    !targetBlocked &&
    binding !== undefined &&
    (fresh || admitted.current?.binding === binding);
  const {
    currentData: review,
    isFetching,
    error,
    refetch,
  } = useGetReviewQuery({ reviewId: ref?.id ?? "" }, { skip: !observeReview });
  const exact =
    review?.id === ref?.id && review?.owner_chat_id === owner
      ? review
      : undefined;
  const exactThread = exact?.threads.find((item) => item.id === ref?.thread_id);
  const exactContribution = exactThread?.contributions.find(
    (item) =>
      item.id === ref?.contribution_id && item.thread_id === exactThread.id,
  );
  const admittedReview =
    admitted.current?.binding === binding
      ? admitted.current?.review
      : undefined;
  const displayReview = exactContribution?.blocks?.length
    ? fresh && !isFetching
      ? exact
      : admittedReview
    : undefined;
  const thread = displayReview?.threads.find(
    (item) => item.id === ref?.thread_id,
  );
  const contribution = thread?.contributions.find(
    (item) => item.id === ref?.contribution_id && item.thread_id === thread.id,
  );
  const canonical =
    observeReview && !error && contribution?.blocks?.length
      ? displayReview
      : undefined;
  useLayoutEffect(() => {
    if (fresh && !isFetching && canonical && binding !== undefined)
      admitted.current = { binding, review: canonical };
    else if (!canonical) admitted.current = undefined;
  }, [binding, canonical, fresh, isFetching]);
  const stackPin = usePinReviewCut(owner, "stack", owner, manifest, false);
  const pin = usePinReviewCut(
    owner,
    undefined,
    ref?.id ?? "",
    canonical,
    false,
    stackPin,
  );
  const cacheOwner = useReviewCacheOwner(
    ref?.id ?? "",
    undefined,
    owner,
    canonical?.id,
    manifest === null ? null : manifest?.id,
    member?.id,
    ref?.thread_id,
    ref?.contribution_id,
  );
  if (!ref || !chatId) return <>{fallback}</>;
  if (!canonical || !thread || !contribution?.blocks?.length)
    return (
      <>
        {fallback}
        {isFetching && <span role="status">Loading Review contribution…</span>}
        {stack.isError && !targetBlocked ? (
          <Button
            size="sm"
            variant="ghost"
            loading={stack.isFetching}
            onClick={stack.refetch}
          >
            Retry Review stack
          </Button>
        ) : error && observeReview ? (
          <Button
            size="sm"
            variant="ghost"
            disabled={!fresh}
            loading={isFetching}
            onClick={() => {
              if (stackPin()) refetch();
            }}
          >
            Retry Review contribution
          </Button>
        ) : null}
      </>
    );
  const candidateId = contribution.context?.candidate_id;
  const historical =
    candidateId != null && candidateId !== canonical.current_candidate_id;
  const applicability = contribution.context?.applicability;
  const noncurrent = applicability != null && applicability !== "current";
  const openDiscussion = () => {
    if (onOpenDiscussion) onOpenDiscussion(thread.id);
    else revealReview({ reviewId: canonical.id, threadId: thread.id });
  };
  return (
    <ReviewAuthorityContext.Provider value={pin}>
      <ReviewCacheOwnerContext.Provider value={cacheOwner}>
        <ReviewReadOnlyContext.Provider value={!fresh || isFetching}>
          <ReviewDocumentState key={binding}>
            <RichNavigationContext.Provider
              value={(anchor) =>
                revealReview({ reviewId: canonical.id, anchor })
              }
            >
              <RichFileNavigationContext.Provider
                value={(candidateId, path) =>
                  revealReview({ reviewId: canonical.id, candidateId, path })
                }
              >
                {(historical || noncurrent) && (
                  <p role="status">
                    {historical
                      ? "Historical candidate"
                      : "Review contribution"}
                    {noncurrent ? ` · ${applicability.replace(/_/g, " ")}` : ""}
                  </p>
                )}
                <button type="button" onClick={openDiscussion}>
                  Open discussion
                </button>
                <ReviewRichBlocks
                  review={canonical}
                  blocks={contribution.blocks}
                  body={contribution.body}
                  bindingKey={`${canonical.id}:${contribution.id}`}
                />
              </RichFileNavigationContext.Provider>
            </RichNavigationContext.Provider>
          </ReviewDocumentState>
        </ReviewReadOnlyContext.Provider>
      </ReviewCacheOwnerContext.Provider>
    </ReviewAuthorityContext.Provider>
  );
}
