import React, { useCallback, useEffect, useRef, useState } from "react";

import {
  useOauthStartMutation,
  useOauthExchangeMutation,
  useOauthLogoutMutation,
} from "../../../services/refact";
import type {
  OAuthStartMode,
  OAuthStartResponse,
} from "../../../services/refact";
import { useBusProjection } from "../../../services/refact/eventBus/store";
import { useOpenUrl } from "../../../hooks/useOpenUrl";
import { useAppSelector } from "../../../hooks/useAppSelector";
import { buildApiUrl } from "../../../services/refact/apiUrl";
import {
  canSubmitOAuthCallback,
  OAUTH_SECURE_TRANSPORT_MESSAGE,
} from "../../../services/refact/oauthTransport";
import { Button, FieldText, Surface } from "../../../components/ui";
import type { ClaudeLoginKind } from "./schemaConditions";

import styles from "./ProviderOAuth.module.css";

const PROVIDERS_WITH_AUTO_CALLBACK = [
  "claude_code",
  "openai_codex",
  "xai_oauth",
  "google_antigravity",
];

const PROVIDER_LOGIN_LABELS: Partial<Record<string, string>> = {
  claude_code: "Login with Anthropic",
  openai_codex: "Login with OpenAI",
  github_copilot: "Login with GitHub Copilot",
  xai_oauth: "Login with xAI",
  google_antigravity: "Login with Google",
};

const NATIVE_BACKEND_NAMES: Partial<Record<string, string>> = {
  bedrock: "AWS SSO",
  vertex: "Google Cloud",
  foundry: "Microsoft Azure",
};

type ProviderOAuthProps = {
  providerName: string;
  baseProvider?: string;
  oauthConnected: boolean;
  authStatus: string;
  loginKind?: ClaudeLoginKind;
  backend?: string;
  readonly?: boolean;
};

type ActiveSession = {
  providerName: string;
  sessionId: string;
  mode: OAuthStartMode;
};

function getErrorMessage(error: unknown, fallback: string) {
  if (error instanceof Error) return error.message;
  if (typeof error === "object" && error !== null) {
    const record = error as Record<string, unknown>;
    const data = record.data;
    if (typeof data === "object" && data !== null) {
      const dataRecord = data as Record<string, unknown>;
      if (typeof dataRecord.detail === "string") return dataRecord.detail;
      if (typeof dataRecord.error === "string") return dataRecord.error;
    }
    if (typeof data === "string") return data;
    if (typeof record.error === "string") return record.error;
    if (typeof record.message === "string") return record.message;
  }
  return fallback;
}

function inferOAuthMode(
  providerName: string,
  response: OAuthStartResponse,
): OAuthStartMode {
  if (response.mode) return response.mode;
  if (response.user_code !== undefined || providerName === "github_copilot")
    return "device";
  if (PROVIDERS_WITH_AUTO_CALLBACK.includes(providerName)) return "callback";
  return "manual_code";
}

function nativeFailureMessage(
  backend: string | undefined,
  serviceName: string,
) {
  return backend === "bedrock"
    ? "AWS SSO sign-in failed on the engine host. Check the AWS profile and SSO configuration, then try again. SSO login is not required when using existing AWS credentials or a Bedrock API key."
    : `${serviceName} sign-in failed on the engine host. Check the cloud account configuration, then try again.`;
}

function nativeServiceName(backend: string | undefined): string {
  return (backend && NATIVE_BACKEND_NAMES[backend]) ?? "cloud provider";
}

function loginLabelFor(
  baseProvider: string,
  loginKind: ClaudeLoginKind | undefined,
  backend: string | undefined,
): string {
  if (loginKind === "console") return "Login with Anthropic Console";
  if (loginKind === "native") return `Login with ${nativeServiceName(backend)}`;
  return PROVIDER_LOGIN_LABELS[baseProvider] ?? "Login";
}

export const ProviderOAuth: React.FC<ProviderOAuthProps> = ({
  providerName,
  baseProvider = providerName,
  oauthConnected,
  authStatus,
  loginKind,
  backend,
  readonly = false,
}) => {
  const openUrl = useOpenUrl();
  const config = useAppSelector((state) => state.config);
  const canPasteCallback = canSubmitOAuthCallback(
    buildApiUrl(config, `/v1/providers/${providerName}/oauth/exchange`),
  );
  const [oauthStart] = useOauthStartMutation();
  const [oauthExchange] = useOauthExchangeMutation();
  const [oauthLogout] = useOauthLogoutMutation();

  const [sessionId, setSessionId] = useState<string | null>(null);
  const [authorizeUrl, setAuthorizeUrl] = useState<string | null>(null);
  const [oauthMode, setOauthMode] = useState<OAuthStartMode | null>(null);
  const [userCode, setUserCode] = useState<string | null>(null);
  const [instructions, setInstructions] = useState<string | null>(null);
  const [attemptId, setAttemptId] = useState<string | null>(null);
  const attempt = useBusProjection<{
    phase: "pending" | "completed" | "failed" | "cancelled" | "expired";
  }>(
    attemptId
      ? { topic: "provider.oauth-attempt", resource_id: attemptId }
      : undefined,
  );
  const [nativeOutput, setNativeOutput] = useState<string | null>(null);
  const [completionMessage, setCompletionMessage] = useState<string | null>(
    null,
  );
  const [code, setCode] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [isLoading, setIsLoading] = useState(false);
  const [waitingForCallback, setWaitingForCallback] = useState(false);
  const activeSessionRef = useRef<ActiveSession | null>(null);
  const supportsDeviceFallback =
    baseProvider === "openai_codex" || baseProvider === "xai_oauth";

  const loginLabel = loginLabelFor(baseProvider, loginKind, backend);
  const serviceName = loginLabel.replace("Login with ", "");
  const identity = `${providerName}\u0000${baseProvider}\u0000${
    loginKind ?? ""
  }\u0000${backend ?? ""}`;
  const identityRef = useRef(identity);
  identityRef.current = identity;
  const mountedRef = useRef(false);
  const surfaceClassName = `${styles.container} rf-stagger`;

  const resetOAuthState = useCallback(() => {
    activeSessionRef.current = null;
    setSessionId(null);
    setAuthorizeUrl(null);
    setOauthMode(null);
    setUserCode(null);
    setInstructions(null);
    setAttemptId(null);
    setNativeOutput(null);
    setCode("");
    setWaitingForCallback(false);
  }, []);

  const isCurrentSession = useCallback(
    (id: string) => activeSessionRef.current?.sessionId === id,
    [],
  );

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    const sessions = activeSessionRef;
    return () => {
      const active = sessions.current;
      if (active && (active.mode === "native" || active.mode === "device")) {
        void oauthLogout({
          providerName: active.providerName,
          session_id: active.sessionId,
        });
      }
      resetOAuthState();
      setError(null);
      setCompletionMessage(null);
      setIsLoading(false);
    };
  }, [identity, oauthLogout, resetOAuthState]);

  const handleStartOAuth = async (device = false) => {
    if (readonly) return;
    setError(null);
    setCompletionMessage(null);
    setIsLoading(true);
    const startIdentity = identity;
    try {
      const result = await oauthStart({
        providerName,
        mode: device ? "device" : loginKind === "console" ? "console" : "max",
        replace_callback:
          device && oauthMode === "callback"
            ? sessionId ?? undefined
            : undefined,
      }).unwrap();
      if (startIdentity !== identityRef.current || !mountedRef.current) {
        if (result.attempt_id) {
          void oauthLogout({ providerName, session_id: result.session_id });
        }
        return;
      }
      const mode = inferOAuthMode(baseProvider, result);
      if (
        device &&
        (mode !== "device" || !result.attempt_id || !result.user_code)
      ) {
        if (result.attempt_id)
          void oauthLogout({ providerName, session_id: result.session_id });
        setError(
          "Device sign-in is unavailable. You can still finish browser sign-in.",
        );
        return;
      }
      activeSessionRef.current = {
        providerName,
        sessionId: result.session_id,
        mode,
      };
      setSessionId(result.session_id);
      setAuthorizeUrl(result.authorize_url);
      setOauthMode(mode);
      setUserCode(result.user_code ?? null);
      setInstructions(result.instructions ?? null);
      setAttemptId(result.attempt_id ?? null);
      setNativeOutput(null);
      setCode("");
      if (result.authorize_url) openUrl(result.authorize_url);
      setWaitingForCallback(mode === "callback");
      if ((mode === "device" || mode === "native") && !result.attempt_id) {
        resetOAuthState();
        setError("Sign-in status could not be attached. Start sign-in again.");
      }
    } catch (e) {
      if (startIdentity === identityRef.current) {
        setError(
          device
            ? "Could not start device sign-in. Try again or use browser sign-in."
            : getErrorMessage(e, "Failed to start OAuth"),
        );
      }
    } finally {
      if (startIdentity === identityRef.current) setIsLoading(false);
    }
  };

  useEffect(() => {
    const phase = attempt.data?.phase;
    if (!attemptId || !phase || phase === "pending") return;
    if (phase === "completed") {
      resetOAuthState();
      setIsLoading(false);
      if (oauthMode === "native") {
        setCompletionMessage(
          `${serviceName} sign-in finished on the engine host. The engine checks credentials on the next request.`,
        );
      }
    } else if (phase === "cancelled") {
      resetOAuthState();
      setIsLoading(false);
    } else if (phase === "expired") {
      setError("Sign-in expired. Start sign-in again.");
    } else {
      setError((current) =>
        oauthMode === "native"
          ? current ?? nativeFailureMessage(backend, serviceName)
          : `${serviceName} sign-in failed. Check your account configuration and try again.`,
      );
    }
  }, [
    attempt.data,
    attemptId,
    backend,
    oauthMode,
    resetOAuthState,
    serviceName,
  ]);

  useEffect(() => {
    if (waitingForCallback && oauthConnected) resetOAuthState();
  }, [oauthConnected, resetOAuthState, waitingForCallback]);

  const handleLoadNativeInstructions = async () => {
    if (!sessionId || oauthMode !== "native") return;
    setIsLoading(true);
    try {
      const result = await oauthExchange({
        providerName,
        session_id: sessionId,
        code: "",
      }).unwrap();
      if (!isCurrentSession(sessionId)) return;
      setNativeOutput(result.output ?? null);
      if (result.status === "failed") {
        const failure = result.auth_status.trim();
        setError(
          failure && !/^(error|failed)$/i.test(failure)
            ? failure
            : nativeFailureMessage(backend, serviceName),
        );
      }
    } catch (e) {
      if (isCurrentSession(sessionId))
        setError(getErrorMessage(e, "Could not load sign-in instructions"));
    } finally {
      if (isCurrentSession(sessionId)) setIsLoading(false);
    }
  };

  const handleExchangeCode = async () => {
    if (!sessionId || !code.trim()) return;
    setError(null);
    setIsLoading(true);
    try {
      const pasted = oauthMode === "callback";
      const result = await oauthExchange({
        providerName,
        session_id: sessionId,
        ...(pasted ? { callback_url: code.trim() } : { code: code.trim() }),
      }).unwrap();
      if (!isCurrentSession(sessionId)) return;
      if (!result.success) {
        setError(result.auth_status || "OAuth authorization is not complete");
        return;
      }
      setIsLoading(false);
      resetOAuthState();
    } catch (e) {
      if (isCurrentSession(sessionId)) {
        setError(
          oauthMode === "callback"
            ? "Could not complete sign-in. Check the callback URL or start again."
            : getErrorMessage(e, "Failed to exchange code"),
        );
      }
    } finally {
      if (isCurrentSession(sessionId)) setIsLoading(false);
    }
  };

  const handleLogout = async () => {
    if (readonly) return;
    setError(null);
    setIsLoading(true);
    try {
      await oauthLogout({ providerName }).unwrap();
      resetOAuthState();
    } catch (e) {
      setError(getErrorMessage(e, "Failed to logout"));
    } finally {
      setIsLoading(false);
    }
  };

  const handleCancel = async () => {
    const active = activeSessionRef.current;
    resetOAuthState();
    setIsLoading(false);
    if (!active || (active.mode !== "native" && active.mode !== "device"))
      return;
    try {
      await oauthLogout({
        providerName: active.providerName,
        session_id: active.sessionId,
      }).unwrap();
    } catch (e) {
      setError(getErrorMessage(e, "Failed to cancel sign-in"));
    }
  };

  const handleOpenAuthorizeUrl = () => {
    if (authorizeUrl) openUrl(authorizeUrl);
  };

  if (oauthConnected) {
    return (
      <Surface className={surfaceClassName} variant="glass" animated="rise">
        <div className={`${styles.headerRow} rf-enter-rise`}>
          <div className={styles.inlineRow}>
            <span className={`${styles.title} ${styles.connected}`}>
              Connected
            </span>
            <span className={styles.copy}>{authStatus}</span>
          </div>
          <Button
            variant="danger"
            size="sm"
            disabled={isLoading || readonly}
            onClick={() => void handleLogout()}
          >
            Disconnect
          </Button>
        </div>
      </Surface>
    );
  }

  const waitingForAttempt = !attempt.data || attempt.data.phase === "pending";

  if (sessionId && oauthMode === "native") {
    return (
      <Surface className={surfaceClassName} variant="glass" animated="rise">
        <div className={`${styles.title} rf-enter-rise`}>
          Sign in with {serviceName}
        </div>
        <div className={`${styles.copy} rf-enter-rise`}>
          {instructions ??
            "The engine host is running the cloud sign-in command. Follow the instructions below to finish."}
        </div>
        {nativeOutput ? (
          <div className={`${styles.codeBox} rf-enter-rise`}>
            {nativeOutput.split("\n").map((line, index) => (
              <div key={index}>{line}</div>
            ))}
          </div>
        ) : null}
        {waitingForAttempt ? (
          <div className={`${styles.copy} rf-enter-rise`} role="status">
            Waiting for the sign-in command to finish
          </div>
        ) : null}
        <div className={`${styles.actionRow} rf-enter-rise`}>
          <Button
            variant="soft"
            disabled={isLoading}
            onClick={() => void handleLoadNativeInstructions()}
          >
            {nativeOutput
              ? "Refresh sign-in instructions"
              : "Load sign-in instructions"}
          </Button>
          {!waitingForAttempt ? (
            <Button
              variant="primary"
              disabled={isLoading || readonly}
              onClick={() => void handleStartOAuth()}
            >
              Try again
            </Button>
          ) : null}
          <Button variant="ghost" size="sm" onClick={() => void handleCancel()}>
            Cancel
          </Button>
        </div>
        {error ? (
          <div className={`${styles.errorText} rf-enter-rise`} role="alert">
            {error}
          </div>
        ) : null}
      </Surface>
    );
  }

  if (sessionId && authorizeUrl) {
    if (oauthMode === "device" || userCode) {
      return (
        <Surface className={surfaceClassName} variant="glass" animated="rise">
          <div className={`${styles.title} rf-enter-rise`}>
            Authorize{" "}
            {(PROVIDER_LOGIN_LABELS[baseProvider] ?? "provider").replace(
              "Login with ",
              "",
            )}
          </div>
          <div className={`${styles.copy} rf-enter-rise`}>
            {instructions ??
              "Open the verification page and enter the code shown below."}
          </div>
          {userCode ? (
            <div className="rf-enter-rise">
              <div className={styles.copy}>User code</div>
              <div className={styles.codeBox}>{userCode}</div>
            </div>
          ) : null}
          <div className="rf-enter-rise">
            <div className={styles.copy}>Verification URL</div>
            <a
              href={authorizeUrl}
              className={styles.urlLink}
              onClick={(event) => {
                event.preventDefault();
                handleOpenAuthorizeUrl();
              }}
            >
              {authorizeUrl}
            </a>
          </div>
          <div className={`${styles.copy} rf-enter-rise`}>
            {waitingForAttempt
              ? "Waiting for device authorization"
              : "Device authorization ended"}
          </div>
          <div className={`${styles.actionRow} rf-enter-rise`}>
            <Button variant="primary" onClick={handleOpenAuthorizeUrl}>
              Open verification page
            </Button>
            {!waitingForAttempt && (
              <Button
                variant="soft"
                disabled={isLoading}
                onClick={() => void handleStartOAuth(supportsDeviceFallback)}
              >
                Try again
              </Button>
            )}
            {supportsDeviceFallback && !waitingForAttempt ? (
              <Button
                variant="soft"
                disabled={isLoading}
                onClick={() => void handleStartOAuth()}
              >
                Restart browser sign-in
              </Button>
            ) : null}
            <Button
              variant="ghost"
              size="sm"
              onClick={() => void handleCancel()}
            >
              Cancel
            </Button>
          </div>
          {error ? (
            <div className={`${styles.errorText} rf-enter-rise`}>{error}</div>
          ) : null}
        </Surface>
      );
    }

    if (oauthMode === "callback" && waitingForCallback) {
      return (
        <Surface className={surfaceClassName} variant="glass" animated="rise">
          <div className={`${styles.title} rf-enter-rise`}>
            Waiting for authentication...
          </div>
          <div className={`${styles.copy} rf-enter-rise`}>
            Complete the login in the browser window that opened. This page will
            update automatically.
          </div>
          <details>
            <summary>Sign-in didn&apos;t finish?</summary>
            {supportsDeviceFallback ? (
              <Button
                variant="soft"
                disabled={isLoading}
                onClick={() => void handleStartOAuth(true)}
              >
                Use a device code
              </Button>
            ) : null}
            {canPasteCallback ? (
              <>
                <div className={styles.copy}>
                  If the browser cannot reach localhost, copy the full URL from
                  its address bar and paste it here.
                </div>
                <div className={styles.actionRow}>
                  <FieldText
                    aria-label="OAuth callback URL"
                    autoComplete="off"
                    spellCheck={false}
                    className={styles.fullWidthInput}
                    placeholder="Paste callback URL"
                    value={code}
                    onChange={setCode}
                  />
                  <Button
                    variant="primary"
                    disabled={isLoading || !code.trim()}
                    onClick={() => void handleExchangeCode()}
                  >
                    Complete sign-in
                  </Button>
                </div>
              </>
            ) : (
              <div className={styles.copy}>
                {OAUTH_SECURE_TRANSPORT_MESSAGE}
              </div>
            )}
          </details>
          <div className={`${styles.actionRow} rf-enter-rise`}>
            <span className={styles.copy}>
              Browser didn&apos;t open?{" "}
              <a
                href={authorizeUrl}
                className={styles.urlLink}
                onClick={(event) => {
                  event.preventDefault();
                  handleOpenAuthorizeUrl();
                }}
              >
                Click here
              </a>
            </span>
            <Button
              variant="ghost"
              size="sm"
              onClick={() => void handleCancel()}
            >
              Cancel
            </Button>
          </div>
          {error ? (
            <div className={`${styles.errorText} rf-enter-rise`}>{error}</div>
          ) : null}
        </Surface>
      );
    }

    return (
      <Surface className={surfaceClassName} variant="glass" animated="rise">
        <div className={`${styles.title} rf-enter-rise`}>
          Paste the authorization code
        </div>
        <div className={`${styles.copy} rf-enter-rise`}>
          A browser window should have opened. Log in and copy the code shown on
          the page.
        </div>
        <div className={`${styles.actionRow} rf-enter-rise`}>
          <FieldText
            className={styles.fullWidthInput}
            placeholder="Paste code here..."
            value={code}
            onChange={setCode}
            onKeyDown={(event) => {
              if (event.key === "Enter") void handleExchangeCode();
            }}
          />
          <Button
            variant="primary"
            disabled={isLoading || !code.trim()}
            onClick={() => void handleExchangeCode()}
          >
            {isLoading ? "Connecting..." : "Connect"}
          </Button>
        </div>
        <div className={`${styles.actionRow} rf-enter-rise`}>
          <span className={styles.copy}>
            Browser didn&apos;t open?{" "}
            <a
              href={authorizeUrl}
              className={styles.urlLink}
              onClick={(event) => {
                event.preventDefault();
                handleOpenAuthorizeUrl();
              }}
            >
              Click here
            </a>
          </span>
          <Button variant="ghost" size="sm" onClick={() => void handleCancel()}>
            Cancel
          </Button>
        </div>
        {error ? (
          <div className={`${styles.errorText} rf-enter-rise`}>{error}</div>
        ) : null}
      </Surface>
    );
  }

  return (
    <Surface className={surfaceClassName} variant="glass" animated="rise">
      <div className={`${styles.headerRow} rf-enter-rise`}>
        <div className={styles.title}>{loginLabel}</div>
        <Button
          variant="primary"
          disabled={isLoading || readonly}
          onClick={() => void handleStartOAuth()}
        >
          {isLoading ? "Starting..." : "Login"}
        </Button>
      </div>
      {completionMessage ? (
        <div className={`${styles.copy} rf-enter-rise`} role="status">
          {completionMessage}
        </div>
      ) : null}
      {error ? (
        <div className={`${styles.errorText} rf-enter-rise`} role="alert">
          {error}
        </div>
      ) : null}
      {error && supportsDeviceFallback ? (
        <Button
          variant="soft"
          disabled={isLoading || readonly}
          onClick={() => void handleStartOAuth(true)}
        >
          Use a device code
        </Button>
      ) : null}
    </Surface>
  );
};
