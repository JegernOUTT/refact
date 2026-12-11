import { createContext, useContext } from "react";
import type { ReactElement, ReactNode } from "react";

import type { WhoamiSession } from "../../../services/refact/authApi";

export type SessionPermission =
  | "manageUsers"
  | "manageProjectSettings"
  | "manageHostRuntime"
  | "readKnowledge"
  | "editKnowledge"
  | "readCodeIntelligence"
  | "editCodeIntelligence";

export type SessionPermissions = Readonly<Record<SessionPermission, boolean>>;

const NO_PERMISSIONS: SessionPermissions = Object.freeze({
  manageUsers: false,
  manageProjectSettings: false,
  manageHostRuntime: false,
  readKnowledge: false,
  editKnowledge: false,
  readCodeIntelligence: false,
  editCodeIntelligence: false,
});

const OWNER_PERMISSIONS: SessionPermissions = Object.freeze({
  manageUsers: true,
  manageProjectSettings: true,
  manageHostRuntime: true,
  readKnowledge: true,
  editKnowledge: true,
  readCodeIntelligence: true,
  editCodeIntelligence: true,
});

const ADMIN_PERMISSIONS: SessionPermissions = Object.freeze({
  ...OWNER_PERMISSIONS,
  manageHostRuntime: false,
});

const MEMBER_PERMISSIONS: SessionPermissions = Object.freeze({
  ...NO_PERMISSIONS,
  readKnowledge: true,
  readCodeIntelligence: true,
});

const permissionsContext = createContext<SessionPermissions>(NO_PERMISSIONS);

function permissionsFor(session: WhoamiSession): SessionPermissions {
  if (session.mode === "off") return OWNER_PERMISSIONS;
  const { caller } = session;
  if (caller.kind === "owner") return OWNER_PERMISSIONS;
  if (caller.kind !== "account") return NO_PERMISSIONS;
  return caller.account.role === "admin"
    ? ADMIN_PERMISSIONS
    : MEMBER_PERMISSIONS;
}

export function provideSessionPermissions(
  session: WhoamiSession,
  children: ReactNode,
): ReactElement {
  return (
    <permissionsContext.Provider value={permissionsFor(session)}>
      {children}
    </permissionsContext.Provider>
  );
}

export function useSessionPermissions(): SessionPermissions {
  return useContext(permissionsContext);
}
