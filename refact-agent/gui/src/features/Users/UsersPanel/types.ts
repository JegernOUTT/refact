export type UserRole = "admin" | "user";

export type UsersViewer =
  | { kind: "owner"; accountId: string | null }
  | { kind: "account"; accountId: string; role: UserRole }
  | { kind: "unauthenticated" };

export type AccessSummary =
  | { kind: "everything" }
  | { kind: "selected"; chats: number; tasks: number };

export interface AccountCapabilities {
  changeRole: boolean;
  resetPassword: boolean;
  remove: boolean;
  manageAccess: boolean;
}

export interface AccountSummary {
  id: string;
  username: string;
  role: UserRole;
  owner: boolean;
  access: AccessSummary | null;
  lastActiveAt: number | null;
  capabilities: AccountCapabilities;
}

export interface InviteSummary {
  id: string;
  role: UserRole;
  access: AccessSummary | null;
  uses: { used: number; limit: number | null } | null;
  expiresAt: number | "never" | null;
}

export type ModeRequest =
  | { status: "idle" }
  | { status: "pending" }
  | { status: "failed"; message: string };

export type UsersPanelState =
  | { status: "loading" }
  | { status: "error"; message: string }
  | { status: "off" }
  | {
      status: "on";
      accounts: AccountSummary[];
      invites: InviteSummary[] | null;
    };
