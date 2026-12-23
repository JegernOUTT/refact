import React, {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useContext,
} from "react";
import {
  Code,
  Copy,
  Download,
  ExternalLink,
  Eye,
  FileCode,
  ChevronDown,
  ChevronUp,
  RefreshCw,
} from "lucide-react";
import { Button, Tooltip } from "../ui";
import { BlockAction, MarkdownBlock } from "./MarkdownBlock";
import { SourceCode } from "./Pre";
import { useAppearance } from "../../hooks/useAppearance";
import { useConfig } from "../../hooks/useConfig";
import { useEventsBusForIDE } from "../../hooks/useEventBusForIDE";
import { reportBuddyFrontendError } from "../../features/Buddy/reportBuddyFrontendError";
import {
  DEFAULT_IFRAME_HEIGHT,
  MAX_IFRAME_HEIGHT,
  MIN_HEIGHT_DELTA,
  wrapArtifactHtml,
} from "./renderUtils";
import { blockSize, rememberBlockSize } from "./blockSizes";
import styles from "./ArtifactBlock.module.css";
import { QuestionArtifactContext } from "./questionArtifactContext";
import { ArtifactPolicyContext } from "./ArtifactPolicyContext";
import {
  REVIEW_PAGE_MAX_HEIGHT,
  REVIEW_THEME_TOKENS,
  reviewArtifactHtml,
  reviewThemePayload,
} from "./artifactPolicy";
import { useTokens } from "../ui/useToken";
import { useReducedMotion } from "../../hooks/useReducedMotion";
import {
  questionArtifactHtml,
  readQuestionArtifactAnswer,
} from "./questionArtifact";
import { v4 as uuidv4 } from "uuid";

export interface ArtifactBlockProps {
  code: string;
  isStreaming?: boolean;
  onCopyClick?: (str: string) => void;
  staticFallback?: string;
}

const MAX_ERROR_MESSAGE_LENGTH = 500;
const MAX_ERROR_REPORTS_PER_MOUNT = 3;
// Rounding of fractional layout widths between the frame and its document.
const MAX_WIDTH_SKEW = 2;
const BLOB_URL_REVOKE_DELAY_MS = 60_000;

// Measured iframe heights survive virtualization unmounts and reloads, so a
// preview scrolled back into view reappears at its real height instead of
// jumping from the default.
const heightKey = (codeKey: string) => `artifact:${codeKey}`;

function cachedHeight(codeKey: string): number {
  return blockSize(heightKey(codeKey))?.height ?? DEFAULT_IFRAME_HEIGHT;
}

function rememberHeight(codeKey: string, height: number) {
  rememberBlockSize(heightKey(codeKey), { width: 0, height });
}

function hashArtifactCode(code: string): string {
  let h = 0;
  for (let i = 0; i < code.length; i++) {
    h = (h * 31 + code.charCodeAt(i)) | 0;
  }
  return `${code.length}_${h}`;
}

const _ArtifactBlock: React.FC<ArtifactBlockProps> = ({
  code,
  isStreaming = false,
  onCopyClick,
  staticFallback,
}) => {
  const codeKey = useMemo(() => hashArtifactCode(code), [code]);
  const question = useContext(QuestionArtifactContext);
  const policy = useContext(ArtifactPolicyContext);
  const isReview = policy !== null;
  const pageRef = useRef(policy?.page);
  pageRef.current = policy?.page;
  const isPage = !!policy?.page;
  // A tour page is the document itself: it flows at full height in one scroll.
  const heightCapRef = useRef(MAX_IFRAME_HEIGHT);
  heightCapRef.current = isPage ? REVIEW_PAGE_MAX_HEIGHT : MAX_IFRAME_HEIGHT;
  const revealAnchorRef = useRef(policy?.onRevealAnchor);
  revealAnchorRef.current = policy?.onRevealAnchor;
  const revealAnchorCountRef = useRef(policy?.revealAnchorCount);
  revealAnchorCountRef.current = policy?.revealAnchorCount;
  const allowRevealAnchor = !!policy?.onRevealAnchor;
  const reviewBindingKey = policy?.bindingKey;
  const reviewTokens = useTokens([...REVIEW_THEME_TOKENS]);
  const reducedMotion = useReducedMotion();
  const choiceIdentity = JSON.stringify([
    reviewBindingKey,
    code,
    reducedMotion,
  ]);
  const [liveChoice, setLiveChoice] = useState<{
    identity: string;
    live: boolean;
  } | null>(null);
  const hasFallback = !!staticFallback?.trim();
  // A tour page is the content itself; its static form is offered only for reduced motion.
  const offerStatic = isPage ? reducedMotion : hasFallback || reducedMotion;
  const showStatic =
    offerStatic &&
    !(liveChoice?.identity === choiceIdentity
      ? liveChoice.live
      : !reducedMotion);
  const bindingRef = useRef(question);
  bindingRef.current = question;
  const questionInstance = question?.instance;
  const channel = useMemo(() => {
    const kind = allowRevealAnchor
      ? "review"
      : questionInstance
        ? "question"
        : "preview";
    return `${hashArtifactCode(code)}:${kind}:${hashArtifactCode(
      reviewBindingKey ?? "",
    )}:${uuidv4()}`;
  }, [code, questionInstance, allowRevealAnchor, reviewBindingKey]);

  const [showSource, setShowSource] = useState(false);
  const [isOpen, setIsOpen] = useState(true);
  const [height, setHeight] = useState(() => cachedHeight(codeKey));
  const [loadedFrame, setLoadedFrame] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);

  const iframeRef = useRef<HTMLIFrameElement>(null);
  const prevStreaming = useRef(isStreaming);
  const codeKeyRef = useRef(codeKey);
  codeKeyRef.current = codeKey;
  const lastAppliedHeightRef = useRef(height);
  const pendingHeightRef = useRef<number | null>(null);
  const rafRef = useRef<number | null>(null);
  const errorReportsRef = useRef(0);
  const anchorTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const pendingAnchorRef = useRef<number | null>(null);

  const { isDarkMode } = useAppearance();
  const { host } = useConfig();
  const { newFile } = useEventsBusForIDE();
  const isIdeHost = host === "vscode" || host === "jetbrains" || host === "ide";

  useEffect(() => {
    if (prevStreaming.current && !isStreaming) {
      setShowSource(false);
    }
    prevStreaming.current = isStreaming;
  }, [isStreaming]);

  const wrappedHtml = useMemo(
    () =>
      isReview
        ? reviewArtifactHtml(code, channel, allowRevealAnchor, isPage)
        : questionInstance
          ? questionArtifactHtml(code, channel)
          : wrapArtifactHtml(code),
    [code, channel, questionInstance, isReview, allowRevealAnchor, isPage],
  );

  useEffect(() => {
    const handler = (event: MessageEvent) => {
      if (event.source !== iframeRef.current?.contentWindow) return;
      if (questionInstance ?? isReview) event.stopImmediatePropagation();
      const data = event.data as Record<string, unknown> | null;
      if (!data || typeof data.type !== "string") return;
      if (isReview && data.channel !== channel) return;
      if (isReview && data.type === "refact-review-reveal-anchor") {
        if (
          !revealAnchorRef.current ||
          typeof data.index !== "number" ||
          !Number.isSafeInteger(data.index) ||
          data.index < 0 ||
          (revealAnchorCountRef.current !== undefined &&
            data.index >= revealAnchorCountRef.current)
        )
          return;
        pendingAnchorRef.current = data.index;
        if (anchorTimerRef.current === null) {
          anchorTimerRef.current = setTimeout(() => {
            anchorTimerRef.current = null;
            const index = pendingAnchorRef.current;
            pendingAnchorRef.current = null;
            if (index !== null) revealAnchorRef.current?.(index);
          }, 150);
        }
        return;
      }
      if (isReview && data.type === "refact-review-block-action") {
        const page = pageRef.current;
        if (
          page &&
          (data.action === "reveal" || data.action === "comment") &&
          typeof data.id === "string" &&
          data.id.length <= 256 &&
          page.previews.filter((p) => p.id === data.id && p.available)
            .length === 1
        )
          page.onAction(data.action, data.id);
        return;
      }
      const answer = readQuestionArtifactAnswer(data, channel);
      if (!isReview && answer !== null && bindingRef.current?.enabled) {
        bindingRef.current.onAnswer(answer);
        return;
      }

      if (data.type === "refact-artifact-resize") {
        if (isReview && typeof data.height !== "number") return;
        const h = Number(data.height);
        if (!Number.isFinite(h) || !(h > 0)) return;
        // A preview measured before the frame got its width reports a height
        // for another layout; the frame reports again at its real width.
        if (
          !isReview &&
          typeof data.width === "number" &&
          Math.abs(data.width - iframeRef.current.clientWidth) > MAX_WIDTH_SKEW
        )
          return;
        // Coalesce resize bursts to one application per frame, always keeping
        // the latest value. Growth always applies so the frame never scrolls
        // itself; small shrinks of the *clamped* height are ignored.
        pendingHeightRef.current = h;
        if (rafRef.current === null) {
          rafRef.current = requestAnimationFrame(() => {
            rafRef.current = null;
            const pending = pendingHeightRef.current;
            pendingHeightRef.current = null;
            if (pending === null) return;
            const next = Math.max(
              1,
              Math.min(Math.ceil(pending), heightCapRef.current),
            );
            const last = lastAppliedHeightRef.current;
            if (
              next === last ||
              (next < last && last - next <= MIN_HEIGHT_DELTA)
            ) {
              return;
            }
            lastAppliedHeightRef.current = next;
            rememberHeight(codeKeyRef.current, next);
            setHeight(next);
          });
        }
        return;
      }

      if (data.type === "refact-artifact-error") {
        const msg = String(data.message).slice(0, MAX_ERROR_MESSAGE_LENGTH);
        setError(msg);
        if (
          !isReview &&
          errorReportsRef.current < MAX_ERROR_REPORTS_PER_MOUNT
        ) {
          errorReportsRef.current += 1;
          void reportBuddyFrontendError({
            source: "artifact_iframe",
            error: msg,
            sourceFile: "frontend/artifact_iframe",
            toolName: "artifact_iframe",
          });
        }
      }
    };
    window.addEventListener("message", handler, true);
    return () => {
      window.removeEventListener("message", handler, true);
      if (rafRef.current !== null) cancelAnimationFrame(rafRef.current);
      rafRef.current = null;
      pendingHeightRef.current = null;
      if (anchorTimerRef.current !== null) clearTimeout(anchorTimerRef.current);
      anchorTimerRef.current = null;
      pendingAnchorRef.current = null;
    };
  }, [channel, questionInstance, isReview]);

  useEffect(() => {
    setError(null);
    errorReportsRef.current = 0;
    // Cancel any resize application scheduled for the previous artifact so a
    // late message cannot leak its height into the new one.
    if (rafRef.current !== null) {
      cancelAnimationFrame(rafRef.current);
      rafRef.current = null;
    }
    pendingHeightRef.current = null;
    const next = cachedHeight(codeKey);
    lastAppliedHeightRef.current = next;
    setHeight(next);
  }, [codeKey]);

  const themeValue = isDarkMode ? "dark" : "light";
  const reviewTheme = JSON.stringify(
    reviewThemePayload(
      policy?.theme ?? {
        appearance: themeValue,
        tokens: reviewTokens,
        reducedMotion,
      },
    ),
  );
  const postThemeToIframe = useCallback(() => {
    iframeRef.current?.contentWindow?.postMessage(
      isReview
        ? {
            type: "refact-review-theme",
            channel,
            theme: JSON.parse(reviewTheme) as unknown,
          }
        : { type: "refact-artifact-theme", theme: themeValue },
      "*",
    );
  }, [themeValue, isReview, channel, reviewTheme]);

  const pagePayload = JSON.stringify(policy?.page?.previews ?? []);
  const postPage = useCallback(() => {
    if (!isPage) return;
    iframeRef.current?.contentWindow?.postMessage(
      {
        type: "refact-review-page-data",
        channel,
        previews: JSON.parse(pagePayload) as unknown,
      },
      "*",
    );
  }, [channel, isPage, pagePayload]);
  useEffect(() => {
    postPage();
  }, [postPage]);

  const questionEnabled = question?.enabled;
  const postQuestionState = useCallback(() => {
    if (isReview || questionEnabled === undefined) return;
    iframeRef.current?.contentWindow?.postMessage(
      {
        type: "refact-question-state",
        channel,
        enabled: questionEnabled,
      },
      "*",
    );
  }, [channel, questionEnabled, isReview]);

  useEffect(() => {
    postQuestionState();
  }, [postQuestionState]);

  useEffect(() => {
    postThemeToIframe();
  }, [postThemeToIframe]);

  const handleToggle = useCallback(() => setIsOpen((v) => !v), []);
  const handleToggleSource = useCallback(() => setShowSource((v) => !v), []);
  const handleReload = useCallback(() => {
    setError(null);
    errorReportsRef.current = 0;
    setReloadNonce((n) => n + 1);
  }, []);

  const handleCopy = useCallback(() => {
    onCopyClick?.(code);
  }, [onCopyClick, code]);

  const handleOpenAsIdeFile = useCallback(() => {
    newFile(code);
  }, [newFile, code]);

  const handleDownload = useCallback(() => {
    const blob = new Blob([wrappedHtml], { type: "text/html" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = "artifact.html";
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), BLOB_URL_REVOKE_DELAY_MS);
  }, [wrappedHtml]);

  const handleOpenInTab = useCallback(() => {
    const frame = document.createElement("iframe");
    frame.setAttribute("sandbox", "allow-scripts");
    frame.referrerPolicy = "no-referrer";
    frame.srcdoc = wrappedHtml;
    const wrapperHtml = `<!DOCTYPE html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>HTML Preview</title>
<style>*{margin:0;padding:0}html,body{height:100%}iframe{display:block;width:100%;height:100%;border:0}</style>
</head><body>${frame.outerHTML}</body></html>`;
    const blob = new Blob([wrapperHtml], { type: "text/html" });
    const url = URL.createObjectURL(blob);
    window.open(url, "_blank", "noopener,noreferrer");
    setTimeout(() => URL.revokeObjectURL(url), BLOB_URL_REVOKE_DELAY_MS);
  }, [wrappedHtml]);

  const effectiveShowSource = isStreaming || showSource;
  const showIframe = !isReview && !isStreaming && !showSource;
  const frameKey = `${codeKey}_${reloadNonce}`;

  if (isReview) {
    return (
      <div className={styles.review_artifact}>
        {offerStatic && (
          <>
            <Button
              type="button"
              size="sm"
              variant="ghost"
              aria-pressed={showStatic}
              onClick={() =>
                setLiveChoice({ identity: choiceIdentity, live: showStatic })
              }
            >
              {showStatic ? "Show live explanation" : "Show static explanation"}
            </Button>
            {showStatic && (
              <section aria-label="Static explanation">
                {hasFallback ? (
                  <p>{staticFallback}</p>
                ) : (
                  <>
                    <p>
                      No static explanation was provided. Inert visual source is
                      available below; live scripts have not started.
                    </p>
                    <pre>{code}</pre>
                  </>
                )}
                <small>
                  Live explanation is stopped. Switching to live restarts it.
                </small>
              </section>
            )}
          </>
        )}
        {!isStreaming && !showStatic && (
          <iframe
            key={channel}
            ref={iframeRef}
            className={styles.review_iframe}
            srcDoc={wrappedHtml}
            sandbox="allow-scripts"
            referrerPolicy="no-referrer"
            title={policy.title ?? "Tour visual"}
            style={{ height: `${height}px` }}
            onLoad={() => {
              postThemeToIframe();
              postPage();
            }}
          />
        )}
        {error && (
          <p className={styles.review_error}>Visual could not render.</p>
        )}
      </div>
    );
  }

  return (
    <MarkdownBlock
      previewHeight={isOpen ? height : undefined}
      actions={
        <>
          {isOpen && (
            <>
              <BlockAction
                onClick={handleToggleSource}
                disabled={isStreaming}
                aria-label={
                  effectiveShowSource ? "Show preview" : "Show source"
                }
                icon={effectiveShowSource ? Eye : Code}
              />
              <BlockAction
                onClick={handleReload}
                disabled={!showIframe}
                aria-label="Re-run preview"
                icon={RefreshCw}
              />
              {isIdeHost ? (
                <BlockAction
                  onClick={handleOpenAsIdeFile}
                  disabled={isStreaming}
                  aria-label="Open as file in IDE"
                  icon={FileCode}
                />
              ) : (
                <>
                  <BlockAction
                    onClick={handleOpenInTab}
                    disabled={isStreaming}
                    aria-label="Open in new tab"
                    icon={ExternalLink}
                  />
                  <BlockAction
                    onClick={handleDownload}
                    disabled={isStreaming}
                    aria-label="Download HTML file"
                    tooltip="Download as .html"
                    icon={Download}
                  />
                </>
              )}
              {onCopyClick && (
                <BlockAction
                  onClick={handleCopy}
                  aria-label="Copy HTML source"
                  tooltip="Copy source"
                  icon={Copy}
                />
              )}
            </>
          )}
          <Tooltip content={isOpen ? "Collapse preview" : "Expand preview"}>
            <Button
              size="sm"
              variant={isOpen ? "plain" : "ghost"}
              onClick={handleToggle}
              aria-expanded={isOpen}
              aria-label={isOpen ? "Collapse preview" : "Expand preview"}
              leftIcon={isOpen ? ChevronUp : ChevronDown}
            >
              {!isOpen && "Show preview"}
            </Button>
          </Tooltip>
        </>
      }
    >
      {isOpen && (
        <>
          {effectiveShowSource && <SourceCode code={code} />}
          {showIframe && (
            <div className={styles.frame}>
              <iframe
                key={frameKey}
                ref={iframeRef}
                className={styles.iframe}
                srcDoc={wrappedHtml}
                sandbox="allow-scripts"
                referrerPolicy="no-referrer"
                title="HTML Preview"
                style={{ height: `${height}px` }}
                onLoad={() => {
                  setLoadedFrame(frameKey);
                  postThemeToIframe();
                  postQuestionState();
                }}
              />
              {loadedFrame !== frameKey && (
                <div
                  aria-hidden="true"
                  className={`rf-shimmer ${styles.frame_loading}`}
                />
              )}
            </div>
          )}
        </>
      )}
      {error && (
        <div role="alert" className={styles.error_bar}>
          JS Error: {error}
        </div>
      )}
    </MarkdownBlock>
  );
};

export const ArtifactBlock = React.memo(_ArtifactBlock);
