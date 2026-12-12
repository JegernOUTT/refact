import { useEffect, useState } from "react";
import { Link2Off } from "lucide-react";
import { Button } from "../../../components/ui";
import {
  publicLinkApi,
  type PublicLinkSummary,
  type PublicShareTarget,
} from "../../../services/refact/publicShareApi";
import type { UsersProject } from "../../../services/refact/usersApi";
import { SettingsGroup } from "../../Settings/SettingsSection";
import styles from "./PublicLinkDialog.module.css";

function matches(link: PublicLinkSummary, target: PublicShareTarget) {
  return (
    link.targetId === target.id &&
    link.kind === target.kind &&
    (target.kind !== "message" ||
      (link.kind === "message" && link.chatId === target.chatId))
  );
}

function label(link: PublicLinkSummary) {
  const kind =
    link.kind === "message" ? "Message" : link.kind === "chat" ? "Chat" : "App";
  const mode =
    link.kind === "app"
      ? "Published"
      : link.mode === "live"
        ? "Live"
        : "Snapshot";
  return `${kind} · ${mode} · ${link.id.slice(0, 8)}`;
}

export function PublicLinks({
  project: { projectId, mount },
  target,
}: {
  project: UsersProject;
  target?: PublicShareTarget;
}) {
  const [state, setState] = useState<{
    api: ReturnType<typeof publicLinkApi>;
    links: PublicLinkSummary[];
  } | null>();
  const [revoking, setRevoking] = useState<string>();
  const [result, setResult] = useState<"revoked" | "failed">();
  useEffect(() => {
    const controller = new AbortController();
    const api = publicLinkApi({ projectId, mount }, controller.signal);
    void api.list().then(
      (links) => {
        if (!controller.signal.aborted) setState({ api, links });
      },
      () => {
        if (!controller.signal.aborted) setState(null);
      },
    );
    return () => controller.abort();
  }, [projectId, mount]);
  if (state === undefined)
    return (
      <p className={styles.text} role="status">
        Loading links…
      </p>
    );
  if (!state)
    return (
      <p className={styles.alert} role="alert">
        Couldn’t load public links.
      </p>
    );
  const { api, links } = state;
  const shown = target ? links.filter((link) => matches(link, target)) : links;
  const revoke = async (id: string) => {
    setRevoking(id);
    setResult(undefined);
    try {
      await api.revoke(id);
      setState({ api, links: links.filter((link) => link.id !== id) });
      setResult("revoked");
    } catch {
      setResult("failed");
    }
    setRevoking(undefined);
  };
  return (
    <div className={styles.section}>
      {shown.length === 0 ? (
        <p className={styles.text}>No active public links.</p>
      ) : (
        <ul className={styles.links} aria-label="Active public links">
          {shown.map((link) => (
            <li key={link.id}>
              <div>
                <strong>{label(link)}</strong>
                {!target && (
                  <p className={styles.text}>
                    {link.kind === "message" && <>{link.chatId} / </>}
                    {link.targetId}
                  </p>
                )}
              </div>
              <Button
                aria-label={`Revoke ${label(link)}`}
                disabled={revoking !== undefined}
                loading={revoking === link.id}
                leftIcon={Link2Off}
                onClick={() => void revoke(link.id)}
                variant="danger"
                size="sm"
              >
                Revoke
              </Button>
            </li>
          ))}
        </ul>
      )}
      {result === "failed" && (
        <p className={styles.alert} role="alert">
          Couldn’t revoke the link. It may still work.
        </p>
      )}
      {result === "revoked" && (
        <p className={styles.text} role="status">
          Public link revoked.
        </p>
      )}
    </div>
  );
}

export function ProjectPublicLinks({ project }: { project: UsersProject }) {
  const [open, setOpen] = useState(false);
  return (
    <SettingsGroup
      className={styles.projectLinks}
      title="Public links"
      description="Anyone with a public link can read it without signing in. Revoking a link can’t take back saved copies."
    >
      <div>
        <Button
          aria-expanded={open}
          onClick={() => setOpen(!open)}
          variant="soft"
        >
          {open ? "Hide public links" : "Manage public links"}
        </Button>
      </div>
      {open && <PublicLinks project={project} />}
    </SettingsGroup>
  );
}
