import { collectTabIds } from "../ChatPanes/panesTree";
import { useEffect } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { selectCurrentThreadId } from "../Chat/Thread";
import { useAppDispatch, useAppSelector, useConfig } from "../../hooks";
import {
  buildApiUrl,
  hasUsableEngineEndpoint,
} from "../../services/refact/apiUrl";
import { appsApi } from "../../services/refact/apps";
import { publishAppEvent, readAppStream } from "./appStream";
import {
  GuiSubscriptionError,
  subscribeGuiSlot,
  usesGuiSubscription,
} from "../../services/refact/guiSubscription";

const useAppStore = useStore.withTypes<AppStore>();

export function useAppsStream() {
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const config = useConfig();
  const activeChat = useAppSelector(selectCurrentThreadId);
  const views = useAppSelector((state) => state.apps.views);
  const workspace = useAppSelector((state) => state.workspace);
  const open = new Set([
    ...workspace.tabs,
    ...Object.values(workspace.groups).flatMap((group) =>
      group ? collectTabIds(group.root) : [],
    ),
  ]);
  const scopes = JSON.stringify(
    Array.from(
      new Set([
        activeChat || null,
        ...Object.entries(views)
          .filter(([key]) => open.has(key))
          .map(([, view]) => view?.scopeChatId ?? view?.chatId ?? null),
      ]),
    ).sort(),
  );
  const token = config.apiKey;
  const ready = hasUsableEngineEndpoint(config);
  const baseUrl = buildApiUrl(config, "/v1/apps/subscribe");
  const grouped = usesGuiSubscription(config);
  useEffect(() => {
    if (!ready) return;
    const chatIds = JSON.parse(scopes) as (string | null)[];
    const stops = chatIds.map((chatId) => {
      let stop: (() => void) | undefined;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const subscribe = () => {
        stop?.();
        const start = (read: (signal: AbortSignal) => Promise<Response>) => {
          const abort = new AbortController();
          const hostReady = () =>
            !!chatId &&
            store.getState().chat.threads[chatId]?.snapshot_received === true;
          const coldHost = grouped && !!chatId && !hostReady();
          let stopWaiting: (() => void) | undefined;
          const run = async () => {
            try {
              const response = await read(abort.signal);
              await readAppStream(response, abort.signal, (event) => {
                if (abort.signal.aborted) return;
                if (event.kind === "snapshot" || event.kind === "reset")
                  dispatch(
                    appsApi.util.invalidateTags(["Apps", "AppDocument"]),
                  );
                publishAppEvent({ ...event, hostChatId: chatId });
              });
            } catch (error) {
              if (abort.signal.aborted) return;
              if (
                coldHost &&
                error instanceof GuiSubscriptionError &&
                error.status === 400
              ) {
                const retryWhenReady = () => {
                  if (!hostReady() || abort.signal.aborted) return;
                  stopWaiting?.();
                  timer = setTimeout(subscribe, 0);
                };
                stopWaiting = store.subscribe(retryWhenReady);
                retryWhenReady();
                return;
              }
              if (
                error instanceof GuiSubscriptionError &&
                error.status >= 400 &&
                error.status < 500 &&
                error.status !== 408 &&
                error.status !== 429
              )
                return;
            }
            if (!abort.signal.aborted) {
              timer = setTimeout(subscribe, 3000);
            }
          };
          void run();
          return () => {
            abort.abort();
            stopWaiting?.();
            clearTimeout(timer);
          };
        };
        stop = grouped
          ? subscribeGuiSlot(
              token ?? null,
              { source: "apps", ...(chatId && { chat_id: chatId }) },
              start,
            )
          : start((signal) =>
              fetch(
                chatId
                  ? `${baseUrl}?chat_id=${encodeURIComponent(chatId)}`
                  : baseUrl,
                {
                  signal,
                  headers: token ? { Authorization: `Bearer ${token}` } : {},
                },
              ),
            );
      };
      subscribe();
      return () => {
        stop?.();
        clearTimeout(timer);
      };
    });
    return () => stops.forEach((stop) => stop());
  }, [dispatch, store, scopes, baseUrl, token, ready, grouped]);
}
