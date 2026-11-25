import { useLayoutEffect, useRef, useState } from "react";
import {
  ArrowDown,
  ArrowUp,
  CaseSensitive,
  Ellipsis,
  WholeWord,
  X,
} from "lucide-react";
import { IconButton, Menu } from "../../../components/ui";
import { FieldText } from "../../../components/ui/Field";
import { visibleText } from "../../../components/ChatContent/ToolCard/safeText";
import { useShellCommand } from "./shellCommands";
import type { ShellTabProps } from "./types";
import { MAX_FIND_QUERY_LENGTH, useFind } from "./useFind";
import styles from "./FindBar.module.css";

export type FindBarProps = ShellTabProps;

export function FindBar({ runtimeId, tabId }: FindBarProps) {
  if (!runtimeId) return null;
  return (
    <ActiveFindBar
      key={`${runtimeId}:${tabId}`}
      runtimeId={runtimeId}
      tabId={tabId}
    />
  );
}

function ActiveFindBar(props: FindBarProps) {
  const [open, setOpen] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const returnFocus = useRef<(() => void) | undefined>();
  const { options, counts, error, update, cycle, clear } = useFind(props, open);
  useLayoutEffect(() => {
    if (!open) return;
    input.current?.focus();
    input.current?.select();
  }, [open]);

  function close() {
    if (!open) return false;
    clear();
    setOpen(false);
    if (returnFocus.current) returnFocus.current();
    else
      input.current
        ?.closest("[data-browser-shell]")
        ?.querySelector<HTMLElement>("[data-browser-page-input]")
        ?.focus({ preventScroll: true });
    returnFocus.current = undefined;
    return true;
  }

  useShellCommand("find", (restoreFocus) => {
    if (restoreFocus !== undefined || !open) returnFocus.current = restoreFocus;
    if (!open) {
      setOpen(true);
    } else {
      input.current?.focus();
      input.current?.select();
    }
  });
  useShellCommand("findNext", () => open && cycle("next"));
  useShellCommand("findPrev", () => open && cycle("prev"));
  useShellCommand("escape", close, open);

  if (!open) return null;
  const toggleCase = () => update({ match_case: !options.match_case });
  const toggleWord = () => update({ whole_word: !options.whole_word });

  return (
    <div
      className={`rf-glass-panel ${styles.bar}`}
      role="group"
      aria-label="Find controls"
      onKeyDown={(event) => {
        if (event.key === "Escape" && !event.defaultPrevented) {
          event.preventDefault();
          event.stopPropagation();
          close();
        }
      }}
    >
      <FieldText
        ref={input}
        className={styles.field}
        type="search"
        aria-label="Find in page"
        placeholder="Find in page"
        maxLength={MAX_FIND_QUERY_LENGTH}
        value={options.query}
        onChange={(query) => update({ query }, true)}
        onKeyDown={(event) => {
          if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
          event.preventDefault();
          event.stopPropagation();
          cycle(event.shiftKey ? "prev" : "next");
        }}
      />
      <span className={`rf-truncate ${styles.count}`} role="status">
        {counts && options.query
          ? `${counts.active}/${counts.matches}${counts.capped ? "+" : ""}`
          : ""}
      </span>
      <IconButton
        aria-label="Previous match"
        title="Previous match"
        icon={ArrowUp}
        size="sm"
        variant="ghost"
        disabled={!options.query}
        onClick={() => cycle("prev")}
      />
      <IconButton
        aria-label="Next match"
        title="Next match"
        icon={ArrowDown}
        size="sm"
        variant="ghost"
        disabled={!options.query}
        onClick={() => cycle("next")}
      />
      <div className={styles.options}>
        <IconButton
          aria-label="Match case"
          title="Match case"
          aria-pressed={options.match_case}
          icon={CaseSensitive}
          size="sm"
          variant="ghost"
          onClick={toggleCase}
        />
        <IconButton
          aria-label="Whole word"
          title="Whole word"
          aria-pressed={options.whole_word}
          icon={WholeWord}
          size="sm"
          variant="ghost"
          onClick={toggleWord}
        />
      </div>
      <div className={styles.more}>
        <Menu modal={false}>
          <Menu.Trigger asChild>
            <IconButton
              aria-label="Find options"
              title="Find options"
              icon={Ellipsis}
              size="sm"
              variant="ghost"
            />
          </Menu.Trigger>
          <Menu.Content align="end">
            <Menu.Item onSelect={toggleCase}>
              {options.match_case ? "Disable match case" : "Match case"}
            </Menu.Item>
            <Menu.Item onSelect={toggleWord}>
              {options.whole_word ? "Disable whole word" : "Whole word"}
            </Menu.Item>
          </Menu.Content>
        </Menu>
      </div>
      <IconButton
        aria-label="Close find"
        title="Close find"
        icon={X}
        size="sm"
        variant="ghost"
        onClick={close}
      />
      {error && (
        <span
          role="alert"
          className={`rf-truncate ${styles.error}`}
          title={visibleText(error)}
        >
          {visibleText(error)}
        </span>
      )}
    </div>
  );
}
