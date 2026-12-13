import classNames from "classnames";
import { Clock, Eye, EyeOff, TriangleAlert } from "lucide-react";
import React, { useId, useState } from "react";

import {
  Avatar,
  Button,
  FieldError,
  Icon,
  IconButton,
  LoadingState,
} from "../../../components/ui";
import { RefactIcon } from "../../../images/RefactIcon";
import { useUsernameValidation } from "../accountValidation";
import { parseAuthRoute } from "../authRoute";
import styles from "./JoinForm.module.css";

export type JoinRole = "admin" | "user";

export interface JoinReadyInvite {
  status: "ready";
  code: string;
  role: JoinRole;
  inviter?: string;
  usesLeft?: number;
  expiresInSeconds?: number;
}

export type JoinInvite =
  | { status: "loading" }
  | { status: "unavailable"; code: string; inviter?: string }
  | JoinReadyInvite;

export interface JoinFormProps {
  hash: string;
  invite: JoinInvite;
  failed?: boolean;
}

const ROLES: Record<JoinRole, { article: string; label: string }> = {
  admin: { article: "an", label: "Admin" },
  user: { article: "a", label: "User" },
};

const MINUTE = 60;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;
const EXPIRY_UNITS: [number, string][] = [
  [DAY, "day"],
  [HOUR, "hour"],
  [MINUTE, "minute"],
];

function expiresIn(seconds: number): string {
  const unit = EXPIRY_UNITS.find(([size]) => seconds >= size);
  if (unit === undefined) return "in less than a minute";
  const count = Math.floor(seconds / unit[0]);
  return `in ${count} ${unit[1]}${count === 1 ? "" : "s"}`;
}

function linkFacts({ usesLeft, expiresInSeconds }: JoinReadyInvite): string {
  const facts: string[] = [];
  if (usesLeft !== undefined) {
    facts.push(
      usesLeft === 1 ? "works once" : `can be used ${usesLeft} more times`,
    );
  }
  if (expiresInSeconds !== undefined) {
    facts.push(`expires ${expiresIn(expiresInSeconds)}`);
  }
  return facts.length === 0 ? "" : `This link ${facts.join(" and ")}. `;
}

function Logo() {
  return (
    <span aria-hidden="true" className={styles.logo}>
      <RefactIcon className={styles.logoMark} />
    </span>
  );
}

function JoinHeader({ titleId }: { titleId?: string }) {
  return (
    <header className={classNames(styles.header, styles.start)}>
      <Logo />
      <h1 className={styles.title} id={titleId}>
        Join Refact
      </h1>
      <p className={classNames(styles.host, "rf-wrap-anywhere")}>
        {window.location.host}
      </p>
    </header>
  );
}

function SignInLink() {
  return (
    <Button asChild className={styles.signIn} size="lg">
      <a href="#/sign-in">I already have an account</a>
    </Button>
  );
}

function LinkNotice({
  title,
  detail,
  inviter,
}: {
  title: string;
  detail: string;
  inviter?: string;
}) {
  return (
    <main className={styles.root}>
      <div className={styles.card}>
        <header className={styles.header}>
          <Logo />
          <h1 className={styles.title}>{title}</h1>
          <p className={styles.host}>{detail}</p>
        </header>
        <p className={styles.inviter}>
          {inviter ? (
            <Avatar decorative kind="person" name={inviter} size="sm" />
          ) : null}
          <span>
            Ask{" "}
            {inviter ? <b className={styles.strong}>{inviter}</b> : "an admin"}{" "}
            for a new link.
          </span>
        </p>
        <SignInLink />
      </div>
    </main>
  );
}

function CheckingLink() {
  return (
    <main className={styles.root}>
      <div className={classNames(styles.card, styles.wide)}>
        <JoinHeader />
        <LoadingState label="Checking your invite link…" />
        <SignInLink />
      </div>
    </main>
  );
}

function JoinReady({
  code,
  invite,
  failed,
}: {
  code: string;
  invite: JoinReadyInvite;
  failed: boolean;
}) {
  const titleId = useId();
  const usernameId = useId();
  const usernameHelpId = useId();
  const passwordId = useId();
  const validation = useUsernameValidation();
  const [username, setUsername] = useState("");
  const [passwordShown, setPasswordShown] = useState(false);
  const role = ROLES[invite.role];
  const preview = username === "" ? "your-name" : username;

  return (
    <main className={styles.root}>
      <div className={classNames(styles.card, styles.wide)}>
        <JoinHeader titleId={titleId} />
        <p className={styles.inviter}>
          {invite.inviter ? (
            <Avatar decorative kind="person" name={invite.inviter} size="sm" />
          ) : null}
          <span>
            {invite.inviter ? (
              <>
                <b className={styles.strong}>{invite.inviter}</b> invited you
              </>
            ) : (
              "You were invited"
            )}{" "}
            as {role.article} <b className={styles.strong}>{role.label}</b>.
          </span>
        </p>
        <form
          action={`v1/auth/invite/${encodeURIComponent(code)}`}
          aria-labelledby={titleId}
          className={styles.form}
          method="post"
          onSubmit={validation.validate}
        >
          <div className={styles.identity}>
            <Avatar decorative kind="person" name={preview} size="xl" />
            <div className={styles.identityText}>
              <b
                className={classNames(
                  styles.identityName,
                  username === "" && styles.placeholder,
                  "rf-wrap-anywhere",
                )}
              >
                {preview}
              </b>
              <span className={styles.help}>
                Your avatar is generated from your username.
              </span>
            </div>
          </div>
          <div className={styles.field}>
            <label className={styles.label} htmlFor={usernameId}>
              Username
            </label>
            <input
              aria-describedby={usernameHelpId}
              aria-invalid={validation.error ? true : undefined}
              autoCapitalize="none"
              autoComplete="username"
              autoCorrect="off"
              className={styles.input}
              id={usernameId}
              name="username"
              onChange={(event) => setUsername(event.currentTarget.value)}
              onInput={validation.clear}
              ref={validation.ref}
              required
              spellCheck={false}
              type="text"
              value={username}
            />
            {validation.error ? (
              <FieldError id={usernameHelpId}>{validation.error}</FieldError>
            ) : (
              <small className={styles.help} id={usernameHelpId}>
                2–32 ASCII letters, digits, dots, dashes or underscores,
                starting with a letter or digit.
              </small>
            )}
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
              Could not create your account. Check the username and password,
              then try again.
            </p>
          ) : null}
          <Button
            className={styles.submit}
            size="lg"
            type="submit"
            variant="primary"
          >
            Create account and sign in
          </Button>
        </form>
        <p className={styles.note}>
          <Icon
            className={styles.noteIcon}
            icon={Clock}
            size="sm"
            tone="muted"
          />
          <span>
            {linkFacts(invite)}After joining you stay signed in on this browser.
          </span>
        </p>
      </div>
    </main>
  );
}

export const JoinForm: React.FC<JoinFormProps> = ({
  hash,
  invite,
  failed = false,
}) => {
  const route = parseAuthRoute(hash);
  if (route.type !== "invite") {
    return (
      <LinkNotice
        detail="Check that you opened the complete link."
        title="This invite link is not valid"
      />
    );
  }
  if (invite.status === "loading" || invite.code !== route.code) {
    return <CheckingLink />;
  }
  if (invite.status === "unavailable") {
    return (
      <LinkNotice
        detail="It may have been used or revoked, or it may have expired."
        inviter={invite.inviter}
        title="This invite link can't be used"
      />
    );
  }
  return (
    <JoinReady
      code={route.code}
      failed={failed}
      invite={invite}
      key={route.code}
    />
  );
};

JoinForm.displayName = "JoinForm";
