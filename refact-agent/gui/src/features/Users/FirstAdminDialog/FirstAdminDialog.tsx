import classNames from "classnames";
import { Eye, EyeOff, TriangleAlert } from "lucide-react";
import React, { useId, useState } from "react";

import {
  Button,
  Dialog,
  FieldError,
  Icon,
  IconButton,
} from "../../../components/ui";
import { useUsernameValidation } from "../../Auth/accountValidation";
import { authFormAction } from "../../Auth/authRoute";
import type { UsersViewer } from "../UsersPanel";
import styles from "./FirstAdminDialog.module.css";

export type FirstAdminEnablement = "available" | "unavailable";

export interface FirstAdminDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  viewer: UsersViewer;
  enablement: FirstAdminEnablement;
  setupIdentity?: string;
  resume?: true;
  suggestedUsername?: string;
  failed?: boolean;
}

const ENABLE_ACTION = "v1/auth/enable";

function setupMount(pathname: string): string | null {
  return pathname === "/" || /^\/p\/[A-Za-z0-9_-]+\/$/.test(pathname)
    ? pathname
    : null;
}

function targetsMount(form: HTMLFormElement, mount: string): boolean {
  return (
    setupMount(window.location.pathname) === mount &&
    authFormAction(form)?.href ===
      `${window.location.origin}${mount}${ENABLE_ACTION}`
  );
}

function EnableForm({
  formId,
  mount,
  suggestedUsername,
  failed,
  onRetarget,
}: {
  formId: string;
  mount: string;
  suggestedUsername?: string;
  failed: boolean;
  onRetarget: () => void;
}) {
  const usernameId = useId();
  const usernameHelpId = useId();
  const passwordId = useId();
  const validation = useUsernameValidation();
  const [initialUsername] = useState(suggestedUsername ?? "");
  const [passwordShown, setPasswordShown] = useState(false);

  return (
    <form
      action={ENABLE_ACTION}
      className={styles.form}
      id={formId}
      method="post"
      onSubmit={(event) => {
        if (!targetsMount(event.currentTarget, mount)) {
          event.preventDefault();
          onRetarget();
          return;
        }
        validation.validate(event);
      }}
    >
      <div className={styles.field}>
        <label className={styles.label} htmlFor={usernameId}>
          Username
        </label>
        <input
          aria-describedby={
            validation.error ?? initialUsername ? usernameHelpId : undefined
          }
          aria-invalid={validation.error ? true : undefined}
          autoCapitalize="none"
          autoComplete="username"
          autoCorrect="off"
          className={styles.input}
          defaultValue={initialUsername}
          id={usernameId}
          name="username"
          onInput={validation.clear}
          ref={validation.ref}
          required
          spellCheck={false}
          type="text"
        />
        {validation.error ? (
          <FieldError id={usernameHelpId}>{validation.error}</FieldError>
        ) : initialUsername ? (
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
            autoComplete="new-password"
            className={classNames(styles.input, styles.passwordInput)}
            id={passwordId}
            name="password"
            required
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
      </div>
      {failed && !validation.error ? (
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
  setupIdentity,
  resume,
  suggestedUsername,
  failed = false,
}) => {
  const formId = useId();
  const [retargeted, setRetargeted] = useState(false);
  if (retargeted && !open) {
    setRetargeted(false);
  }
  const mount = setupMount(window.location.pathname);
  const target =
    viewer.kind === "owner" && enablement === "available" && mount !== null
      ? {
          mount,
          key: JSON.stringify([
            setupIdentity ?? null,
            mount,
            viewer.accountId,
            resume,
          ]),
        }
      : null;
  const form = retargeted ? null : target;

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <Dialog.Content>
        <Dialog.Title>
          {resume
            ? "Turn multi-user mode back on?"
            : "Create your admin account"}
        </Dialog.Title>
        <Dialog.Description>
          {resume
            ? "People will regain their previous access. Existing public links will work again."
            : "Multi-user mode needs an admin. This browser signs in right away and stays signed in."}
        </Dialog.Description>
        {retargeted ? (
          <p className={styles.notice} role="alert">
            Nothing was sent because this page changed. Close this and try
            again.
          </p>
        ) : form === null ? (
          <p className={styles.notice}>
            {viewer.kind === "owner"
              ? "Multi-user mode can’t be turned on here right now."
              : "Only the owner can turn on multi-user mode."}
          </p>
        ) : resume ? (
          <form
            action={ENABLE_ACTION}
            id={formId}
            method="post"
            onSubmit={(event) => {
              if (!targetsMount(event.currentTarget, form.mount)) {
                event.preventDefault();
                setRetargeted(true);
              }
            }}
          >
            <input type="hidden" name="action" value="resume" />
          </form>
        ) : (
          <EnableForm
            failed={failed}
            formId={formId}
            key={form.key}
            mount={form.mount}
            onRetarget={() => setRetargeted(true)}
            suggestedUsername={suggestedUsername}
          />
        )}
        <Dialog.Footer>
          <Dialog.Close asChild>
            <Button variant="soft">{form === null ? "Close" : "Cancel"}</Button>
          </Dialog.Close>
          {form === null ? null : (
            <Button form={formId} type="submit" variant="primary">
              {resume ? "Turn back on" : "Turn on and sign in"}
            </Button>
          )}
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog>
  );
};

FirstAdminDialog.displayName = "FirstAdminDialog";
