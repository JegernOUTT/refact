import type { DaemonEvent } from "../../../services/refact/daemon";

export function filterDaemonEvents(
  events: DaemonEvent[],
  kinds: ReadonlySet<string>,
  projectId: string | null,
): DaemonEvent[] {
  return events.filter(
    (event) =>
      (kinds.size === 0 || kinds.has(event.kind)) &&
      (projectId === null || event.project_id === projectId),
  );
}

export function timelineFollowAfterScroll(
  following: boolean,
  scrollTop: number,
): boolean {
  return following && scrollTop <= 0;
}

export function newestDaemonEventFirst(
  left: DaemonEvent,
  right: DaemonEvent,
): number {
  return (
    right.seq.length - left.seq.length || right.seq.localeCompare(left.seq)
  );
}

export function newLogLines(
  lines: string[],
  cleared: string[] | undefined,
): string[] {
  if (!cleared?.length || !lines.length) return lines;
  const prefix = [0];
  for (let index = 1, match = 0; index < lines.length; index++) {
    while (match > 0 && lines[index] !== lines[match])
      match = prefix[match - 1];
    if (lines[index] === lines[match]) match++;
    prefix.push(match);
  }
  let overlap = 0;
  for (const line of cleared) {
    while (overlap > 0 && line !== lines[overlap])
      overlap = prefix[overlap - 1];
    if (line === lines[overlap]) overlap++;
  }
  return lines.slice(overlap);
}
