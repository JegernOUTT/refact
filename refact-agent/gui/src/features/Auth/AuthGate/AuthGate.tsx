import React, {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import { Button, ErrorState, LoadingState } from "../../../components/ui";
import {
  readWhoami,
  type VerifiedWhoami,
  type WhoamiResult,
} from "../../../services/refact/authApi";
import { authFormAction, parseAuthRoute } from "../authRoute";
import { JoinForm } from "../JoinForm";
import type { JoinInvite, JoinRole } from "../JoinForm";
import { ResetPasswordForm } from "../ResetPasswordForm";
import { SignInForm } from "../SignInForm";
import styles from "./AuthGate.module.css";
import { readHash, readPath, subscribeToLocation } from "./authLocation";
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
  children:
    | React.ReactNode
    | ((
        verified: VerifiedWhoami,
        revalidate: () => boolean,
        busPaused: boolean,
      ) => React.ReactNode);
  loadInvite: LinkStatusLoader<InviteLinkStatus>;
  loadReset: LinkStatusLoader<ResetLinkStatus>;
  recheckAfterLink?: boolean;
  browserSession?: {
    pauseBus: () => void;
    discardWorkspace: () => void;
    watchReconnect: (recheck: () => void) => () => void;
  };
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

const SESSION_CHANGED = "refact:browser-session-changed";
const NATIVE_FORM = "refact:native-auth-form:";
type NativeAuth = "login" | "logout" | "invite" | "reset" | "enable";

function nativeAuthForm(event: Event, mount: string): NativeAuth | undefined {
  const form = event.target;
  if (
    event.defaultPrevented ||
    !(form instanceof HTMLFormElement) ||
    form.method !== "post" ||
    (form.target !== "" && form.target !== "_self") ||
    readPath() !== mount
  )
    return;
  const action = authFormAction(form);
  const prefix = `${mount}v1/auth/`;
  if (
    !action ||
    action.origin !== window.location.origin ||
    !action.pathname.startsWith(prefix)
  )
    return;
  const route = action.pathname.slice(prefix.length);
  if (route === "login" || route === "logout" || route === "enable")
    return route;
  if (/^invite\/[^/]+$/.test(route)) return "invite";
  if (/^reset\/[^/]+$/.test(route)) return "reset";
}

function announceSessionChange() {
  try {
    // The value is just a fresh storage-event nonce. Never share session facts.
    window.localStorage.setItem(
      SESSION_CHANGED,
      `${Date.now()}:${Math.random()}`,
    );
  } catch {
    // Storage may be unavailable; visibility, focus and reconnect still check.
  }
}

function consumeNativeChange(mount: string, verified: VerifiedWhoami) {
  let action: string | null;
  try {
    const key = NATIVE_FORM + mount;
    action = window.sessionStorage.getItem(key);
    window.sessionStorage.removeItem(key);
  } catch {
    return false;
  }
  if (verified.session.mode !== "on") return false;
  const signedIn = verified.session.caller.kind !== "unauthenticated";
  if (readHash() === "")
    return (
      action === "enable" ||
      (signedIn && (action === "login" || action === "invite"))
    );
  return (
    readHash() === "#/sign-in" &&
    (action === "reset" || (action === "logout" && !signedIn))
  );
}

function callerChanged(previous: VerifiedWhoami, next: VerifiedWhoami) {
  const before = previous.session;
  const after = next.session;
  const beforeAccount =
    "account" in before.caller ? before.caller.account : null;
  const afterAccount = "account" in after.caller ? after.caller.account : null;
  return (
    before.mode !== after.mode ||
    before.caller.kind !== after.caller.kind ||
    beforeAccount?.id !== afterAccount?.id ||
    beforeAccount?.role !== afterAccount?.role
  );
}

type CheckReason =
  | "initial"
  | "explicit"
  | "return"
  | "restore"
  | "notice"
  | "reconnect";

function useSessionCheck(
  mount: string,
  browser: AuthGateProps["browserSession"],
) {
  const [check, setCheck] = useState<Latest<VerifiedWhoami>>({
    status: "loading",
  });
  const [busPaused, setBusPaused] = useState(false);
  const request = useRef<AbortController>();
  const previous = useRef<VerifiedWhoami>();
  const submitting = useRef(false);

  const recheck = useCallback(
    (reason: CheckReason) => {
      if (submitting.current || readPath() !== mount) return false;
      const prior = previous.current;
      if (
        reason === "return" &&
        (request.current !== undefined || prior?.session.mode === "off")
      )
        return false;
      if (reason === "reconnect" && prior?.session.mode !== "on") return false;

      request.current?.abort();
      const controller = new AbortController();
      request.current = controller;
      if (reason === "notice" || reason === "reconnect") {
        browser?.pauseBus();
        setBusPaused(true);
      }
      const keepMounted =
        browser &&
        (reason === "return" ||
          reason === "restore" ||
          reason === "notice" ||
          reason === "reconnect");
      if (!keepMounted || !prior) setCheck({ status: "loading" });

      const settle = (result?: WhoamiResult) => {
        if (controller.signal.aborted || readPath() !== mount) return;
        request.current = undefined;
        const changed =
          result?.ok === true &&
          prior !== undefined &&
          callerChanged(prior, result);
        const projectChanged =
          result?.ok === true &&
          prior !== undefined &&
          prior.project?.projectId !== result.project?.projectId;
        const lostAccess =
          prior !== undefined &&
          prior.session.caller.kind !== "unauthenticated" &&
          (!result?.ok || result.session.caller.kind === "unauthenticated");
        if (changed || projectChanged || lostAccess) browser?.pauseBus();
        if (lostAccess) browser?.discardWorkspace();
        if (result?.ok) {
          if (
            browser &&
            (consumeNativeChange(mount, result) ||
              (reason === "explicit" && changed))
          )
            announceSessionChange();
          previous.current = result;
          setCheck({ status: "done", value: result });
        } else {
          previous.current = undefined;
          setCheck({ status: "failed" });
        }
        setBusPaused(false);
      };
      void readWhoami(controller.signal).then(settle, () => settle());
      return true;
    },
    [browser, mount],
  );

  useLayoutEffect(() => {
    recheck("initial");
    return () => request.current?.abort();
  }, [recheck]);

  useLayoutEffect(() => {
    const clearSubmission = () => {
      if (!submitting.current) return;
      submitting.current = false;
      try {
        window.sessionStorage.removeItem(NATIVE_FORM + mount);
      } catch {
        // The in-document guard does not depend on storage.
      }
    };
    const onRestore = (event: PageTransitionEvent) => {
      if (!event.persisted) return;
      clearSubmission();
      recheck("restore");
    };
    window.addEventListener("pageshow", onRestore);
    if (!browser)
      return () => window.removeEventListener("pageshow", onRestore);

    const onSubmit = (event: Event) => {
      const action = nativeAuthForm(event, mount);
      if (!action) return;
      // Do not let a whoami result preempt this native POST's redirect/cookie.
      submitting.current = true;
      request.current?.abort();
      request.current = undefined;
      try {
        window.sessionStorage.setItem(NATIVE_FORM + mount, action);
      } catch {
        // The POST must work even when storage is disabled.
      }
    };
    const onNavigationError = () => {
      if (!submitting.current) return;
      clearSubmission();
      recheck("explicit");
    };
    const onReturn = () => {
      if (document.visibilityState === "visible") recheck("return");
    };
    const onOnline = () => recheck("return");
    const onNotice = (event: StorageEvent) => {
      if (event.key === SESSION_CHANGED && event.newValue !== null)
        recheck("notice");
    };
    const navigation = (window as Window & { navigation?: EventTarget })
      .navigation;
    navigation?.addEventListener("navigateerror", onNavigationError);
    window.addEventListener("submit", onSubmit);
    window.addEventListener("storage", onNotice);
    window.addEventListener("focus", onReturn);
    window.addEventListener("online", onOnline);
    document.addEventListener("visibilitychange", onReturn);
    const unwatch = browser.watchReconnect(() => recheck("reconnect"));
    return () => {
      unwatch();
      window.removeEventListener("pageshow", onRestore);
      navigation?.removeEventListener("navigateerror", onNavigationError);
      window.removeEventListener("submit", onSubmit);
      window.removeEventListener("storage", onNotice);
      window.removeEventListener("focus", onReturn);
      window.removeEventListener("online", onOnline);
      document.removeEventListener("visibilitychange", onReturn);
    };
  }, [browser, mount, recheck]);

  const retry = useCallback(() => recheck("explicit"), [recheck]);
  return { check, retry, busPaused };
}

function SessionGate({
  children,
  loadInvite,
  loadReset,
  recheckAfterLink,
  browserSession,
  mount,
}: AuthGateProps & { mount: string }) {
  const hash = useSyncExternalStore(subscribeToLocation, readHash);
  const {
    check: whoami,
    retry,
    busPaused,
  } = useSessionCheck(mount, browserSession);

  const route = parseAuthRoute(hash);
  const kind = route.type === "invalid" ? route.kind : route.type;
  const link = kind === "invite" || kind === "reset";
  const [paused, setPaused] = useState(false);
  const leavingLink = paused && !link;
  const pauseForLink =
    recheckAfterLink &&
    link &&
    whoami.status === "done" &&
    whoami.value.session.mode === "on";
  useLayoutEffect(() => {
    if (leavingLink) {
      if (retry()) setPaused(false);
    } else if (pauseForLink) {
      setPaused(true);
    }
  }, [leavingLink, pauseForLink, retry]);

  if (leavingLink || whoami.status === "loading") return <Opening />;
  if (whoami.status === "failed") {
    return (
      <CheckFailed
        description="Your workspace stays closed until this check succeeds."
        onRetry={retry}
        title="Couldn't check your sign-in"
      />
    );
  }
  const verified = whoami.value;
  const { session } = verified;
  const workspace = () =>
    provideSessionPermissions(
      session,
      typeof children === "function"
        ? children(verified, retry, busPaused)
        : children,
    );
  if (session.mode === "off") return workspace();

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
  if (session.caller.kind === "unauthenticated")
    return <SignInForm failed={route.type === "sign-in" && route.failed} />;
  return workspace();
}

export const AuthGate: React.FC<AuthGateProps> = (props) => {
  const path = useSyncExternalStore(subscribeToLocation, readPath);
  return <SessionGate key={path} {...props} mount={path} />;
};

AuthGate.displayName = "AuthGate";
