import classNames from "classnames";
import { Eye, EyeOff, TriangleAlert } from "lucide-react";
import React, { useId, useState } from "react";

import { Button, Dialog, Icon, IconButton } from "../../../components/ui";
import type { UsersViewer } from "../UsersPanel";
import styles from "./FirstAdminDialog.module.css";

export type FirstAdminEnablement = "available" | "unavailable";

export interface FirstAdminDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  viewer: UsersViewer;
  enablement: FirstAdminEnablement;
  suggestedUsername?: string;
  failed?: boolean;
}

function setupMount(pathname: string): string | null {
  return pathname === "/" || /^\/p\/[A-Za-z0-9_-]+\/$/.test(pathname)
    ? pathname
    : null;
}

function EnableForm({
  formId,
  suggestedUsername,
  failed,
}: {
  formId: string;
  suggestedUsername?: string;
  failed: boolean;
}) {
  const usernameId = useId();
  const usernameHelpId = useId();
  const passwordId = useId();
  const passwordHelpId = useId();
  const [initialUsername] = useState(suggestedUsername ?? "");
  const [passwordShown, setPasswordShown] = useState(false);

  return (
    <form
      action="v1/auth/enable"
      className={styles.form}
      id={formId}
      method="post"
      noValidate
    >
      <div className={styles.field}>
        <label className={styles.label} htmlFor={usernameId}>
          Username
        </label>
        <input
          aria-describedby={initialUsername ? usernameHelpId : undefined}
          autoCapitalize="none"
          autoComplete="username"
          autoCorrect="off"
          className={styles.input}
          defaultValue={initialUsername}
          id={usernameId}
          name="username"
          spellCheck={false}
          type="text"
        />
        {initialUsername ? (
          <small className={styles.help} id={usernameHelpId}>
            Suggested from your system user name.
          </small>
        ) : null}
      </div>
      <div className={styles.field}>
        <label className={styles.label} htmlFor={passwordId}>
          Password
        </label>
        <div className={styles.passwordControl}>
          <input
            aria-describedby={passwordHelpId}
            autoComplete="new-password"
            className={classNames(styles.input, styles.passwordInput)}
            id={passwordId}
            name="password"
            type={passwordShown ? "text" : "password"}
          />
          <IconButton
            aria-controls={passwordId}
            aria-label="Show password"
            aria-pressed={passwordShown}
            className={styles.reveal}
            icon={passwordShown ? EyeOff : Eye}
            onClick={() => setPasswordShown((shown) => !shown)}
            size="sm"
          />
        </div>
        <small className={styles.help} id={passwordHelpId}>
          At least 8 characters.
        </small>
      </div>
      {failed ? (
        <p className={styles.error} role="alert">
          <Icon icon={TriangleAlert} size="sm" tone="danger" />
          Could not turn on multi-user mode. Check the username and password,
          then try again.
        </p>
      ) : null}
    </form>
  );
}

export const FirstAdminDialog: React.FC<FirstAdminDialogProps> = ({
  open,
  onOpenChange,
  viewer,
  enablement,
  suggestedUsername,
  failed = false,
}) => {
  const formId = useId();
  const mount = setupMount(window.location.pathname);
  const context =
    viewer.kind === "owner" && enablement === "available" && mount !== null
      ? JSON.stringify([mount, viewer.accountId])
      : null;

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <Dialog.Content>
        <Dialog.Title>Create your admin account</Dialog.Title>
        <Dialog.Description>
          Multi-user mode needs an admin. This browser signs in right away and
          stays signed in.
        </Dialog.Description>
        {context === null ? (
          <p className={styles.notice}>
            {viewer.kind === "owner"
              ? "Multi-user mode can’t be turned on here right now."
              : "Only the owner can turn on multi-user mode."}
          </p>
        ) : (
          <EnableForm
            failed={failed}
            formId={formId}
            key={context}
            suggestedUsername={suggestedUsername}
          />
        )}
        <Dialog.Footer>
          <Dialog.Close asChild>
            <Button variant="soft">
              {context === null ? "Close" : "Cancel"}
            </Button>
          </Dialog.Close>
          {context === null ? null : (
            <Button form={formId} type="submit" variant="primary">
              Turn on and sign in
            </Button>
          )}
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog>
  );
};

FirstAdminDialog.displayName = "FirstAdminDialog";
