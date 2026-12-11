import React, {
  useCallback,
  useEffect,
  useState,
  useSyncExternalStore,
} from "react";

import { Button, ErrorState, LoadingState } from "../../../components/ui";
import { readWhoami } from "../../../services/refact/authApi";
import { parseAuthRoute } from "../authRoute";
import { JoinForm } from "../JoinForm";
import type { JoinInvite, JoinRole } from "../JoinForm";
import { ResetPasswordForm } from "../ResetPasswordForm";
import { SignInForm } from "../SignInForm";
import styles from "./AuthGate.module.css";
import { provideSessionPermissions } from "./authPermissions";

export type InviteLinkStatus =
  | { status: "unavailable"; inviter?: string }
  | {
      status: "ready";
      role: JoinRole;
      inviter?: string;
      usesLeft?: number;
      expiresInSeconds?: number;
    };

export type ResetLinkStatus =
  | { status: "unavailable" }
  | { status: "ready"; account?: string };

export type LinkStatusLoader<T> = (
  code: string,
  signal: AbortSignal,
) => Promise<T>;

export interface AuthGateProps {
  children: React.ReactNode;
  loadInvite: LinkStatusLoader<InviteLinkStatus>;
  loadReset: LinkStatusLoader<ResetLinkStatus>;
}

type Query<T> = (signal: AbortSignal) => Promise<T>;

type Outcome<T> = { ok: true; value: T } | { ok: false };

type Settled<T> = {
  attempt: number;
  query: Query<T>;
  outcome: Outcome<T>;
};

type Latest<T> =
  | { status: "loading" }
  | { status: "failed" }
  | { status: "done"; value: T };

function subscribeToLocation(onChange: () => void): () => void {
  window.addEventListener("hashchange", onChange);
  window.addEventListener("popstate", onChange);
  return () => {
    window.removeEventListener("hashchange", onChange);
    window.removeEventListener("popstate", onChange);
  };
}

function readPath(): string {
  return window.location.pathname;
}

function readHash(): string {
  return window.location.hash;
}

function useLatest<T>(query: Query<T>): [Latest<T>, () => void] {
  const [attempt, setAttempt] = useState(0);
  const [settled, setSettled] = useState<Settled<T> | null>(null);
  const retry = useCallback(() => setAttempt((count) => count + 1), []);

  useEffect(() => {
    const controller = new AbortController();
    const settle = (outcome: Outcome<T>) => {
      if (!controller.signal.aborted) {
        setSettled({ attempt, query, outcome });
      }
    };
    void new Promise<T>((resolve) => {
      resolve(query(controller.signal));
    }).then(
      (value) => settle({ ok: true, value }),
      () => settle({ ok: false }),
    );
    return () => controller.abort();
  }, [attempt, query]);

  if (
    settled === null ||
    settled.attempt !== attempt ||
    settled.query !== query
  ) {
    return [{ status: "loading" }, retry];
  }
  return [
    settled.outcome.ok
      ? { status: "done", value: settled.outcome.value }
      : { status: "failed" },
    retry,
  ];
}

function Opening() {
  return (
    <main className={styles.root}>
      <LoadingState
        className={styles.state}
        label="Opening Refact…"
        variant="full"
      />
    </main>
  );
}

function CheckFailed({
  title,
  description,
  onRetry,
}: {
  title: string;
  description?: string;
  onRetry: () => void;
}) {
  return (
    <main className={styles.root}>
      <ErrorState
        className={styles.state}
        description={description}
        retry={
          <Button onClick={onRetry} variant="primary">
            Try again
          </Button>
        }
        title={title}
        variant="full"
      />
    </main>
  );
}

function taggedInvite(code: string, facts: InviteLinkStatus): JoinInvite {
  if (facts.status === "unavailable") {
    return { status: "unavailable", code, inviter: facts.inviter };
  }
  return {
    status: "ready",
    code,
    role: facts.role,
    inviter: facts.inviter,
    usesLeft: facts.usesLeft,
    expiresInSeconds: facts.expiresInSeconds,
  };
}

function InviteLink({
  code,
  hash,
  load,
}: {
  code: string;
  hash: string;
  load: LinkStatusLoader<InviteLinkStatus>;
}) {
  const query = useCallback(
    (signal: AbortSignal) => load(code, signal),
    [code, load],
  );
  const [lookup, retry] = useLatest(query);
  if (lookup.status === "failed") {
    return (
      <CheckFailed onRetry={retry} title="Couldn't check your invite link" />
    );
  }
  return (
    <JoinForm
      hash={hash}
      invite={
        lookup.status === "loading"
          ? { status: "loading" }
          : taggedInvite(code, lookup.value)
      }
    />
  );
}

function ResetLink({
  code,
  load,
}: {
  code: string;
  load: LinkStatusLoader<ResetLinkStatus>;
}) {
  const query = useCallback(
    (signal: AbortSignal) => load(code, signal),
    [code, load],
  );
  const [lookup, retry] = useLatest(query);
  if (lookup.status === "failed") {
    return (
      <CheckFailed onRetry={retry} title="Couldn't check your reset link" />
    );
  }
  if (lookup.status === "loading") {
    return <ResetPasswordForm code={code} status="pending" />;
  }
  if (lookup.value.status === "unavailable") {
    return <ResetPasswordForm code={code} status="unavailable" />;
  }
  return (
    <ResetPasswordForm
      account={lookup.value.account}
      code={code}
      status="ready"
    />
  );
}

function SessionGate({ children, loadInvite, loadReset }: AuthGateProps) {
  const hash = useSyncExternalStore(subscribeToLocation, readHash);
  const [whoami, retry] = useLatest(readWhoami);

  if (whoami.status === "loading") return <Opening />;
  if (whoami.status === "failed" || !whoami.value.ok) {
    return (
      <CheckFailed
        description="Your workspace stays closed until this check succeeds."
        onRetry={retry}
        title="Couldn't check your sign-in"
      />
    );
  }
  const { session } = whoami.value;
  if (session.mode === "off")
    return provideSessionPermissions(session, children);

  const route = parseAuthRoute(hash);
  if (route.type === "invite") {
    return <InviteLink code={route.code} hash={hash} load={loadInvite} />;
  }
  if (route.type === "reset") {
    return <ResetLink code={route.code} load={loadReset} />;
  }
  if (route.type === "invalid" && route.kind === "invite") {
    return <JoinForm hash={hash} invite={{ status: "loading" }} />;
  }
  if (route.type === "invalid" && route.kind === "reset") {
    return <ResetPasswordForm />;
  }
  if (session.caller.kind === "unauthenticated") return <SignInForm />;
  return provideSessionPermissions(session, children);
}

export const AuthGate: React.FC<AuthGateProps> = ({
  children,
  loadInvite,
  loadReset,
}) => {
  const path = useSyncExternalStore(subscribeToLocation, readPath);
  return (
    <SessionGate key={path} loadInvite={loadInvite} loadReset={loadReset}>
      {children}
    </SessionGate>
  );
};

AuthGate.displayName = "AuthGate";
