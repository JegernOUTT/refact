import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
} from "react";
import { useStore } from "react-redux";
import { shortText } from "../../../components/ChatContent/ToolCard/safeText";
import type { AppStore, RootState } from "../../../app/store";
import { Badge, Button } from "../../../components/ui";
import { useAppDispatch } from "../../../hooks";
import {
  isPromptGone,
  promptsApi,
} from "../../../services/refact/browserShell/prompts";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import type { ShellChooser } from "../../../services/refact/browserShellEvents";
import { selectAgentActivity, selectShellTab } from "./browserShellSlice";
import {
  fileUploadFailureMessage,
  fileUploadPercent,
  useFileUpload,
} from "./useFileUpload";
import styles from "./FileChooserPrompt.module.css";

export type FileChooserPromptProps = {
  runtimeId: string;
  tabId: string;
  chooser: ShellChooser;
};

const ORIGIN_MAX = 256;
const SHELL_SELECTOR = "[data-browser-shell]";
const REMEMBERED_CHOOSERS = 256;

const useAppStore = useStore.withTypes<AppStore>();

const considered = new Set<string>();

// A chooser is weighed for the native picker once: remounting its prompt must never open it again.
function firstConsideration(key: string): boolean {
  if (considered.has(key)) return false;
  considered.add(key);
  if (considered.size > REMEMBERED_CHOOSERS) {
    const oldest = considered.values().next();
    if (!oldest.done) considered.delete(oldest.value);
  }
  return true;
}

function userActivationIsActive(): boolean {
  const { userActivation } = navigator as {
    userActivation?: { isActive: boolean };
  };
  return userActivation?.isActive === true;
}

function agentIsActive(
  state: RootState,
  runtimeId: string,
  tabId: string,
): boolean {
  const activity = selectAgentActivity(state, runtimeId, tabId);
  return (
    Boolean(selectShellTab(state, runtimeId, tabId)?.agent) ||
    (activity !== undefined && activity.phase !== "end")
  );
}

export function FileChooserPrompt(props: FileChooserPromptProps) {
  const { chooser } = props;
  return (
    <ChooserBar key={`${chooser.chooser_id}:${chooser.opened_ms}`} {...props} />
  );
}

function ChooserBar({ runtimeId, tabId, chooser }: FileChooserPromptProps) {
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const input = useRef<HTMLInputElement>(null);
  const autoPicker = useRef(false);
  const cancelling = useRef(false);
  const [choosing, setChoosing] = useState(false);
  const [cancelPending, setCancelPending] = useState(false);
  const [cancelError, setCancelError] = useState<string>();
  const { state, start, retry, abort } = useFileUpload({
    runtimeId,
    tabId,
    chooserId: chooser.chooser_id,
  });
  const origin = shortText(chooser.frame_origin, ORIGIN_MAX).shown;
  const chooserKey = `${runtimeId}|${tabId}|${chooser.chooser_id}|${chooser.opened_ms}`;

  const cancel = useCallback(async () => {
    if (cancelling.current) return;
    cancelling.current = true;
    setCancelPending(true);
    setCancelError(undefined);
    await abort();
    try {
      await dispatch(
        promptsApi.endpoints.cancelChooser.initiate(
          {
            runtime_id: runtimeId,
            tab_id: tabId,
            chooser_id: chooser.chooser_id,
          },
          { track: false },
        ),
      ).unwrap();
    } catch (cause) {
      if (!isPromptGone(cause)) {
        setCancelError(browserShellErrorMessage(cause));
        cancelling.current = false;
        setCancelPending(false);
      }
    }
  }, [abort, chooser.chooser_id, dispatch, runtimeId, tabId]);

  // Only the user working in this very surface, with no agent in charge of the tab, can have asked for this picker.
  useEffect(() => {
    const element = input.current;
    if (!element || !firstConsideration(chooserKey)) return;
    const focused = document.activeElement;
    const shell = element.closest(SHELL_SELECTOR);
    if (
      !userActivationIsActive() ||
      !shell ||
      !focused ||
      !shell.contains(focused) ||
      agentIsActive(store.getState(), runtimeId, tabId)
    )
      return;
    autoPicker.current = true;
    setChoosing(true);
    element.click();
  }, [chooserKey, runtimeId, store, tabId]);

  useEffect(() => {
    const element = input.current;
    if (!element) return;
    const onPickerCancel = () => {
      if (!autoPicker.current) return;
      autoPicker.current = false;
      setChoosing(false);
      void cancel();
    };
    element.addEventListener("cancel", onPickerCancel);
    return () => element.removeEventListener("cancel", onPickerCancel);
  }, [cancel]);

  const onPicked = (event: ChangeEvent<HTMLInputElement>) => {
    const files = Array.from(event.currentTarget.files ?? []);
    event.currentTarget.value = "";
    const automatic = autoPicker.current;
    autoPicker.current = false;
    setChoosing(false);
    if (files.length > 0) void start(files);
    else if (automatic) void cancel();
  };

  const choose = () => {
    autoPicker.current = false;
    input.current?.click();
  };

  const { phase } = state;
  const working = phase === "uploading" || phase === "committing";
  const canRetry =
    phase === "failed" &&
    (state.reason === "busy" || state.reason === "unconfirmed");
  const canChoose = phase === "idle" || (phase === "failed" && !canRetry);
  const canCancel = canChoose || canRetry || phase === "uploading";
  const wanted = chooser.directory
    ? "a folder"
    : chooser.mode === "multiple"
      ? "files"
      : "a file";
  const problem =
    cancelError ??
    (phase === "failed" ? fileUploadFailureMessage(state.reason) : undefined);
  const directory = chooser.directory ? { webkitdirectory: "" } : undefined;

  return (
    <>
      <div className={styles.bar} role="group" aria-label="File upload request">
        <div className={styles.status}>
          {phase === "uploading" ? (
            <>
              <p className={styles.message} role="status">
                Uploading {state.fileCount}{" "}
                {state.fileCount === 1 ? "file" : "files"}{" "}
                <Badge tone="accent" size="xs">
                  {fileUploadPercent(state)}%
                </Badge>
              </p>
              <progress
                className={styles.meter}
                aria-label="Upload progress"
                max={100}
                value={fileUploadPercent(state)}
              />
            </>
          ) : phase === "committing" ? (
            <p className={styles.message} role="status">
              Finishing the upload…
            </p>
          ) : phase === "done" ? (
            <p className={styles.message} role="status">
              Sent to the page.
            </p>
          ) : choosing ? (
            <p className={styles.message}>
              Choosing {wanted} for <strong>{origin}</strong>…
            </p>
          ) : (
            <p className={styles.message}>
              <strong>{origin}</strong> wants {wanted} from your computer.
            </p>
          )}
          {problem && (
            <p className={styles.error} role="alert">
              {problem}
            </p>
          )}
        </div>
        {canCancel && (
          <div className={styles.actions}>
            {canRetry && (
              <Button
                variant="primary"
                size="sm"
                disabled={cancelPending}
                onClick={() => void retry()}
              >
                Try again
              </Button>
            )}
            {canChoose && (
              <Button
                variant="primary"
                size="sm"
                disabled={cancelPending}
                onClick={choose}
              >
                {chooser.directory ? "Choose folder…" : "Choose files…"}
              </Button>
            )}
            <Button
              size="sm"
              disabled={cancelPending}
              onClick={() => void cancel()}
            >
              Cancel
            </Button>
          </div>
        )}
      </div>
      <input
        {...directory}
        ref={input}
        className={styles.input}
        type="file"
        tabIndex={-1}
        aria-hidden="true"
        accept={
          chooser.accept.length > 0 ? chooser.accept.join(",") : undefined
        }
        multiple={chooser.mode === "multiple"}
        disabled={working || phase === "done"}
        onChange={onPicked}
      />
    </>
  );
}
