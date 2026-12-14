import { Users } from "lucide-react";
import {
  createContext,
  useContext,
  type ReactNode,
  useEffect,
  useState,
  useSyncExternalStore,
} from "react";
import { createPortal } from "react-dom";
import {
  Avatar,
  Button,
  IconButton,
  Popover,
  Spinner,
  Switch,
} from "../../../components/ui";
import { useAppSelector } from "../../../hooks/useAppSelector";
import {
  getAccessVersion,
  subscribeAccessChanges,
  usersApi,
  type UsersProject,
  type ItemUser,
} from "../../../services/refact/usersApi";
import {
  selectSnapshotReceivedById,
  selectThreadById,
} from "../../Chat/Thread/selectors";
import { getChatById } from "../../History/historySlice";
import type { AccessKey } from "../../Users/AccessSheet";
import {
  usePaneHeaderTarget,
  usePaneSurfaceActive,
} from "../../Workspace/PaneHeaderContext";
import { PublicLinkButton } from "../PublicLinkDialog/PublicLinkButton";
import { useAccessProject } from "./useAccessProject";
import styles from "./NamedAccess.module.css";

function ShareControl({
  project: { projectId, mount },
  item,
}: {
  project: UsersProject;
  item: AccessKey;
}) {
  const [access, setAccess] = useState<{
    users: ItemUser[];
    api: ReturnType<typeof usersApi>;
  } | null>();
  const [reload, setReload] = useState(0);
  const version = useSyncExternalStore(
    subscribeAccessChanges,
    getAccessVersion,
  );
  const [saving, setSaving] = useState<string>();
  const [error, setError] = useState(false);
  const kind = item.startsWith("task:") ? "task" : "chat";
  const label = `Share ${kind}`;
  useEffect(() => {
    const controller = new AbortController();
    const api = usersApi({ projectId, mount }, controller.signal);
    setAccess(undefined);
    void api.itemAccess(item).then(
      ({ users }) => {
        if (!controller.signal.aborted) setAccess({ users, api });
      },
      () => {
        if (!controller.signal.aborted) setAccess(null);
      },
    );
    return () => controller.abort();
  }, [item, projectId, mount, reload, version]);

  const update = async (id: string, granted: boolean) => {
    if (!access || saving) return;
    setSaving(id);
    setError(false);
    try {
      await access.api.setItemAccess(item, id, granted);
    } catch {
      setError(true);
    } finally {
      setSaving(undefined);
    }
  };
  const shared = access?.users
    .filter((user) => user.granted)
    .map((user) => user.username);
  const marker = shared?.length
    ? `Shared with ${shared.join(", ")}`
    : undefined;
  return (
    <Popover>
      <Popover.Trigger asChild>
        <IconButton
          icon={Users}
          size="sm"
          variant={marker ? "soft" : "plain"}
          aria-label={label}
          title={marker ?? label}
        />
      </Popover.Trigger>
      <Popover.Content align="end">
        <section aria-label={label} className={styles.panel}>
          <strong>{label}</strong>
          <span className={styles.note}>
            {kind === "task"
              ? "Access includes the board and its planner and agent chats."
              : "Access includes the root chat and its branches and agents."}
          </span>
          {access === undefined ? (
            <Spinner label="Loading access" />
          ) : access === null ? (
            <>
              <span role="alert">Could not load sharing settings.</span>
              <Button size="sm" onClick={() => setReload((value) => value + 1)}>
                Retry
              </Button>
            </>
          ) : access.users.length === 0 ? (
            <span>
              No other members to share with. Invite someone in Users.
            </span>
          ) : (
            <>
              {marker && <span className="rf-wrap-anywhere">{marker}</span>}
              {access.users.map((user) => (
                <div key={user.id} className={styles.user}>
                  <Avatar kind="person" name={user.username} decorative />
                  <span className={`rf-truncate ${styles.username}`}>
                    {user.username}
                  </span>
                  {user.everything && (
                    <span className={styles.note}>Managed in Users</span>
                  )}
                  <Switch
                    aria-label={user.username}
                    checked={user.granted}
                    disabled={user.everything || saving !== undefined}
                    onCheckedChange={(granted) => void update(user.id, granted)}
                  />
                </div>
              ))}
              {saving && <span role="status">Saving…</span>}
              {error && (
                <span role="alert">Could not change access. Try again.</span>
              )}
            </>
          )}
        </section>
      </Popover.Content>
    </Popover>
  );
}

const ChatSharingContext = createContext<string | null>(null);

export function ChatSharingProvider({
  chatId,
  children,
}: {
  chatId: string;
  children: ReactNode;
}) {
  return (
    <ChatSharingContext.Provider value={chatId}>
      {children}
    </ChatSharingContext.Provider>
  );
}

export function ChatSharing({
  chatId,
  inline = false,
}: {
  chatId: string;
  inline?: boolean;
}) {
  const surface = useContext(ChatSharingContext);
  return surface === chatId ? (
    <NamedAccess chatId={chatId} inline={inline} />
  ) : null;
}

export function NamedAccess({
  chatId,
  taskId,
  inline = false,
}: {
  inline?: boolean;
  chatId?: string;
  taskId?: string;
}) {
  const target = usePaneHeaderTarget();
  const active = usePaneSurfaceActive();
  const project = useAccessProject();
  const item = useAppSelector((state): AccessKey | undefined => {
    if (!project || target === null || !active) return;
    if (taskId) return `task:${taskId}`;
    if (
      !chatId ||
      chatId.startsWith("draft:") ||
      !selectSnapshotReceivedById(state, chatId)
    )
      return;
    const thread = selectThreadById(state, chatId);
    const history = getChatById(state, chatId);
    const task = thread?.task_meta?.task_id ?? history?.task_id;
    if (task) return `task:${task}`;
    const root = thread?.root_chat_id ?? history?.root_chat_id;
    if (!root && (thread?.parent_id ?? history?.parent_id)) return;
    return `chat:${root ?? chatId}`;
  });
  if (!item || !project) return null;
  const controls = (
    <div data-pane-sharing="" className={styles.actions}>
      <ShareControl
        key={JSON.stringify([project.identity, item])}
        project={project}
        item={item}
      />
      {chatId && <PublicLinkButton target={{ kind: "chat", id: chatId }} />}
    </div>
  );
  if (inline) return controls;
  return target ? (
    createPortal(controls, target)
  ) : (
    <div className={styles.standalone}>{controls}</div>
  );
}
