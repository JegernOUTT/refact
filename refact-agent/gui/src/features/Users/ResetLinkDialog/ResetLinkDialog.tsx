import classNames from "classnames";
import { Copy, TriangleAlert } from "lucide-react";
import React, { useState } from "react";

import { Button, Dialog, Icon } from "../../../components/ui";
import { parseAuthRoute } from "../../Auth/authRoute";
import type { UsersViewer } from "../UsersPanel";
import styles from "./ResetLinkDialog.module.css";

export interface ResetLinkAccount {
  id: string;
  username: string;
}

export interface ResetLinkOpening {
  readonly openingSequence: number;
  readonly viewer: UsersViewer;
  readonly projectId: string;
  readonly mount?: string;
}

export interface ConfirmedResetLink extends ResetLinkOpening {
  accountId: string;
  url: string;
  expiresAt?: number;
}

export type ResetLinkState =
  | { status: "pending" }
  | { status: "failed" }
  | { status: "ready"; link: ConfirmedResetLink };

export interface ResetLinkDialogProps extends ResetLinkOpening {
  open: boolean;
  account: ResetLinkAccount;
  link: ResetLinkState;
  copyText: ((text: string) => Promise<void>) | null;
  onClose: () => void;
}

interface ShownLink {
  url: string;
  expiresAt: number | null;
}

interface CopyAttempt {
  url: string;
  phase: "pending" | "copied" | "failed";
}

function canReset(viewer: UsersViewer): boolean {
  return (
    viewer.kind === "owner" ||
    (viewer.kind === "account" && viewer.role === "admin")
  );
}

function viewerKey(viewer: UsersViewer | null | undefined): string | null {
  if (!viewer) return null;
  return JSON.stringify([
    viewer.kind,
    viewer.kind === "unauthenticated" ? null : viewer.accountId,
    viewer.kind === "account" ? viewer.role : null,
  ]);
}

function validExpiry(expiresAt: number | undefined): number | null | false {
  if (expiresAt === undefined) return null;
  return Number.isNaN(new Date(expiresAt).getTime()) ? false : expiresAt;
}

function parsedUrl(url: string): URL | null {
  try {
    return new URL(url);
  } catch {
    return null;
  }
}

function shownLink({
  link: state,
  openingSequence,
  viewer,
  projectId,
  mount,
  account,
}: ResetLinkDialogProps): ShownLink | null {
  if (state.status !== "ready") return null;
  const { link } = state;
  const projectMount = `/p/${encodeURIComponent(projectId)}/`;
  if (
    link.mount !== mount ||
    (mount !== undefined &&
      (mount !== window.location.pathname ||
        (mount !== "/" && mount !== projectMount))) ||
    link.openingSequence !== openingSequence ||
    viewerKey(link.viewer) !== viewerKey(viewer) ||
    projectId === "" ||
    link.projectId !== projectId ||
    link.accountId !== account.id
  ) {
    return null;
  }
  const expiresAt = validExpiry(link.expiresAt);
  if (expiresAt === false) return null;
  const url = parsedUrl(link.url);
  if (
    url === null ||
    url.href !== link.url ||
    (url.protocol !== "https:" && url.protocol !== "http:") ||
    url.origin !== window.location.origin ||
    url.username !== "" ||
    url.password !== "" ||
    url.pathname !== (mount ?? projectMount) ||
    url.search !== "" ||
    parseAuthRoute(url.hash).type !== "reset"
  ) {
    return null;
  }
  return { url: link.url, expiresAt };
}

function expiryLabel(expiresAt: number): string {
  return new Date(expiresAt).toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
}

export function ResetLinkDialog(props: ResetLinkDialogProps) {
  const { open, viewer, projectId, account, openingSequence } = props;
  const key = open
    ? JSON.stringify([viewerKey(viewer), projectId, account.id, props.mount])
    : "closed";
  const [latest, setLatest] = useState<{
    sequence: number;
    key: string | null;
  }>({ sequence: 0, key: null });
  const fresh =
    Number.isSafeInteger(openingSequence) && openingSequence > latest.sequence;
  const current =
    fresh || (openingSequence === latest.sequence && key === latest.key);
  if (fresh) {
    setLatest({ sequence: openingSequence, key });
  } else if (!current && latest.key !== null) {
    setLatest({ ...latest, key: null });
  }

  return (
    <ResetLinkSession
      key={current ? `${key}:${openingSequence}` : key}
      {...props}
      current={current}
    />
  );
}

function ResetLinkSession(props: ResetLinkDialogProps & { current: boolean }) {
  const { open, viewer, account, link, copyText, onClose, current } = props;
  const [copy, setCopy] = useState<CopyAttempt | null>(null);
  const allowed = canReset(viewer);
  const shown = open && allowed && current ? shownLink(props) : null;
  if (copy !== null && copy.url !== shown?.url) {
    setCopy(null);
  }
  const phase = copy?.phase;

  const copyLink = async (
    url: string,
    write: (text: string) => Promise<void>,
  ) => {
    const attempt: CopyAttempt = { url, phase: "pending" };
    setCopy(attempt);
    const settle = (phase: "copied" | "failed") =>
      setCopy((current) => (current === attempt ? { url, phase } : current));
    try {
      await write(url);
      settle("copied");
    } catch {
      settle("failed");
    }
  };

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          onClose();
        }
      }}
    >
      <Dialog.Content maxWidth="calc(var(--rf-space-6) * 16)">
        {!allowed ? (
          <>
            <Dialog.Title>Password reset link</Dialog.Title>
            <Dialog.Description>
              Only the owner or an admin can create password reset links.
            </Dialog.Description>
          </>
        ) : (
          <>
            <Dialog.Title>
              Password reset link for{" "}
              <span className="rf-wrap-anywhere">{account.username}</span>
            </Dialog.Title>
            <Dialog.Description>
              Opening it lets {account.username} choose a new password. Once
              it’s saved, their other sessions are signed out.
            </Dialog.Description>
            <div className={styles.body}>
              {shown !== null ? (
                <>
                  <p className={styles.text}>
                    It works once.
                    {shown.expiresAt !== null ? (
                      <>
                        {" "}
                        It expires{" "}
                        <time
                          dateTime={new Date(shown.expiresAt).toISOString()}
                        >
                          {expiryLabel(shown.expiresAt)}
                        </time>
                        .
                      </>
                    ) : null}
                  </p>
                  <div className={styles.linkRow}>
                    <input
                      aria-label="Reset link"
                      autoComplete="off"
                      className={styles.url}
                      readOnly
                      spellCheck={false}
                      type="text"
                      value={shown.url}
                    />
                    {copyText !== null ? (
                      <Button
                        disabled={phase === "pending"}
                        leftIcon={Copy}
                        onClick={() => void copyLink(shown.url, copyText)}
                        variant="soft"
                      >
                        Copy link
                      </Button>
                    ) : null}
                  </div>
                  {copyText === null ? (
                    <p className={styles.text}>
                      Copying is off here. Select the link and copy it manually.
                    </p>
                  ) : null}
                  {phase === "copied" ? (
                    <Notice role="status">Reset link copied.</Notice>
                  ) : null}
                  {phase === "failed" ? (
                    <Notice role="alert">
                      Couldn’t copy the reset link. Select it and copy it
                      manually.
                    </Notice>
                  ) : null}
                </>
              ) : link.status === "pending" ? (
                <Notice role="status">Creating the reset link…</Notice>
              ) : link.status === "failed" ? (
                <Notice role="alert">
                  Couldn’t create the reset link. Close this and try again.
                </Notice>
              ) : (
                <Notice role="alert">
                  This reset link can’t be shown. Close this and create a new
                  one.
                </Notice>
              )}
            </div>
          </>
        )}
        <Dialog.Footer>
          <Dialog.Close asChild>
            <Button variant={shown !== null ? "primary" : "soft"}>
              {shown !== null ? "Done" : "Close"}
            </Button>
          </Dialog.Close>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog>
  );
}

interface NoticeProps {
  role: "status" | "alert";
  children: React.ReactNode;
}

function Notice({ role, children }: NoticeProps) {
  return (
    <p
      className={classNames(styles.notice, role === "alert" && styles.alert)}
      role={role}
    >
      {role === "alert" ? (
        <Icon icon={TriangleAlert} size="sm" tone="danger" />
      ) : null}
      <span>{children}</span>
    </p>
  );
}
