import {
  useCallback,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";

import {
  isCurrentUsersProject,
  usersApi,
} from "../../services/refact/usersApi";
import type { UsersData, UsersProject } from "../../services/refact/usersApi";
import { ProjectPublicLinks } from "../Sharing/PublicLinkDialog/PublicLinks";
import { AccessSheet } from "./AccessSheet";
import { CreateInviteDialog } from "./CreateInviteDialog";
import { ResetLinkDialog } from "./ResetLinkDialog";
import type { ResetLinkOpening, ResetLinkState } from "./ResetLinkDialog";
import { UsersPanel } from "./UsersPanel";
import type { AccountSummary, ModeRequest, UsersViewer } from "./UsersPanel";
import { UsersSetup } from "./UsersSetup";
import type { UsersSetupProps } from "./UsersSetup";
import styles from "./UsersWorkspace.module.css";

export interface UsersWorkspaceProps
  extends UsersProject,
    Omit<UsersSetupProps, "panelActions"> {
  onDisabled: () => void;
}

type Snapshot =
  | { status: "loading" }
  | { status: "error"; message: string }
  | ({ status: "on" } & UsersData);

type Dialog =
  | { kind: "invite" }
  | { kind: "access"; account: AccountSummary }
  | {
      kind: "reset";
      account: AccountSummary;
      opening: ResetLinkOpening;
      link: ResetLinkState;
    };

type Api = ReturnType<typeof usersApi>;

function subscribe(onChange: () => void) {
  window.addEventListener("popstate", onChange);
  window.addEventListener("hashchange", onChange);
  return () => {
    window.removeEventListener("popstate", onChange);
    window.removeEventListener("hashchange", onChange);
  };
}

function currentPath() {
  return window.location.pathname;
}

export function UsersWorkspace(props: UsersWorkspaceProps) {
  const sequence = useRef(0);
  const path = useSyncExternalStore(subscribe, currentPath);
  if (
    path !== props.mount ||
    !isCurrentUsersProject(props) ||
    !props.setupIdentity.trim()
  )
    return null;
  const { caller, mode } = props.session;
  const viewer: UsersViewer =
    caller.kind === "unauthenticated"
      ? { kind: caller.kind }
      : caller.kind === "owner"
        ? { kind: caller.kind, accountId: caller.account?.id ?? null }
        : {
            kind: caller.kind,
            accountId: caller.account.id,
            role: caller.account.role,
          };
  return (
    <WorkspaceSession
      key={JSON.stringify([
        props.setupIdentity,
        props.projectId,
        props.mount,
        mode,
        viewer,
      ])}
      {...props}
      viewer={viewer}
      nextOpening={() => ++sequence.current}
    />
  );
}

function WorkspaceSession({
  session,
  viewer,
  projectId,
  mount,
  setupIdentity,
  availability,
  onDisabled,
  nextOpening,
}: UsersWorkspaceProps & {
  viewer: UsersViewer;
  nextOpening: () => number;
}) {
  const authorized =
    session.mode === "on" &&
    (viewer.kind === "owner" ||
      (viewer.kind === "account" && viewer.role === "admin"));
  const self = viewer.kind === "unauthenticated" ? null : viewer.accountId;
  const [state, setState] = useState<Snapshot>({ status: "loading" });
  const [modeRequest, setModeRequest] = useState<ModeRequest>({
    status: "idle",
  });
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const active = useRef<AbortController | null>(null);
  const refreshOnClose = useRef(false);

  const refresh = useCallback(() => {
    if (!authorized) return;
    active.current?.abort();
    const controller = new AbortController();
    active.current = controller;
    const { signal } = controller;
    setState({ status: "loading" });
    setModeRequest({ status: "idle" });
    void usersApi({ projectId, mount }, signal)
      .load()
      .then(
        (data) => {
          if (signal.aborted) return;
          active.current = null;
          const accounts = data.accounts.map((account) => {
            if (account.owner || account.id === self) {
              return {
                ...account,
                capabilities: {
                  changeRole: false,
                  manageAccess: false,
                  remove: false,
                  resetPassword: false,
                  signOutEverywhere: false,
                },
              };
            }
            return account;
          });
          setState({ status: "on", ...data, accounts });
        },
        () => {
          if (signal.aborted) return;
          controller.abort();
          active.current = null;
          setState({
            status: "error",
            message:
              "Couldn’t load the accounts, invite links and access for this project.",
          });
        },
      );
  }, [authorized, projectId, mount, self]);

  useLayoutEffect(() => {
    refresh();
    return () => active.current?.abort();
  }, [refresh]);

  const begin = () => {
    if (
      !authorized ||
      state.status !== "on" ||
      active.current !== null ||
      !isCurrentUsersProject({ projectId, mount })
    )
      return null;
    const controller = new AbortController();
    active.current = controller;
    setNotice(null);
    setModeRequest({ status: "idle" });
    return controller;
  };

  const change = (
    run: (api: Api) => Promise<void>,
    result: { notice: string } | { disable: true },
  ) => {
    const controller = begin();
    if (!controller) return;
    const { signal } = controller;
    if ("disable" in result) setModeRequest({ status: "pending" });
    else setState({ status: "loading" });
    void run(usersApi({ projectId, mount }, signal)).then(
      () => {
        if (signal.aborted || !isCurrentUsersProject({ projectId, mount }))
          return;
        if ("disable" in result) {
          setState({ status: "loading" });
          onDisabled();
        } else {
          setNotice(result.notice);
          refresh();
        }
      },
      () => {
        if (signal.aborted) return;
        active.current = null;
        if ("disable" in result)
          setModeRequest({
            status: "failed",
            message: "Couldn’t turn off multi-user mode. Try again.",
          });
        else
          setState({
            status: "error",
            message:
              "Couldn’t confirm the change. Reload users before trying again.",
          });
      },
    );
  };

  const target = (id: string) =>
    state.status === "on"
      ? state.accounts.find((account) => account.id === id)
      : undefined;
  const actions: UsersSetupProps["panelActions"] = {
    onRetry: refresh,
    onRequestDisable: () => change((api) => api.disable(), { disable: true }),
    onInvite: () => {
      if (begin()) setDialog({ kind: "invite" });
    },
    onChangeRole: (id, role) => {
      const account = target(id);
      if (
        account?.capabilities.changeRole &&
        !account.pending &&
        account.role !== role
      )
        change((api) => api.changeRole(id, role), { notice: "Role updated." });
    },
    onSignOutEverywhere: (id) => {
      const account = target(id);
      if (account?.capabilities.signOutEverywhere === true && !account.pending)
        change((api) => api.signOutEverywhere(id), {
          notice: `Signed ${account.username} out of all browsers.`,
        });
    },
    onRemove: (id) => {
      if (target(id)?.capabilities.remove)
        change((api) => api.remove(id), { notice: "Account removed." });
    },
    onRevokeInvite: (id) => {
      if (
        state.status === "on" &&
        state.invites.some((invite) => invite.id === id)
      )
        change((api) => api.revokeInvite(id), {
          notice: "Invite link revoked.",
        });
    },
    onManageAccess: (id) => {
      const account = target(id);
      if (
        account?.role === "user" &&
        account.capabilities.manageAccess &&
        !account.pending &&
        begin()
      )
        setDialog({ kind: "access", account });
    },
    onResetPassword: (id) => {
      const account = target(id);
      if (!account?.capabilities.resetPassword || account.pending) return;
      const controller = begin();
      if (!controller) return;
      const { signal } = controller;
      const opening: ResetLinkOpening = {
        projectId,
        mount,
        viewer,
        openingSequence: nextOpening(),
      };
      const show = (link: ResetLinkState) => {
        if (!signal.aborted)
          setDialog({ kind: "reset", account, opening, link });
      };
      show({ status: "pending" });
      void usersApi({ projectId, mount }, signal)
        .resetLink(id)
        .then(
          (issued) => {
            if (signal.aborted) return;
            refreshOnClose.current = true;
            show({
              status: "ready",
              link: { ...opening, accountId: id, ...issued },
            });
          },
          () => show({ status: "failed" }),
        );
    },
  };

  if (session.mode === "off")
    return (
      <UsersSetup
        session={session}
        setupIdentity={setupIdentity}
        availability={availability}
        panelActions={actions}
      />
    );

  const controller = active.current;
  const close = () => {
    if (!controller || controller.signal.aborted) return;
    controller.abort();
    active.current = null;
    setDialog(null);
    if (refreshOnClose.current) {
      refreshOnClose.current = false;
      refresh();
    }
  };
  const copyText = async (text: string) => {
    if (
      !controller ||
      controller.signal.aborted ||
      !isCurrentUsersProject({ projectId, mount })
    )
      throw new Error("Copy unavailable");
    await navigator.clipboard.writeText(text);
  };

  return (
    <>
      {state.status === "on" && notice && (
        <p className={styles.notice} role="status">
          {notice}
        </p>
      )}
      <UsersPanel
        {...actions}
        viewer={viewer}
        state={state}
        modeRequest={modeRequest}
        onRequestEnable={refresh}
      />
      {authorized &&
        state.status === "on" &&
        modeRequest.status !== "pending" && (
          <ProjectPublicLinks project={{ projectId, mount }} />
        )}
      {controller && state.status === "on" && dialog?.kind === "invite" && (
        <CreateInviteDialog
          open
          projectId={projectId}
          authority={viewer.kind === "owner" ? "owner" : "admin"}
          choices={state.choices}
          createInvite={(request) => {
            refreshOnClose.current = true;
            return usersApi(
              { projectId, mount },
              controller.signal,
            ).createInvite(request);
          }}
          copyText={copyText}
          onClose={close}
        />
      )}
      {controller && state.status === "on" && dialog?.kind === "access" && (
        <AccessSheet
          open
          projectId={projectId}
          account={{
            id: dialog.account.id,
            name: dialog.account.username,
            role: dialog.account.role,
          }}
          choices={state.choices}
          grant={
            state.grants.find((item) => item.accountId === dialog.account.id)
              ?.grant ?? { mode: "selected", keys: [] }
          }
          onSave={async (request) => {
            if (request.accountId !== dialog.account.id)
              throw new Error("Account changed");
            await usersApi({ projectId, mount }, controller.signal).saveAccess(
              request,
            );
            refreshOnClose.current = true;
          }}
          onClose={close}
        />
      )}
      {dialog?.kind === "reset" && (
        <ResetLinkDialog
          open
          {...dialog.opening}
          account={dialog.account}
          link={dialog.link}
          copyText={"clipboard" in navigator ? copyText : null}
          onClose={close}
        />
      )}
    </>
  );
}
