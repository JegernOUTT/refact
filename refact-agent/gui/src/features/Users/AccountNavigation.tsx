import { createContext, useContext, type ReactNode } from "react";
import { isCurrentUsersProject } from "../../services/refact/usersApi";
import {
  useSessionPermissions,
  useVerifiedSession,
} from "../Auth/AuthGate/authPermissions";
import type { Config } from "../Config/configSlice";
import type { UsersWorkspaceProps } from "./UsersWorkspace";

export type UsersNavigationContext = Omit<UsersWorkspaceProps, "session">;

const usersContext = createContext<UsersNavigationContext | null>(null);

export function provideUsersNavigation(
  context: UsersNavigationContext | null,
  children: ReactNode,
) {
  return (
    <usersContext.Provider value={context}>{children}</usersContext.Provider>
  );
}

function matchesProject(context: UsersNavigationContext, setup: boolean) {
  const { availability, setupIdentity, mount } = context;
  if (
    !setupIdentity.trim() ||
    !isCurrentUsersProject(context) ||
    typeof context.onDisabled !== "function"
  )
    return false;
  if (availability.status === "unavailable") return !setup;
  return (
    availability.setupIdentity === setupIdentity &&
    availability.mount === mount &&
    (!setup || mount === "/" || /^\/p\/[A-Za-z0-9_-]+\/$/u.test(mount))
  );
}

export function useAccountNavigation(host: Config["host"]) {
  const session = useVerifiedSession();
  const permissions = useSessionPermissions();
  const context = useContext(usersContext);
  const legacy = host !== "web" || session === null;
  const caller =
    !legacy &&
    session.mode === "on" &&
    session.caller.kind !== "unauthenticated"
      ? session.caller
      : null;
  const users =
    !legacy &&
    permissions.manageUsers &&
    context &&
    matchesProject(context, session.mode === "off")
      ? { ...context, session }
      : null;

  return {
    users,
    caller,
    manageHostRuntime: legacy || permissions.manageHostRuntime,
    manageProjectSettings: legacy || permissions.manageProjectSettings,
    readKnowledge: legacy || permissions.readKnowledge,
    editKnowledge: legacy || permissions.editKnowledge,
    readCodeIntelligence: legacy || permissions.readCodeIntelligence,
    editCodeIntelligence: legacy || permissions.editCodeIntelligence,
    isMember: caller?.kind === "account" && !permissions.manageProjectSettings,
  };
}
