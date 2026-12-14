import React, {
  useMemo,
  useState,
  useRef,
  useCallback,
  useEffect,
} from "react";
import { formatToolDisplayName } from "../../../utils/toolNameAliases";
import type { ToolCall } from "../../../services/refact/types";
import { Portal } from "../../Portal";
import { crossingHoverGap, onHoverInterrupt } from "../../ui/hover";
import styles from "./ToolCallTooltip.module.css";

const DELAY_MS = 10000;

const MAX_TOOLTIP_ENTRIES = 12;
const MAX_TOOLTIP_VALUE_LENGTH = 500;
const HIDDEN_ARGS_LABEL = "more arguments hidden";

function truncateTooltipValue(value: string): string {
  if (value.length <= MAX_TOOLTIP_VALUE_LENGTH) return value;
  return `${value.slice(0, MAX_TOOLTIP_VALUE_LENGTH)}… truncated (${
    value.length
  } chars)`;
}

function formatTooltipValue(value: unknown): string {
  const formatted =
    typeof value === "string" ? value : JSON.stringify(value, null, 2);
  return truncateTooltipValue(formatted);
}

function parseArgs(toolCall: ToolCall): [string, string][] {
  try {
    const parsed = JSON.parse(toolCall.function.arguments) as Record<
      string,
      unknown
    >;
    const parsedEntries = Object.entries(parsed);
    const entries = parsedEntries
      .slice(0, MAX_TOOLTIP_ENTRIES)
      .map(([k, v]) => [k, formatTooltipValue(v)] satisfies [string, string]);

    if (parsedEntries.length > MAX_TOOLTIP_ENTRIES) {
      entries.push(["…", HIDDEN_ARGS_LABEL]);
    }

    return entries;
  } catch {
    if (toolCall.function.arguments) {
      return [["(raw)", truncateTooltipValue(toolCall.function.arguments)]];
    }
    return [];
  }
}

interface ToolCallTooltipProps {
  toolCall: ToolCall;
  children: React.ReactNode;
}

export const ToolCallTooltip: React.FC<ToolCallTooltipProps> = ({
  toolCall,
  children,
}) => {
  const [visible, setVisible] = useState(false);
  const [pos, setPos] = useState({ x: 0, y: 0 });
  const wrapperRef = useRef<HTMLDivElement>(null);
  const popupRef = useRef<HTMLDivElement>(null);
  const timer = useRef<number>();
  const stopWatching = useRef<() => void>();

  const toolName = formatToolDisplayName(toolCall.function.name ?? "unknown");
  const entries = useMemo(
    () => (visible ? parseArgs(toolCall) : []),
    [toolCall, visible],
  );

  const clear = useCallback(() => {
    window.clearTimeout(timer.current);
    stopWatching.current?.();
    stopWatching.current = undefined;
  }, []);
  useEffect(() => clear, [clear]);

  const dismiss = () => {
    clear();
    setVisible(false);
  };
  const enter = () => {
    window.clearTimeout(timer.current);
    if (visible) return;
    stopWatching.current?.();
    stopWatching.current = onHoverInterrupt(dismiss);
    timer.current = window.setTimeout(() => {
      const rect = wrapperRef.current?.getBoundingClientRect();
      if (!rect) return;
      setPos({ x: rect.left, y: rect.top - 8 });
      setVisible(true);
    }, DELAY_MS);
  };
  const leave = (event: React.MouseEvent) => {
    window.clearTimeout(timer.current);
    if (crossingHoverGap(event, wrapperRef.current, popupRef.current)) {
      timer.current = window.setTimeout(dismiss, 100);
    } else dismiss();
  };

  return (
    <div ref={wrapperRef} onMouseEnter={enter} onMouseLeave={leave}>
      {children}
      {visible && (
        <Portal>
          <div
            ref={popupRef}
            className={styles.tooltipPopup}
            style={{ left: pos.x, top: pos.y, transform: "translateY(-100%)" }}
          >
            <div className={styles.toolName}>{toolName}</div>
            {entries.length > 0 && (
              <>
                <div className={styles.separator} />
                <div className={styles.args}>
                  {entries.map(([key, value]) => (
                    <div key={key} className={styles.argRow}>
                      <span className={styles.argKey}>{key}</span>
                      <span className={styles.argValue}>{value}</span>
                    </div>
                  ))}
                </div>
              </>
            )}
          </div>
        </Portal>
      )}
    </div>
  );
};
