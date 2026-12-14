import React from "react";
import { flushSync } from "react-dom";
import { Box } from "@radix-ui/themes";
import { ArchivedResults } from "./ArchivedResults";
import type { DisplayItem } from "./ChatContentDisplayItems";
import styles from "./ToolRunGroup.module.css";

const BATCH = 12;
export const WINDOW_MEMBERS = 40;
const OVERSCAN = 600;

type Props = {
  members: readonly DisplayItem[];
  renderMember: (item: DisplayItem) => React.ReactNode;
  target?: string;
};

function Member({
  member,
  renderMember,
}: Pick<Props, "renderMember"> & { member: DisplayItem }) {
  const results = member.type === "assistant" && member.archivedResults;
  return (
    <div className={styles.member} data-member-key={member.key}>
      {results ? (
        <ArchivedResults.Provider value={results}>
          {renderMember(member)}
        </ArchivedResults.Provider>
      ) : (
        renderMember(member)
      )}
    </div>
  );
}

type BatchRegistry = Map<HTMLDivElement, (near: boolean) => void>;

function useVisibleBatches() {
  const [batches] = React.useState<BatchRegistry>(() => new Map());
  React.useLayoutEffect(() => {
    const first = batches.keys().next().value;
    const container = first?.parentElement;
    const root = container?.closest<HTMLElement>("[data-virtuoso-scroller]");
    if (!container || !root) {
      for (const setNear of batches.values()) setNear(true);
      return;
    }
    const update = (event?: Event) => {
      const viewport = root.getBoundingClientRect();
      if (!viewport.height) return;
      const bounds = container.getBoundingClientRect();
      if (
        bounds.bottom < viewport.top - OVERSCAN ||
        bounds.top > viewport.bottom + OVERSCAN
      )
        return;
      const changes: (() => void)[] = [];
      let urgent = false;
      for (const [node, setNear] of batches) {
        const rect = node.getBoundingClientRect();
        const near =
          rect.top < viewport.bottom + OVERSCAN &&
          rect.bottom > viewport.top - OVERSCAN;
        if (near === (node.dataset.near === "true")) continue;
        if (
          near &&
          !node.childElementCount &&
          rect.top < viewport.bottom &&
          rect.bottom > viewport.top
        )
          urgent = true;
        changes.push(() => setNear(near));
      }
      // Commit the scroll window before paint; a deferred unmount can blank a later wheel frame.
      if (!changes.length) return;
      if (urgent || event)
        flushSync(() => changes.forEach((change) => change()));
      else changes.forEach((change) => change());
    };
    const resize = new ResizeObserver(() => update());
    resize.observe(container);
    resize.observe(root);
    root.addEventListener("scroll", update, { passive: true });
    return () => {
      root.removeEventListener("scroll", update);
      resize.disconnect();
    };
  }, [batches]);
  return batches;
}

function MemberBatch({
  members,
  renderMember,
  pinned,
  batches,
}: Props & { pinned: boolean; batches: BatchRegistry }) {
  const ref = React.useRef<HTMLDivElement>(null);
  const [near, setNear] = React.useState(false);
  const [focused, setFocused] = React.useState(false);
  const [height, setHeight] = React.useState<number>();
  const visible = near || focused || pinned;
  React.useLayoutEffect(() => {
    const node = ref.current;
    if (!node) return;
    batches.set(node, (next) => {
      if (!next && node.childElementCount) setHeight(node.offsetHeight);
      setNear(next);
    });
    return () => {
      batches.delete(node);
    };
  }, [batches]);
  return (
    <Box
      ref={ref}
      data-near={near}
      height={
        visible
          ? undefined
          : height === undefined
            ? `calc(${members.length} * var(--rf-transcript-row-h))`
            : `${height}px`
      }
      onFocusCapture={() => setFocused(true)}
      onBlurCapture={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget))
          setFocused(false);
      }}
    >
      {visible &&
        members.map((member) => (
          <Member
            key={member.key}
            member={member}
            renderMember={renderMember}
          />
        ))}
    </Box>
  );
}

export const ToolRunMembers = React.memo(function ToolRunMembers({
  members,
  target,
  renderMember,
}: Props) {
  if (members.length <= WINDOW_MEMBERS)
    return (
      <>
        {members.map((member) => (
          <Member
            key={member.key}
            member={member}
            renderMember={renderMember}
          />
        ))}
      </>
    );
  return (
    <WindowedMembers
      members={members}
      target={target}
      renderMember={renderMember}
    />
  );
});

function WindowedMembers({ members, target, renderMember }: Props) {
  const registry = useVisibleBatches();
  const batches = [];
  // Count from the newer end so prepending a page doesn't remount later cards.
  for (let end = members.length; end > 0; end -= BATCH) {
    const start = Math.max(0, end - BATCH);
    const batch = members.slice(start, end);
    const last = batch[batch.length - 1];
    batches.push(
      <MemberBatch
        key={last.key}
        batches={registry}
        members={batch}
        renderMember={renderMember}
        pinned={start === 0 || batch.some((member) => member.key === target)}
      />,
    );
  }
  return <>{batches.reverse()}</>;
}
