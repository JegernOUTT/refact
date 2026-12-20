import { useState } from "react";
import {
  Film,
  Image as ImageIcon,
  LoaderCircle,
  Play,
  RotateCw,
  TriangleAlert,
} from "lucide-react";
import { DialogImage } from "../../components/DialogImage";
import { Icon } from "../../components/ui";
import { FeedButton } from "./FeedControls";
import type { AutomationFeedPart, MediaKind } from "./automation";
import {
  partView,
  useInlineMediaUrl,
  useLazyMedia,
  useSeen,
  type PartView,
} from "./feedMedia";
import styles from "./Feeds.module.css";

function MediaView({
  kind,
  url,
  label,
}: {
  kind: MediaKind;
  url: string;
  label: string;
}) {
  return (
    <div className={styles.media}>
      {kind === "image" ? (
        <DialogImage src={url} size="auto" alt={label} fallback="" />
      ) : (
        <video
          src={url}
          controls
          playsInline
          preload="metadata"
          aria-label={label}
        />
      )}
    </div>
  );
}

function InlineMedia({
  kind,
  base64,
  mime,
  label,
}: {
  kind: MediaKind;
  base64: string;
  mime: string;
  label: string;
}) {
  const url = useInlineMediaUrl(kind, base64, mime);
  return url ? <MediaView kind={kind} url={url} label={label} /> : null;
}

function LazyMedia({
  chatId,
  mediaId,
  kind,
  label,
}: {
  chatId: string;
  mediaId: string;
  kind: MediaKind;
  label: string;
}) {
  const [requested, setRequested] = useState(false);
  const [observe, seen] = useSeen<HTMLDivElement>();
  // Stills load when scrolled near; clips can be large, so they wait for a click.
  const media = useLazyMedia(
    chatId,
    mediaId,
    kind,
    kind === "image" ? seen : requested,
  );
  if (media.status === "ready" && media.url)
    return <MediaView kind={kind} url={media.url} label={label} />;
  return (
    <div
      ref={observe}
      className={styles.placeholder}
      data-media-status={media.status}
    >
      <Icon icon={kind === "image" ? ImageIcon : Film} size="sm" />
      {media.status === "error" ? (
        <>
          <span role="alert">{media.error}</span>
          <FeedButton
            icon={RotateCw}
            aria-label="Retry"
            onClick={media.retry}
          />
        </>
      ) : media.status === "loading" ? (
        <span role="status">
          Loading {kind === "image" ? "image" : "clip"}…
        </span>
      ) : kind === "video" ? (
        <FeedButton
          icon={Play}
          aria-label="Load clip"
          onClick={() => setRequested(true)}
        />
      ) : (
        <span>Image</span>
      )}
    </div>
  );
}

function PartBody({
  chatId,
  view,
  label,
}: {
  chatId: string;
  view: PartView;
  label: string;
}) {
  switch (view.kind) {
    case "text":
      return <pre className={styles.text}>{view.text}</pre>;
    case "pending":
      return (
        <div className={styles.placeholder} role="status">
          <Icon icon={LoaderCircle} size="sm" />
          <span>Collecting {label}…</span>
        </div>
      );
    case "unavailable":
      return (
        <div className={styles.placeholder}>
          <Icon icon={TriangleAlert} size="sm" tone="warning" />
          <span>{view.reason}</span>
        </div>
      );
    default:
      return "inline" in view ? (
        <InlineMedia
          kind={view.kind}
          base64={view.inline}
          mime={view.mime}
          label={label}
        />
      ) : (
        <LazyMedia
          chatId={chatId}
          mediaId={view.mediaId}
          kind={view.kind}
          label={label}
        />
      );
  }
}

export function FeedPart({
  chatId,
  part,
  label,
}: {
  chatId: string;
  part: AutomationFeedPart;
  label: string;
}) {
  return (
    <div
      className={styles.part}
      data-testid="feed-part"
      data-part-id={part.id}
      data-part-state={part.state}
    >
      <PartBody
        chatId={chatId}
        view={partView(part)}
        label={`${label} · ${part.id}`}
      />
    </div>
  );
}
