import classNames from "classnames";
import type { LucideIcon } from "lucide-react";
import {
  ChevronRight,
  Link,
  Lock,
  MessageSquare,
  MoreHorizontal,
  Shield,
  TriangleAlert,
  UserPlus,
  Users,
} from "lucide-react";
import { useCallback, useId, useMemo, useRef, useState } from "react";

import {
  Avatar,
  Badge,
  Button,
  Card,
  DataTable,
  EmptyState,
  ErrorState,
  Icon,
  IconButton,
  LoadingState,
  Menu,
  Select,
  Switch,
} from "../../../components/ui";
import type { DataTableColumn } from "../../../components/ui";
import { formatRelativeTime } from "../../Dashboard/dateUtils";
import { SettingsSection } from "../../Settings/SettingsSection";
import { RemoveAccountConfirmation } from "./RemoveAccountConfirmation";
import type {
  AccessSummary,
  AccountSummary,
  InviteSummary,
  ModeRequest,
  UserRole,
  UsersPanelState,
  UsersViewer,
} from "./types";
import styles from "./UsersPanel.module.css";

export interface UsersPanelProps {
  viewer: UsersViewer;
  state: UsersPanelState;
  modeRequest: ModeRequest;
  onRetry: () => void;
  onInvite: () => void;
  onRequestEnable: () => void;
  onRequestDisable: () => void;
  onChangeRole: (accountId: string, role: UserRole) => void;
  onResetPassword: (accountId: string) => void;
  onSignOutEverywhere?: (accountId: string) => void;
  onRemove: (accountId: string) => void;
  onManageAccess: (accountId: string) => void;
  onRevokeInvite: (inviteId: string) => void;
}

const ROLE_LABEL: Record<UserRole, string> = { admin: "Admin", user: "User" };

const MODE_ON_TEXT =
  "Everyone signs in with a username and password, and stays signed in until they sign out. VS Code and JetBrains on this computer don’t sign in: they act as the owner.";
const MODE_OFF_TEXT =
  "Anyone who can open this Refact uses it without signing in.";

const BENEFITS: { icon: LucideIcon; text: string }[] = [
  {
    icon: Lock,
    text: "Everyone signs in with a username and password. Browsers can save and autofill them, and sessions don’t expire.",
  },
  {
    icon: Shield,
    text: "You become the first admin. Admins invite people and choose which chats and tasks each person can open.",
  },
  {
    icon: MessageSquare,
    text: "Chats can be shared. Messages show who wrote them, and the model sees the author’s name.",
  },
];

function isUserRole(value: string): value is UserRole {
  return value === "admin" || value === "user";
}

function isAdministrator(viewer: UsersViewer): boolean {
  return (
    viewer.kind === "owner" ||
    (viewer.kind === "account" && viewer.role === "admin")
  );
}

function plural(count: number, noun: string): string {
  return `${count} ${noun}${count === 1 ? "" : "s"}`;
}

function accessLabel(access: AccessSummary | null): string {
  if (access === null) return "Access unknown";
  if (access.kind === "all_project") return "Everything";
  if (access.kind === "everything") return "With a recorded creator";
  const parts: string[] = [];
  if (access.chats > 0) parts.push(plural(access.chats, "chat"));
  if (access.tasks > 0) parts.push(plural(access.tasks, "task"));
  return parts.length ? parts.join(", ") : "Nothing yet";
}

function usesLabel(uses: InviteSummary["uses"]): string {
  if (uses === null) return "Uses unknown";
  if (uses.limit === null) return `${uses.used} used, no limit`;
  if (uses.limit === 1) return "Single use";
  return `${uses.used} of ${uses.limit} used`;
}

function expiryLabel(expiresAt: InviteSummary["expiresAt"]): string {
  if (expiresAt === null) return "Expiry unknown";
  if (expiresAt === "never") return "Never expires";
  return `Expires ${new Date(expiresAt).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
  })}`;
}

function lastActiveLabel(lastActiveAt: number | null): string {
  if (lastActiveAt === null) return "Unknown";
  return formatRelativeTime(lastActiveAt) || "Unknown";
}

function roleLockReason(
  account: AccountSummary,
  selfId: string | null,
): string | null {
  if (account.id === selfId) return "You can’t change your own role";
  if (account.owner) return "The owner is always an admin";
  if (account.pending === true || !account.capabilities.changeRole) {
    return "Role changes aren’t available for this account";
  }
  return null;
}

function canRemoveAccount(
  account: AccountSummary,
  selfId: string | null,
): boolean {
  return account.capabilities.remove && account.id !== selfId && !account.owner;
}

interface PendingRemoval {
  accountId: string;
  viewer: UsersViewer;
  trigger: HTMLElement | null;
}

interface RemovalTarget {
  account: AccountSummary;
  trigger: HTMLElement | null;
}

type RequestRemove = (accountId: string, trigger: HTMLElement | null) => void;

function sameViewer(a: UsersViewer, b: UsersViewer): boolean {
  if (a.kind === "unauthenticated" || b.kind === "unauthenticated") {
    return a.kind === b.kind;
  }
  return a.kind === b.kind && a.accountId === b.accountId;
}

function removalTarget(
  pending: PendingRemoval | null,
  viewer: UsersViewer,
  state: UsersPanelState,
): RemovalTarget | null {
  if (pending === null) return null;
  if (viewer.kind === "unauthenticated" || !isAdministrator(viewer)) {
    return null;
  }
  if (!sameViewer(pending.viewer, viewer) || state.status !== "on") return null;
  const account = state.accounts.find(
    (candidate) => candidate.id === pending.accountId,
  );
  if (!account || !canRemoveAccount(account, viewer.accountId)) return null;
  return { account, trigger: pending.trigger };
}

function ModeRow({
  on,
  canToggle,
  request,
  onToggle,
}: {
  on: boolean;
  canToggle: boolean;
  request: ModeRequest;
  onToggle: () => void;
}) {
  return (
    <div className={styles.mode}>
      <span className={styles.modeIcon}>
        <Icon icon={Users} />
      </span>
      <div className={styles.modeCopy}>
        <span className={styles.modeTitle}>
          Multi-user mode
          <Badge tone={on ? "success" : "muted"}>{on ? "On" : "Off"}</Badge>
        </span>
        <span className={styles.muted}>
          {on ? MODE_ON_TEXT : MODE_OFF_TEXT}
        </span>
      </div>
      {canToggle ? (
        <Switch
          aria-busy={request.status === "pending"}
          aria-label="Multi-user mode"
          checked={on}
          className={styles.modeSwitch}
          disabled={request.status === "pending"}
          onCheckedChange={onToggle}
        />
      ) : null}
      {request.status === "failed" ? (
        <p className={styles.modeError} role="alert">
          <Icon icon={TriangleAlert} size="sm" tone="danger" />
          {request.message}
        </p>
      ) : null}
    </div>
  );
}

function AccountActions({
  account,
  canReset,
  canRemove,
  onResetPassword,
  onSignOutEverywhere,
  onRequestRemove,
}: {
  account: AccountSummary;
  canReset: boolean;
  canRemove: boolean;
  onResetPassword: (accountId: string) => void;
  onSignOutEverywhere?: (accountId: string) => void;
  onRequestRemove: RequestRemove;
}) {
  const trigger = useRef<HTMLButtonElement>(null);
  const [open, setOpen] = useState(false);
  return (
    <Menu onOpenChange={setOpen} open={open}>
      <Menu.Trigger asChild ref={trigger}>
        <IconButton
          aria-label={`More actions for ${account.username}`}
          icon={MoreHorizontal}
          size="sm"
        />
      </Menu.Trigger>
      <Menu.Content align="end">
        {canReset ? (
          <Menu.Item
            onSelect={() => {
              setOpen(false);
              onResetPassword(account.id);
            }}
          >
            Create password reset link…
          </Menu.Item>
        ) : null}
        {onSignOutEverywhere ? (
          <Menu.Item onSelect={() => onSignOutEverywhere(account.id)}>
            Sign out everywhere
          </Menu.Item>
        ) : null}
        {canRemove ? (
          <Menu.Item
            onSelect={() => {
              setOpen(false);
              onRequestRemove(account.id, trigger.current);
            }}
          >
            Remove {account.username}…
          </Menu.Item>
        ) : null}
      </Menu.Content>
    </Menu>
  );
}

function accountColumns(
  selfId: string | null,
  props: Pick<
    UsersPanelProps,
    | "onChangeRole"
    | "onManageAccess"
    | "onResetPassword"
    | "onSignOutEverywhere"
  >,
  onRequestRemove: RequestRemove,
): DataTableColumn<AccountSummary>[] {
  return [
    {
      id: "person",
      header: "Person",
      cell: (account) => (
        <span className={styles.person}>
          <Avatar decorative kind="person" name={account.username} size="md" />
          <span className={styles.personCopy}>
            <span className={styles.personName}>
              <span className={classNames(styles.username, "rf-truncate")}>
                {account.username}
              </span>
              {account.id === selfId ? <Badge tone="muted">You</Badge> : null}
              {account.pending ? <Badge tone="muted">Pending</Badge> : null}
            </span>
            {account.owner ? <span className={styles.muted}>Owner</span> : null}
          </span>
        </span>
      ),
    },
    {
      id: "role",
      header: "Role",
      cell: (account) => {
        const lockReason = roleLockReason(account, selfId);
        return (
          <span className={styles.role}>
            <Select
              disabled={lockReason !== null}
              value={account.role}
              onValueChange={(next) => {
                if (isUserRole(next)) props.onChangeRole(account.id, next);
              }}
            >
              <Select.Trigger aria-label={`Role for ${account.username}`} />
              <Select.Content>
                <Select.Item value="admin">{ROLE_LABEL.admin}</Select.Item>
                <Select.Item value="user">{ROLE_LABEL.user}</Select.Item>
              </Select.Content>
            </Select>
            {lockReason ? (
              <span className={styles.muted}>{lockReason}</span>
            ) : null}
          </span>
        );
      },
    },
    {
      id: "access",
      header: "Can open",
      cell: (account) => {
        if (account.role === "admin") {
          return (
            <span className={styles.locked} title="Admins can open everything">
              <Icon icon={Shield} size="sm" tone="muted" />
              Everything
            </span>
          );
        }
        const label = accessLabel(account.access);
        if (account.pending === true || !account.capabilities.manageAccess)
          return label;
        return (
          <Button
            aria-label={`Manage access for ${account.username}: ${label}`}
            onClick={() => props.onManageAccess(account.id)}
            rightIcon={ChevronRight}
            size="sm"
          >
            {label}
          </Button>
        );
      },
    },
    {
      id: "lastActive",
      header: "Last active",
      cell: (account) => (
        <span className={styles.muted}>
          {lastActiveLabel(account.lastActiveAt)}
        </span>
      ),
    },
    {
      id: "actions",
      header: <span className={styles.srOnly}>Actions</span>,
      align: "end",
      hideLabelOnCard: true,
      cell: (account) => {
        const canReset = !account.pending && account.capabilities.resetPassword;
        const canRemove = canRemoveAccount(account, selfId);
        const signOut =
          account.capabilities.signOutEverywhere === true &&
          !account.pending &&
          !account.owner &&
          account.id !== selfId
            ? props.onSignOutEverywhere
            : undefined;
        if (!canReset && !canRemove && !signOut) return null;
        return (
          <AccountActions
            account={account}
            canRemove={canRemove}
            canReset={canReset}
            onRequestRemove={onRequestRemove}
            onResetPassword={props.onResetPassword}
            onSignOutEverywhere={signOut}
          />
        );
      },
    },
  ];
}

function InviteList({
  invites,
  onRevokeInvite,
}: {
  invites: InviteSummary[] | null;
  onRevokeInvite: (inviteId: string) => void;
}) {
  if (invites === null) {
    return (
      <p className={styles.muted}>Invite links aren’t available right now.</p>
    );
  }
  if (!invites.length) {
    return <p className={styles.muted}>No active invite links.</p>;
  }
  return (
    <ul className={styles.invites}>
      {invites.map((invite) => {
        const title = `${ROLE_LABEL[invite.role]} invite`;
        const meta = [
          invite.role === "admin" ? "Everything" : accessLabel(invite.access),
          usesLabel(invite.uses),
          expiryLabel(invite.expiresAt),
        ].join(" · ");
        return (
          <li className={styles.invite} key={invite.id}>
            <Icon icon={Link} tone="muted" />
            <span className={styles.inviteCopy}>
              <span className={styles.inviteTitle}>
                {title} <span className={styles.inviteId}>{invite.id}</span>
              </span>
              <span className={styles.muted}>{meta}</span>
            </span>
            <Button
              aria-label={`Revoke ${title.toLowerCase()} ${invite.id}`}
              onClick={() => onRevokeInvite(invite.id)}
              size="sm"
            >
              Revoke
            </Button>
          </li>
        );
      })}
    </ul>
  );
}

export function UsersPanel(props: UsersPanelProps) {
  const peopleId = useId();
  const invitesId = useId();
  const {
    modeRequest,
    onChangeRole,
    onManageAccess,
    onResetPassword,
    onSignOutEverywhere,
    state,
    viewer,
  } = props;
  const [pendingRemoval, setPendingRemoval] = useState<PendingRemoval | null>(
    null,
  );
  const removing = removalTarget(pendingRemoval, viewer, state);
  if (pendingRemoval !== null && removing === null) setPendingRemoval(null);
  const selfId = viewer.kind === "unauthenticated" ? null : viewer.accountId;
  const requestRemove = useCallback<RequestRemove>(
    (accountId, trigger) => setPendingRemoval({ accountId, viewer, trigger }),
    [viewer],
  );
  const columns = useMemo(
    () =>
      accountColumns(
        selfId,
        { onChangeRole, onManageAccess, onResetPassword, onSignOutEverywhere },
        requestRemove,
      ),
    [
      selfId,
      onChangeRole,
      onManageAccess,
      onResetPassword,
      onSignOutEverywhere,
      requestRemove,
    ],
  );

  if (!isAdministrator(viewer)) {
    return (
      <SettingsSection title="Users">
        <EmptyState
          description="Ask an admin if you need to invite someone or change what you can open."
          icon={Lock}
          title="Only admins can manage users"
          variant="full"
        />
      </SettingsSection>
    );
  }

  if (state.status === "loading") {
    return (
      <SettingsSection title="Users">
        <LoadingState label="Loading users" variant="full" />
      </SettingsSection>
    );
  }

  if (state.status === "error") {
    return (
      <SettingsSection title="Users">
        <ErrorState
          description={state.message}
          retry={<Button onClick={props.onRetry}>Try again</Button>}
          title="Couldn’t load users"
          variant="full"
        />
      </SettingsSection>
    );
  }

  if (state.status === "off") {
    const canEnable = viewer.kind === "owner";
    return (
      <SettingsSection
        description="Let teammates use this Refact from their own browsers."
        title="Users"
      >
        <Card className={styles.card}>
          <ModeRow
            canToggle={canEnable}
            on={false}
            onToggle={props.onRequestEnable}
            request={modeRequest}
          />
          <div className={styles.benefits}>
            <h2 className={styles.benefitsTitle}>When you turn it on</h2>
            <ul className={styles.benefitList}>
              {BENEFITS.map(({ icon, text }) => (
                <li className={styles.benefit} key={text}>
                  <Icon icon={icon} tone="muted" />
                  <span>{text}</span>
                </li>
              ))}
            </ul>
            {canEnable ? (
              <Button
                className={styles.enable}
                loading={modeRequest.status === "pending"}
                onClick={props.onRequestEnable}
                variant="primary"
              >
                Turn on multi-user mode…
              </Button>
            ) : (
              <p className={styles.muted}>
                Only the owner can turn on multi-user mode.
              </p>
            )}
          </div>
        </Card>
      </SettingsSection>
    );
  }

  return (
    <SettingsSection
      actions={
        <Button leftIcon={UserPlus} onClick={props.onInvite} variant="primary">
          Invite people
        </Button>
      }
      description="People who can sign in to this Refact, and the chats and tasks each of them can open."
      title="Users"
    >
      <Card className={styles.card}>
        <ModeRow
          canToggle
          on
          onToggle={props.onRequestDisable}
          request={modeRequest}
        />
      </Card>
      <section aria-labelledby={peopleId} className={styles.section}>
        <h2 className={styles.sectionTitle}>
          <span id={peopleId}>People</span>
          <span className={styles.count}>{state.accounts.length}</span>
        </h2>
        {state.accounts.length ? (
          <DataTable
            columns={columns}
            getRowId={(account) => account.id}
            rows={state.accounts}
          />
        ) : (
          <EmptyState
            description="Invite people so they can sign in with their own username and password."
            title="No accounts yet"
          />
        )}
      </section>
      <section aria-labelledby={invitesId} className={styles.section}>
        <div className={styles.sectionHead}>
          <h2 className={styles.sectionTitle}>
            <span id={invitesId}>Invite links</span>
            {state.invites ? (
              <span className={styles.count}>{state.invites.length}</span>
            ) : null}
          </h2>
          <span className={styles.muted}>
            Anyone with an active link can create an account.
          </span>
        </div>
        <InviteList
          invites={state.invites}
          onRevokeInvite={props.onRevokeInvite}
        />
      </section>
      {removing ? (
        <RemoveAccountConfirmation
          onCancel={() => setPendingRemoval(null)}
          onConfirm={() => {
            props.onRemove(removing.account.id);
            setPendingRemoval(null);
          }}
          returnFocusTo={removing.trigger}
          username={removing.account.username}
        />
      ) : null}
    </SettingsSection>
  );
}
