import { KeyRound, TriangleAlert } from "lucide-react";
import {
  useEffect,
  useId,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent,
} from "react";
import { useStore } from "react-redux";
import { shortText } from "../../../components/ChatContent/ToolCard/safeText";
import { Button, Field, FieldText, Icon } from "../../../components/ui";
import type { AppStore } from "../../../app/store";
import {
  isPromptGone,
  sendAuthResponse,
  type AuthRespondRequest,
} from "../../../services/refact/browserShell/prompts";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import type { ShellAuthChallenge } from "../../../services/refact/browserShellEvents";
import {
  PageText,
  TabModalActions,
  TabModalBody,
  TabModalTitle,
} from "./TabModal";
import { useAutofocusOnMount } from "./tabModalFocus";
import styles from "./AuthPrompt.module.css";

export type AuthPromptProps = {
  runtimeId: string;
  tabId: string;
  auth: ShellAuthChallenge;
};

const ORIGIN_MAX = 256;
const REALM_MAX = 256;

const useAppStore = useStore.withTypes<AppStore>();

export function AuthPrompt(props: AuthPromptProps) {
  const { auth } = props;
  return <SignIn key={`${auth.auth_id}:${auth.opened_ms}`} {...props} />;
}

function SignIn({ runtimeId, tabId, auth }: AuthPromptProps) {
  const store = useAppStore();
  const usernameId = useId();
  const passwordId = useId();
  const root = useRef<HTMLFormElement>(null);
  const sending = useRef(false);
  useAutofocusOnMount(root);
  const request = useRef<{ abort: () => void } | null>(null);
  const mounted = useRef(true);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [settled, setSettled] = useState(false);
  const [error, setError] = useState<string>();
  const origin = shortText(auth.origin, ORIGIN_MAX).shown;
  const realm = shortText(auth.realm, REALM_MAX).shown;

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      request.current?.abort();
    };
  }, []);

  const clear = () => {
    setUsername("");
    setPassword("");
  };

  const answer = async (action: AuthRespondRequest["action"]) => {
    if (sending.current) return;
    sending.current = true;
    setError(undefined);
    const body: AuthRespondRequest = {
      runtime_id: runtimeId,
      tab_id: tabId,
      auth_id: auth.auth_id,
      action,
    };
    if (action === "provide") {
      body.username = username;
      body.password = password;
    } else {
      clear();
    }
    const sent = sendAuthResponse(store, body);
    request.current = sent;
    const outcome = await sent.outcome;
    request.current = null;
    if (!mounted.current) return;
    if (outcome.ok || isPromptGone(outcome.error)) {
      clear();
      setSettled(true);
    } else {
      setError(browserShellErrorMessage(outcome.error));
      sending.current = false;
    }
  };

  const onSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    void answer("provide");
  };

  const onKeyDown = (event: KeyboardEvent<HTMLFormElement>) => {
    if (event.nativeEvent.isComposing) return;
    if (event.key === "Enter" && event.repeat) {
      event.preventDefault();
    } else if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      void answer("cancel");
    }
  };

  return (
    <form
      ref={root}
      className={styles.form}
      autoComplete="off"
      tabIndex={-1}
      onSubmit={onSubmit}
      onKeyDown={onKeyDown}
    >
      <TabModalBody>
        <TabModalTitle icon={KeyRound}>Sign in</TabModalTitle>
        <p className={styles.lede}>
          {auth.is_proxy ? "The proxy " : ""}
          <strong>{origin}</strong> requires a username and password.
        </p>
        {realm && (
          <>
            <p className={styles.caption}>Realm</p>
            <PageText>{realm}</PageText>
          </>
        )}
        {auth.insecure && (
          <p className={styles.warning}>
            <Icon icon={TriangleAlert} tone="warning" />
            <span>
              This connection is not secure. Your username and password will be
              sent without encryption.
            </span>
          </p>
        )}
        {auth.retry && (
          <p className={styles.error} role="alert">
            Incorrect username or password. Try again.
          </p>
        )}
        <Field label="Username" htmlFor={usernameId}>
          <FieldText
            id={usernameId}
            autoCapitalize="off"
            autoComplete="off"
            data-autofocus=""
            disabled={settled}
            spellCheck={false}
            value={username}
            onChange={setUsername}
          />
        </Field>
        <Field label="Password" htmlFor={passwordId}>
          <FieldText
            id={passwordId}
            autoCapitalize="off"
            autoComplete="new-password"
            disabled={settled}
            spellCheck={false}
            type="password"
            value={password}
            onChange={setPassword}
          />
        </Field>
        {error && (
          <p className={styles.error} role="alert">
            {error}
          </p>
        )}
      </TabModalBody>
      <TabModalActions>
        <Button disabled={settled} onClick={() => void answer("cancel")}>
          Cancel
        </Button>
        <Button type="submit" variant="primary" disabled={settled}>
          Sign in
        </Button>
      </TabModalActions>
    </form>
  );
}
