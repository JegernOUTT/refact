import React, { useEffect, useLayoutEffect, useRef, useState } from "react";
import { integrationsApi } from "../../../services/refact/integrations";
import { useMcpOauthStatus } from "../../../services/refact/mcpServerInfo";
import { useIntegrationScope } from "../../../hooks/useGetIntegrationDataByPathQuery";
import { useAppSelector } from "../../../hooks/useAppSelector";
import { useOpenUrl } from "../../../hooks/useOpenUrl";
import { buildApiUrl } from "../../../services/refact/apiUrl";
import {
  canSubmitOAuthCallback,
  OAUTH_SECURE_TRANSPORT_MESSAGE,
} from "../../../services/refact/oauthTransport";
import { Badge, Button, FieldTextarea, Flex, Spinner, Text } from "../../ui";
import styles from "./MCPOAuth.module.css";

type MCPOAuthProps = {
  configPath: string;
  authStatus?: string;
};

export const MCPOAuth: React.FC<MCPOAuthProps> = (props) => {
  const scope = useIntegrationScope();
  const identity = useAppSelector((state) => state.eventBus.identity);
  if (scope === null || !props.configPath) return null;
  return (
    <MCPOAuthControls
      key={JSON.stringify([
        scope,
        identity?.project_id,
        identity?.instance_id,
        props.configPath,
      ])}
      {...props}
    />
  );
};

const MCPOAuthControls: React.FC<MCPOAuthProps> = ({
  configPath,
  authStatus,
}) => {
  const openUrl = useOpenUrl();
  const config = useAppSelector((state) => state.config);
  const canPasteCallback = canSubmitOAuthCallback(
    buildApiUrl(config, "/v1/mcp/oauth/exchange"),
  );
  const { data: status, isError } = useMcpOauthStatus(configPath);
  const [oauthStart] = integrationsApi.useMcpOauthStartMutation();
  const [oauthExchange] = integrationsApi.useMcpOauthExchangeMutation();
  const [oauthLogout] = integrationsApi.useMcpOauthLogoutMutation();
  const [oauthCancel] = integrationsApi.useMcpOauthCancelMutation();

  const [sessionId, setSessionId] = useState<string | null>(null);
  const [authorizeUrl, setAuthorizeUrl] = useState<string | null>(null);
  const [code, setCode] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [isWorking, setIsWorking] = useState(false);
  const [waitingForCallback, setWaitingForCallback] = useState(false);

  useEffect(() => {
    if (waitingForCallback && status?.authenticated) {
      setWaitingForCallback(false);
      setSessionId(null);
      setAuthorizeUrl(null);
      setCode("");
    }
  }, [waitingForCallback, status?.authenticated]);

  const active = useRef(false);
  useLayoutEffect(() => {
    active.current = true;
    return () => {
      active.current = false;
    };
  }, []);

  const handleStartOAuth = async () => {
    setError(null);
    setIsWorking(true);
    try {
      const result = await oauthStart({ config_path: configPath }).unwrap();
      if (!active.current) return;
      setSessionId(result.session_id);
      setAuthorizeUrl(result.authorize_url);
      openUrl(result.authorize_url);
      setWaitingForCallback(true);
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to start OAuth");
    } finally {
      setIsWorking(false);
    }
  };

  const handleExchangeCode = async () => {
    if (!canPasteCallback || !sessionId || !code.trim()) return;
    const value = code.trim();
    setError(null);
    setIsWorking(true);
    try {
      await oauthExchange({
        session_id: sessionId,
        ...(/^https?:/i.test(value)
          ? { callback_url: value }
          : { code: value }),
      }).unwrap();
      if (!active.current) return;
      setSessionId(null);
      setAuthorizeUrl(null);
      setCode("");
      setWaitingForCallback(false);
    } catch {
      if (active.current) {
        setError(
          "Could not complete sign-in. Check the callback URL or code, or start again.",
        );
      }
    } finally {
      if (active.current) setIsWorking(false);
    }
  };

  const handleLogout = async () => {
    setError(null);
    setIsWorking(true);
    try {
      await oauthLogout({ config_path: configPath }).unwrap();
    } catch (e) {
      setError(e instanceof Error ? e.message : "Failed to logout");
    } finally {
      setIsWorking(false);
    }
  };

  const handleCancel = async () => {
    if (sessionId) {
      try {
        await oauthCancel({ session_id: sessionId }).unwrap();
      } catch {
        setError(null);
      }
    }
    setSessionId(null);
    setAuthorizeUrl(null);
    setCode("");
    setWaitingForCallback(false);
  };

  if (
    isError &&
    (authStatus === "needs_login" || authStatus === "needs_reauth")
  ) {
    return (
      <Text role="status" size="2" color="gray">
        OAuth status is unavailable.
      </Text>
    );
  }
  if (!status) return null;
  const oauthConfigured = status.auth_type === "oauth2_pkce";
  const oauthOffered = status.needs_login && status.oauth_available;
  if (!oauthConfigured && !oauthOffered) return null;

  const expiryDate = status.expires_at > 0 ? new Date(status.expires_at) : null;
  const isExpired = expiryDate !== null && status.expires_at < Date.now();

  if (status.authenticated) {
    return (
      <div className={styles.container}>
        <Flex direction="column" gap="2">
          <Flex align="center" justify="between" gap="2" wrap="wrap">
            <Flex align="center" gap="2" wrap="wrap">
              <Badge aria-label="Authenticated" tone="success">
                Authenticated
              </Badge>
              {expiryDate && (
                <Text size="1" color="gray">
                  Expires: {expiryDate.toLocaleString()}
                </Text>
              )}
            </Flex>
            <Button
              variant="danger"
              size="sm"
              disabled={isWorking}
              onClick={() => void handleLogout()}
            >
              Logout
            </Button>
          </Flex>
          {error && (
            <Text as="p" size="1" color="red">
              {error}
            </Text>
          )}
        </Flex>
      </div>
    );
  }

  if (waitingForCallback && sessionId && authorizeUrl) {
    return (
      <div className={styles.container}>
        <Flex direction="column" gap="2">
          <Flex align="center" gap="2">
            <Spinner size="sm" />
            <Text size="2" weight="medium">
              Waiting for authorization...
            </Text>
          </Flex>
          <Text as="p" size="1" color="gray">
            Complete the login in the browser window that opened. Refact will
            update automatically.
          </Text>
          <details>
            <summary>Sign-in didn&apos;t finish?</summary>
            {canPasteCallback ? (
              <Flex direction="column" gap="2">
                <Text size="2">
                  Paste the full callback URL from the browser address bar, or
                  enter the authorization code if one was displayed.
                </Text>
                <FieldTextarea
                  placeholder="Paste callback URL or authorization code"
                  value={code}
                  onChange={setCode}
                  rows={2}
                  aria-label="OAuth callback URL or authorization code"
                  autoComplete="off"
                  spellCheck={false}
                />
                <Button
                  size="md"
                  variant="primary"
                  disabled={isWorking || !code.trim()}
                  onClick={() => void handleExchangeCode()}
                >
                  Complete sign-in
                </Button>
              </Flex>
            ) : (
              <Text size="1">{OAUTH_SECURE_TRANSPORT_MESSAGE}</Text>
            )}
          </details>
          <Flex gap="2" wrap="wrap">
            <Button
              size="md"
              variant="ghost"
              onClick={() => void handleCancel()}
            >
              Cancel
            </Button>
          </Flex>
          <Flex gap="2" align="center">
            <Text size="1" color="gray">
              Browser didn&apos;t open?{" "}
              <a
                href="#"
                className={styles.accentLink}
                onClick={(e) => {
                  e.preventDefault();
                  openUrl(authorizeUrl);
                }}
              >
                Click here
              </a>
            </Text>
          </Flex>
          {error && (
            <Text as="p" size="1" color="red">
              {error}
            </Text>
          )}
        </Flex>
      </div>
    );
  }

  return (
    <div className={styles.container}>
      <Flex direction="column" gap="2">
        {!oauthConfigured && oauthOffered && (
          <Text as="p" size="1" color="gray">
            This server requires authentication. Login with OAuth to connect.
          </Text>
        )}
        <Flex align="center" justify="between" gap="2" wrap="wrap">
          <Flex align="center" gap="2">
            {isExpired ? (
              <Badge tone="warning">Session expired</Badge>
            ) : (
              <Badge tone="muted">Not authenticated</Badge>
            )}
          </Flex>
          <Button
            size="md"
            variant="primary"
            disabled={isWorking}
            onClick={() => void handleStartOAuth()}
          >
            {isWorking ? "Starting..." : "Login with OAuth"}
          </Button>
        </Flex>
        {isExpired && (
          <Text as="p" size="1" color="gray">
            Session expired, please re-login
          </Text>
        )}
        {error && (
          <Text as="p" size="1" color="red">
            {error}
          </Text>
        )}
      </Flex>
    </div>
  );
};
