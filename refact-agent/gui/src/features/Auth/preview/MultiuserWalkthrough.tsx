import { FlaskConical, Share2 } from "lucide-react";
import { useId, useRef, useState } from "react";
import type { Dispatch, FormEvent, SetStateAction } from "react";

import { Button, Icon, SegmentedControl } from "../../../components/ui";
import { PublicLinkDialog } from "../../Sharing/PublicLinkDialog";
import type {
  PublicLink,
  PublicLinkAuthority,
  PublicLinkKind,
  PublicLinkRequest,
} from "../../Sharing/PublicLinkDialog";
import { AccessSheet } from "../../Users/AccessSheet";
import type {
  AccessChoice,
  AccessGrant,
  AccessSaveRequest,
} from "../../Users/AccessSheet";
import { UsersPanel } from "../../Users/UsersPanel";
import type {
  AccessSummary,
  AccountSummary,
  InviteSummary,
  UsersViewer,
} from "../../Users/UsersPanel";
import { parseAuthRoute } from "../authRoute";
import { JoinForm } from "../JoinForm";
import type { JoinInvite } from "../JoinForm";
import { ResetPasswordForm } from "../ResetPasswordForm";
import styles from "./MultiuserWalkthrough.module.css";

const SCREENS = [
  { id: "join", label: "Join with an invite" },
  { id: "reset", label: "Reset a password" },
  { id: "users", label: "Users and access" },
  { id: "share", label: "Public link" },
] as const;

type Screen = (typeof SCREENS)[number]["id"];

const LINK_VARIANTS = ["valid", "broken"] as const;
type LinkVariant = (typeof LINK_VARIANTS)[number];

const LINK_LABELS: Record<LinkVariant, string> = {
  valid: "Valid link",
  broken: "Broken link",
};

const INVITE_LINKS: Record<LinkVariant, string> = {
  valid: "#/invite/preview-invite",
  broken: "#/invite/",
};

const RESET_LINKS: Record<LinkVariant, string> = {
  valid: "#/reset/preview-reset",
  broken: "#/reset/",
};

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

type AccountFixture = Omit<AccountSummary, "access" | "lastActiveAt"> & {
  activeAgo: number | null;
};

const EVERY_ACTION = {
  changeRole: true,
  resetPassword: true,
  remove: true,
  manageAccess: true,
};

const AVERY: AccountFixture = {
  id: "acct-preview-avery",
  username: "avery.demo",
  role: "admin",
  owner: true,
  activeAgo: 5 * MINUTE,
  capabilities: {
    changeRole: false,
    resetPassword: false,
    remove: false,
    manageAccess: false,
  },
};

const BLAKE: AccountFixture = {
  id: "acct-preview-blake",
  username: "blake.demo",
  role: "admin",
  owner: false,
  activeAgo: 2 * HOUR,
  capabilities: EVERY_ACTION,
};

const CASEY: AccountFixture = {
  id: "acct-preview-casey",
  username: "casey.demo",
  role: "user",
  owner: false,
  activeAgo: 26 * HOUR,
  capabilities: EVERY_ACTION,
};

const DEVON: AccountFixture = {
  id: "acct-preview-devon",
  username: "devon.demo",
  role: "user",
  owner: false,
  activeAgo: null,
  capabilities: EVERY_ACTION,
};

const ACCOUNTS = [AVERY, BLAKE, CASEY, DEVON];

const VIEWER_IDS = ["owner", "admin", "user"] as const;
type ViewerId = (typeof VIEWER_IDS)[number];

interface ViewerFixture {
  label: string;
  viewer: UsersViewer;
  authority: PublicLinkAuthority | null;
}

const VIEWERS: Record<ViewerId, ViewerFixture> = {
  owner: {
    label: "Owner",
    viewer: { kind: "owner", accountId: AVERY.id },
    authority: "owner",
  },
  admin: {
    label: "Admin",
    viewer: { kind: "account", accountId: BLAKE.id, role: "admin" },
    authority: "admin",
  },
  user: {
    label: "User",
    viewer: { kind: "account", accountId: CASEY.id, role: "user" },
    authority: null,
  },
};

const SHARE_KINDS = ["message", "chat", "app"] as const;

const SHARE_LABELS: Record<PublicLinkKind, string> = {
  message: "Message",
  chat: "Chat",
  app: "Published App",
};

const SHARE_NOUNS: Record<PublicLinkKind, string> = {
  message: "message",
  chat: "chat",
  app: "published App",
};

type SampleGrants = Partial<Record<string, AccessGrant>>;

interface ProjectFixture {
  id: string;
  name: string;
  choices: AccessChoice[];
  grants: SampleGrants;
  shared: Record<PublicLinkKind, { id: string; title: string }>;
}

const PROJECTS: ProjectFixture[] = [
  {
    id: "project-preview-atlas",
    name: "Atlas",
    choices: [
      {
        key: "chat:atlas-release-notes",
        title: "Release notes draft",
        smallName: "otter-41",
        topic: "Launch",
      },
      {
        key: "task:atlas-launch-plan",
        title: "Launch plan",
        smallName: "lynx-07",
        topic: "Launch",
      },
      {
        key: "chat:atlas-onboarding",
        title: "Onboarding copy",
        smallName: "heron-12",
        topic: "Growth",
        ownerAccountId: CASEY.id,
      },
      {
        key: "chat:atlas-scratchpad",
        title: "Scratchpad",
        smallName: "fox-88",
      },
    ],
    grants: {
      [CASEY.id]: { mode: "selected", keys: ["chat:atlas-release-notes"] },
      [DEVON.id]: { mode: "everything" },
    },
    shared: {
      message: {
        id: "message-preview-atlas",
        title: "A reply in Release notes draft",
      },
      chat: { id: "chat-preview-atlas", title: "Release notes draft" },
      app: { id: "app-preview-atlas", title: "Launch status board" },
    },
  },
  {
    id: "project-preview-beacon",
    name: "Beacon",
    choices: [
      {
        key: "chat:beacon-incident-review",
        title: "Incident review",
        smallName: "crane-23",
        topic: "Reliability",
      },
      {
        key: "task:beacon-alert-cleanup",
        title: "Alert cleanup",
        smallName: "badger-15",
        topic: "Reliability",
      },
      {
        key: "chat:beacon-roadmap",
        title: "Roadmap notes",
        smallName: "wren-60",
      },
    ],
    grants: {
      [CASEY.id]: { mode: "selected", keys: [] },
      [DEVON.id]: {
        mode: "selected",
        keys: [
          "chat:beacon-incident-review",
          "chat:beacon-roadmap",
          "task:beacon-alert-cleanup",
        ],
      },
    },
    shared: {
      message: {
        id: "message-preview-beacon",
        title: "A reply in Incident review",
      },
      chat: { id: "chat-preview-beacon", title: "Incident review" },
      app: { id: "app-preview-beacon", title: "On-call dashboard" },
    },
  },
];

const NOTHING: AccessGrant = { mode: "selected", keys: [] };

const SUBMIT_RESULT =
  "Preview only: the form was stopped before sending. No account was created, no one was signed in and no password was changed.";

function isOneOf<T extends string>(
  values: readonly T[],
  value: string,
): value is T {
  return values.some((candidate) => candidate === value);
}

function fixture<T extends { id: string }>(items: readonly T[], id: string): T {
  const item = items.find((candidate) => candidate.id === id);
  if (item === undefined) {
    throw new Error(`Unknown preview fixture: ${id}`);
  }
  return item;
}

function inviteFor(hash: string): JoinInvite {
  const route = parseAuthRoute(hash);
  if (route.type !== "invite") return { status: "loading" };
  return {
    status: "ready",
    code: route.code,
    role: "user",
    inviter: AVERY.username,
    usesLeft: 1,
    expiresInSeconds: (6 * DAY) / 1000,
  };
}

function resetCodeFor(hash: string): string | undefined {
  const route = parseAuthRoute(hash);
  return route.type === "reset" ? route.code : undefined;
}

function summarize(grant: AccessGrant): AccessSummary {
  if (grant.mode === "everything") return { kind: "everything" };
  const tasks = grant.keys.filter((key) => key.startsWith("task:")).length;
  return { kind: "selected", chats: grant.keys.length - tasks, tasks };
}

function accountSummary(
  { activeAgo, ...account }: AccountFixture,
  grant: AccessGrant,
  now: number,
): AccountSummary {
  return {
    ...account,
    access:
      account.role === "admin" ? { kind: "everything" } : summarize(grant),
    lastActiveAt: activeAgo === null ? null : now - activeAgo,
  };
}

interface StepProps {
  project: ProjectFixture;
  viewer: ViewerFixture;
  onResult: (text: string) => void;
}

interface UsersStepProps extends StepProps {
  grants: SampleGrants;
  setGrants: Dispatch<SetStateAction<SampleGrants>>;
}

function UsersStep({
  project,
  viewer,
  grants,
  setGrants,
  onResult,
}: UsersStepProps) {
  const [now] = useState(() => Date.now());
  const [editing, setEditing] = useState<string | null>(null);
  const editingAccount = editing === null ? null : fixture(ACCOUNTS, editing);
  const nameOf = (accountId: string) => fixture(ACCOUNTS, accountId).username;
  const invite: InviteSummary = {
    id: "inv_preview",
    role: "user",
    access: { kind: "selected", chats: 1, tasks: 0 },
    uses: { used: 0, limit: 1 },
    expiresAt: now + 6 * DAY,
  };

  const saveAccess = (request: AccessSaveRequest) => {
    const savedIn = fixture(PROJECTS, request.projectId);
    const name = nameOf(request.accountId);
    setGrants((current) => ({
      ...current,
      [request.accountId]: request.grant,
    }));
    onResult(
      `Preview only: ${name}’s access in ${savedIn.name} is kept in this page until you change the sample project or viewer. No grant was sent.`,
    );
    return Promise.resolve();
  };

  return (
    <>
      <UsersPanel
        modeRequest={{ status: "idle" }}
        onChangeRole={(accountId) =>
          onResult(`Preview only: ${nameOf(accountId)}’s role was not changed.`)
        }
        onInvite={() => onResult("Preview only: no invite link was made.")}
        onManageAccess={setEditing}
        onRemove={(accountId) =>
          onResult(`Preview only: ${nameOf(accountId)} was not removed.`)
        }
        onRequestDisable={() =>
          onResult("Preview only: multi-user mode was not changed.")
        }
        onRequestEnable={() =>
          onResult("Preview only: multi-user mode was not changed.")
        }
        onResetPassword={(accountId) =>
          onResult(
            `Preview only: no reset link was made for ${nameOf(accountId)}.`,
          )
        }
        onRetry={() => onResult("Preview only: nothing was reloaded.")}
        onRevokeInvite={(inviteId) =>
          onResult(`Preview only: invite ${inviteId} was not revoked.`)
        }
        state={{
          status: "on",
          accounts: ACCOUNTS.map((account) =>
            accountSummary(account, grants[account.id] ?? NOTHING, now),
          ),
          invites: [invite],
        }}
        viewer={viewer.viewer}
      />
      {editingAccount === null ? null : (
        <AccessSheet
          account={{
            id: editingAccount.id,
            name: editingAccount.username,
            role: editingAccount.role,
          }}
          choices={project.choices}
          grant={grants[editingAccount.id] ?? NOTHING}
          onClose={() => setEditing(null)}
          onSave={saveAccess}
          open
          projectId={project.id}
        />
      )}
    </>
  );
}

function ShareStep({ project, viewer, onResult }: StepProps) {
  const titleId = useId();
  const kindLabelId = useId();
  const [kind, setKind] = useState<PublicLinkKind>("chat");
  const [open, setOpen] = useState(false);
  const made = useRef(0);
  const item = project.shared[kind];

  const createLink = (request: PublicLinkRequest): Promise<PublicLink> => {
    made.current += 1;
    const shows = request.kind === "app" ? "read-only" : request.mode;
    onResult(
      `Preview only: made a ${shows} sample link for one ${
        SHARE_NOUNS[request.kind]
      }. Its .invalid address opens nothing.`,
    );
    return Promise.resolve({
      id: `preview-link-${made.current}`,
      url: `https://share.preview.invalid/${request.kind}/sample-${made.current}`,
    });
  };

  return (
    <section aria-labelledby={titleId} className={styles.share}>
      <h1 className={styles.title} id={titleId}>
        Share one item
      </h1>
      <p className={styles.text}>
        A public link opens exactly one message, chat or published App for
        anyone who has it.
      </p>
      <div className={styles.control}>
        <span className={styles.controlLabel} id={kindLabelId}>
          Item
        </span>
        <SegmentedControl
          aria-labelledby={kindLabelId}
          layout="content"
          onValueChange={(value) => {
            if (isOneOf(SHARE_KINDS, value)) setKind(value);
          }}
          options={SHARE_KINDS.map((value) => ({
            value,
            label: SHARE_LABELS[value],
          }))}
          size="sm"
          value={kind}
        />
      </div>
      <div className={styles.item}>
        <span className={styles.itemKind}>{SHARE_LABELS[kind]}</span>
        <span className={styles.itemTitle}>{item.title}</span>
      </div>
      <Button
        className={styles.shareButton}
        leftIcon={Share2}
        onClick={() => setOpen(true)}
        variant="primary"
      >
        Share publicly…
      </Button>
      <PublicLinkDialog
        authority={viewer.authority}
        copyText={() => {
          onResult("Preview only: nothing was copied to your clipboard.");
          return Promise.resolve();
        }}
        createLink={createLink}
        onOpenChange={setOpen}
        open={open}
        revokeLink={() => {
          onResult("Preview only: nothing was revoked.");
          return Promise.resolve();
        }}
        target={{ kind, id: item.id }}
      />
    </section>
  );
}

interface StageProps extends StepProps {
  screen: Screen;
  link: LinkVariant;
}

function SampleStage({ screen, link, project, viewer, onResult }: StageProps) {
  const [grants, setGrants] = useState(project.grants);

  return (
    <div className={styles.stage}>
      {screen === "join" ? (
        <JoinForm
          hash={INVITE_LINKS[link]}
          invite={inviteFor(INVITE_LINKS[link])}
        />
      ) : null}
      {screen === "reset" ? (
        <ResetPasswordForm
          account={CASEY.username}
          code={resetCodeFor(RESET_LINKS[link])}
        />
      ) : null}
      {screen === "users" ? (
        <UsersStep
          grants={grants}
          onResult={onResult}
          project={project}
          setGrants={setGrants}
          viewer={viewer}
        />
      ) : null}
      {screen === "share" ? (
        <ShareStep onResult={onResult} project={project} viewer={viewer} />
      ) : null}
    </div>
  );
}

export function MultiuserWalkthrough() {
  const linkLabelId = useId();
  const projectLabelId = useId();
  const viewerLabelId = useId();
  const [screen, setScreen] = useState<Screen>("join");
  const [link, setLink] = useState<LinkVariant>("valid");
  const [projectId, setProjectId] = useState(PROJECTS[0].id);
  const [viewerId, setViewerId] = useState<ViewerId>("owner");
  const [result, setResult] = useState("");
  const project = fixture(PROJECTS, projectId);
  const viewer = VIEWERS[viewerId];
  const auth = screen === "join" || screen === "reset";

  const blockSubmit = (event: FormEvent) => {
    event.preventDefault();
    setResult(SUBMIT_RESULT);
  };

  return (
    <div className={styles.root} onSubmitCapture={blockSubmit}>
      <div className={styles.bar}>
        <p className={styles.note}>
          <Icon
            className={styles.noteIcon}
            icon={FlaskConical}
            tone="warning"
          />
          <span>
            <strong>Preview only.</strong> Sample data stays in this page: no
            real sign-in, account, access grant, network request or revocation
            happens.
          </span>
        </p>
        <nav aria-label="Multi-user walkthrough">
          <ol className={styles.steps}>
            {SCREENS.map(({ id, label }) => (
              <li key={id}>
                <Button
                  aria-current={id === screen ? "page" : undefined}
                  onClick={() => {
                    setScreen(id);
                    setResult("");
                  }}
                  size="sm"
                  variant={id === screen ? "primary" : "soft"}
                >
                  {label}
                </Button>
              </li>
            ))}
          </ol>
        </nav>
        <div className={styles.controls}>
          {auth ? (
            <div className={styles.control}>
              <span className={styles.controlLabel} id={linkLabelId}>
                Link
              </span>
              <SegmentedControl
                aria-labelledby={linkLabelId}
                layout="content"
                onValueChange={(value) => {
                  if (!isOneOf(LINK_VARIANTS, value)) return;
                  setLink(value);
                  setResult("");
                }}
                options={LINK_VARIANTS.map((value) => ({
                  value,
                  label: LINK_LABELS[value],
                }))}
                size="sm"
                value={link}
              />
            </div>
          ) : (
            <>
              <div className={styles.control}>
                <span className={styles.controlLabel} id={projectLabelId}>
                  Sample project
                </span>
                <SegmentedControl
                  aria-labelledby={projectLabelId}
                  layout="content"
                  onValueChange={(value) => {
                    setProjectId(value);
                    setResult("");
                  }}
                  options={PROJECTS.map(({ id, name }) => ({
                    value: id,
                    label: name,
                  }))}
                  size="sm"
                  value={projectId}
                />
              </div>
              <div className={styles.control}>
                <span className={styles.controlLabel} id={viewerLabelId}>
                  Viewing as
                </span>
                <SegmentedControl
                  aria-labelledby={viewerLabelId}
                  layout="content"
                  onValueChange={(value) => {
                    if (!isOneOf(VIEWER_IDS, value)) return;
                    setViewerId(value);
                    setResult("");
                  }}
                  options={VIEWER_IDS.map((value) => ({
                    value,
                    label: VIEWERS[value].label,
                  }))}
                  size="sm"
                  value={viewerId}
                />
              </div>
            </>
          )}
        </div>
        <p aria-label="Preview result" className={styles.result} role="status">
          {result}
        </p>
      </div>
      <SampleStage
        key={JSON.stringify([projectId, viewerId])}
        link={link}
        onResult={setResult}
        project={project}
        screen={screen}
        viewer={viewer}
      />
    </div>
  );
}
