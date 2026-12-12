import classNames from "classnames";
import { Copy, Globe, Link2Off, TriangleAlert } from "lucide-react";
import React, { useId, useState } from "react";

import { Checkbox } from "../../../components/Checkbox";
import {
  Button,
  Dialog,
  Field,
  Icon,
  SegmentedControl,
} from "../../../components/ui";
import styles from "./PublicLinkDialog.module.css";

export type PublicLinkKind = "message" | "chat" | "app";
export type PublicLinkMode = "snapshot" | "live";
export type PublicLinkAuthority = "owner" | "admin";

export interface PublicLinkTarget {
  kind: PublicLinkKind;
  id: string;
}

export type PublicLinkRequest =
  | { kind: "message" | "chat"; id: string; mode: PublicLinkMode }
  | { kind: "app"; id: string };

export interface PublicLink {
  id: string;
  url: string;
}

export interface PublicLinkDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  target: PublicLinkTarget;
  authority: PublicLinkAuthority | null;
  createLink: (request: PublicLinkRequest) => Promise<PublicLink>;
  revokeLink: (linkId: string) => Promise<void>;
  copyText: ((text: string) => Promise<void>) | null;
  existingLinks?: React.ReactNode;
  returnFocusTo?: HTMLElement;
}

type SessionProps = Omit<PublicLinkDialogProps, "open" | "onOpenChange">;

type SharedLink = PublicLink & { mode: PublicLinkMode | null };

type Operation = "create" | "copy" | "revoke";

type Notice = { role: "status" | "alert"; text: string };

const DESCRIPTIONS: Record<PublicLinkKind, string> = {
  message:
    "A read-only link to this message only, never the messages around it.",
  chat: "A read-only link to this chat.",
  app: "A read-only link to the published App. App actions and saving are off for recipients.",
};

const MODE_TEXT: Record<"message" | "chat", Record<PublicLinkMode, string>> = {
  message: {
    snapshot: "Shows the message as it is now. Later edits aren't shared.",
    live: "Live: later edits to this message become visible to anyone with the link.",
  },
  chat: {
    snapshot:
      "Shows the chat as it is now. Later edits and replies aren't shared.",
    live: "Live: later edits and new replies become visible to anyone with the link.",
  },
};

const LIVE_CONFIRMATIONS: Record<"message" | "chat", string> = {
  message: "I understand later edits to this message will be visible",
  chat: "I understand later edits and new replies will be visible",
};

function isMode(value: string): value is PublicLinkMode {
  return value === "snapshot" || value === "live";
}

function isAuthority(value: unknown): value is PublicLinkAuthority {
  return value === "owner" || value === "admin";
}

const PublicLinkSession: React.FC<SessionProps> = ({
  target,
  authority,
  createLink,
  revokeLink,
  copyText,
  existingLinks,
  returnFocusTo,
}) => {
  const { kind, id } = target;
  const urlId = useId();
  const [mode, setMode] = useState<PublicLinkMode>("snapshot");
  const [liveConfirmed, setLiveConfirmed] = useState(false);
  const [link, setLink] = useState<SharedLink | null>(null);
  const [pending, setPending] = useState<Operation | null>(null);
  const [notice, setNotice] = useState<Notice | null>(null);

  const canCreate =
    pending === null &&
    (kind === "app" || mode === "snapshot" || liveConfirmed);

  const create = async () => {
    if (authority === null || link !== null || !canCreate) return;
    const request: PublicLinkRequest =
      kind === "app" ? { kind, id } : { kind, id, mode };
    setPending("create");
    setNotice(null);
    try {
      const created = await createLink(request);
      setLink({
        id: created.id,
        url: created.url,
        mode: request.kind === "app" ? null : request.mode,
      });
    } catch {
      setNotice({ role: "alert", text: "Couldn't create the link." });
    }
    setPending(null);
  };

  const copy = async (url: string) => {
    if (authority === null || pending !== null || copyText === null) return;
    setPending("copy");
    setNotice(null);
    try {
      await copyText(url);
      setNotice({ role: "status", text: "Link copied." });
    } catch {
      setNotice({
        role: "alert",
        text: "Couldn't copy the link. Select it and copy it manually.",
      });
    }
    setPending(null);
  };

  const revoke = async (linkId: string) => {
    if (authority === null || pending !== null) return;
    setPending("revoke");
    setNotice(null);
    try {
      await revokeLink(linkId);
      setLink(null);
      setMode("snapshot");
      setLiveConfirmed(false);
      setNotice({
        role: "status",
        text: "Link revoked. Copies people already saved can't be taken back.",
      });
    } catch {
      setNotice({
        role: "alert",
        text: "Couldn't revoke the link. It may still work.",
      });
    }
    setPending(null);
  };

  return (
    <Dialog.Content
      maxWidth="calc(var(--rf-space-6) * 18)"
      onCloseAutoFocus={(event) => {
        if (returnFocusTo?.isConnected) {
          event.preventDefault();
          returnFocusTo.focus();
        }
      }}
    >
      <Dialog.Title>Public link</Dialog.Title>
      <Dialog.Description>{DESCRIPTIONS[kind]}</Dialog.Description>
      {authority === null ? (
        <p className={styles.text}>
          Only the owner or an admin can create or revoke public links.
        </p>
      ) : (
        <div className={styles.body}>
          <div className={styles.audience}>
            <Icon className={styles.audienceIcon} icon={Globe} tone="warning" />
            <div className={styles.audienceCopy}>
              <p className={styles.audienceTitle}>
                Anyone with the link, no sign-in
              </p>
              <p className={styles.text}>
                Not a member invite: whoever has the link can open it, and you
                can&apos;t limit it to named people.
              </p>
            </div>
          </div>
          {link === null ? (
            <div className={styles.section}>
              {kind === "app" ? null : (
                <>
                  <SegmentedControl
                    aria-label="What the link shows"
                    onValueChange={(value) => {
                      if (!isMode(value)) return;
                      setMode(value);
                      setLiveConfirmed(false);
                    }}
                    options={[
                      {
                        value: "snapshot",
                        label: "Snapshot",
                        disabled: pending !== null,
                      },
                      {
                        value: "live",
                        label: "Live",
                        disabled: pending !== null,
                      },
                    ]}
                    value={mode}
                  />
                  <p className={styles.text}>{MODE_TEXT[kind][mode]}</p>
                  {mode === "live" ? (
                    <Checkbox
                      checked={liveConfirmed}
                      disabled={pending !== null}
                      onCheckedChange={(checked) =>
                        setLiveConfirmed(checked === true)
                      }
                    >
                      {LIVE_CONFIRMATIONS[kind]}
                    </Checkbox>
                  ) : null}
                </>
              )}
              {existingLinks && (kind === "app" || mode === "snapshot") && (
                <p className={styles.text}>
                  {kind === "app" ? "Only static content is supported. " : null}
                  This copy stays available even if the original is deleted,
                  until you revoke the link.
                </p>
              )}
              <Button
                className={styles.create}
                disabled={!canCreate}
                loading={pending === "create"}
                onClick={() => void create()}
                variant="primary"
              >
                Create link
              </Button>
              {existingLinks}
            </div>
          ) : (
            <div className={styles.section}>
              {kind !== "app" && link.mode !== null ? (
                <p className={styles.text}>{MODE_TEXT[kind][link.mode]}</p>
              ) : null}
              {existingLinks && (
                <p className={styles.text}>
                  Link {link.id.slice(0, 8)} · Copy the URL now. Only the link
                  ID is shown later.
                </p>
              )}
              <Field htmlFor={urlId} label="Public link">
                <input
                  className={styles.url}
                  id={urlId}
                  readOnly
                  spellCheck={false}
                  type="text"
                  value={link.url}
                />
              </Field>
              {copyText === null ? (
                <p className={styles.text}>
                  Copying is off here, so nothing goes to your clipboard.
                </p>
              ) : null}
              <div className={styles.actions}>
                {copyText === null ? null : (
                  <Button
                    disabled={pending !== null}
                    leftIcon={Copy}
                    onClick={() => void copy(link.url)}
                    variant="soft"
                  >
                    Copy link
                  </Button>
                )}
                <Button
                  disabled={pending !== null}
                  leftIcon={Link2Off}
                  loading={pending === "revoke"}
                  onClick={() => void revoke(link.id)}
                  variant="danger"
                >
                  Revoke link
                </Button>
              </div>
              <p className={styles.text}>
                Revoking can&apos;t take back copies people already saved.
              </p>
            </div>
          )}
          {notice === null ? null : (
            <p
              className={classNames(
                styles.notice,
                notice.role === "alert" && styles.alert,
              )}
              role={notice.role}
            >
              {notice.role === "alert" ? (
                <Icon icon={TriangleAlert} size="sm" tone="danger" />
              ) : null}
              {notice.text}
            </p>
          )}
        </div>
      )}
      <Dialog.Footer>
        <Dialog.Close asChild>
          <Button variant="soft">Done</Button>
        </Dialog.Close>
      </Dialog.Footer>
    </Dialog.Content>
  );
};

export const PublicLinkDialog: React.FC<PublicLinkDialogProps> = ({
  open,
  onOpenChange,
  authority,
  ...session
}) => {
  const granted = isAuthority(authority) ? authority : null;
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <PublicLinkSession
        key={`${session.target.kind}:${session.target.id}:${granted ?? "none"}`}
        authority={granted}
        {...session}
      />
    </Dialog>
  );
};
