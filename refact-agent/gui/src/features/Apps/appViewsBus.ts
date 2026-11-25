import { isAppRecord } from "../../services/refact/apps";

export type AppViewEvent = {
  generation: string;
  seq: number;
  kind: string;
  data: unknown;
};

export function isAppViewEvent(event: unknown): event is AppViewEvent {
  return (
    isAppRecord(event) &&
    typeof event.generation === "string" &&
    typeof event.kind === "string" &&
    typeof event.seq === "number" &&
    Number.isSafeInteger(event.seq) &&
    event.seq >= 0
  );
}

type AppViewRow = {
  view_id: string;
  app_id: string;
  generation: string;
  revision: string;
};

type AppViews = {
  views: AppViewRow[];
  events: AppViewEvent[];
  sources: unknown[];
};

export function parseAppViews(payload: unknown): AppViews | undefined {
  if (
    !isAppRecord(payload) ||
    !Array.isArray(payload.views) ||
    !Array.isArray(payload.events) ||
    !Array.isArray(payload.sources)
  )
    return;
  return {
    views: payload.views.filter(
      (row: unknown): row is AppViewRow =>
        isAppRecord(row) &&
        typeof row.view_id === "string" &&
        typeof row.app_id === "string" &&
        typeof row.generation === "string" &&
        typeof row.revision === "string",
    ),
    events: payload.events.filter(isAppViewEvent),
    sources: payload.sources as unknown[],
  };
}

export class AppEventCursor {
  private readonly generations = new Map<string, number>();

  take(events: AppViewEvent[]): AppViewEvent[] {
    return events.filter(({ generation, seq }) => {
      if (seq <= (this.generations.get(generation) ?? -1)) return false;
      this.generations.set(generation, seq);
      if (this.generations.size > 16) {
        const oldest = this.generations.keys().next().value;
        if (oldest !== undefined) this.generations.delete(oldest);
      }
      return true;
    });
  }
}
