import { useEffect, useRef } from "react";
import { LayoutGrid } from "lucide-react";
import { IconButton } from "../../components/ui";
import { useAppDispatch, useAppSelector } from "../../hooks";
import {
  isAppRecord,
  useAppsCatalog,
  type AppCatalog,
} from "../../services/refact/apps";
import { canSubscribe } from "../../services/refact/eventBus/account";
import { hasUsableEngineEndpoint } from "../../services/refact/apiUrl";
import {
  subscribeToBus,
  type ProjectionFrame,
} from "../../services/refact/eventBus/store";
import {
  selectOpenThreadIds,
  selectSnapshotReceivedById,
} from "../Chat/Thread/selectors";
import { AppEventCursor, isAppViewEvent } from "./appViewsBus";
import { openRequestedApp } from "./appWorkspacePersistence";
import {
  selectWorkspaceDock,
  setDockOpen,
  setDockSection,
} from "../Workspace/workspaceSlice";

function AppOpenRequests({
  chatId,
  catalog,
}: {
  chatId?: string;
  catalog?: AppCatalog;
}) {
  const dispatch = useAppDispatch();
  const ready = useAppSelector(
    (state) => !chatId || selectSnapshotReceivedById(state, chatId),
  );
  const cursor = useRef(new AppEventCursor());
  const latestCatalog = useRef(catalog);
  latestCatalog.current = catalog;
  useEffect(() => {
    if (!ready) return;
    let subscribed = false;
    const receive = (frame: ProjectionFrame) => {
      if (
        !subscribed ||
        frame.type !== "delta" ||
        !isAppViewEvent(frame.payload)
      )
        return;
      const event = frame.payload;
      const data = event.data;
      if (
        event.kind !== "view_request" ||
        !isAppRecord(data) ||
        data.method !== "open" ||
        typeof data.app_id !== "string" ||
        (data.chat_id ?? undefined) !== chatId ||
        cursor.current.take([event]).length === 0
      )
        return;
      const appId = data.app_id;
      dispatch(
        openRequestedApp({
          appId,
          chatId,
          bindingId:
            typeof data.binding_id === "string" ? data.binding_id : undefined,
          name:
            latestCatalog.current?.apps.find(
              (app) => app.manifest.app_id === appId,
            )?.manifest.name ?? "App",
        }),
      );
    };
    const stop = dispatch(
      subscribeToBus({ topic: "apps.views", chat_id: chatId }, receive),
    );
    subscribed = true;
    return () => {
      subscribed = false;
      stop();
    };
  }, [chatId, dispatch, ready]);
  return null;
}

export function AppRail({ className }: { className?: string }) {
  const dispatch = useAppDispatch();
  const ready = useAppSelector((state) =>
    hasUsableEngineEndpoint(state.config),
  );
  const chatIds = useAppSelector(selectOpenThreadIds);
  const dock = useAppSelector(selectWorkspaceDock);
  const catalogOpen = dock.open && dock.section === "apps";
  const listenForOpens = ready && canSubscribe("apps.views");
  const { data } = useAppsCatalog(listenForOpens);
  return (
    <>
      {listenForOpens && <AppOpenRequests catalog={data} />}
      {listenForOpens &&
        chatIds.map((chatId) => (
          <AppOpenRequests key={chatId} chatId={chatId} catalog={data} />
        ))}
      <IconButton
        aria-label="Apps"
        aria-controls="workspace-apps-panel"
        aria-expanded={catalogOpen}
        aria-pressed={catalogOpen}
        className={className}
        icon={LayoutGrid}
        size="sm"
        variant="ghost"
        onClick={() => {
          dispatch(setDockSection("apps"));
          dispatch(setDockOpen(!catalogOpen));
        }}
      />
    </>
  );
}
