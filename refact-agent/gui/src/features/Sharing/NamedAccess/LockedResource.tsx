import { LockKeyhole } from "lucide-react";
import { EmptyState } from "../../../components/ui";

export function LockedResource({ kind }: { kind: "chat" | "task" }) {
  return (
    <EmptyState
      role="status"
      icon={LockKeyhole}
      title={`This ${kind} is not shared with you`}
      description="Ask an admin to share it with your account, then reopen it."
      variant="full"
    />
  );
}
