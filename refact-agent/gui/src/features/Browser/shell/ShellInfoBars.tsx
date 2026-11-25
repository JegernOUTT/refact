import { useAppSelector } from "../../../hooks";
import { AgentActivityBanner } from "./AgentActivityBanner";
import { selectShellPending } from "./browserShellSlice";
import { FileChooserPrompt } from "./FileChooserPrompt";
import type { ShellTabProps } from "./types";

export type ShellInfoBarsProps = ShellTabProps;

export function ShellInfoBars({ runtimeId, tabId }: ShellInfoBarsProps) {
  const { chooser } = useAppSelector((state) =>
    selectShellPending(state, runtimeId, tabId),
  );
  return (
    <>
      <AgentActivityBanner runtimeId={runtimeId} tabId={tabId} />
      {runtimeId && chooser && (
        <FileChooserPrompt
          runtimeId={runtimeId}
          tabId={tabId}
          chooser={chooser}
        />
      )}
    </>
  );
}
