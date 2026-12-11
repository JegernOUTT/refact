import classNames from "classnames";
import {
  Copy,
  Info,
  LayoutGrid,
  Link,
  MessageSquare,
  TriangleAlert,
  UserPlus,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";
import React, { useId, useMemo, useState } from "react";

import {
  Badge,
  Button,
  Dialog,
  FieldText,
  Icon,
  SegmentedControl,
} from "../../../components/ui";
import type { AccessChoice, AccessKey, AccessMode } from "../AccessSheet";
import type { UserRole } from "../UsersPanel";
import {
  EXPIRY_LABEL,
  ROLE_LABEL,
  USES_LABEL,
  choiceKind,
  inviteAccessLabel,
  inviteRequest,
  isInviteAuthority,
  visibleGroups,
} from "./createInviteModel";
import type {
  CreateInviteRequest,
  CreatedInvite,
  InviteAuthority,
  InviteExpiry,
  InviteUses,
} from "./createInviteModel";
import styles from "./CreateInviteDialog.module.css";

export interface CreateInviteDialogProps {
  open: boolean;
  projectId: string;
  authority: InviteAuthority | null;
  choices: readonly AccessChoice[];
  createInvite: (request: CreateInviteRequest) => Promise<CreatedInvite>;
  copyText: (text: string) => Promise<void>;
  onClose: () => void;
}

type Pending = "create" | "copy";

interface Notice {
  role: "status" | "alert";
  text: string;
}

interface Created {
  request: CreateInviteRequest;
  invite: CreatedInvite;
}

const ROLE_OPTIONS: { value: UserRole; label: string }[] = [
  { value: "user", label: "User" },
  { value: "admin", label: "Admin" },
];

const ACCESS_OPTIONS: { value: AccessMode; label: string }[] = [
  { value: "selected", label: "Selected" },
  { value: "everything", label: "Everything" },
];

const USES_OPTIONS: { value: string; uses: InviteUses; label: string }[] = [
  { value: "1", uses: 1, label: "For one person" },
  { value: "10", uses: 10, label: "For up to 10" },
];

const EXPIRY_OPTIONS: { value: InviteExpiry; label: string }[] = [
  { value: "1d", label: "In 1 day" },
  { value: "7d", label: "In 7 days" },
  { value: "never", label: "Never" },
];

export function CreateInviteDialog(props: CreateInviteDialogProps) {
  const authority = isInviteAuthority(props.authority) ? props.authority : null;
  return (
    <CreateInviteSession
      key={props.open ? JSON.stringify([props.projectId, authority]) : "closed"}
      {...props}
      authority={authority}
    />
  );
}

function CreateInviteSession({
  open,
  projectId,
  authority,
  choices,
  createInvite,
  copyText,
  onClose,
}: CreateInviteDialogProps) {
  const labelId = useId();
  const [role, setRole] = useState<UserRole>("user");
  const [access, setAccess] = useState<AccessMode>("selected");
  const [keys, setKeys] = useState<ReadonlySet<AccessKey>>(() => new Set());
  const [query, setQuery] = useState("");
  const [uses, setUses] = useState<InviteUses>(1);
  const [expiry, setExpiry] = useState<InviteExpiry>("7d");
  const [pending, setPending] = useState<Pending | null>(null);
  const [created, setCreated] = useState<Created | null>(null);
  const [notice, setNotice] = useState<Notice | null>(null);

  const chooseRole = (value: string) => {
    const next = ROLE_OPTIONS.find((option) => option.value === value);
    if (!next) return;
    setRole(next.value);
    if (next.value === "admin") {
      setAccess("selected");
      setKeys(new Set());
      setQuery("");
    }
  };

  const toggle = (key: AccessKey, checked: boolean) => {
    setKeys((current) => {
      const next = new Set(current);
      if (checked) {
        next.add(key);
      } else {
        next.delete(key);
      }
      return next;
    });
  };

  const create = async () => {
    const request = inviteRequest(projectId, {
      role,
      access,
      keys,
      uses,
      expiry,
    });
    setPending("create");
    setNotice(null);
    try {
      const invite = await createInvite(request);
      setCreated({ request, invite: { id: invite.id, url: invite.url } });
    } catch (failure) {
      setNotice({
        role: "alert",
        text: `Couldn’t create the invite link. ${failureText(failure)}`,
      });
    }
    setPending(null);
  };

  const copy = async (url: string) => {
    setPending("copy");
    setNotice(null);
    try {
      await copyText(url);
      setNotice({ role: "status", text: "Invite link copied." });
    } catch {
      setNotice({
        role: "alert",
        text: "Couldn’t copy the invite link. Select it and copy it manually.",
      });
    }
    setPending(null);
  };

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          onClose();
        }
      }}
    >
      <Dialog.Content maxWidth="calc(var(--rf-space-6) * 16)">
        {authority === null ? (
          <>
            <Dialog.Title>Invite people</Dialog.Title>
            <Dialog.Description>
              Only the owner or an admin can invite people.
            </Dialog.Description>
            <Dialog.Footer>
              <Dialog.Close asChild>
                <Button variant="soft">Close</Button>
              </Dialog.Close>
            </Dialog.Footer>
          </>
        ) : created === null ? (
          <>
            <Dialog.Title>Invite people</Dialog.Title>
            <Dialog.Description>
              Anyone with the link can create an account on this Refact.
            </Dialog.Description>
            <div className={styles.body}>
              <div className={styles.callout}>
                <Icon
                  className={styles.calloutIcon}
                  icon={UserPlus}
                  tone="warning"
                />
                <div className={styles.calloutCopy}>
                  <p className={styles.calloutTitle}>
                    This link creates accounts
                  </p>
                  <p className={styles.text}>
                    It isn’t a read-only public link. Whoever opens it can join
                    this Refact as a member with the role and access chosen
                    here, until the link is used up, expires or is revoked.
                  </p>
                </div>
              </div>
              <fieldset
                className={styles.fields}
                disabled={pending === "create"}
              >
                <legend className={styles.srOnly}>Invite settings</legend>
                <OptionRow id={`${labelId}-role`} label="Role">
                  <SegmentedControl
                    aria-labelledby={`${labelId}-role`}
                    className={styles.control}
                    onValueChange={chooseRole}
                    options={ROLE_OPTIONS}
                    value={role}
                  />
                </OptionRow>
                <OptionRow id={`${labelId}-access`} label="Can open">
                  {role === "admin" ? (
                    <p className={styles.text}>
                      Admins can open every chat and task, invite people and
                      manage users. That comes from the admin role, so it can’t
                      be limited here.
                    </p>
                  ) : (
                    <SegmentedControl
                      aria-labelledby={`${labelId}-access`}
                      className={styles.control}
                      onValueChange={(value) => {
                        const next = ACCESS_OPTIONS.find(
                          (option) => option.value === value,
                        );
                        if (next) setAccess(next.value);
                      }}
                      options={ACCESS_OPTIONS}
                      value={access}
                    />
                  )}
                </OptionRow>
                {role === "user" && access === "selected" ? (
                  <InvitePicker
                    choices={choices}
                    keys={keys}
                    onQueryChange={setQuery}
                    onToggle={toggle}
                    query={query}
                  />
                ) : null}
                {role === "user" && access === "everything" ? (
                  <Hint icon={Info}>
                    Every chat and task in this project, including ones created
                    later.
                  </Hint>
                ) : null}
                <OptionRow id={`${labelId}-uses`} label="Link works">
                  <SegmentedControl
                    aria-labelledby={`${labelId}-uses`}
                    className={styles.control}
                    onValueChange={(value) => {
                      const next = USES_OPTIONS.find(
                        (option) => option.value === value,
                      );
                      if (next) setUses(next.uses);
                    }}
                    options={USES_OPTIONS}
                    value={String(uses)}
                  />
                </OptionRow>
                <OptionRow id={`${labelId}-expiry`} label="Expires">
                  <SegmentedControl
                    aria-labelledby={`${labelId}-expiry`}
                    className={styles.control}
                    onValueChange={(value) => {
                      const next = EXPIRY_OPTIONS.find(
                        (option) => option.value === value,
                      );
                      if (next) setExpiry(next.value);
                    }}
                    options={EXPIRY_OPTIONS}
                    value={expiry}
                  />
                </OptionRow>
              </fieldset>
              <NoticeLine notice={notice} />
            </div>
            <Dialog.Footer>
              <Dialog.Close asChild>
                <Button variant="soft">Cancel</Button>
              </Dialog.Close>
              <Button
                leftIcon={Link}
                loading={pending === "create"}
                onClick={() => void create()}
                variant="primary"
              >
                Create link
              </Button>
            </Dialog.Footer>
          </>
        ) : (
          <>
            <Dialog.Title>Invite link ready</Dialog.Title>
            <Dialog.Description>
              Send it to the people you’re inviting, for example over Slack,
              Telegram or e-mail.
            </Dialog.Description>
            <div className={styles.body}>
              <div className={styles.linkRow}>
                <input
                  aria-label="Invite link"
                  className={styles.url}
                  readOnly
                  spellCheck={false}
                  type="text"
                  value={created.invite.url}
                />
                <Button
                  disabled={pending !== null}
                  leftIcon={Copy}
                  onClick={() => void copy(created.invite.url)}
                  variant="soft"
                >
                  Copy link
                </Button>
              </div>
              <div className={styles.summary}>
                <Badge
                  tone={created.request.role === "admin" ? "accent" : "muted"}
                >
                  {ROLE_LABEL[created.request.role]}
                </Badge>
                <Badge tone="muted">{inviteAccessLabel(created.request)}</Badge>
                <Badge tone="muted">{USES_LABEL[created.request.uses]}</Badge>
                <Badge tone="muted">
                  {EXPIRY_LABEL[created.request.expiry]}
                </Badge>
              </div>
              <p className={styles.text}>
                Listed under Invite links as {ROLE_LABEL[created.request.role]}{" "}
                invite{" "}
                <span className={styles.reference}>{created.invite.id}</span>.
                Revoke it there to stop it creating accounts.
              </p>
              <NoticeLine notice={notice} />
            </div>
            <Dialog.Footer>
              <Dialog.Close asChild>
                <Button variant="primary">Done</Button>
              </Dialog.Close>
            </Dialog.Footer>
          </>
        )}
      </Dialog.Content>
    </Dialog>
  );
}

interface OptionRowProps {
  id: string;
  label: string;
  children: React.ReactNode;
}

function OptionRow({ id, label, children }: OptionRowProps) {
  return (
    <div className={styles.row}>
      <span className={styles.rowLabel} id={id}>
        {label}
      </span>
      {children}
    </div>
  );
}

interface InvitePickerProps {
  choices: readonly AccessChoice[];
  keys: ReadonlySet<AccessKey>;
  onQueryChange: (query: string) => void;
  onToggle: (key: AccessKey, checked: boolean) => void;
  query: string;
}

function InvitePicker({
  choices,
  keys,
  onQueryChange,
  onToggle,
  query,
}: InvitePickerProps) {
  const idBase = useId();
  const groups = useMemo(() => visibleGroups(choices, query), [choices, query]);

  return (
    <div
      aria-labelledby={`${idBase}-label`}
      className={styles.picker}
      role="group"
    >
      <div className={styles.pickerTop}>
        <span className={styles.pickerLabel} id={`${idBase}-label`}>
          Starting chats and tasks
        </span>
        <span className={styles.count}>{keys.size} selected</span>
      </div>
      <div className={styles.pickerSearch}>
        <FieldText
          aria-label="Search chats and tasks"
          onChange={onQueryChange}
          placeholder="Search chats, tasks, small names"
          type="search"
          value={query}
        />
      </div>
      <div className={styles.list}>
        {groups.length === 0 ? (
          <p className={styles.empty}>
            {choices.length === 0
              ? "There are no chats or tasks in this project yet."
              : `No chats or tasks match “${query.trim()}”.`}
          </p>
        ) : (
          groups.map((group, index) => (
            <div
              aria-labelledby={`${idBase}-group-${index}`}
              className={styles.group}
              key={group.topic}
              role="group"
            >
              <span
                className={classNames(styles.groupTitle, "rf-truncate")}
                id={`${idBase}-group-${index}`}
              >
                {group.topic}
              </span>
              {group.choices.map((choice) => (
                <ChoiceRow
                  checked={keys.has(choice.key)}
                  choice={choice}
                  key={choice.key}
                  onToggle={onToggle}
                />
              ))}
            </div>
          ))
        )}
      </div>
    </div>
  );
}

interface ChoiceRowProps {
  checked: boolean;
  choice: AccessChoice;
  onToggle: (key: AccessKey, checked: boolean) => void;
}

function ChoiceRow({ checked, choice, onToggle }: ChoiceRowProps) {
  const kind = choiceKind(choice.key);

  return (
    <label className={styles.choice}>
      <input
        checked={checked}
        className={styles.check}
        onChange={(event) => onToggle(choice.key, event.currentTarget.checked)}
        type="checkbox"
      />
      <span className={styles.choiceMain}>
        <Icon
          icon={kind === "task" ? LayoutGrid : MessageSquare}
          size="sm"
          tone="muted"
        />
        <span className={styles.srOnly}>
          {kind === "task" ? "Task:" : "Chat:"}
        </span>{" "}
        <span className={classNames(styles.choiceTitle, "rf-truncate")}>
          {choice.title}
        </span>
        {choice.smallName ? (
          <>
            {" "}
            <span className={styles.smallName}>{choice.smallName}</span>
          </>
        ) : null}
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

function NoticeLine({ notice }: { notice: Notice | null }) {
  if (notice === null) {
    return null;
  }
  return (
    <p
      className={classNames(
        styles.notice,
        notice.role === "alert" && styles.alert,
      )}
      role={notice.role}
    >
      {notice.role === "alert" ? (
        <Icon icon={TriangleAlert} size="sm" tone="danger" />
      ) : null}
      <span>{notice.text}</span>
    </p>
  );
}

function failureText(failure: unknown): string {
  if (failure instanceof Error && failure.message.trim() !== "") {
    return failure.message;
  }
  return "Try again.";
}
