import {
  createContext,
  useContext,
  useEffect,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import { Badge } from "../../../components/ui";
import {
  getAccessVersion,
  subscribeAccessChanges,
  usersApi,
} from "../../../services/refact/usersApi";
import type { AccessKey } from "../../Users/AccessSheet";
import { useAccessProject } from "./useAccessProject";

type Counts = ReadonlyMap<AccessKey, number>;
const CountsContext = createContext<Counts | undefined>(undefined);

export function SharingMarkers({ children }: { children: ReactNode }) {
  const project = useAccessProject();
  const version = useSyncExternalStore(
    subscribeAccessChanges,
    getAccessVersion,
  );
  const [snapshot, setSnapshot] = useState<{
    identity: string;
    counts: Counts;
    version: number;
  }>();
  const { identity, projectId, mount } = project ?? {};
  useEffect(() => {
    if (!identity || !projectId || !mount) {
      setSnapshot(undefined);
      return;
    }
    const controller = new AbortController();
    void usersApi({ projectId, mount }, controller.signal)
      .loadAccess()
      .then(
        ({ choices, grants }) => {
          if (controller.signal.aborted) return;
          const counts = new Map<AccessKey, number>();
          const owners = new Map(
            choices.map((item) => [item.key, item.ownerAccountId]),
          );
          const everyone = new Set<string>();
          let includingOlder = 0;
          for (const { grant, accountId } of grants) {
            if (grant.mode !== "selected") {
              everyone.add(accountId);
              if (grant.mode === "all_project") includingOlder++;
            } else
              for (const key of grant.keys) {
                if (owners.get(key) !== accountId)
                  counts.set(key, (counts.get(key) ?? 0) + 1);
              }
          }
          for (const [key, owner] of owners) {
            const shared = owner
              ? everyone.size - Number(everyone.has(owner))
              : includingOlder;
            counts.set(key, (counts.get(key) ?? 0) + shared);
          }
          setSnapshot({ identity, counts, version });
        },
        () => {
          if (!controller.signal.aborted) setSnapshot(undefined);
        },
      );
    return () => controller.abort();
  }, [identity, projectId, mount, version]);
  return (
    <CountsContext.Provider
      value={
        identity &&
        snapshot?.identity === identity &&
        snapshot.version === version
          ? snapshot.counts
          : undefined
      }
    >
      {children}
    </CountsContext.Provider>
  );
}

export function SharedWith({
  item,
}: {
  item: { kind: "chat" | "task"; id: string };
}) {
  const count = useContext(CountsContext)?.get(`${item.kind}:${item.id}`);
  return count ? (
    <Badge size="xs" tone="accent">
      Shared with {count}
    </Badge>
  ) : null;
}
