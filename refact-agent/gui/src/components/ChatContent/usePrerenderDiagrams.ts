import { useCallback, useRef } from "react";
import type { ListRange } from "react-virtuoso";
import { useAppearance } from "../../hooks/useAppearance";
import {
  mermaidSources,
  prerenderMermaid,
  type MermaidTheme,
} from "../Markdown/mermaidRender";
import type { ArchivedChatRow } from "./LoadChatHistory";
import type { TranscriptDisplayItem } from "./toolRunGroups";

const PRERENDER_ROWS = 6;
const sourcesByMessage = new WeakMap<object, string[]>();

function diagramSources(
  row: ArchivedChatRow | TranscriptDisplayItem,
): string[] {
  const item = row.type === "archived" ? row.item : row;
  if (item?.type !== "assistant") return [];
  const { message } = item;
  const known = sourcesByMessage.get(message);
  if (known) return known;
  const sources =
    typeof message.content === "string" ? mermaidSources(message.content) : [];
  sourcesByMessage.set(message, sources);
  return sources;
}

// Rows just outside the rendered range draw their diagrams while the page is
// idle, so they mount at their final height instead of growing on screen.
export function usePrerenderDiagrams(
  items: readonly (ArchivedChatRow | TranscriptDisplayItem)[],
  firstItemIndex: number,
  onRangeChanged?: (range: ListRange) => void,
) {
  const { appearance } = useAppearance();
  const theme: MermaidTheme = appearance === "dark" ? "dark" : "light";
  const latest = useRef({ items, firstItemIndex, theme });
  latest.current = { items, firstItemIndex, theme };
  // The list repeats its range to every new listener, so this one is stable.
  return useCallback(
    (range: ListRange) => {
      onRangeChanged?.(range);
      const { items, firstItemIndex, theme } = latest.current;
      const first = range.startIndex - firstItemIndex;
      const last = range.endIndex - firstItemIndex;
      // Farthest first: the newest request renders first.
      for (let distance = PRERENDER_ROWS; distance > 0; distance--) {
        for (const index of [first - distance, last + distance]) {
          const row = index >= 0 ? items.at(index) : undefined;
          if (!row) continue;
          for (const source of diagramSources(row))
            prerenderMermaid(source, theme);
        }
      }
    },
    [onRangeChanged],
  );
}
