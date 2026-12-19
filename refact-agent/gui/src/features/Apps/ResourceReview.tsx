import { useState } from "react";
import { Button, Dialog, FieldError } from "../../components/ui";
import { isAppRecord } from "../../services/refact/apps";
import styles from "./AppRecipe.module.css";

const labels = new Map([
  ["agents", "Child agent titles, activity and pending counts"],
  ["goal", "Goal text, progress, budget and stop reason"],
  ["questions", "Pending questions and available choices"],
  ["tasks", "Goal tasks, descriptions and status"],
  ["verification", "Verification status, criteria and gaps"],
  ["status", "Chat title and activity"],
  ["usage", "Model usage, cost and context"],
  ["worktree", "Worktree status"],
]);

function declared(sources: unknown[]) {
  const items = new Set<string>();
  for (const source of sources) {
    if (
      !isAppRecord(source) ||
      !isAppRecord(source.driver) ||
      source.driver.type !== "internal"
    )
      continue;
    const topic = source.driver.topic;
    if (typeof topic !== "string" || !topic.startsWith("refact.")) continue;
    const name = topic.slice(7);
    if (
      labels.has(name) &&
      Array.isArray(source.permissions) &&
      source.permissions.some(
        (p: unknown) =>
          isAppRecord(p) && p.type === "internal" && p.topic === topic,
      )
    )
      items.add(name);
  }
  return Array.from(items);
}

export function ResourceReview({
  sources,
  revision,
  chatId,
  change,
}: {
  sources: unknown[];
  revision: string;
  chatId: string;
  change: (name: string, allow: boolean) => Promise<void>;
}) {
  const [open, setOpen] = useState(false);
  const [granted, setGranted] = useState<string[]>([]);
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const names = declared(sources);
  if (!names.length) return null;
  async function decide(name: string, allow: boolean) {
    setBusy(true);
    setError(undefined);
    try {
      await change(name, allow);
      setGranted((prev) =>
        allow ? [...prev, name] : prev.filter((entry) => entry !== name),
      );
    } catch {
      setError(
        "Access was not confirmed. Check the published source grant and current view. Close the App to end all view permissions.",
      );
    } finally {
      setBusy(false);
    }
  }
  return (
    <div className={styles.notice}>
      <Button size="sm" onClick={() => setOpen(true)}>
        Review chat access ({granted.length}/{names.length})
      </Button>
      <Dialog open={open} onOpenChange={setOpen}>
        <Dialog.Content>
          <Dialog.Title>Share chat data with this view?</Dialog.Title>
          <Dialog.Description>
            Chat {chatId} · App revision {revision}. Only allow trusted code.
            The App can save data or include it in events. Revoking stops future
            reads, not copies already made.
          </Dialog.Description>
          <p>
            Each resource needs a separate published source grant. View access
            expires when the view closes or is replaced.
          </p>
          {names.map((name) => {
            const allowed = granted.includes(name);
            return (
              <div className={styles.notice} key={name}>
                <span>{labels.get(name)}</span>
                <Button
                  disabled={busy}
                  size="sm"
                  onClick={() => {
                    void decide(name, !allowed);
                  }}
                >
                  {allowed ? "Revoke" : "Allow"} {name}
                </Button>
              </div>
            );
          })}
          {error && <FieldError>{error}</FieldError>}
          <Dialog.Footer>
            <Button onClick={() => setOpen(false)}>Done</Button>
          </Dialog.Footer>
        </Dialog.Content>
      </Dialog>
    </div>
  );
}
