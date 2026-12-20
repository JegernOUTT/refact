import {
  useEffect,
  useCallback,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
  type ReactNode,
} from "react";

import { Button, SegmentedControl } from "../../components/ui";
import {
  ArtifactPolicyProvider,
  type ArtifactPolicy,
} from "../../components/Markdown/ArtifactPolicyContext";
import {
  reviewErrorMessage,
  useGetReviewByChatQuery,
  useGetReviewStackByChatQuery,
  type Review,
} from "../../services/refact/review";
import { canSubscribe } from "../../services/refact/eventBus/account";
import { useBusConnection } from "../../services/refact/eventBus/store";
import { useAppSelector } from "../../hooks";
import { isLocalDraftChatId } from "../Chat/Thread/draftSettings";
import {
  selectRuntimeById,
  selectThreadModeById,
} from "../Chat/Thread/selectors";
import {
  ReviewSurfaceActiveContext,
  ReviewAcceptedNavigationContext,
} from "./ReviewCanvas";
import { ReviewStackSurface } from "./ReviewStackSurface";
import { useReviewNativeTargetBlocked } from "./readOnly";
import styles from "./Review.module.css";
import { ReviewSplitHandle } from "./ReviewSplitHandle";
import splitStyles from "./ReviewSplitHandle.module.css";

export type ReviewChatSurfaceProps = {
  chatId: string;
  children: ReactNode;
};

const MIN_CHAT_WIDTH = 272;
const MAX_DEFAULT_CHAT_WIDTH = 460;
const REVIEW_ARTIFACT_POLICY: ArtifactPolicy = {
  mode: "review-seamless",
};

/**
 * The chat stays in the same tree position whether or not a review exists,
 * so a review appearing, refreshing or failing never remounts it.
 */
export function ReviewChatSurface({
  chatId,
  children,
}: ReviewChatSurfaceProps) {
  const containerRef = useRef<HTMLDivElement>(null);
  const chatSlotId = useId();
  const canvasSlotId = useId();
  const [focusedSurface, setFocusedSurface] = useState("chat");
  const [containerWidth, setContainerWidth] = useState(0);
  const [chosenChatWidth, setChatWidth] = useState<number | null>(null);
  useEffect(() => {
    const element = containerRef.current;
    if (!element || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver((entries) => {
      setContainerWidth(entries[0].contentRect.width);
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  const ready = useAppSelector(
    (state) => selectRuntimeById(state, chatId)?.snapshot_received ?? false,
  );
  const { status } = useBusConnection();
  const targetBlocked = useReviewNativeTargetBlocked();
  const skip = isLocalDraftChatId(chatId);
  const reviewQuery = useGetReviewByChatQuery({ chatId }, { skip });
  const mode = useAppSelector((state) => selectThreadModeById(state, chatId));
  const stackQuery = useGetReviewStackByChatQuery({ chatId }, { skip });
  const stack =
    stackQuery.data?.owner_chat_id === chatId ? stackQuery.data : null;
  const stackCut = stackQuery.data === null ? null : stack ?? undefined;
  const ownReview =
    !reviewQuery.isError && reviewQuery.data?.owner_chat_id === chatId
      ? reviewQuery.data
      : null;
  const admittedStandalone = useRef<Review | null>(null);
  const standaloneFresh =
    stackCut === null &&
    status === "connected" &&
    !stackQuery.isFetching &&
    !reviewQuery.isFetching;
  const retainedStandalone =
    stackCut === null &&
    ownReview !== null &&
    admittedStandalone.current?.id === ownReview.id &&
    admittedStandalone.current.owner_chat_id === chatId
      ? admittedStandalone.current
      : null;
  useLayoutEffect(() => {
    if (standaloneFresh) admittedStandalone.current = ownReview;
    else admittedStandalone.current = retainedStandalone;
  }, [ownReview, retainedStandalone, standaloneFresh]);
  const review =
    stack !== null || standaloneFresh ? ownReview : retainedStandalone;
  // The canvas does not wait for the chat transcript; it stays read-only until it arrives.
  const stale = !ready || status !== "connected";
  const stackStale =
    stale ||
    stackQuery.isFetching ||
    (stack === null && stackQuery.data !== null);
  const hasWorkspace = !targetBlocked && (review !== null || stack !== null);
  const reviewError = reviewQuery.error;
  const stackError = stackQuery.error;
  const showReviewError =
    reviewError !== undefined &&
    !("code" in reviewError && reviewError.code === "revoked");
  const showStackError =
    stackError !== undefined &&
    !("code" in stackError && stackError.code === "revoked");
  const hasError =
    targetBlocked || (ready && (showReviewError || showStackError));
  const refreshingWorkspace =
    stackQuery.isFetching || (stack === null && reviewQuery.isFetching);
  const narrow = containerWidth > 0 && containerWidth <= 680;
  const resizable = hasWorkspace && !narrow && containerWidth > 0;
  const acceptNavigation = useCallback(
    (reviewId: string) => {
      if (
        reviewId !== review?.id &&
        !stack?.members.some(
          (member) =>
            member.review_id === reviewId &&
            member.state === "ready" &&
            (stack.scope_choice.scope !== "single" ||
              stack.scope_choice.selected_member_id === member.id),
        )
      )
        return;
      setFocusedSurface("canvas");
    },
    [review?.id, stack],
  );
  const maxWidth = Math.max(MIN_CHAT_WIDTH, containerWidth - 400);
  const chatWidth =
    chosenChatWidth ??
    Math.min(MAX_DEFAULT_CHAT_WIDTH, Math.round(containerWidth * 0.3));
  const width = Math.min(maxWidth, Math.max(MIN_CHAT_WIDTH, chatWidth));
  const splitStyle = { "--review-chat-width": `${width}px` } as CSSProperties;

  return (
    <div className={styles.surfaceContainer} ref={containerRef}>
      {hasWorkspace && narrow && (
        <div className={styles.focusSwitch}>
          <SegmentedControl
            aria-label="Review surface"
            aria-controls={`${chatSlotId} ${canvasSlotId}`}
            value={focusedSurface}
            onValueChange={setFocusedSurface}
            options={[
              { value: "chat", label: "Chat" },
              {
                value: "canvas",
                label: "Canvas",
              },
            ]}
          />
        </div>
      )}
      <div
        className={`${styles.surface} ${
          resizable ? splitStyles.resizable : ""
        }`}
        data-review={hasWorkspace}
        data-narrow={narrow}
        style={resizable ? splitStyle : undefined}
      >
        <div
          className={styles.chatSlot}
          id={chatSlotId}
          hidden={hasWorkspace && narrow && focusedSurface !== "chat"}
        >
          {!hasWorkspace &&
            mode === "review" &&
            canSubscribe("review.status") && (
              <p className={styles.orientation}>
                Describe what to review (a branch, commit range or your current
                changes) and the review canvas opens here once a candidate is
                captured.
              </p>
            )}
          {children}
        </div>
        {resizable && (
          <ReviewSplitHandle
            value={width}
            min={MIN_CHAT_WIDTH}
            max={maxWidth}
            onChange={setChatWidth}
            controls={chatSlotId}
          />
        )}
        {(hasWorkspace || hasError) && (
          <div
            className={styles.canvasSlot}
            id={canvasSlotId}
            hidden={hasWorkspace && narrow && focusedSurface !== "canvas"}
          >
            {hasWorkspace &&
              (status === "reconnecting" || refreshingWorkspace) && (
                <p className={styles.notice} role="status">
                  Waiting for a fresh Review snapshot. Showing the last loaded
                  state read-only.
                </p>
              )}
            {targetBlocked && (
              <p className={styles.notice} role="alert">
                Review cannot verify the changed IDE connection. Reopen the IDE
                chat view to establish a new connection.
              </p>
            )}
            {!targetBlocked && showReviewError && (
              <div className={styles.notice} role="alert">
                <span className={styles.grow}>
                  Review unavailable: {reviewErrorMessage(reviewError)}.
                </span>
                <Button
                  type="button"
                  size="sm"
                  variant="ghost"
                  loading={reviewQuery.isFetching}
                  onClick={reviewQuery.refetch}
                >
                  Retry
                </Button>
              </div>
            )}
            {!targetBlocked && showStackError && (
              <div className={styles.notice} role="alert">
                <span className={styles.grow}>
                  Stack unavailable: {reviewErrorMessage(stackError)}.
                </span>
                <Button
                  type="button"
                  size="sm"
                  variant="ghost"
                  loading={stackQuery.isFetching}
                  onClick={stackQuery.refetch}
                >
                  Retry stack
                </Button>
              </div>
            )}
            {!targetBlocked && (
              <ArtifactPolicyProvider value={REVIEW_ARTIFACT_POLICY}>
                <ReviewAcceptedNavigationContext.Provider
                  value={acceptNavigation}
                >
                  <ReviewSurfaceActiveContext.Provider
                    value={!narrow || focusedSurface === "canvas"}
                  >
                    <ReviewStackSurface
                      chatId={chatId}
                      stack={stack}
                      review={review}
                      stale={stackStale}
                      reviewStale={
                        reviewQuery.isFetching || reviewQuery.isError
                      }
                      stackCut={stackCut}
                    />
                  </ReviewSurfaceActiveContext.Provider>
                </ReviewAcceptedNavigationContext.Provider>
              </ArtifactPolicyProvider>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
