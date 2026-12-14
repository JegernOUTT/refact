import classNames from "classnames";
import {
  Info,
  LayoutGrid,
  Search,
  ShieldCheck,
  TriangleAlert,
  X,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";
import React, { useEffect, useId, useMemo, useRef, useState } from "react";

import {
  Avatar,
  Badge,
  Button,
  FieldText,
  Icon,
  IconButton,
  Sheet,
} from "../../../components/ui";
import {
  accessKind,
  groupChoices,
  initialKeys,
  saveRequest,
} from "./accessSheetModel";
import type {
  AccessAccount,
  AccessChoice,
  AccessChoiceGroup,
  AccessGrant,
  AccessKey,
  AccessMode,
  AccessSaveRequest,
} from "./accessSheetModel";
import styles from "./AccessSheet.module.css";

export interface AccessSheetProps {
  open: boolean;
  projectId: string;
  account: AccessAccount;
  choices: readonly AccessChoice[];
  grant: AccessGrant;
  onSave: (request: AccessSaveRequest) => Promise<void>;
  onClose: () => void;
}

export function AccessSheet(props: AccessSheetProps) {
  return (
    <AccessSheetSession
      key={
        props.open
          ? JSON.stringify([props.projectId, props.account.id])
          : "closed"
      }
      {...props}
    />
  );
}

function AccessSheetSession({
  open,
  projectId,
  account,
  choices,
  grant,
  onSave,
  onClose,
}: AccessSheetProps) {
  const radioName = useId();
  const [mode, setMode] = useState<AccessMode>(grant.mode);
  const [keys, setKeys] = useState(() => initialKeys(grant));
  const [query, setQuery] = useState("");
  const [saving, setSaving] = useState(false);
  const [failed, setFailed] = useState(false);
  const savingRef = useRef(false);
  const mountedRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const editable = account.role === "user";

  const requestClose = () => {
    if (!savingRef.current) {
      onClose();
    }
  };

  const setChecked = (targets: readonly AccessKey[], checked: boolean) => {
    setKeys((current) => {
      const next = new Set(current);
      for (const key of targets) {
        if (checked) {
          next.add(key);
        } else {
          next.delete(key);
        }
      }
      return next;
    });
  };

  const save = async () => {
    if (savingRef.current) {
      return;
    }
    savingRef.current = true;
    setSaving(true);
    setFailed(false);
    try {
      await onSave(saveRequest(projectId, account.id, mode, keys));
    } catch {
      savingRef.current = false;
      if (mountedRef.current) {
        setSaving(false);
        setFailed(true);
      }
      return;
    }
    savingRef.current = false;
    if (mountedRef.current) {
      setSaving(false);
      onClose();
    }
  };

  return (
    <Sheet
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          requestClose();
        }
      }}
    >
      <Sheet.Content
        maxWidth="var(--rf-overlay-popover-max)"
        scrollable={false}
        side="right"
      >
        <header className={styles.header}>
          <Avatar decorative kind="person" name={account.name} size="lg" />
          <div className={styles.who}>
            <Sheet.Title className="rf-truncate">{account.name}</Sheet.Title>
            <Sheet.Description>{accountSummary(account)}</Sheet.Description>
          </div>
          <IconButton
            aria-label="Close"
            disabled={saving}
            icon={X}
            onClick={requestClose}
          />
        </header>
        <div className={styles.body}>
          {editable ? (
            <fieldset className={styles.fields} disabled={saving}>
              <legend className={styles.legend}>Can open</legend>
              <ModeOption
                checked={mode === "all_project"}
                description="All current and future chats and tasks in this project, including those from before multi-user mode."
                name={radioName}
                onSelect={() => setMode("all_project")}
                title="Everything"
              />
              <ModeOption
                checked={mode === "everything"}
                description="All current and future chats and tasks with a recorded creator."
                name={radioName}
                onSelect={() => setMode("everything")}
                title="With a recorded creator"
              />
              <ModeOption
                checked={mode === "selected"}
                description="Only the ones ticked below."
                name={radioName}
                onSelect={() => setMode("selected")}
                title="Selected chats and tasks"
              />
              {mode === "selected" ? (
                <AccessPicker
                  account={account}
                  choices={choices}
                  keys={keys}
                  onCheckedChange={setChecked}
                  onQueryChange={setQuery}
                  query={query}
                />
              ) : mode === "everything" ? (
                <Hint icon={Info}>
                  Older chats and tasks without a recorded creator are excluded.
                  Choose Everything to include them.
                </Hint>
              ) : null}
              <Hint icon={Info}>
                Chats and tasks {account.name} starts are always theirs.
                Subagent chats follow their parent chat. Agents themselves can
                read everything in this project.
              </Hint>
              <Hint icon={Info}>
                People can post in chats they can open. This does not create a
                public link.
              </Hint>
            </fieldset>
          ) : (
            <Hint icon={ShieldCheck}>
              {account.name} is an admin, and admins can open every chat and
              task. That access comes from the admin role, so it can’t be
              limited here.
            </Hint>
          )}
        </div>
        {editable ? (
          <footer className={styles.footer}>
            {failed ? (
              <p className={styles.error} role="alert">
                <Icon
                  className={styles.hintIcon}
                  icon={TriangleAlert}
                  size="sm"
                  tone="danger"
                />
                <span>Couldn’t save access. Try again.</span>
              </p>
            ) : null}
            <div className={styles.actions}>
              <Button disabled={saving} onClick={requestClose} variant="soft">
                Cancel
              </Button>
              <Button
                loading={saving}
                onClick={() => void save()}
                variant="primary"
              >
                Save access
              </Button>
            </div>
          </footer>
        ) : null}
      </Sheet.Content>
    </Sheet>
  );
}

interface ModeOptionProps {
  checked: boolean;
  description: string;
  name: string;
  onSelect: () => void;
  title: string;
}

function ModeOption({
  checked,
  description,
  name,
  onSelect,
  title,
}: ModeOptionProps) {
  const titleId = useId();
  const descriptionId = useId();

  return (
    <label className={classNames(styles.option, checked && styles.optionOn)}>
      <input
        aria-describedby={descriptionId}
        aria-labelledby={titleId}
        checked={checked}
        className={styles.choiceInput}
        name={name}
        onChange={onSelect}
        type="radio"
      />
      <span className={styles.optionText}>
        <span className={styles.optionTitle} id={titleId}>
          {title}
        </span>
        <span className={styles.optionDescription} id={descriptionId}>
          {description}
        </span>
      </span>
    </label>
  );
}

interface AccessPickerProps {
  account: AccessAccount;
  choices: readonly AccessChoice[];
  keys: ReadonlySet<AccessKey>;
  onCheckedChange: (targets: readonly AccessKey[], checked: boolean) => void;
  onQueryChange: (query: string) => void;
  query: string;
}

function AccessPicker({
  account,
  choices,
  keys,
  onCheckedChange,
  onQueryChange,
  query,
}: AccessPickerProps) {
  const groupIdBase = useId();
  const groups = useMemo(() => groupChoices(choices, query), [choices, query]);
  const isOwned = (choice: AccessChoice) =>
    choice.ownerAccountId === account.id;

  return (
    <div className={styles.picker}>
      <div className={styles.pickerTop}>
        <span className={styles.search}>
          <Icon
            className={styles.searchIcon}
            icon={Search}
            size="sm"
            tone="muted"
          />
          <FieldText
            aria-label="Search chats and tasks"
            className={styles.searchInput}
            onChange={onQueryChange}
            placeholder="Search chats, tasks, small names"
            type="search"
            value={query}
          />
        </span>
        <span className={styles.count}>{keys.size} selected</span>
      </div>
      <div className={styles.list}>
        {groups.length === 0 ? (
          <p className={styles.empty}>
            {choices.length === 0
              ? "There are no chats or tasks in this project yet."
              : `No chats or tasks match “${query.trim()}”.`}
          </p>
        ) : (
          groups.map((group, index) => {
            const headingId = `${groupIdBase}-${index}`;
            const grantable = group.choices
              .filter((choice) => !isOwned(choice))
              .map((choice) => choice.key);
            const allOn =
              grantable.length > 0 && grantable.every((key) => keys.has(key));
            const bulk = bulkLabels(group, allOn);

            return (
              <div
                aria-labelledby={headingId}
                className={styles.group}
                key={group.topic}
                role="group"
              >
                <div className={styles.groupHeader}>
                  <span
                    className={classNames(styles.groupTitle, "rf-truncate")}
                    id={headingId}
                  >
                    {group.topic}
                  </span>
                  {grantable.length > 0 ? (
                    <Button
                      aria-label={bulk.label}
                      onClick={() => onCheckedChange(grantable, !allOn)}
                      size="sm"
                      variant="plain"
                    >
                      {bulk.text}
                    </Button>
                  ) : null}
                </div>
                {group.choices.map((choice) => (
                  <AccessRow
                    checked={isOwned(choice) || keys.has(choice.key)}
                    choice={choice}
                    key={choice.key}
                    onCheckedChange={onCheckedChange}
                    ownerName={isOwned(choice) ? account.name : null}
                  />
                ))}
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}

interface AccessRowProps {
  checked: boolean;
  choice: AccessChoice;
  onCheckedChange: (targets: readonly AccessKey[], checked: boolean) => void;
  ownerName: string | null;
}

function AccessRow({
  checked,
  choice,
  onCheckedChange,
  ownerName,
}: AccessRowProps) {
  const kind = accessKind(choice.key);

  return (
    <label
      className={classNames(styles.row, ownerName !== null && styles.rowOwned)}
    >
      <input
        checked={checked}
        className={styles.choiceInput}
        disabled={ownerName !== null}
        onChange={(event) =>
          onCheckedChange([choice.key], event.currentTarget.checked)
        }
        type="checkbox"
      />
      <span className={styles.rowMain}>
        <span className={styles.rowTitle}>
          {kind === "task" ? (
            <Icon icon={LayoutGrid} size="sm" tone="muted" />
          ) : null}
          <span className={styles.srOnly}>
            {kind === "task" ? "Task:" : "Chat:"}
          </span>{" "}
          <span className={classNames(styles.rowTitleText, "rf-truncate")}>
            {choice.title}
          </span>
        </span>
        {choice.smallName ? (
          <>
            {" "}
            <span className={styles.smallName}>{choice.smallName}</span>
          </>
        ) : null}
        {ownerName === null ? null : (
          <>
            {" "}
            <Badge size="sm" tone="muted">
              started by {ownerName}
            </Badge>
          </>
        )}
      </span>
    </label>
  );
}

interface HintProps {
  icon: LucideIcon;
  children: React.ReactNode;
}

function Hint({ icon, children }: HintProps) {
  return (
    <p className={styles.hint}>
      <Icon className={styles.hintIcon} icon={icon} size="sm" tone="muted" />
      <span>{children}</span>
    </p>
  );
}

function bulkLabels(
  group: AccessChoiceGroup,
  allOn: boolean,
): { text: string; label: string } {
  const verb = allOn ? "Clear" : "Select";
  if (group.filtered) {
    return {
      text: `${verb} shown results`,
      label: `${verb} shown results in ${group.topic}`,
    };
  }
  return {
    text: allOn ? "Clear" : "Select all",
    label: `${verb} all in ${group.topic}`,
  };
}

function accountSummary(account: AccessAccount): string {
  const parts = [account.role === "admin" ? "Admin" : "User"];
  if (account.joined !== undefined) {
    parts.push(`joined ${account.joined}`);
  }
  if (account.lastActive !== undefined) {
    parts.push(`last active ${account.lastActive}`);
  }
  return parts.join(" · ");
}
