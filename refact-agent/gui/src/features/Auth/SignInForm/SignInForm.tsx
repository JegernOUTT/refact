import classNames from "classnames";
import { Clock, Eye, EyeOff, TriangleAlert } from "lucide-react";
import React, { useId, useState } from "react";

import { Button, Icon, IconButton } from "../../../components/ui";
import { RefactIcon } from "../../../images/RefactIcon";
import styles from "./SignInForm.module.css";

export interface SignInFormProps {
  failed?: boolean;
}

export const SignInForm: React.FC<SignInFormProps> = ({ failed = false }) => {
  const titleId = useId();
  const usernameId = useId();
  const passwordId = useId();
  const [passwordShown, setPasswordShown] = useState(false);

  return (
    <main className={styles.root}>
      <div className={styles.card}>
        <header className={styles.header}>
          <span aria-hidden="true" className={styles.logo}>
            <RefactIcon className={styles.logoMark} />
          </span>
          <h1 className={styles.title} id={titleId}>
            Sign in to Refact
          </h1>
          <p className={classNames(styles.host, "rf-wrap-anywhere")}>
            {window.location.host}
          </p>
        </header>
        <form
          action="v1/auth/login"
          aria-labelledby={titleId}
          className={styles.form}
          method="post"
          noValidate
        >
          <div className={styles.field}>
            <label className={styles.label} htmlFor={usernameId}>
              Username
            </label>
            <input
              autoCapitalize="none"
              autoComplete="username"
              autoCorrect="off"
              className={styles.input}
              id={usernameId}
              name="username"
              spellCheck={false}
              type="text"
            />
          </div>
          <div className={styles.field}>
            <label className={styles.label} htmlFor={passwordId}>
              Password
            </label>
            <div className={styles.passwordControl}>
              <input
                autoComplete="current-password"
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
          </div>
          {failed ? (
            <p className={styles.error} role="alert">
              <Icon icon={TriangleAlert} size="sm" tone="danger" />
              Wrong username or password.
            </p>
          ) : null}
          <Button
            className={styles.submit}
            size="lg"
            type="submit"
            variant="primary"
          >
            Sign in
          </Button>
        </form>
        <p className={styles.note}>
          <Icon
            className={styles.noteIcon}
            icon={Clock}
            size="sm"
            tone="muted"
          />
          <span>This browser stays signed in until you sign out.</span>
        </p>
      </div>
      <p className={styles.footer}>
        No account yet? Ask an admin for an invite link.
        <br />
        Forgot your password? An admin can make you a reset link.
      </p>
    </main>
  );
};

SignInForm.displayName = "SignInForm";
