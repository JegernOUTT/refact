import {
  createContext,
  useContext,
  useEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  ChevronUp,
  ChevronDown,
  Columns2,
  MessageSquarePlus,
} from "lucide-react";

import {
  Badge,
  Button,
  IconButton,
  Tooltip,
  SegmentedControl,
  Select,
} from "../../components/ui";
import {
  buildMutation,
  isReviewConflict,
  isAnchor,
  reviewErrorMessage,
  reviewApi,
  useMutateReviewMutation,
  useReportReviewSelectionMutation,
  useResolveAnchorMutation,
  useLazyGetReviewHandoffQuery,
  type Anchor,
  type Evidence,
  type DocumentTarget,
  type Review,
  type ReviewThread,
} from "../../services/refact/review";
import { useInlineDiscussions } from "./diff/useInlineDiscussions";
import { Drawer, SourcesAndEvidence, WorkerActivity } from "./ReviewDrawers";
import { ReviewFileDiff } from "./ReviewFileDiff";
import { ReviewDocument } from "./ReviewDocument";
import { ReviewHeader } from "./ReviewHeader";
import {
  ReviewDocumentState,
  RichDiscussionContext,
  RichNavigationContext,
  RichFileNavigationContext,
} from "./ReviewRichBlocks";
import { ThreadCard, ReviewObjects } from "./ReviewObjects";
import { ReviewDiffControls, ReviewToolbar } from "./ReviewToolbar";
import { ReviewHandoff } from "./ReviewHandoff";
import { ReviewFindings } from "./ReviewFindings";
import { ReviewDiscussion } from "./ReviewDiscussion";
import { ReviewRemoteContext, useReviewRemote } from "./ReviewRemote";
import type { DiffPosition, RevealRequest } from "./diff/ReviewDiffEditors";
import type { LineRange } from "./diff/reviewHighlights";
import { FILE_STATUS_LETTER, formatTime, isRunActive, label } from "./labels";
import {
  diffPanes,
  groupReviewFiles,
  findCandidate,
  firstAnchorOf,
  objectAnchor,
  paneFor,
  newRequestKey,
  distinctCandidates,
  previousCandidate,
  reattachOperation,
  reviewFiles,
  shortOid,
  stalledTargets,
  type PaneId,
  type ReviewFileEntry,
  type StalledTarget,
} from "./model";
import {
  initialViewState,
  reviewViewReducer,
  tourStepPath,
  viewedCandidateId,
  type ReviewTab,
} from "./viewState";
import {
  useReviewAuthority,
  useReviewCacheArgs,
  useReviewReadOnly,
  useReviewReadSubscription,
} from "./readOnly";
import styles from "./Review.module.css";

type Selection = { pane: PaneId; range: LineRange } | null;

export const StackHeaderContext = createContext<{
  controls: ReactNode;
  status: ReactNode;
  pending?: { token: number; detail: unknown };
} | null>(null);

export const ReviewSurfaceActiveContext = createContext(true);
export const ReviewAcceptedNavigationContext = createContext<
  (reviewId: string) => void
>(() => undefined);

const SELECTION_REPORT_DELAY_MS = 400;
const TABS: ReviewTab[] = ["tour", "files", "findings", "discussion"];

function targetLink(reference: string): { href: string; label: string } | null {
  try {
    const url = new URL(reference);
    if (url.protocol !== "https:" && url.protocol !== "http:") return null;
    const last = url.pathname.split("/").filter(Boolean).at(-1);
    return {
      href: url.href,
      label: `${url.hostname}${last && /^\d+$/.test(last) ? ` #${last}` : ""}`,
    };
  } catch {
    return null;
  }
}

function ReviewFileItem({
  file: f,
  selected,
  onSelect,
}: {
  file: ReviewFileEntry;
  selected: boolean;
  onSelect: (path: string) => void;
}) {
  return (
    <li>
      <button
        type="button"
        className={styles.navItem}
        aria-current={selected}
        aria-label={f.path}
        title={f.path}
        onClick={() => onSelect(f.path)}
      >
        <span
          className={styles.statusLetter}
          data-status={f.status}
          aria-label={label(f.status)}
        >
          {FILE_STATUS_LETTER[f.status]}
        </span>
        <span className={styles.fileIdentity}>
          <span className={styles.fileBasename}>
            {f.path.split("/").at(-1)}
          </span>
          {f.path.includes("/") && (
            <span className={styles.fileParent}>
              {f.path.split("/").length > 3 ? "…/" : ""}
              {f.path.split("/").slice(-3, -1).join("/")}
            </span>
          )}
        </span>
        {f.findingCount > 0 && (
          <Badge tone="warning" size="xs">
            {f.findingCount}
          </Badge>
        )}
        {f.threadCount > 0 && (
          <Badge tone="accent" size="xs">
            {f.threadCount}
          </Badge>
        )}
      </button>
    </li>
  );
}

export function ReviewCanvas({
  review: loaded,
  active: memberActive = true,
}: {
  review: Review;
  active?: boolean;
}) {
  const acceptNavigation = useContext(ReviewAcceptedNavigationContext);
  const navigationToggleRef = useRef<HTMLDivElement>(null);
  const closeNavigation = () => {
    const toggle = navigationToggleRef.current;
    if (
      toggle &&
      toggle.parentElement?.contains(document.activeElement) &&
      getComputedStyle(toggle).display !== "none"
    )
      toggle.querySelector("button")?.focus();
    setNavigationOpen(false);
  };
  const surfaceActive = useContext(ReviewSurfaceActiveContext);
  const active = memberActive && surfaceActive;
  const [navigationOpen, setNavigationOpen] = useState(false);
  const navigationId = `review-${loaded.id}-navigation`;
  const [view, dispatch] = useReducer(reviewViewReducer, {
    ...initialViewState,
    navTab: "tour",
  });
  // The polled review lists changed and referenced files; browsing unchanged ones loads the rest.
  const browsedId = viewedCandidateId(loaded, view);
  const fileListQueryArgs = useMemo(
    () => ({ reviewId: loaded.id, candidateId: browsedId ?? "" }),
    [loaded.id, browsedId],
  );
  const fileListArgs = useReviewCacheArgs(fileListQueryArgs);
  const fileList = reviewApi.endpoints.getReviewCandidateFiles;
  const showUnchanged = view.showUnchanged && browsedId !== null;
  const { currentData: everyFile, error: fileListError } =
    fileList.useQueryState(fileListArgs, {
      skip: !showUnchanged || fileListArgs.cacheOwner === undefined,
    });
  useReviewReadSubscription(
    fileList,
    fileListArgs,
    showUnchanged,
    fileListError,
  );
  const review = useMemo(
    () =>
      everyFile
        ? {
            ...loaded,
            candidates: loaded.candidates.map((item) =>
              item.id === browsedId ? { ...item, files: everyFile } : item,
            ),
          }
        : loaded,
    [loaded, everyFile, browsedId],
  );
  const readOnly = useReviewReadOnly();
  const pin = useReviewAuthority();
  const remote = useReviewRemote(review.id);
  const stackHeader = useContext(StackHeaderContext);
  const [documentTarget, setDocumentTarget] = useState<{
    target: DocumentTarget;
    token: number;
    threadId?: string;
  }>();
  const consumedNavigation = useRef<unknown>(null);
  const pendingNavigation = useRef<unknown>(null);
  const [selection, setSelection] = useState<Selection>(null);
  const [layoutChosen, setLayoutChosen] = useState(false);
  const canvasRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || layoutChosen || typeof ResizeObserver === "undefined")
      return;
    const observer = new ResizeObserver(([entry]) => {
      const width = entry.contentRect.width;
      if (width <= 0) return;
      dispatch({
        type: "set_diff_mode",
        diffMode: width <= 900 ? "unified" : "side-by-side",
      });
    });
    observer.observe(canvas);
    return () => observer.disconnect();
  }, [layoutChosen]);
  const [draftAnchors, setDraftAnchors] = useState<Anchor[]>([]);
  const draftFocus = useRef(new WeakMap<Anchor, boolean>());
  const setDraftAnchor = (anchor: Anchor) =>
    setDraftAnchors((current) =>
      current.some(
        (a) => JSON.stringify(a.position) === JSON.stringify(anchor.position),
      )
        ? current
        : [...current, anchor],
    );
  const [reattach, setReattach] = useState<StalledTarget | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [reveal, setReveal] = useState<RevealRequest | null>(null);
  const revealToken = useRef(0);
  const diffPositions = useRef(new Map<string, DiffPosition>());
  const revealedObject = useRef<string | null>(null);

  const [resolveAnchor, resolveState] = useResolveAnchorMutation();
  const [mutateReview, mutateState] = useMutateReviewMutation();
  const [reportSelection] = useReportReviewSelectionMutation();
  const [loadHandoff] = useLazyGetReviewHandoffQuery();
  const handoffArgs = useReviewCacheArgs({ reviewId: review.id });

  const candidateId = viewedCandidateId(review, view);
  const candidate = findCandidate(review, candidateId);
  const isHistorical =
    candidate !== null && candidate.id !== review.current_candidate_id;
  const previous = candidate ? previousCandidate(review, candidate.id) : null;
  const panes = useMemo(
    () => (candidate ? diffPanes(candidate, previous, view.compare) : null),
    [candidate, previous, view.compare],
  );
  const selectionSource = selection && panes ? panes[selection.pane] : null;
  const candidates = distinctCandidates(review, candidate?.id ?? null);
  const reference = review.target_reference;
  const link = reference ? targetLink(reference) : null;

  const files = useMemo(
    () =>
      candidate
        ? reviewFiles(review, candidate, view.compare, view.showUnchanged)
        : [],
    [review, candidate, view.compare, view.showUnchanged],
  );
  const { changed, unchanged } = useMemo(
    () => groupReviewFiles(files),
    [files],
  );
  const selectFile = (path: string) => {
    closeNavigation();
    dispatch({ type: "select_file", path });
  };
  const path =
    view.path &&
    (files.some((f) => f.path === view.path) ||
      candidate?.files.some((f) => f.path === view.path))
      ? view.path
      : files.at(0)?.path ?? null;

  const commentThreads = useMemo(
    () =>
      [...review.threads].sort((a, b) => {
        const created = (thread: typeof a) =>
          Math.min(...thread.contributions.map((c) => c.created_at_ms));
        return created(a) - created(b) || a.id.localeCompare(b.id);
      }),
    [review.threads],
  );
  const commentIndex = commentThreads.findIndex(
    (thread) => thread.id === view.activeObjectId,
  );
  const [unlocatedThreadId, setUnlocatedThreadId] = useState<string | null>(
    null,
  );
  const unlocatedThread = review.threads.find(
    (thread) => thread.id === unlocatedThreadId,
  );
  const navigateComment = (direction: number) => {
    const index =
      commentIndex < 0
        ? direction > 0
          ? 0
          : commentThreads.length - 1
        : commentIndex + direction;
    if (index < 0 || index >= commentThreads.length) return;
    showThread(commentThreads[index]);
  };
  const showThread = (thread: ReviewThread, keepTab = false) => {
    if (thread.target) {
      window.dispatchEvent(
        new CustomEvent("refact:review-reveal", {
          detail: { reviewId: review.id, threadId: thread.id },
        }),
      );
      return;
    }
    const anchor = thread.anchors.find((item) => item.status === "current");
    if (anchor) {
      setUnlocatedThreadId(null);
      revealExactAnchor(anchor);
    } else if (!keepTab) {
      dispatch({ type: "set_nav_tab", tab: "files" });
      setUnlocatedThreadId(thread.id);
      setReveal(null);
    }
    dispatch({ type: "focus_object", objectId: thread.id, path: null });
  };
  const showObject = (objectId: string) => {
    const anchor = objectAnchor(review, objectId);
    if (anchor) revealExactAnchor(anchor);
    dispatch({
      type: "focus_object",
      objectId,
      path: anchor?.position.path ?? null,
    });
  };

  const stalled = useMemo(() => stalledTargets(review), [review]);
  const activeRuns = review.runs.filter((r) => isRunActive(r.status)).length;
  const findingCount = review.annotations.filter(
    (annotation) => annotation.kind === "finding",
  ).length;
  const counted = (name: string, count: number) =>
    count > 0 ? `${name} · ${count}` : name;
  const hasRail = view.navTab === "tour" || view.navTab === "files";
  const shownStepId =
    review.tour.find((step) => step.id === view.tourStepId)?.id ??
    review.tour.at(0)?.id ??
    null;
  const toggleFollow = () => {
    if (view.followTour) {
      dispatch({ type: "stop_follow" });
      return;
    }
    const stepId = view.tourStepId ?? review.tour.at(0)?.id ?? null;
    dispatch({
      type: "start_follow",
      stepId,
      path: stepId ? tourStepPath(review, stepId) : null,
    });
  };

  // Following the tour tracks the newest step as the agent publishes it;
  // this only scrolls the diff and never moves keyboard focus.
  const lastStepId = review.tour.at(-1)?.id ?? null;
  useEffect(() => {
    if (!view.followTour || !lastStepId || lastStepId === view.tourStepId) {
      return;
    }
    dispatch({
      type: "tour_step",
      stepId: lastStepId,
      path: tourStepPath(review, lastStepId),
    });
  }, [view.followTour, lastStepId, view.tourStepId, review]);

  const activeAnchor = view.activeObjectId
    ? objectAnchor(review, view.activeObjectId)
    : null;
  const revealPane =
    activeAnchor?.status === "current" &&
    activeAnchor.position.path === path &&
    panes
      ? paneFor(panes, activeAnchor.position)
      : null;
  const revealLineNumber = activeAnchor?.position.start_line ?? 0;
  const currentDiffMode = useRef(view.diffMode);
  currentDiffMode.current = view.diffMode;
  useEffect(() => {
    if (!revealPane || revealedObject.current === view.activeObjectId) return;
    revealedObject.current = view.activeObjectId;
    if (revealPane === "left" && currentDiffMode.current === "unified") {
      dispatch({ type: "set_diff_mode", diffMode: "side-by-side" });
    }
    revealToken.current += 1;
    setReveal({
      scope: JSON.stringify([review.id, panes, path]),
      path: path ?? undefined,
      pane: revealPane,
      line: revealLineNumber,
      token: revealToken.current,
    });
  }, [
    view.activeObjectId,
    revealPane,
    revealLineNumber,
    path,
    panes,
    review.id,
  ]);

  // Report the viewed candidate/selection as ephemeral chat context.
  const viewedId = candidate?.id ?? null;
  useEffect(() => {
    if (!viewedId || !active || readOnly) return;
    const timer = window.setTimeout(() => {
      if (!pin()) return;
      void reportSelection({
        reviewId: review.id,
        candidate_id: selectionSource?.candidateId ?? viewedId,
        action: selection ? "select_range" : "view_file",
        path,
        side: selectionSource?.side ?? null,
        start_line: selection?.range.startLine ?? null,
        end_line: selection?.range.endLine ?? null,
        object_id: view.activeObjectId,
        request_key: newRequestKey(),
      });
    }, SELECTION_REPORT_DELAY_MS);
    return () => window.clearTimeout(timer);
  }, [
    viewedId,
    active,
    readOnly,
    pin,
    path,
    selection,
    selectionSource,
    view.activeObjectId,
    review.id,
    reportSelection,
  ]);

  useEffect(() => {
    setSelection(null);
  }, [viewedId, path, view.compare]);

  const revealEvidence = (evidence: Evidence) => {
    if (evidence.source.kind !== "source") return;
    dispatch({ type: "set_nav_tab", tab: "files" });
    dispatch({ type: "stop_follow" });
    const anchor = evidence.source.anchor;
    if (anchor?.status === "current") {
      revealExactAnchor(anchor);
      return;
    }
    const candidateForEvidence =
      anchor?.position.candidate_id ?? evidence.candidate_id;
    if (candidateForEvidence !== candidate?.id) {
      dispatch({
        type: "select_candidate",
        candidateId:
          candidateForEvidence === review.current_candidate_id
            ? null
            : candidateForEvidence,
      });
    }
    dispatch({ type: "select_file", path: evidence.source.path });
  };

  const revealExactAnchor = (anchor: Anchor) => {
    if (anchor.status !== "current") return;
    dispatch({ type: "set_nav_tab", tab: "files" });
    dispatch({ type: "stop_follow" });
    const exactPane = panes ? paneFor(panes, anchor.position) : null;
    if (!exactPane) {
      dispatch({
        type: "select_candidate",
        candidateId:
          anchor.position.candidate_id === review.current_candidate_id
            ? null
            : anchor.position.candidate_id,
      });
      dispatch({ type: "set_compare", compare: "full" });
    }
    const pane =
      exactPane ?? (anchor.position.side === "base" ? "left" : "right");
    if (pane === "left" && view.diffMode === "unified")
      dispatch({ type: "set_diff_mode", diffMode: "side-by-side" });
    dispatch({ type: "select_file", path: anchor.position.path });
    revealToken.current += 1;
    setReveal({
      scope: JSON.stringify([
        review.id,
        exactPane
          ? panes
          : {
              left: { candidateId: anchor.position.candidate_id, side: "base" },
              right: {
                candidateId: anchor.position.candidate_id,
                side: "head",
              },
            },
        anchor.position.path,
      ]),
      path: anchor.position.path,
      pane,
      line: anchor.position.start_line,
      token: revealToken.current,
    });
  };

  useEffect(() => {
    const receive = (event: Event) => {
      if (!(event instanceof CustomEvent)) return;
      const detail: unknown = event.detail;
      if (consumedNavigation.current === detail) return;
      if (
        typeof detail !== "object" ||
        detail === null ||
        !("reviewId" in detail) ||
        detail.reviewId !== review.id
      )
        return;
      pendingNavigation.current = detail;
      if ("threadId" in detail && typeof detail.threadId === "string") {
        const thread = review.threads.find(
          (item) => item.id === detail.threadId,
        );
        if (!thread) return;
        if (thread.target) {
          const target = thread.target;
          if (
            !review.tour.some(
              (step) =>
                step.id === target.step_id &&
                [step.current, ...step.history].some(
                  (version) => version.version === target.version,
                ),
            )
          )
            return;
          revealToken.current += 1;
          setDocumentTarget({
            target,
            threadId: thread.id,
            token: revealToken.current,
          });
          dispatch({ type: "stop_follow" });
          dispatch({ type: "set_nav_tab", tab: "tour" });
          dispatch({
            type: "tour_step",
            stepId: thread.target.step_id,
            path: null,
          });
        } else {
          const anchor = firstAnchorOf(thread.anchors);
          dispatch({ type: "set_nav_tab", tab: "files" });
          if (anchor?.status === "current") {
            setUnlocatedThreadId(null);
            revealExactAnchor(anchor);
          } else {
            setUnlocatedThreadId(thread.id);
            setReveal(null);
          }
        }
        dispatch({ type: "focus_object", objectId: thread.id, path: null });
      } else if ("anchor" in detail && isAnchor(detail.anchor)) {
        if (detail.anchor.status !== "current") return;
        const position = detail.anchor.position;
        if (
          !review.candidates.some(
            (item) =>
              item.id === position.candidate_id &&
              item.files.some((file) => file.path === position.path),
          )
        )
          return;
        dispatch({ type: "set_nav_tab", tab: "files" });
        revealExactAnchor(detail.anchor);
      } else if (
        "candidateId" in detail &&
        typeof detail.candidateId === "string" &&
        "path" in detail &&
        typeof detail.path === "string"
      ) {
        const path = detail.path;
        if (
          !review.candidates.some(
            (item) =>
              item.id === detail.candidateId &&
              item.files.some((file) => file.path === path),
          )
        )
          return;
        dispatch({ type: "set_nav_tab", tab: "files" });
        dispatch({ type: "select_candidate", candidateId: detail.candidateId });
        dispatch({ type: "set_compare", compare: "full" });
        dispatch({ type: "select_file", path });
      } else {
        return;
      }
      acceptNavigation(review.id);
      consumedNavigation.current = detail;
      pendingNavigation.current = null;
    };
    if (stackHeader?.pending)
      receive(
        new CustomEvent("refact:review-reveal", {
          detail: stackHeader.pending.detail,
        }),
      );
    if (pendingNavigation.current)
      receive(
        new CustomEvent("refact:review-reveal", {
          detail: pendingNavigation.current,
        }),
      );
    window.addEventListener("refact:review-reveal", receive);
    return () => window.removeEventListener("refact:review-reveal", receive);
  });

  const selectStep = (stepId: string) => {
    closeNavigation();
    dispatch({ type: "stop_follow" });
    dispatch({
      type: "tour_step",
      stepId,
      path: tourStepPath(review, stepId),
    });
  };

  const anchorSelection = async (
    selected = selection,
  ): Promise<Anchor | null> => {
    const current = pin();
    const source = selected && panes ? panes[selected.pane] : null;
    if (!current || !selected || !source || !path) return null;
    setActionError(null);
    const result = await resolveAnchor({
      reviewId: review.id,
      candidate_id: source.candidateId,
      path,
      side: source.side,
      start_line: selected.range.startLine,
      end_line: selected.range.endLine,
    });
    if (!current()) return null;
    if ("error" in result) {
      setActionError(reviewErrorMessage(result.error));
      return null;
    }
    return result.data;
  };

  const navigationIdentity = JSON.stringify([
    review.id,
    candidateId,
    panes,
    path,
    view.compare,
    view.diffMode,
  ]);
  const focusNavigation = useRef({ active, epoch: 0 });
  if (focusNavigation.current.active !== active) {
    focusNavigation.current = {
      active,
      epoch: focusNavigation.current.epoch + 1,
    };
  }
  const currentNavigation = useRef(navigationIdentity);
  const [lineCounts, setLineCounts] = useState<{
    identity: string;
    left: number;
    right: number;
  } | null>(null);
  currentNavigation.current = navigationIdentity;
  const openComment = async (selected = selection) => {
    if (readOnly) return;
    dispatch({ type: "stop_follow" });
    const requestedFrom = currentNavigation.current;
    const requestedEpoch = focusNavigation.current.epoch;
    const anchor = await anchorSelection(selected);
    if (anchor) {
      draftFocus.current.set(
        anchor,
        requestedFrom === currentNavigation.current &&
          focusNavigation.current.active &&
          requestedEpoch === focusNavigation.current.epoch,
      );
      setDraftAnchor(anchor);
    }
  };
  const startComment = () => openComment();

  const { inlineHosts, portals, placedIds } = useInlineDiscussions({
    review,
    active,
    panes,
    path,
    draftAnchors,
    lineCounts:
      lineCounts?.identity === navigationIdentity ? lineCounts : undefined,
    focusAllowed: (anchor) => draftFocus.current.get(anchor) ?? false,
    onCloseDraft: (anchor: Anchor) =>
      setDraftAnchors((current) => current.filter((a) => a !== anchor)),
    activeObjectId: view.activeObjectId,
    onFocusObject: (objectId) => {
      const anchor = objectAnchor(review, objectId);
      if (anchor) revealExactAnchor(anchor);
      dispatch({ type: "focus_object", objectId, path });
    },
  });

  const applyReattach = async () => {
    const current = pin();
    if (!reattach || !current) return;
    const anchor = await anchorSelection();
    if (!anchor || !current()) return;
    const operation = reattachOperation(review, reattach, anchor);
    if (!operation) {
      setActionError("That item no longer exists.");
      setReattach(null);
      return;
    }
    const result = await mutateReview({
      reviewId: review.id,
      mutation: buildMutation(review, newRequestKey(), operation),
    });
    if ("error" in result) {
      setActionError(
        isReviewConflict(result.error)
          ? "The review changed; check the item and reattach again."
          : reviewErrorMessage(result.error),
      );
      return;
    }
    setReattach(null);
  };

  const selectionLabel =
    selection && selectionSource
      ? `${label(selectionSource.side)} L${selection.range.startLine}${
          selection.range.endLine !== selection.range.startLine
            ? `–${selection.range.endLine}`
            : ""
        }`
      : null;

  return (
    <ReviewRemoteContext.Provider value={remote}>
      <ReviewDocumentState>
        <RichFileNavigationContext.Provider
          value={(candidateId, path) => {
            dispatch({ type: "set_nav_tab", tab: "files" });
            dispatch({
              type: "select_candidate",
              candidateId:
                candidateId === review.current_candidate_id
                  ? null
                  : candidateId,
            });
            dispatch({ type: "set_compare", compare: "full" });
            dispatch({ type: "select_file", path });
          }}
        >
          <RichNavigationContext.Provider
            value={(anchor) => {
              dispatch({ type: "set_nav_tab", tab: "files" });
              revealExactAnchor(anchor);
            }}
          >
            <RichDiscussionContext.Provider
              value={(id) => {
                const thread = review.threads.find((item) => item.id === id);
                return thread ? (
                  <ThreadCard
                    review={review}
                    thread={thread}
                    active={false}
                    pending={new Set()}
                    onFocus={() =>
                      window.dispatchEvent(
                        new CustomEvent("refact:review-reveal", {
                          detail: { reviewId: review.id, threadId: id },
                        }),
                      )
                    }
                  />
                ) : null;
              }}
            >
              <div
                ref={canvasRef}
                className={styles.canvas}
                data-read-only={readOnly}
                aria-label="Review canvas"
                role="region"
              >
                <ReviewHeader
                  stackControls={stackHeader?.controls}
                  identity={
                    stackHeader ? null : (
                      <span title={review.target_reference}>
                        {review.title || "Review"}
                      </span>
                    )
                  }
                  status={
                    <>
                      {stackHeader?.status}
                      {isHistorical && (
                        <span>
                          Historical {shortOid(candidate.head_oid)} ·{" "}
                          {formatTime(candidate.created_at_ms)}{" "}
                          <Button
                            size="sm"
                            variant="ghost"
                            onClick={() =>
                              dispatch({
                                type: "select_candidate",
                                candidateId: null,
                              })
                            }
                          >
                            Back to current
                          </Button>
                        </span>
                      )}
                    </>
                  }
                  reviewControls={
                    <div className={styles.unifiedControls}>
                      <SegmentedControl
                        size="sm"
                        layout="content"
                        aria-label="Review views"
                        value={view.navTab}
                        onValueChange={(value) =>
                          dispatch({
                            type: "set_nav_tab",
                            tab: TABS.find((tab) => tab === value) ?? "tour",
                          })
                        }
                        options={[
                          { value: "tour", label: "Tour" },
                          {
                            value: "files",
                            label: counted("Changes", changed.length),
                          },
                          {
                            value: "findings",
                            label: counted("Findings", findingCount),
                          },
                          {
                            value: "discussion",
                            label: counted("Discussion", review.threads.length),
                          },
                        ]}
                      />
                      <ReviewToolbar
                        compact
                        title={review.title}
                        reference={
                          !stackHeader &&
                          reference &&
                          (link ? (
                            <a
                              className={styles.reference}
                              href={link.href}
                              title={reference}
                              target="_blank"
                              rel="noreferrer"
                            >
                              {link.label}
                            </a>
                          ) : (
                            <span
                              className={styles.reference}
                              title={reference}
                            >
                              {reference}
                            </span>
                          ))
                        }
                        candidate={candidate}
                        candidates={candidates}
                        currentCandidateId={review.current_candidate_id}
                        showUnchanged={view.showUnchanged}
                        sourcesOpen={view.sourcesOpen}
                        workersOpen={view.activityOpen}
                        sourcesId={`review-${review.id}-sources`}
                        workersId={`review-${review.id}-workers`}
                        activeWorkers={activeRuns}
                        onCandidate={(value) => {
                          setReveal(null);
                          dispatch({
                            type: "select_candidate",
                            candidateId:
                              value === review.current_candidate_id
                                ? null
                                : value,
                          });
                        }}
                        onUnchanged={() => {
                          const first = changed.at(0)?.path;
                          if (
                            view.showUnchanged &&
                            first &&
                            !changed.some((file) => file.path === path)
                          ) {
                            setReveal(null);
                            selectFile(first);
                          }
                          dispatch({ type: "set_nav_tab", tab: "files" });
                          dispatch({ type: "toggle_unchanged" });
                        }}
                        onSources={() => dispatch({ type: "toggle_sources" })}
                        onWorkers={() => dispatch({ type: "toggle_activity" })}
                        onSyncPr={readOnly ? undefined : remote.syncNow}
                        handoff={
                          <ReviewHandoff
                            key={handoffArgs.cacheOwner}
                            reviewId={review.id}
                            revision={review.revision}
                            disabled={readOnly}
                            load={async () => {
                              const current = pin();
                              if (
                                !current ||
                                handoffArgs.cacheOwner === undefined
                              )
                                throw new Error("Review is no longer current.");
                              const result =
                                await loadHandoff(handoffArgs).unwrap();
                              if (!current())
                                throw new Error("Review is no longer current.");
                              return result;
                            }}
                          />
                        }
                      />
                    </div>
                  }
                />

                {stalled.length > 0 && (
                  <div className={styles.notice} role="status">
                    <span className={styles.grow}>
                      {stalled.length} item(s) lost their code location.
                      {reattach
                        ? ` Select lines in the diff, then reattach “${reattach.label}”.`
                        : ""}
                    </span>
                    {reattach ? (
                      <>
                        <Button
                          type="button"
                          size="sm"
                          variant="primary"
                          disabled={!selection || readOnly}
                          loading={
                            resolveState.isLoading || mutateState.isLoading
                          }
                          onClick={() => void applyReattach()}
                        >
                          Reattach to selection
                        </Button>
                        <Button
                          type="button"
                          size="sm"
                          variant="ghost"
                          onClick={() => setReattach(null)}
                        >
                          Cancel
                        </Button>
                      </>
                    ) : (
                      <Select
                        value=""
                        onValueChange={(value) =>
                          setReattach(
                            stalled.find(
                              (t) => `${t.kind}:${t.id}:${t.index}` === value,
                            ) ?? null,
                          )
                        }
                      >
                        <Select.Trigger
                          aria-label="Reattach a stalled item"
                          placeholder="Reattach…"
                        />
                        <Select.Content>
                          {stalled.map((t) => (
                            <Select.Item
                              key={`${t.kind}:${t.id}:${t.index}`}
                              value={`${t.kind}:${t.id}:${t.index}`}
                            >
                              {`${label(t.kind)}: ${t.label} — ${
                                t.anchor.stalled_reason ??
                                "location unavailable"
                              }`}
                            </Select.Item>
                          ))}
                        </Select.Content>
                      </Select>
                    )}
                  </div>
                )}

                <div className={styles.body} data-rail={hasRail}>
                  {hasRail && (
                    <nav
                      className={styles.nav}
                      aria-label="Review navigation"
                      data-open={navigationOpen}
                    >
                      <div
                        className={styles.navigationToggle}
                        ref={navigationToggleRef}
                      >
                        <Button
                          size="sm"
                          variant="ghost"
                          aria-expanded={navigationOpen}
                          aria-controls={navigationId}
                          onClick={() => setNavigationOpen((open) => !open)}
                        >
                          {navigationOpen ? "Hide" : "Browse"}{" "}
                          {view.navTab === "tour" ? "topics" : "files"}
                        </Button>
                        <span
                          className={styles.navigationSelection}
                          title={
                            view.navTab === "tour"
                              ? review.tour.find(
                                  (step) => step.id === shownStepId,
                                )?.current.title
                              : path ?? undefined
                          }
                        >
                          {view.navTab === "tour"
                            ? review.tour.find(
                                (step) => step.id === shownStepId,
                              )?.current.title
                            : path}
                        </span>
                      </div>
                      <div className={styles.navigationLists} id={navigationId}>
                        {view.navTab === "files" ? (
                          <>
                            <ul
                              className={styles.navList}
                              aria-label="Changed files"
                            >
                              {changed.map((f) => (
                                <ReviewFileItem
                                  key={f.path}
                                  file={f}
                                  selected={f.path === path}
                                  onSelect={selectFile}
                                />
                              ))}
                              {changed.length === 0 && (
                                <li className={styles.meta}>
                                  No changed files.
                                </li>
                              )}
                            </ul>
                            {view.showUnchanged && (
                              <>
                                <h3 className={styles.sectionLabel}>
                                  Unchanged files
                                </h3>
                                <ul
                                  className={styles.navList}
                                  aria-label="Unchanged files"
                                >
                                  {unchanged.map((f) => (
                                    <ReviewFileItem
                                      key={f.path}
                                      file={f}
                                      selected={f.path === path}
                                      onSelect={selectFile}
                                    />
                                  ))}
                                  {unchanged.length === 0 && (
                                    <li className={styles.meta}>
                                      No unchanged files.
                                    </li>
                                  )}
                                </ul>
                              </>
                            )}
                          </>
                        ) : (
                          <>
                            <ol
                              className={styles.navList}
                              aria-label="Tour steps"
                            >
                              {review.tour.map((step, index) => (
                                <li key={step.id}>
                                  <button
                                    type="button"
                                    className={styles.navItem}
                                    aria-current={step.id === shownStepId}
                                    title={
                                      step.current.body || step.current.title
                                    }
                                    onClick={() => selectStep(step.id)}
                                  >
                                    <span className={styles.statusLetter}>
                                      {index + 1}
                                    </span>
                                    <span className={styles.topicTitle}>
                                      {step.current.title}
                                    </span>
                                    {step.current.version > 1 && (
                                      <Badge tone="muted" size="xs">
                                        v{step.current.version}
                                      </Badge>
                                    )}
                                  </button>
                                </li>
                              ))}
                              {review.tour.length === 0 && (
                                <li className={styles.meta}>No tour yet.</li>
                              )}
                            </ol>
                            {review.tour.length > 0 && (
                              <div className={styles.navFooter}>
                                <Button
                                  type="button"
                                  size="sm"
                                  variant={view.followTour ? "soft" : "ghost"}
                                  aria-pressed={view.followTour}
                                  aria-label={
                                    view.followTour
                                      ? "Stop following"
                                      : "Follow tour"
                                  }
                                  title="Open each new page as it is published"
                                  onClick={toggleFollow}
                                >
                                  {view.followTour
                                    ? "Following"
                                    : "Follow new pages"}
                                </Button>
                              </div>
                            )}
                          </>
                        )}
                      </div>
                    </nav>
                  )}

                  <div className={styles.main}>
                    <div
                      className={styles.documentPane}
                      hidden={view.navTab !== "tour"}
                    >
                      <ReviewDocument
                        review={review}
                        revealTarget={documentTarget}
                        stepId={shownStepId}
                        onSelectStep={selectStep}
                        onManualScroll={() => dispatch({ type: "stop_follow" })}
                        active={active && view.navTab === "tour"}
                        working={activeRuns > 0}
                        onRevealAnchor={revealExactAnchor}
                      />
                    </div>
                    {view.navTab === "findings" && (
                      <ReviewFindings
                        review={review}
                        activeObjectId={view.activeObjectId}
                        working={activeRuns > 0}
                        onShow={showObject}
                      />
                    )}
                    {view.navTab === "discussion" && (
                      <ReviewDiscussion
                        review={review}
                        activeObjectId={view.activeObjectId}
                        onShow={(thread) => showThread(thread, true)}
                      />
                    )}
                    <div
                      className={styles.reviewPane}
                      hidden={view.navTab !== "files"}
                    >
                      {path && candidate ? (
                        <>
                          <div className={styles.fileHeader}>
                            <span className={styles.filePath} title={path}>
                              {path}
                            </span>
                            <IconButton
                              icon={ChevronUp}
                              aria-label="Previous comment"
                              title="Previous comment"
                              size="sm"
                              variant="ghost"
                              disabled={
                                !commentThreads.length || commentIndex === 0
                              }
                              onClick={() => navigateComment(-1)}
                            />
                            <IconButton
                              icon={ChevronDown}
                              aria-label="Next comment"
                              title="Next comment"
                              size="sm"
                              variant="ghost"
                              disabled={
                                !commentThreads.length ||
                                commentIndex === commentThreads.length - 1
                              }
                              onClick={() => navigateComment(1)}
                            />
                            <ReviewDiffControls
                              candidate={candidate}
                              currentCandidateId={review.current_candidate_id}
                              compare={view.compare}
                              sinceLastAvailable={previous !== null}
                              diffMode={view.diffMode}
                              onCompare={(compare) => {
                                setReveal(null);
                                dispatch({ type: "set_compare", compare });
                              }}
                              onDiffMode={(diffMode) => {
                                setLayoutChosen(true);
                                dispatch({ type: "set_diff_mode", diffMode });
                              }}
                            />
                            {view.diffMode === "unified" &&
                              inlineHosts.left.length > 0 && (
                                <Tooltip>
                                  <Tooltip.Trigger asChild>
                                    <IconButton
                                      icon={Columns2}
                                      aria-label={`Show ${inlineHosts.left.length} left-side discussions in Split`}
                                      size="sm"
                                      variant="soft"
                                      onClick={() => {
                                        dispatch({ type: "stop_follow" });
                                        setLayoutChosen(true);
                                        dispatch({
                                          type: "set_diff_mode",
                                          diffMode: "side-by-side",
                                        });
                                      }}
                                    />
                                  </Tooltip.Trigger>
                                  <Tooltip.Content>
                                    Show left-side discussions in Split
                                  </Tooltip.Content>
                                </Tooltip>
                              )}
                            {selectionLabel && !reattach && !readOnly && (
                              <Tooltip>
                                <Tooltip.Trigger asChild>
                                  <IconButton
                                    icon={MessageSquarePlus}
                                    aria-label={`Comment on ${selectionLabel}`}
                                    size="sm"
                                    variant="soft"
                                    loading={resolveState.isLoading}
                                    onClick={() => void startComment()}
                                  />
                                </Tooltip.Trigger>
                                <Tooltip.Content>
                                  Comment on {selectionLabel}
                                </Tooltip.Content>
                              </Tooltip>
                            )}
                          </div>
                          {actionError && (
                            <p role="alert" className={styles.errorText}>
                              {actionError}
                            </p>
                          )}
                          <div className={styles.diffArea}>
                            {panes && view.navTab === "files" && (
                              <ReviewFileDiff
                                key={navigationIdentity}
                                navigationKey={navigationIdentity}
                                positions={diffPositions.current}
                                review={review}
                                panes={panes}
                                diffMode={view.diffMode}
                                preferSingleSided={!layoutChosen}
                                path={path}
                                activeObjectId={view.activeObjectId}
                                reveal={
                                  reveal?.scope ===
                                  JSON.stringify([review.id, panes, path])
                                    ? reveal
                                    : null
                                }
                                inlineHosts={inlineHosts}
                                onLineCounts={(counts) =>
                                  setLineCounts((current) =>
                                    current?.identity === navigationIdentity &&
                                    current.left === counts.left &&
                                    current.right === counts.right
                                      ? current
                                      : {
                                          identity: navigationIdentity,
                                          ...counts,
                                        },
                                  )
                                }
                                onCommentLine={(pane, line) => {
                                  if (readOnly) return;
                                  dispatch({ type: "stop_follow" });
                                  const selected = {
                                    pane,
                                    range: { startLine: line, endLine: line },
                                  };
                                  setSelection(selected);
                                  void openComment(selected);
                                }}
                                onSelection={(pane, range) =>
                                  setSelection(range ? { pane, range } : null)
                                }
                              />
                            )}
                          </div>
                          {unlocatedThread && (
                            <section
                              className={styles.objects}
                              aria-label="Historical comment"
                            >
                              <p className={styles.meta}>
                                Code location unavailable; showing the saved
                                discussion without guessing a line.
                              </p>
                              <ThreadCard
                                review={review}
                                thread={unlocatedThread}
                                active
                                pending={new Set()}
                                onFocus={() => undefined}
                              />
                            </section>
                          )}
                          <ReviewObjects
                            review={review}
                            fallbackOnly
                            placedIds={placedIds}
                            candidateId={candidate.id}
                            path={path}
                            activeObjectId={view.activeObjectId}
                            onFocusObject={(objectId) => {
                              const anchor = objectAnchor(review, objectId);
                              if (anchor) revealExactAnchor(anchor);
                              dispatch({
                                type: "focus_object",
                                objectId,
                                path,
                              });
                            }}
                          />
                        </>
                      ) : (
                        <p className={styles.unavailable}>
                          {candidate
                            ? "Select a file to review."
                            : "Waiting for the first candidate capture."}
                        </p>
                      )}
                    </div>
                  </div>
                </div>

                {candidate && (
                  <Drawer
                    title="Sources & Evidence"
                    placement="inspector"
                    chrome="external"
                    id={`review-${review.id}-sources`}
                    open={view.sourcesOpen}
                    onToggle={() => dispatch({ type: "toggle_sources" })}
                  >
                    <SourcesAndEvidence
                      review={review}
                      candidateId={candidate.id}
                      selectedAnnotationId={
                        review.annotations.some(
                          (a) => a.id === view.activeObjectId,
                        )
                          ? view.activeObjectId
                          : null
                      }
                      onRevealSource={revealEvidence}
                    />
                  </Drawer>
                )}
                {portals}
                <Drawer
                  title={`Workers${
                    activeRuns > 0 ? ` (${activeRuns} active)` : ""
                  }`}
                  chrome="external"
                  id={`review-${review.id}-workers`}
                  open={view.activityOpen}
                  onToggle={() => dispatch({ type: "toggle_activity" })}
                >
                  <WorkerActivity review={review} />
                </Drawer>
              </div>
            </RichDiscussionContext.Provider>
          </RichNavigationContext.Provider>
        </RichFileNavigationContext.Provider>
      </ReviewDocumentState>
    </ReviewRemoteContext.Provider>
  );
}
