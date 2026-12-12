import { useEffect, useState, useSyncExternalStore } from "react";

import type { WhoamiSession } from "../../services/refact/authApi";
import { FirstAdminDialog } from "./FirstAdminDialog";
import { UsersPanel } from "./UsersPanel";
import type { UsersPanelProps } from "./UsersPanel";

type AvailableSetup = {
  status: "available";
  setupIdentity: string;
  mount: string;
  resume?: true;
};

export interface UsersSetupProps {
  session: WhoamiSession;
  setupIdentity: string;
  availability: AvailableSetup | { status: "unavailable" };
  panelActions: Omit<
    UsersPanelProps,
    "viewer" | "state" | "modeRequest" | "onRequestEnable"
  >;
}

function subscribeToMount(onChange: () => void) {
  window.addEventListener("popstate", onChange);
  window.addEventListener("hashchange", onChange);
  return () => {
    window.removeEventListener("popstate", onChange);
    window.removeEventListener("hashchange", onChange);
  };
}

function currentMount() {
  const { pathname } = window.location;
  return pathname === "/" || /^\/p\/[A-Za-z0-9_-]+\/$/.test(pathname)
    ? pathname
    : null;
}

export function UsersSetup({
  session,
  setupIdentity,
  availability,
  panelActions,
}: UsersSetupProps) {
  const mount = useSyncExternalStore(subscribeToMount, currentMount);
  const [openedFor, setOpenedFor] = useState<AvailableSetup | null>(null);
  const eligible =
    session.caller.kind === "owner" &&
    session.mode === "off" &&
    availability.status === "available" &&
    setupIdentity.trim() !== "" &&
    availability.setupIdentity === setupIdentity &&
    availability.mount === mount;

  const open =
    eligible &&
    openedFor?.setupIdentity === setupIdentity &&
    openedFor.mount === mount &&
    openedFor.resume === availability.resume;
  useEffect(() => {
    if (openedFor && !open) setOpenedFor(null);
  }, [openedFor, open]);

  if (!eligible) return null;

  const owner = { kind: session.caller.kind, accountId: null };
  return (
    <>
      <UsersPanel
        {...panelActions}
        modeRequest={{ status: "idle" }}
        onRequestEnable={() => setOpenedFor(availability)}
        state={{ status: "off" }}
        viewer={owner}
      />
      <FirstAdminDialog
        enablement={availability.status}
        onOpenChange={(open) => setOpenedFor(open ? availability : null)}
        open={open}
        resume={availability.resume}
        setupIdentity={setupIdentity}
        viewer={owner}
      />
    </>
  );
}
