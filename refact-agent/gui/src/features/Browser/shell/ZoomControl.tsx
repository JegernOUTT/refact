import { Minus, Plus } from "lucide-react";
import { useState } from "react";
import {
  Button,
  Chip,
  IconButton,
  Popover,
  Tooltip,
} from "../../../components/ui";
import { useShellCommand, useShellCommands } from "./shellCommands";
import type { ShellTabProps } from "./types";
import {
  useBrowserZoomPreference,
  useBrowserZoomTarget,
} from "./useBrowserZoom";
import { DEFAULT_BROWSER_ZOOM, stepBrowserZoom } from "./zoomMath";
import styles from "./ZoomControl.module.css";

export type ZoomControlProps = ShellTabProps & {
  toolViewportOverride?: boolean;
};

const TOOL_VIEWPORT =
  "Zoom is unavailable while the agent controls the viewport.";

export function ZoomControl({
  runtimeId,
  tabId,
  toolViewportOverride,
}: ZoomControlProps) {
  const { projectId, url, scope, statusOverride, reportedZoom } =
    useBrowserZoomTarget(runtimeId, tabId);
  const disabled = toolViewportOverride ?? statusOverride;
  const zoom = useBrowserZoomPreference(projectId, url, disabled, scope);
  const commands = useShellCommands();
  const [open, setOpen] = useState(false);
  useShellCommand("openZoom", () => setOpen(true), Boolean(runtimeId));
  const applied = disabled ? DEFAULT_BROWSER_ZOOM : reportedZoom ?? zoom;
  const percent = `${Math.round(applied * 100)}%`;
  const preferredPercent = `${Math.round(zoom * 100)}%`;
  const showChip = applied !== DEFAULT_BROWSER_ZOOM;
  return (
    <Popover open={open} onOpenChange={setOpen} responsive={false}>
      <Tooltip content="Page zoom">
        <Popover.Trigger asChild>
          <Button
            type="button"
            aria-label={`Zoom ${percent}`}
            aria-hidden={!showChip || undefined}
            tabIndex={showChip ? undefined : -1}
            data-hidden={!showChip || undefined}
            className={styles.trigger}
            size="sm"
            variant="plain"
          >
            {showChip && <Chip radius="chip">{percent}</Chip>}
          </Button>
        </Popover.Trigger>
      </Tooltip>
      <Popover.Content align="end" className={styles.panel}>
        <strong>Page zoom</strong>
        <div className={styles.actions}>
          <IconButton
            aria-label="Zoom out"
            size="sm"
            icon={Minus}
            disabled={disabled || stepBrowserZoom(zoom, "out") === zoom}
            onClick={() => commands.dispatch("zoomOut")}
          />
          <output className={styles.percent}>{percent}</output>
          <IconButton
            aria-label="Zoom in"
            size="sm"
            icon={Plus}
            disabled={disabled || stepBrowserZoom(zoom, "in") === zoom}
            onClick={() => commands.dispatch("zoomIn")}
          />
          <Button
            size="sm"
            disabled={disabled || zoom === DEFAULT_BROWSER_ZOOM}
            onClick={() => commands.dispatch("zoomReset")}
          >
            Reset
          </Button>
        </div>
        {disabled ? (
          <div className={styles.reason}>{TOOL_VIEWPORT}</div>
        ) : preferredPercent !== percent ? (
          <div className={styles.reason}>
            Preferred zoom: {preferredPercent}
          </div>
        ) : null}
      </Popover.Content>
    </Popover>
  );
}
