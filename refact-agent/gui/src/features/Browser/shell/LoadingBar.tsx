import { useState } from "react";
import { useAppSelector } from "../../../hooks";
import { selectShellTab } from "./browserShellSlice";
import type { ShellTabProps } from "./types";
import styles from "./LoadingBar.module.css";

export type LoadingBarProps = ShellTabProps;

export function LoadingBar({ runtimeId, tabId }: LoadingBarProps) {
  const tab = useAppSelector((state) =>
    selectShellTab(state, runtimeId, tabId),
  );
  if (!tab?.loading) return null;
  return (
    <NavigationProgress
      key={`${runtimeId}:${tabId}:${tab.url}`}
      current={tab.progress}
    />
  );
}

const NAVIGATION_START_PROGRESS = 0.1;

function NavigationProgress({ current }: { current: number }) {
  const [progress, setProgress] = useState(current);
  const next =
    current <= NAVIGATION_START_PROGRESS
      ? current
      : Math.max(progress, current);
  if (next !== progress) setProgress(next);
  return (
    <progress
      className={styles.bar}
      aria-label="Page loading"
      max={1}
      value={next}
    />
  );
}
