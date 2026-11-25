import classNames from "classnames";
import {
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { Combobox } from "../../../components/ui";
import { visibleText } from "../../../components/ChatContent/ToolCard/safeText";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import { useDeleteBrowserHistoryMutation } from "../../../services/refact/browserShell/history";
import { browserApi } from "../../../services/refact/browser";
import { browserShellErrorMessage } from "../../../services/refact/browserShellApi";
import { browserAddress } from "../browserAddress";
import { openBrowserTabForChat } from "../browserViews";
import {
  useAddressSuggestions,
  type AddressSuggestion,
} from "./AddressSuggestions";
import { selectShellTab } from "./browserShellSlice";
import { useShellCommand, useShellSignal } from "./shellCommands";
import type { ShellNavigationRunner, ShellTabProps } from "./types";
import styles from "./AddressBar.module.css";

export const INVALID_ADDRESS = "Not a web address";

export type AddressBarProps = ShellTabProps & {
  url: string;
  disabled: boolean;
  run: ShellNavigationRunner;
  onError: (message: string | undefined) => void;
  leading?: ReactNode;
  trailing?: ReactNode;
};

function displayAddress(raw: string) {
  try {
    const parsed = new URL(raw);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:")
      return { full: visibleText(raw) };
    if (parsed.username || parsed.password) return { full: visibleText(raw) };
    return {
      full: visibleText(parsed.href),
      prefix: parsed.protocol === "https:" ? "" : "http://",
      host: visibleText(parsed.host),
      suffix: visibleText(parsed.href.slice(parsed.origin.length)),
    };
  } catch {
    return { full: visibleText(raw) };
  }
}

export function AddressBar(props: AddressBarProps) {
  return <AddressField key={`${props.runtimeId}:${props.tabId}`} {...props} />;
}

function AddressField({
  runtimeId,
  tabId,
  url,
  disabled,
  run,
  onError,
  leading,
  trailing,
}: AddressBarProps) {
  const dispatch = useAppDispatch();
  const tabUrl = useAppSelector(
    (state) => selectShellTab(state, runtimeId, tabId)?.url,
  );
  const [navigate] = browserApi.useProjectBrowserNavigateMutation();
  const [deleteHistory] = useDeleteBrowserHistoryMutation();
  const [draft, setDraft] = useState<string>();
  const [focused, setFocused] = useState(false);
  const [caretAtEnd, setCaretAtEnd] = useState(true);
  const focusRevision = useRef(0);
  const [dismissed, setDismissed] = useState(false);
  const [invalid, setInvalid] = useState(false);
  const [suppressCompletion, setSuppressCompletion] = useState(false);
  const [restorePageFocus, setRestorePageFocus] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const acceptedOrigin = useRef<{ text: string; url: string }>();
  const submitted = useRef(false);
  const id = useId();
  const display = displayAddress(tabUrl ?? url);
  const { options, completion: candidate } = useAddressSuggestions(
    { runtimeId, tabId },
    focused && !dismissed && !disabled ? draft : undefined,
  );
  const completion = !suppressCompletion && caretAtEnd ? candidate : undefined;
  const completionText = completion?.text;
  const unfocused = display.host
    ? `${display.prefix}${display.host}${display.suffix}`
    : display.full;
  const value = focused
    ? completionText ?? draft ?? display.full
    : draft ?? unfocused;
  const preview = !focused && draft === undefined && Boolean(value);
  const open = focused && !disabled && !dismissed && options.length > 0;
  const focusPage = () => {
    const page = input.current
      ?.closest("[data-browser-shell]")
      ?.querySelector<HTMLElement>("[data-browser-page-input]:not(:disabled)");
    if (page) page.focus({ preventScroll: true });
    else input.current?.blur();
  };
  const reset = () => {
    submitted.current = false;
    acceptedOrigin.current = undefined;
    setDraft(undefined);
    setSuppressCompletion(false);
    setCaretAtEnd(true);
    setInvalid(false);
    setDismissed(true);
  };
  useShellSignal("navigated", reset);
  useLayoutEffect(() => {
    if (disabled || !restorePageFocus) return;
    const field = input.current;
    const shell = field?.closest("[data-browser-shell]");
    if (!field || !shell) return;
    const restore = () => {
      const focusedElement = document.activeElement;
      if (focusedElement !== field && focusedElement !== document.body) {
        setRestorePageFocus(false);
        return true;
      }
      const page = shell.querySelector<HTMLElement>(
        "[data-browser-page-input]:not(:disabled)",
      );
      if (!page) return false;
      page.focus({ preventScroll: true });
      setRestorePageFocus(false);
      return true;
    };
    if (restore()) return;
    const observer = new MutationObserver(() => {
      if (restore()) observer.disconnect();
    });
    observer.observe(shell, {
      attributes: true,
      attributeFilter: ["disabled"],
      childList: true,
      subtree: true,
    });
    const cancel = () => setRestorePageFocus(false);
    document.addEventListener("focusin", cancel);
    return () => {
      observer.disconnect();
      document.removeEventListener("focusin", cancel);
    };
  }, [disabled, restorePageFocus]);
  const cancelFocusReturn = () => {
    focusRevision.current += 1;
    setRestorePageFocus(false);
  };
  useShellCommand(
    "focusAddress",
    () => {
      cancelFocusReturn();
      input.current?.focus();
      input.current?.select();
    },
    !disabled,
  );
  useLayoutEffect(() => {
    if (!focused) return;
    if (draft === undefined) input.current?.select();
    else if (completionText) {
      const frame = window.requestAnimationFrame(() => {
        const field = input.current;
        if (
          field &&
          field === document.activeElement &&
          field.value === completionText
        ) {
          field.setSelectionRange(draft.length, completionText.length);
        }
      });
      return () => window.cancelAnimationFrame(frame);
    }
  }, [completionText, draft, focused]);
  const submit = (option?: AddressSuggestion, shown = value) => {
    if (disabled) return;
    if (option?.kind === "tab") {
      reset();
      focusPage();
      dispatch(openBrowserTabForChat({ tabId: option.tabId }));
      return;
    }
    const accepted = acceptedOrigin.current;
    const acceptedCompletion = !option
      ? shown === completionText
        ? completion?.url
        : accepted?.text === shown
          ? accepted.url
          : undefined
      : undefined;
    const target = option?.url ?? acceptedCompletion ?? browserAddress(shown);
    if (!target) {
      setInvalid(true);
      setDismissed(true);
      return;
    }
    setInvalid(false);
    setDismissed(true);
    submitted.current = true;
    const revision = focusRevision.current;
    const transition =
      option?.kind === "history" || acceptedCompletion ? "suggestion" : "typed";
    void run(() =>
      navigate({ url: target, tab_id: tabId, transition }).unwrap(),
    ).then((ok) => {
      if (ok) {
        reset();
        if (revision === focusRevision.current) setRestorePageFocus(true);
      }
    });
  };
  const remove = (url: string) => {
    void deleteHistory({ urls: [url] })
      .unwrap()
      .catch((error: unknown) => onError(browserShellErrorMessage(error)));
  };
  return (
    <div className={styles.address}>
      {leading}
      <div className={styles.field} data-preview={preview || undefined}>
        <Combobox
          aria-label="Address"
          aria-invalid={invalid || undefined}
          aria-describedby={invalid ? id : undefined}
          aria-autocomplete="both"
          className={classNames(styles.input, "rf-truncate")}
          placeholder="Enter a URL"
          inputRef={input}
          disabled={disabled}
          value={value}
          items={options}
          filterItems={false}
          selectValueOnClick={false}
          open={open}
          onOpenChange={(next) => {
            if (!next && open) setDismissed(true);
          }}
          unstyledControl
          onFocus={() => {
            cancelFocusReturn();
            setFocused(true);
            setDismissed(false);
          }}
          onBlur={() => {
            setFocused(false);
            if (!submitted.current) reset();
          }}
          onSelectCapture={(event) => {
            if (!completionText) {
              const field = event.currentTarget;
              setCaretAtEnd(
                field.selectionStart === field.value.length &&
                  field.selectionEnd === field.value.length,
              );
            }
          }}
          onPointerDown={cancelFocusReturn}
          onValueChange={(next) => {
            acceptedOrigin.current = undefined;
            submitted.current = false;
            cancelFocusReturn();
            setCaretAtEnd(input.current?.selectionEnd === next.length);
            if (next.length < value.length && draft !== undefined)
              setSuppressCompletion(true);
            else if (next !== value) setSuppressCompletion(false);
            setDraft(next);
            setInvalid(false);
            setDismissed(false);
            onError(undefined);
          }}
          onSelect={(item) =>
            submit(options.find((option) => option.value === item.value))
          }
          onInputKeyDown={(event, item) => {
            if (event.nativeEvent.isComposing) return;
            const active = options.find(
              (option) => option.value === item?.value,
            );
            if (event.key === "Escape") {
              event.preventDefault();
              event.stopPropagation();
              reset();
              onError(undefined);
              focusPage();
            } else if (event.key === "Enter") {
              event.preventDefault();
              submit(active, event.currentTarget.value);
            } else if (
              event.key === "Delete" &&
              event.shiftKey &&
              active?.kind === "history"
            ) {
              event.preventDefault();
              remove(active.rawUrl);
            } else if (
              completion &&
              !event.shiftKey &&
              !event.altKey &&
              !event.ctrlKey &&
              !event.metaKey &&
              (event.key === "End" || event.key === "ArrowRight") &&
              event.currentTarget.selectionStart === draft?.length &&
              event.currentTarget.selectionEnd === completion.text.length
            ) {
              event.preventDefault();
              acceptedOrigin.current = completion;
              setDraft(completion.text);
              setSuppressCompletion(true);
              setCaretAtEnd(true);
              event.currentTarget.setSelectionRange(
                completion.text.length,
                completion.text.length,
              );
            } else if (
              (event.key === "Backspace" || event.key === "Delete") &&
              completionText &&
              event.currentTarget.selectionStart === draft?.length &&
              event.currentTarget.selectionEnd === completionText.length
            ) {
              event.preventDefault();
              setSuppressCompletion(true);
            }
          }}
        />
        {preview && (
          <span aria-hidden="true" className={styles.preview}>
            {display.host ? (
              <>
                {display.prefix && <span>{display.prefix}</span>}
                <strong className={styles.previewHost}>
                  <bdi dir="ltr">{display.host}</bdi>
                </strong>
                <span
                  className={classNames(styles.previewSuffix, "rf-truncate")}
                >
                  {display.suffix}
                </span>
              </>
            ) : (
              <span className="rf-truncate">{display.full}</span>
            )}
          </span>
        )}
        {invalid && (
          <span id={id} role="alert" className={styles.error}>
            {INVALID_ADDRESS}
          </span>
        )}
      </div>
      {trailing && <div className={styles.trailing}>{trailing}</div>}
    </div>
  );
}
