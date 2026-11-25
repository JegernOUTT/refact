import { Globe } from "lucide-react";
import { useId, useRef, useState, type KeyboardEvent } from "react";
import { useStore } from "react-redux";
import {
  shortText,
  visibleText,
} from "../../../components/ChatContent/ToolCard/safeText";
import type { AppStore } from "../../../app/store";
import { Checkbox } from "../../../components/Checkbox";
import { Button, FieldText } from "../../../components/ui";
import {
  isPromptGone,
  sendDialogResponse,
  type DialogRespondRequest,
} from "../../../services/refact/browserShell/prompts";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import type { ShellDialog } from "../../../services/refact/browserShellEvents";
import {
  PageText,
  TabModalActions,
  TabModalBody,
  TabModalTitle,
} from "./TabModal";
import { useAutofocusOnMount } from "./tabModalFocus";
import styles from "./PageDialogs.module.css";

export type PageDialogsProps = {
  runtimeId: string;
  tabId: string;
  dialog: ShellDialog;
};

const MESSAGE_MAX = 4096;
const ORIGIN_MAX = 256;
const ANSWER_MAX = 8192;

const useAppStore = useStore.withTypes<AppStore>();

type Choice = { label: string; accept: boolean };

const CHOICES: Record<ShellDialog["kind"], Choice[]> = {
  alert: [{ label: "OK", accept: true }],
  confirm: [
    { label: "Cancel", accept: false },
    { label: "OK", accept: true },
  ],
  prompt: [
    { label: "Cancel", accept: false },
    { label: "OK", accept: true },
  ],
  beforeunload: [
    { label: "Leave", accept: true },
    { label: "Stay", accept: false },
  ],
};

export function PageDialogs(props: PageDialogsProps) {
  const { dialog } = props;
  return (
    <PageDialog key={`${dialog.dialog_id}:${dialog.opened_ms}`} {...props} />
  );
}

function PageDialog({ runtimeId, tabId, dialog }: PageDialogsProps) {
  const store = useAppStore();
  const messageId = useId();
  const root = useRef<HTMLDivElement>(null);
  const sending = useRef(false);
  useAutofocusOnMount(root);
  const [answer, setAnswer] = useState(() =>
    visibleText(dialog.default_prompt),
  );
  const [edited, setEdited] = useState(false);
  const [suppress, setSuppress] = useState(false);
  const [settled, setSettled] = useState(false);
  const [error, setError] = useState<string>();
  const { kind } = dialog;
  const origin = shortText(dialog.frame_origin, ORIGIN_MAX).shown;
  const message = shortText(dialog.message, MESSAGE_MAX).shown;

  const respond = async (accept: boolean) => {
    if (sending.current) return;
    sending.current = true;
    setError(undefined);
    const request: DialogRespondRequest = {
      runtime_id: runtimeId,
      tab_id: tabId,
      dialog_id: dialog.dialog_id,
      accept,
    };
    if (kind === "prompt" && accept)
      request.prompt_text = edited ? answer : dialog.default_prompt;
    if (suppress && kind !== "beforeunload") request.suppress_further = true;
    const outcome = await sendDialogResponse(store, request).outcome;
    if (outcome.ok || isPromptGone(outcome.error)) {
      setSettled(true);
    } else {
      setError(browserShellErrorMessage(outcome.error));
      sending.current = false;
    }
  };

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.nativeEvent.isComposing) return;
    if (event.key === "Enter" && event.repeat) {
      event.preventDefault();
    } else if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      void respond(false);
    } else if (
      event.key === "Enter" &&
      !(event.target instanceof HTMLButtonElement)
    ) {
      event.preventDefault();
      void respond(true);
    }
  };

  return (
    <div
      ref={root}
      className={styles.dialog}
      tabIndex={-1}
      onKeyDown={onKeyDown}
    >
      <TabModalBody>
        <TabModalTitle icon={Globe}>
          {origin ? `${origin} says` : "This page says"}
        </TabModalTitle>
        {kind === "beforeunload" ? (
          <p className={styles.question}>
            <strong>Leave site?</strong> Changes you made may not be saved.
          </p>
        ) : (
          message && <PageText id={messageId}>{message}</PageText>
        )}
        {kind === "prompt" && (
          <FieldText
            aria-label={message ? undefined : "Answer"}
            aria-labelledby={message ? messageId : undefined}
            autoComplete="off"
            data-autofocus=""
            disabled={settled}
            maxLength={ANSWER_MAX}
            value={answer}
            onChange={(value) => {
              setAnswer(value);
              setEdited(true);
            }}
          />
        )}
        {dialog.during_agent && (
          <p className={styles.note}>
            The agent was using this tab when this dialog opened.
          </p>
        )}
        {kind !== "beforeunload" && (
          <Checkbox
            checked={suppress}
            disabled={settled}
            onCheckedChange={(checked) => setSuppress(checked === true)}
          >
            Prevent this page from creating additional dialogs
          </Checkbox>
        )}
        {error && (
          <p className={styles.error} role="alert">
            {error}
          </p>
        )}
      </TabModalBody>
      <TabModalActions>
        {CHOICES[kind].map(({ label, accept }) => (
          <Button
            key={label}
            variant={accept ? "primary" : "ghost"}
            data-autofocus={accept && kind !== "prompt" ? "" : undefined}
            disabled={settled}
            onClick={() => void respond(accept)}
          >
            {label}
          </Button>
        ))}
      </TabModalActions>
    </div>
  );
}
