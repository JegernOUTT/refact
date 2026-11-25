import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { RefreshCw } from "lucide-react";

import { Button, IconButton, LoadingState, Tooltip } from "../../components/ui";
import {
  reviewErrorMessage,
  useGetReviewQuery,
  reviewApi,
  useRefreshReviewStackMutation,
  type Review,
  type StackManifest,
  type ReviewStackCumulative,
} from "../../services/refact/review";
import { ReviewCanvas, StackHeaderContext } from "./ReviewCanvas";
import { ReviewHeader } from "./ReviewHeader";
import {
  ReviewAuthorityContext,
  ReviewCacheOwnerContext,
  ReviewReadOnlyContext,
  usePinReviewCut,
  useReviewCacheArgs,
  useReviewCacheOwner,
  useReviewReadSubscription,
} from "./readOnly";
import { isStaleReviewRead } from "./reviewAdmission";
import { ReviewStackNavigator } from "./ReviewStackNavigator";
import { DiffEditorsHost } from "../Workspace/GitPanel/diff/DiffEditorsHost";
import { newRequestKey, shortOid } from "./model";
import styles from "./ReviewStackSurface.module.css";

function CumulativeFile({
  chatId,
  memberId,
  comparison,
  path,
}: {
  chatId: string;
  memberId: string;
  comparison: ReviewStackCumulative;
  path: string;
}) {
  const queryArgs = useMemo(
    () => ({
      chatId,
      memberId,
      path,
      stackRevision: comparison.stack_revision,
    }),
    [chatId, memberId, path, comparison.stack_revision],
  );
  const args = useReviewCacheArgs(queryArgs);
  const endpoint = reviewApi.endpoints.getReviewStackCumulativeFile;
  const { currentData, error } = endpoint.useQueryState(args, {
    skip: args.cacheOwner === undefined,
  });
  const staleRead = isStaleReviewRead(error);
  useReviewReadSubscription(endpoint, args, true, error);
  if (!currentData)
    return error && !staleRead ? (
      <p role="alert">{reviewErrorMessage(error)}</p>
    ) : (
      <LoadingState label="Loading stack comparison" />
    );
  const { base, head } = currentData;
  if (base.kind === "binary" || head.kind === "binary")
    return <p>Binary content cannot be shown as a text diff.</p>;
  return (
    <DiffEditorsHost
      mode="side-by-side"
      left={base.kind === "text" ? base.text : ""}
      right={head.kind === "text" ? head.text : ""}
      languagePath={path}
      leftLabel={`Stack base ${shortOid(comparison.candidate.base_oid)}`}
      rightLabel={`Stack head ${shortOid(comparison.candidate.head_oid)}`}
      collapseUnchanged={false}
      onController={() => undefined}
    />
  );
}

function CumulativeView({
  chatId,
  memberId,
  stack,
}: {
  chatId: string;
  memberId: string;
  stack: StackManifest;
}) {
  const queryArgs = useMemo(
    () => ({ chatId, memberId, stackRevision: stack.revision }),
    [chatId, memberId, stack.revision],
  );
  const args = useReviewCacheArgs(queryArgs);
  const endpoint = reviewApi.endpoints.getReviewStackCumulative;
  const { currentData, error } = endpoint.useQueryState(args, {
    skip: args.cacheOwner === undefined,
  });
  const staleRead = isStaleReviewRead(error);
  useReviewReadSubscription(endpoint, args, true, error);
  const [selectedPath, setSelectedPath] = useState<string | null>(null);
  if (!currentData && error && !staleRead)
    return (
      <p className={styles.message} role="alert">
        {reviewErrorMessage(error)}
      </p>
    );
  if (!currentData) return <LoadingState label="Loading stack comparison" />;
  if (currentData.stack_revision !== stack.revision)
    return (
      <p className={styles.message} role="status">
        The stack changed. Refresh the comparison before inspecting it.
      </p>
    );
  const files = currentData.candidate.files.filter(
    (file) =>
      file.base?.digest !== file.head?.digest ||
      file.base_mode !== file.head_mode,
  );
  const path = files.some((file) => file.path === selectedPath)
    ? selectedPath
    : files.at(0)?.path ?? null;
  return (
    <section
      className={styles.comparison}
      aria-label="Cumulative stack comparison"
    >
      <p className={styles.notice}>
        Combined stack comparison · {shortOid(currentData.candidate.base_oid)} →{" "}
        {shortOid(currentData.candidate.head_oid)} · read-only. Discussions
        belong to each branch’s parent-relative review.
      </p>
      <div className={styles.files}>
        <nav aria-label="Stack comparison files" className={styles.fileList}>
          {files.map((file) => (
            <button
              type="button"
              className={styles.file}
              aria-current={file.path === path}
              key={file.path}
              title={file.path}
              onClick={() => setSelectedPath(file.path)}
            >
              {file.path.split("/").at(-1)}
            </button>
          ))}
        </nav>
        <div className={styles.diff}>
          {path ? (
            <CumulativeFile
              key={`${currentData.comparison_id}:${path}`}
              chatId={chatId}
              memberId={memberId}
              comparison={currentData}
              path={path}
            />
          ) : (
            <p className={styles.message}>
              No changes in this stack comparison.
            </p>
          )}
        </div>
      </div>
    </section>
  );
}

function MemberView({
  chatId,
  reviewId,
  stale,
  active,
  stackPin,
  stackId,
  memberId,
}: {
  chatId: string;
  reviewId: string | null;
  stale: boolean;
  active: boolean;
  stackPin: ReturnType<typeof usePinReviewCut>;
  stackId: string;
  memberId: string;
}) {
  const { data, error, isFetching, refetch } = useGetReviewQuery(
    { reviewId: reviewId ?? "" },
    { skip: reviewId === null },
  );
  const available =
    data?.id === reviewId && data.owner_chat_id === chatId ? data : undefined;
  const pin = usePinReviewCut(
    chatId,
    undefined,
    reviewId ?? "",
    available,
    true,
    stackPin,
  );
  const cacheOwner = useReviewCacheOwner(
    reviewId ?? "",
    undefined,
    chatId,
    available?.id,
    stackId,
    memberId,
  );
  if (reviewId === null)
    return (
      <p className={styles.message}>
        This branch is in the review scope but has not been captured yet. Ask
        the owning chat to capture its pinned comparison.
      </p>
    );
  if (!available)
    return error ? (
      <div className={styles.notice} role="alert">
        <span>{reviewErrorMessage(error)}</span>
        <Button
          type="button"
          size="sm"
          variant="ghost"
          loading={isFetching}
          onClick={refetch}
        >
          Retry branch review
        </Button>
      </div>
    ) : (
      <LoadingState label="Loading branch review" />
    );
  return (
    <>
      {isFetching && (
        <p className={styles.notice} role="status">
          Waiting for a fresh branch review. Showing its last loaded review
          read-only.
        </p>
      )}
      <ReviewAuthorityContext.Provider value={pin}>
        <ReviewCacheOwnerContext.Provider value={cacheOwner}>
          <ReviewReadOnlyContext.Provider
            value={stale || isFetching || error !== undefined}
          >
            <ReviewCanvas
              key={available.id}
              review={available}
              active={active}
            />
          </ReviewReadOnlyContext.Provider>
        </ReviewCacheOwnerContext.Provider>
      </ReviewAuthorityContext.Provider>
    </>
  );
}

export function ReviewStackSurface({
  chatId,
  stack,
  review,
  stale,
  reviewStale = false,
  stackCut = stack ?? undefined,
}: {
  chatId: string;
  stack: StackManifest | null;
  review: Review | null;
  stale: boolean;
  reviewStale?: boolean;
  stackCut?: StackManifest | null;
}) {
  const [chosenMember, setChosenMember] = useState<string | null>(null);
  const selected = useRef<{
    chatId: string;
    stackId: string;
    memberId: string | null;
  }>();
  const [pendingNavigation, setPendingNavigation] = useState<{
    token: number;
    detail: unknown;
  }>();
  const [visitedMembers, setVisitedMembers] = useState<string[]>([]);
  const [comparison, setComparison] = useState<"parent" | "cumulative">(
    "parent",
  );
  const [refresh, refreshState] = useRefreshReviewStackMutation();
  const stackPin = usePinReviewCut(chatId, "stack", chatId, stackCut, true);
  const chatPin = usePinReviewCut(
    chatId,
    "chat",
    chatId,
    review ?? undefined,
    true,
    stackPin,
  );
  const chatCacheOwner = useReviewCacheOwner(
    chatId,
    "chat",
    chatId,
    stackCut === null ? review?.id : undefined,
    null,
  );
  useEffect(() => {
    const receive = (event: Event) => {
      if (!(event instanceof CustomEvent)) return;
      const detail: unknown = event.detail;
      if (
        typeof detail !== "object" ||
        detail === null ||
        !("reviewId" in detail) ||
        typeof detail.reviewId !== "string"
      )
        return;
      const member = stack?.members.find(
        (item) => item.review_id === detail.reviewId,
      );
      if (!member || member.state !== "ready") return;
      if (
        stack?.scope_choice.scope === "single" &&
        stack.scope_choice.selected_member_id !== member.id
      )
        return;
      setPendingNavigation({ token: Date.now(), detail });
      setVisitedMembers((current) =>
        Array.from(new Set([...current, member.id])),
      );
      setChosenMember(member.id);
      setComparison("parent");
    };
    window.addEventListener("refact:review-reveal", receive);
    return () => window.removeEventListener("refact:review-reveal", receive);
  }, [stack]);
  const inScope =
    stack?.members.filter(
      (member) =>
        member.state !== "removed" &&
        (stack.scope_choice.scope === "whole" ||
          member.id === stack.scope_choice.selected_member_id),
    ) ?? [];
  const previousMember =
    selected.current?.chatId === chatId &&
    selected.current.stackId === stack?.id
      ? selected.current.memberId
      : null;
  const memberId =
    [
      chosenMember,
      inScope.find((member) => member.review_id === review?.id)?.id,
      previousMember,
      stack?.scope_choice.selected_member_id,
    ].find((id) => inScope.some((member) => member.id === id)) ?? null;
  const stackId = stack?.id;
  const selectedReady = inScope.some(
    (member) => member.id === memberId && member.state === "ready",
  );
  const cumulativeCacheOwner = useReviewCacheOwner(
    chatId,
    "stack",
    chatId,
    selectedReady ? stackId : undefined,
    undefined,
    memberId ?? undefined,
  );
  useLayoutEffect(() => {
    selected.current = stackId ? { chatId, stackId, memberId } : undefined;
  }, [chatId, stackId, memberId]);
  if (!stack)
    return review ? (
      <ReviewAuthorityContext.Provider value={chatPin}>
        <ReviewCacheOwnerContext.Provider value={chatCacheOwner}>
          <ReviewReadOnlyContext.Provider value={stale || reviewStale}>
            <ReviewCanvas key={review.id} review={review} />
          </ReviewReadOnlyContext.Provider>
        </ReviewCacheOwnerContext.Provider>
      </ReviewAuthorityContext.Provider>
    ) : null;
  const recorded = stack.members.some(
    (member) => member.reason?.startsWith("entry:recorded_comparisons:"),
  );
  const effectiveComparison = recorded ? "parent" : comparison;
  const stackControls = (
    <div className={styles.navigation}>
      <ReviewStackNavigator
        stack={stack}
        selectedMemberId={memberId}
        activeReviewId={review?.id}
        onSelect={(id) => {
          setVisitedMembers((ids) =>
            Array.from(new Set([...ids, memberId ?? id, id])),
          );
          setChosenMember(id);
          setComparison("parent");
        }}
        comparison={effectiveComparison}
        onComparisonChange={(value) =>
          setComparison(
            !recorded && stack.scope_choice.scope === "whole"
              ? value
              : "parent",
          )
        }
      />
      {!recorded && (
        <Tooltip>
          <Tooltip.Trigger asChild>
            <IconButton
              icon={RefreshCw}
              aria-label="Refresh stack refs"
              size="sm"
              variant="ghost"
              disabled={stale || refreshState.isLoading}
              title="Refresh local stack refs"
              loading={refreshState.isLoading}
              onClick={() => {
                if (stale || !stackPin()) return;
                void refresh({
                  chatId,
                  expected_revision: stack.revision,
                  request_key: newRequestKey(),
                });
              }}
            />
          </Tooltip.Trigger>
          <Tooltip.Content>Refresh local stack refs</Tooltip.Content>
        </Tooltip>
      )}
    </div>
  );
  const status = stack.scope_choice.scope === "single" && (
    <span>Only this PR is in scope</span>
  );
  return (
    <ReviewAuthorityContext.Provider value={stackPin}>
      <ReviewReadOnlyContext.Provider value={stale}>
        <StackHeaderContext.Provider
          value={{ controls: null, status: null, pending: pendingNavigation }}
        >
          <div className={styles.surface}>
            <ReviewHeader
              stackControls={stackControls}
              identity="Stack review"
              status={status}
            />
            {refreshState.error && (
              <p className={styles.notice} role="alert">
                {reviewErrorMessage(refreshState.error)}
              </p>
            )}
            {memberId &&
              selectedReady &&
              effectiveComparison === "cumulative" &&
              stack.scope_choice.scope === "whole" && (
                <ReviewCacheOwnerContext.Provider value={cumulativeCacheOwner}>
                  <CumulativeView
                    key={memberId}
                    chatId={chatId}
                    memberId={memberId}
                    stack={stack}
                  />
                </ReviewCacheOwnerContext.Provider>
              )}
            {Array.from(
              new Set([...visitedMembers, ...(memberId ? [memberId] : [])]),
            )
              .flatMap((id) => inScope.filter((member) => member.id === id))
              .map(({ id, review_id, state }) => (
                <div
                  key={id}
                  className={styles.memberPane}
                  hidden={
                    id !== memberId ||
                    (selectedReady && effectiveComparison === "cumulative")
                  }
                >
                  {state === "ready" ? (
                    <MemberView
                      chatId={chatId}
                      reviewId={review_id}
                      stale={stale}
                      active={
                        id === memberId && effectiveComparison === "parent"
                      }
                      stackPin={stackPin}
                      stackId={stack.id}
                      memberId={id}
                    />
                  ) : (
                    <p className={styles.message} role="status">
                      This branch is not ready for review.
                    </p>
                  )}
                </div>
              ))}
          </div>
        </StackHeaderContext.Provider>
      </ReviewReadOnlyContext.Provider>
    </ReviewAuthorityContext.Provider>
  );
}
