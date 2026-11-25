import { CircleHelp, Globe, Lock, LockKeyhole, Unlock } from "lucide-react";
import { useAppSelector } from "../../../hooks";
import type {
  ShellSecurity,
  ShellSecurityLevel,
} from "../../../services/refact/browserShellEvents";
import { selectShellTab } from "./browserShellSlice";
import type { ShellTabProps } from "./types";

export const SECURITY = {
  secure: {
    label: "Secure",
    icon: Lock,
    tone: "default",
    summary: "The browser reports a secure connection.",
  },
  warning: {
    label: "Security warning",
    icon: LockKeyhole,
    tone: "warning",
    summary: "The browser cannot verify that this connection is secure.",
  },
  insecure: {
    label: "Not secure",
    icon: Unlock,
    tone: "danger",
    summary: "The browser reports that this connection is not secure.",
  },
  neutral: {
    label: "Local or internal page",
    icon: Globe,
    tone: "muted",
    summary: "This is a local or browser-internal page.",
  },
  unknown: {
    label: "Security status unknown",
    icon: CircleHelp,
    tone: "muted",
    summary:
      "No security information has been reported for this navigation yet.",
  },
} as const;

export function indicatorLevel(
  security: ShellSecurity | undefined,
): ShellSecurityLevel {
  if (!security) return "unknown";
  if (security.level === "secure" && security.mixed_content) return "warning";
  return security.level;
}

export function useSecurityLabel({ runtimeId, tabId }: ShellTabProps) {
  return useAppSelector((state) => {
    const tab = selectShellTab(state, runtimeId, tabId);
    return SECURITY[indicatorLevel(tab?.security)].label;
  });
}
