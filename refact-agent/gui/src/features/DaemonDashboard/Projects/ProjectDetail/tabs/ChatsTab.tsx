import { Surface } from "../../../../../components/ui";
import type { DaemonWorker } from "../../../../../services/refact/daemon";
import type { TrajectoryMeta } from "../../../../../services/refact/trajectories";
import {
  parseHistoryList,
  parseTrajectoryEvent,
} from "../../../../../services/refact/sidebarSubscription";
import type { ProjectionFrame } from "../../../../../services/refact/eventBus/store";
import { useProjectList, type ProjectResource } from "../projectResource";
import { WorkerGate } from "../WorkerGate";
import { ResourceView } from "./shared";
import styles from "../ProjectDetail.module.css";

const MAX_CHATS = 10;

type ChatsTabProps = {
  worker: DaemonWorker;
  openUrl: string;
};

type RecentChat = Pick<TrajectoryMeta, "id" | "title" | "model" | "updated_at">;

function reduceChats(
  current: ProjectResource<RecentChat[]>,
  frame: ProjectionFrame,
): ProjectResource<RecentChat[]> {
  if (frame.type === "snapshot") {
    const snapshot = parseHistoryList(frame.payload);
    return snapshot
      ? { state: "ready", data: snapshot.trajectories }
      : { state: "error" };
  }
  if (frame.type === "unavailable") return { state: "error" };
  if (current.state !== "ready") return current;
  const event = parseTrajectoryEvent(frame.payload);
  if (!event) return current;
  if (event.type === "deleted") {
    return {
      state: "ready",
      data: current.data.filter((chat) => chat.id !== event.id),
    };
  }
  const previous = current.data.find((chat) => chat.id === event.id);
  if (!previous && !event.updated_at) return current;
  const chat: RecentChat = {
    id: event.id,
    model: event.model ?? previous?.model ?? "—",
    title: event.title ?? previous?.title ?? "",
    updated_at: event.updated_at ?? previous?.updated_at ?? "",
  };
  return {
    state: "ready",
    data: [...current.data.filter((item) => item.id !== event.id), chat]
      .sort(
        (left, right) =>
          Date.parse(right.updated_at) - Date.parse(left.updated_at),
      )
      .slice(0, MAX_CHATS),
  };
}

function relativeChatTime(value: string): string {
  const timestamp = Date.parse(value);
  if (!Number.isFinite(timestamp)) return "recently";
  const minutes = Math.max(0, Math.floor((Date.now() - timestamp) / 60_000));
  if (minutes < 1) return "just now";
  if (minutes < 60) return `${String(minutes)}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${String(hours)}h ago`;
  return `${String(Math.floor(hours / 24))}d ago`;
}

function ChatsContent({
  projectId,
  openUrl,
}: {
  projectId: string;
  openUrl: string;
}) {
  const chats = useProjectList("history.list", projectId, reduceChats);

  return (
    <Surface className={styles.section} radius="card" variant="glass">
      <h3 className={styles.sectionTitle}>Recent chats</h3>
      <ResourceView errorText="Recent chats are unavailable." resource={chats}>
        {(items) =>
          items.length === 0 ? (
            <p className={styles.muted}>No chats in this project yet.</p>
          ) : (
            <ul aria-label="Recent chats" className={styles.list}>
              {[...items]
                .sort(
                  (left, right) =>
                    Date.parse(right.updated_at) - Date.parse(left.updated_at),
                )
                .slice(0, MAX_CHATS)
                .map((chat) => (
                  <li className={styles.row} key={chat.id}>
                    <span className={styles.rowCopy}>
                      <strong>{chat.title || "Untitled chat"}</strong>
                      <span>
                        {chat.model} · {relativeChatTime(chat.updated_at)}
                      </span>
                    </span>
                    <span className={styles.rowMeta}>
                      <a
                        href={`${openUrl}?chat=${encodeURIComponent(chat.id)}`}
                      >
                        Resume
                      </a>
                    </span>
                  </li>
                ))}
            </ul>
          )
        }
      </ResourceView>
    </Surface>
  );
}

export function ChatsTab({ worker, openUrl }: ChatsTabProps) {
  return (
    <div className={styles.tabBody}>
      <WorkerGate worker={worker}>
        <ChatsContent openUrl={openUrl} projectId={worker.project_id} />
      </WorkerGate>
    </div>
  );
}
