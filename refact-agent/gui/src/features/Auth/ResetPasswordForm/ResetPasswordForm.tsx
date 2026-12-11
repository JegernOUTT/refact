import classNames from "classnames";
import { Eye, EyeOff, LoaderCircle, LogOut, TriangleAlert } from "lucide-react";
import React, { useId, useState } from "react";

import { Button, Icon, IconButton } from "../../../components/ui";
import { RefactIcon } from "../../../images/RefactIcon";
import { parseAuthRoute } from "../authRoute";
import styles from "./ResetPasswordForm.module.css";

export type ResetPasswordStatus = "ready" | "pending" | "unavailable" | "error";

export interface ResetPasswordFormProps {
  code?: string;
  status?: ResetPasswordStatus;
  account?: string;
}

const MIN_PASSWORD_LENGTH = 8;

function resetAction(code: string | undefined): string | null {
  if (code === undefined) return null;
  const route = parseAuthRoute(`#/reset/${code}`);
  return route.type === "reset"
    ? `v1/auth/reset/${encodeURIComponent(route.code)}`
    : null;
}

interface AuthScreenProps {
  title: string;
  titleId?: string;
  account?: string;
  children: React.ReactNode;
}

const AuthScreen: React.FC<AuthScreenProps> = ({
  title,
  titleId,
  account,
  children,
}) => (
  <main className={styles.root}>
    <div className={styles.card}>
      <header className={styles.header}>
        <span aria-hidden="true" className={styles.logo}>
          <RefactIcon className={styles.logoMark} />
        </span>
        <h1 className={styles.title} id={titleId}>
          {title}
        </h1>
        {account ? (
          <p className={classNames(styles.account, "rf-wrap-anywhere")}>
            for <strong className={styles.accountName}>{account}</strong>
          </p>
        ) : null}
        <p className={classNames(styles.host, "rf-wrap-anywhere")}>
          {window.location.host}
        </p>
      </header>
      {children}
    </div>
    <p className={styles.footer}>
      <a className={styles.link} href="#/sign-in">
        Back to sign in
      </a>
    </p>
  </main>
);

const UnavailableView: React.FC = () => (
  <AuthScreen title="Reset link unavailable">
    <p className={styles.message} role="alert">
      This link is incomplete, expired or already used. Ask an admin for a new
      reset link.
    </p>
  </AuthScreen>
);

const PendingView: React.FC = () => (
  <AuthScreen title="Choose a new password">
    <p className={styles.status} role="status">
      <Icon className="rf-spin" icon={LoaderCircle} size="sm" tone="muted" />
      Checking your reset link…
    </p>
  </AuthScreen>
);

interface NewPasswordViewProps {
  action: string;
  account?: string;
  failed: boolean;
}

const NewPasswordView: React.FC<NewPasswordViewProps> = ({
  action,
  account,
  failed,
}) => {
  const titleId = useId();
  const passwordId = useId();
  const hintId = useId();
  const [passwordShown, setPasswordShown] = useState(false);

  return (
    <AuthScreen
      account={account}
      title="Choose a new password"
      titleId={titleId}
    >
      <form
        action={action}
        aria-labelledby={titleId}
        className={styles.form}
        method="post"
      >
        <div className={styles.field}>
          <label className={styles.label} htmlFor={passwordId}>
            New password
          </label>
          <div className={styles.passwordControl}>
            <input
              aria-describedby={hintId}
              autoComplete="new-password"
              className={classNames(styles.input, styles.passwordInput)}
              id={passwordId}
              minLength={MIN_PASSWORD_LENGTH}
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
          <p className={styles.hint} id={hintId}>
            At least {MIN_PASSWORD_LENGTH} characters.
          </p>
        </div>
        {failed ? (
          <p className={styles.error} role="alert">
            <Icon icon={TriangleAlert} size="sm" tone="danger" />
            Your new password was not saved. Try again.
          </p>
        ) : null}
        <Button
          className={styles.submit}
          size="lg"
          type="submit"
          variant="primary"
        >
          Save new password
        </Button>
      </form>
      <p className={styles.note}>
        <Icon
          className={styles.noteIcon}
          icon={LogOut}
          size="sm"
          tone="muted"
        />
        <span>
          Once your new password is saved, other sessions will be signed out.
        </span>
      </p>
    </AuthScreen>
  );
};

export const ResetPasswordForm: React.FC<ResetPasswordFormProps> = ({
  code,
  status = "ready",
  account,
}) => {
  const action = resetAction(code);
  if (action === null || status === "unavailable") return <UnavailableView />;
  if (status === "pending") return <PendingView />;
  return (
    <NewPasswordView
      key={action}
      account={account}
      action={action}
      failed={status === "error"}
    />
  );
};

ResetPasswordForm.displayName = "ResetPasswordForm";
