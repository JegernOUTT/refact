import { Target } from "lucide-react";
import { IconButton } from "../../../components/ui";
import type { ShellTabProps } from "./types";
import { useFollowAgent } from "./useFollowAgent";

export type FollowAgentToggleProps = ShellTabProps;

export function FollowAgentToggle(props: FollowAgentToggleProps) {
  const { browserWindow, enabled, setEnabled } = useFollowAgent(props);
  if (!browserWindow) return null;
  return (
    <IconButton
      type="button"
      size="sm"
      variant="ghost"
      icon={Target}
      aria-label="Follow agent"
      aria-pressed={enabled}
      title="Follow agent"
      onClick={() => setEnabled(!enabled)}
    />
  );
}
