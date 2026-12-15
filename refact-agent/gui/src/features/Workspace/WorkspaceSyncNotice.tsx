import { Button } from "../../components/ui";
import type { SyncIssue } from "./sharedWorkspaceStatus";
import styles from "./WorkspaceSyncNotice.module.css";

const messages: Record<SyncIssue, string> = {
  conflict:
    "The workspace changed or its name is taken. Your edit wasn’t saved.",
  denied:
    "This workspace is unavailable or you don’t have permission to save this change.",
  load: "Couldn’t load shared workspaces. Changes aren’t syncing.",
  save: "Couldn’t save the workspace. Your edits are still in this tab.",
};

export function WorkspaceSyncNotice({
  issue,
  recover,
  saveCopy,
  volatile,
}: {
  issue: SyncIssue;
  recover: (discard: boolean) => void;
  saveCopy?: () => void;
  volatile?: boolean;
}) {
  const discard = issue === "conflict" || issue === "denied";
  return (
    <div role="alert" className={styles.notice}>
      <span>
        {messages[issue]}
        {volatile && " Reloading this tab will lose unsaved edits."}
      </span>
      {saveCopy && (
        <Button size="sm" variant="soft" onClick={saveCopy}>
          Save as a shareable copy
        </Button>
      )}
      <Button size="sm" variant="plain" onClick={() => recover(discard)}>
        {discard ? "Discard edit and reload" : "Retry sync"}
      </Button>
    </div>
  );
}
