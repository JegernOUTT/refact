import { parseAppCaptureResult } from "./appCapture";
import {
  AppEventCursor,
  parseAppViews,
  type AppViewEvent,
} from "./appViewsBus";
import { hasUsableEngineEndpoint } from "../../services/refact/apiUrl";
import {
  useBusProjection,
  useBusTopic,
} from "../../services/refact/eventBus/store";
import { canSubscribe } from "../../services/refact/eventBus/account";
import { encodeVariant } from "../../services/refact/eventBus/variant";
import { selectSnapshotReceivedById } from "../Chat/Thread/selectors";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../app/store";
import { useAppearance } from "../../hooks/useAppearance";
import { Button, Flex, Text } from "@radix-ui/themes";
import { useAppDispatch, useAppSelector } from "../../hooks";
import {
  isAppRecord,
  useAppCommandMutation,
  useAppsCatalog,
  useGetAppDocumentQuery,
  useGetPublishedAppQuery,
} from "../../services/refact/apps";
import type {
  AppStateScope,
  AppViewIdentity,
} from "../../services/refact/apps";
import { appContextStaged, canStageAppContext } from "./appsSlice";
import { buildAppDocument, APP_IFRAME_SANDBOX } from "./appDocument";
import {
  APP_MAX_AGENT_REQUEST_CHARS,
  AppBridgeError,
  AppBridgeHost,
  createAppChannel,
  type AppCapabilityOp,
} from "./appSdk";
import {
  AppSubscriptions,
  appCapabilityFailure,
  parseAppPresentation,
  parseAppRecipeProposal,
} from "./appCapabilities";
import { ResourceReview } from "./ResourceReview";
import { useAppRecipe } from "./useAppRecipe";
import {
  readAppThemeTokens,
  sameAppThemeTokens,
  type AppThemeTokens,
} from "./appTheme";
import { v4 as uuidv4 } from "uuid";
import styles from "./AppSurface.module.css";
import { closeTab, setActiveTab } from "../Workspace/workspaceSlice";

const useAppStore = useStore.withTypes<AppStore>();

type Props = {
  appId: string;
  bindingId?: string;
  chatId?: string;
  scopeChatId?: string;
  onFocus?: () => void;
  onClose?: () => void;
};
function isViewIdentity(value: unknown): value is AppViewIdentity {
  return (
    isAppRecord(value) &&
    typeof value.view_id === "string" &&
    typeof value.view_token === "string" &&
    typeof value.generation === "string" &&
    typeof value.revision === "string"
  );
}
export function AppSurface(props: Props) {
  const [retry, setRetry] = useState(0);
  const reconnect = () => setRetry((n) => n + 1);
  const ready = useAppSelector((state) =>
    hasUsableEngineEndpoint(state.config),
  );
  const { appId, bindingId, chatId, scopeChatId } = props;
  const hostChatId = scopeChatId ?? chatId;
  const hostReady = useAppSelector(
    (state) => !hostChatId || selectSnapshotReceivedById(state, hostChatId),
  );
  const pending = useAppSelector((state) =>
    bindingId ? state.apps.pendingBindings?.[bindingId] === true : false,
  );
  const worker = useAppSelector((state) => state.eventBus.identity);
  const catalog = useAppsCatalog(ready);
  const revision = catalog.data?.apps.find(
    (app) => app.manifest.app_id === props.appId,
  )?.active_revision;
  const key = JSON.stringify([
    appId,
    bindingId,
    chatId,
    scopeChatId,
    revision,
    retry,
    worker?.project_id,
    worker?.instance_id,
  ]);
  if (!revision || !hostReady || pending) {
    return (
      <div className={styles.root} data-app-surface={props.appId}>
        {!ready || (!revision && (catalog.isError || catalog.data)) ? (
          <div role="alert" className={styles.feedback}>
            <Text>This app is unavailable. Its binding is preserved.</Text>
            <Button onClick={catalog.refetch}>Retry</Button>
          </div>
        ) : (
          <div role="status" className={styles.feedback}>
            Loading app…
          </div>
        )}
      </div>
    );
  }
  if (!canSubscribe("apps.views")) {
    return <PublishedApp key={key} appId={appId} revision={revision} />;
  }
  return (
    <AppSurfaceView
      key={key}
      {...props}
      revision={revision}
      retry={reconnect}
    />
  );
}

function PublishedApp({
  appId,
  revision,
}: {
  appId: string;
  revision: string;
}) {
  const [viewId] = useState(uuidv4);
  const { currentData, isError, refetch } = useGetPublishedAppQuery({
    appId,
    revision,
    viewId,
  });
  return (
    <div className={styles.root} data-app-surface={appId}>
      {isError ? (
        <div role="alert" className={styles.feedback}>
          <Text>This published app is unavailable.</Text>
          <Button onClick={() => void refetch()}>Retry</Button>
        </div>
      ) : currentData === undefined ? (
        <div role="status" className={styles.feedback}>
          Loading app…
        </div>
      ) : (
        <PublishedFrame appId={appId} html={currentData} />
      )}
    </div>
  );
}

function PublishedFrame({ appId, html }: { appId: string; html: string }) {
  const { appearance } = useAppearance();
  const [channel] = useState(createAppChannel);
  const frame = useRef<HTMLIFrameElement>(null);
  const [source] = useState(() =>
    buildAppDocument({
      html,
      channel,
      generation: 1,
      appearance,
      title: appId,
      themeTokens: readAppThemeTokens(null),
    }),
  );
  const theme = useRef(appearance);
  const [bridge] = useState(() => {
    let current: { state: unknown; revision: number } = {
      state: null,
      revision: 0,
    };
    return new AppBridgeHost({
      getFrame: () => frame.current,
      channel,
      generation: 1,
      handlers: {
        ready: () => ({
          app_id: appId,
          ...current,
          appearance: theme.current,
          tokens: readAppThemeTokens(frame.current),
          features: ["state"],
        }),
        "state.get": () => current,
        "state.set": ({ state }) => {
          current = { state, revision: current.revision + 1 };
          return current;
        },
      },
    });
  });
  useLayoutEffect(() => bridge.attach(), [bridge]);
  useEffect(() => {
    theme.current = appearance;
    bridge.notify("theme", {
      appearance,
      tokens: readAppThemeTokens(frame.current),
    });
  }, [appearance, bridge]);
  return (
    <>
      <Text size="1">
        Changes stay in this view. Host actions and live sources are
        unavailable.
      </Text>
      <iframe
        ref={frame}
        title={appId}
        className={styles.frame}
        sandbox={APP_IFRAME_SANDBOX}
        referrerPolicy="no-referrer"
        srcDoc={source}
      />
    </>
  );
}

function AppSurfaceView({
  appId,
  bindingId,
  chatId,
  scopeChatId,
  onFocus,
  onClose,
  revision,
  retry,
}: Props & { revision: string; retry: () => void }) {
  const dispatch = useAppDispatch();
  const { appearance } = useAppearance();
  const theme = useRef(appearance);
  theme.current = appearance;
  const { requestRecipe, recipePrompt } = useAppRecipe(appId, revision);
  // A ref, not an effect dependency: the panel scope behind this callback
  // changes with the focused chat, and rebuilding the bridge would strand the
  // frame's completed ready handshake.
  const recipe = useRef(requestRecipe);
  recipe.current = requestRecipe;
  const root = useRef<HTMLDivElement>(null);
  const tokens = useRef<AppThemeTokens | null>(null);
  const readTokens = () => readAppThemeTokens(root.current);
  const contexts = useAppSelector((state) =>
    chatId ? state.apps.stagedByChat[chatId] : undefined,
  );
  const staged = useRef(contexts);
  staged.current = contexts;
  const hostChatId = scopeChatId ?? chatId;
  const [viewId] = useState(uuidv4);
  const [channel] = useState(createAppChannel);
  const variant = encodeVariant("view", {
    view_id: viewId,
    app_id: appId,
    ...(bindingId !== undefined && { binding_id: bindingId }),
  });
  const interest = variant
    ? { topic: "apps.views", chat_id: hostChatId, variant }
    : undefined;
  const projection = useBusProjection<unknown>(interest);
  const store = useAppStore();
  const status = useAppSelector((state) => state.eventBus.status);
  const denied = projection.isError && status !== "reconnecting";
  const [admission, setAdmission] = useState(0);
  const [hasRegistered, setHasRegistered] = useState(false);
  const admissionSequence = useRef(0);
  const {
    currentData: document,
    error,
    isLoading,
  } = useGetAppDocumentQuery(
    { appId, bindingId, chatId: hostChatId, revision, viewId },
    { skip: !hasRegistered },
  );
  const [command] = useAppCommandMutation();
  const iframe = useRef<HTMLIFrameElement>(null);
  const identity = useRef<AppViewIdentity | null>(null);
  const [reviewGeneration, setReviewGeneration] = useState<string>();
  const accessEpoch = useRef(new Map<string, number>());
  const deniedLocally = useRef(new Set<string>());
  const endResource = useRef<(name: string) => void>();
  const lease = useRef({
    epoch: "",
    rowGeneration: undefined as string | undefined,
    suspended: false,
    fresh: false,
  });
  const refreshPresence = useRef<(() => void) | null>(null);
  const lastRegisteredGeneration = useRef<string>();
  const replacementNeedsState = useRef(false);
  const refreshReplacementState = useRef<(() => void) | null>(null);
  useEffect(
    () =>
      store.subscribe(() => {
        const next = store.getState().eventBus.status;
        if (next === "reconnecting") {
          lease.current.suspended = true;
          lease.current.fresh = false;
        }
      }),
    [store],
  );
  const [failure, setFailure] = useState<string | null>(null);
  const [notice, setNotice] = useState<{
    text: string;
    reconnect?: boolean;
  } | null>(null);
  const receive = useRef<
    ((projection: NonNullable<ReturnType<typeof parseAppViews>>) => void) | null
  >(null);
  const eventCursor = useRef(new AppEventCursor());
  const latestProjection = useRef<ReturnType<typeof parseAppViews>>();
  const restoreLease = useRef<(() => void) | null>(null);
  restoreLease.current = () => {
    const current = lease.current;
    if (
      !identity.current ||
      store.getState().eventBus.status !== "connected" ||
      !current.fresh ||
      (current.suspended &&
        current.rowGeneration !== identity.current.generation)
    )
      return;
    current.suspended = false;
    if (lastRegisteredGeneration.current !== identity.current.generation) {
      replacementNeedsState.current =
        lastRegisteredGeneration.current !== undefined;
      lastRegisteredGeneration.current = identity.current.generation;
    }
    setHasRegistered(true);
    refreshPresence.current?.();
    const snapshot = latestProjection.current;
    if (snapshot) receive.current?.(snapshot);
    refreshReplacementState.current?.();
  };
  useBusTopic(interest, (frame) => {
    if (frame.type === "unavailable") {
      lease.current.suspended = true;
      lease.current.fresh = false;
      identity.current = null;
      latestProjection.current = undefined;
      admissionSequence.current++;
      return;
    }
    if (frame.type !== "snapshot") return;
    const snapshot = parseAppViews(frame.payload);
    if (!snapshot) return;
    const row = snapshot.views.find(
      (view) =>
        view.view_id === viewId &&
        view.app_id === appId &&
        view.revision === revision,
    );
    const previous = lease.current;
    latestProjection.current = snapshot;
    if (
      !row &&
      (previous.epoch !== frame.epoch ||
        previous.rowGeneration !== undefined ||
        previous.suspended)
    ) {
      lease.current = {
        epoch: frame.epoch,
        rowGeneration: undefined,
        suspended: false,
        fresh: true,
      };
      identity.current = null;
      eventCursor.current.take(snapshot.events);
      setAdmission(++admissionSequence.current);
      return;
    }
    lease.current = {
      ...previous,
      epoch: frame.epoch,
      rowGeneration: row?.generation,
      fresh: true,
    };
    restoreLease.current?.();
  });
  const stateRecord = useRef(document?.state);
  if (document && !stateRecord.current) stateRecord.current = document.state;
  const publishedHtml = document?.html;
  const documentReady = document !== undefined;
  const bridgeRef = useRef<AppBridgeHost | null>(null);
  const controls = useRef({ onFocus, onClose });
  controls.current = { onFocus, onClose };
  useEffect(() => {
    const push = () => {
      const next = readTokens();
      if (tokens.current && sameAppThemeTokens(tokens.current, next)) return;
      tokens.current = next;
      bridgeRef.current?.notify("theme", {
        appearance: theme.current,
        tokens: next,
      });
    };
    tokens.current = null;
    push();
    const host = root.current?.closest("[data-appearance], .radix-themes");
    if (!host || typeof MutationObserver === "undefined") return;
    const observer = new MutationObserver(push);
    observer.observe(host, {
      attributes: true,
      attributeFilter: ["class", "style", "data-appearance", "data-host"],
    });
    return () => observer.disconnect();
  }, [appearance]);
  const source = useMemo(() => {
    if (publishedHtml === undefined || !hasRegistered) return undefined;
    tokens.current = readTokens();
    return buildAppDocument({
      html: publishedHtml,
      channel,
      generation: 1,
      appearance: theme.current,
      themeTokens: tokens.current,
      initialState: stateRecord.current?.value,
      title: appId,
    });
  }, [publishedHtml, hasRegistered, channel, appId]);
  useEffect(() => {
    if (!admission || !variant) return;
    let disposed = false;
    setFailure(null);
    setNotice(null);
    void command({
      action: "view_register",
      view_id: viewId,
      app_id: appId,
      chat_id: bindingId ? chatId : undefined,
      binding_id: bindingId,
      hostChatId: hostChatId ?? null,
    })
      .unwrap()
      .then((response) => {
        if (
          !isViewIdentity(response) ||
          response.view_id !== viewId ||
          response.revision !== revision
        )
          throw new Error("Invalid app view registration");
        if (!disposed && admissionSequence.current === admission) {
          identity.current = response;
          setReviewGeneration(response.generation);
          restoreLease.current?.();
        }
      })
      .catch(() => {
        if (!disposed) setFailure("App view registration failed.");
      });
    return () => {
      disposed = true;
    };
  }, [
    admission,
    appId,
    bindingId,
    chatId,
    command,
    hostChatId,
    revision,
    variant,
    viewId,
  ]);
  useEffect(() => {
    if (!hasRegistered || !documentReady || denied) return;
    let active = true;
    const activeIdentity = () =>
      active &&
      store.getState().eventBus.status === "connected" &&
      !lease.current.suspended
        ? identity.current
        : null;
    const viewCredentials = (current = activeIdentity()) => {
      if (!current) throw new Error("App view connection is not ready");
      return {
        view_id: current.view_id,
        view_token: current.view_token,
        hostChatId: hostChatId ?? null,
      };
    };
    const scope: AppStateScope = bindingId
      ? { type: "binding", binding_id: bindingId }
      : { type: "standalone" };
    let stateRevision = stateRecord.current?.revision ?? 0;
    let requestedStateRevision = stateRevision;
    let lastPresence = "";
    const isVisible = () => {
      if (window.document.visibilityState === "hidden") return false;
      for (
        let node: HTMLElement | null = root.current;
        node;
        node = node.parentElement
      ) {
        const style = window.getComputedStyle(node);
        if (
          node.hidden ||
          style.display === "none" ||
          style.visibility === "hidden" ||
          style.visibility === "collapse"
        )
          return false;
      }
      return true;
    };
    const syncPresence = () => {
      const current = activeIdentity();
      if (!current) return;
      const frame = iframe.current;
      const visible = isVisible();
      const presence = {
        ready: bridge.isReady,
        visible,
        focused:
          visible && frame !== null && window.document.activeElement === frame,
      };
      const key = JSON.stringify([current.generation, presence]);
      if (key === lastPresence) return;
      lastPresence = key;
      void command({
        action: "view_presence",
        ...viewCredentials(current),
        ...presence,
      })
        .unwrap()
        .then(() => {
          if (activeIdentity() === current)
            setNotice((notice) => (notice?.reconnect ? null : notice));
        })
        .catch(() => {
          if (activeIdentity() === current) {
            lastPresence = "";
            setNotice({
              text: "App view connection lost. Reconnect to restore live features.",
              reconnect: true,
            });
          }
        });
    };
    const sourceVersions = new Map<
      string,
      { generation: string; seq: number }
    >();
    const deliverSource = (value: unknown) => {
      if (
        !isAppRecord(value) ||
        value.app_id !== appId ||
        typeof value.source_id !== "string" ||
        typeof value.channel !== "string" ||
        typeof value.generation !== "string" ||
        typeof value.seq !== "number"
      )
        return;
      const previous = sourceVersions.get(value.source_id);
      if (
        previous?.generation === value.generation &&
        previous.seq >= value.seq
      )
        return;
      sourceVersions.set(value.source_id, {
        generation: value.generation,
        seq: value.seq,
      });
      bridge.notify("data", { name: value.channel, payload: value });
    };
    const acceptState = (result: unknown, current: AppViewIdentity | null) => {
      if (
        !isAppRecord(result) ||
        !Number.isSafeInteger(result.revision) ||
        !("value" in result)
      )
        throw new Error("Invalid app state response");
      if (activeIdentity() !== current) throw new Error("App view changed");
      if (Number(result.revision) >= stateRevision) {
        const changed = Number(result.revision) > stateRevision;
        stateRevision = Number(result.revision);
        stateRecord.current = { revision: stateRevision, value: result.value };
        if (changed)
          bridge.notify("state", {
            state: result.value,
            revision: stateRevision,
          });
      }
      return { state: stateRecord.current?.value, revision: stateRevision };
    };
    const readScopedState = (current = activeIdentity()) =>
      command({
        action: "state_get",
        app_id: appId,
        scope,
        chat_id: bindingId ? chatId : undefined,
        ...viewCredentials(current),
      })
        .unwrap()
        .then((result) => acceptState(result, current));
    const refreshScopedState = (current: AppViewIdentity) => {
      void readScopedState(current).catch(() => {
        if (activeIdentity() === current)
          setNotice({ text: "App state refresh failed." });
      });
    };
    const liveIdentity = () => {
      const current = activeIdentity();
      if (!current)
        throw new AppBridgeError(
          "unavailable",
          "App view connection is not ready",
        );
      return current;
    };
    // The frame names the operation; the view credentials and the published
    // revision are attached here and never cross into the frame.
    const callCapability = async (
      op: AppCapabilityOp,
      params: Record<string, unknown>,
      current: AppViewIdentity = liveIdentity(),
    ) => {
      if (activeIdentity() !== current || current.revision !== revision)
        throw new AppBridgeError("view_replaced", "The app view was replaced");
      const resource =
        op === "resource" && typeof params.resource === "string"
          ? params.resource.replace(/^refact\./, "")
          : undefined;
      if (resource && deniedLocally.current.has(resource))
        throw new AppBridgeError("denied", "Chat access revoked");
      const epoch = resource ? accessEpoch.current.get(resource) : undefined;
      let result: unknown;
      try {
        result = await command({
          action: "capability",
          app_id: appId,
          expected_revision: revision,
          view_id: current.view_id,
          view_token: current.view_token,
          ...(bindingId !== undefined && { binding_id: bindingId }),
          op,
          params,
          hostChatId: hostChatId ?? null,
        }).unwrap();
      } catch (error) {
        const failure = appCapabilityFailure(error);
        if (failure.code === "denied" && activeIdentity() === current)
          setNotice({ text: `App request denied: ${failure.message}` });
        throw failure;
      }
      if (resource && accessEpoch.current.get(resource) !== epoch)
        throw new AppBridgeError("denied", "Chat access changed");
      const after = activeIdentity();
      if (after === null)
        throw new AppBridgeError("unavailable", "App view connection was lost");
      if (after !== current)
        throw new AppBridgeError("view_replaced", "The app view was replaced");
      return result;
    };
    const stageForReview = async (text: string, label?: string) => {
      if (!chatId || !bindingId)
        throw new AppBridgeError(
          "unsupported",
          "Attach this app to a chat before staging context",
        );
      if (text.length > APP_MAX_AGENT_REQUEST_CHARS)
        throw new AppBridgeError("invalid_request", "Invalid selected context");
      const result = await command({
        action: "context_stage",
        ...viewCredentials(),
        text,
        label: label?.slice(0, 80),
      }).unwrap();
      if (
        !isAppRecord(result) ||
        typeof result.context_id !== "string" ||
        typeof result.label !== "string" ||
        typeof result.text !== "string" ||
        typeof result.captured_at !== "string" ||
        result.app_id !== appId ||
        result.binding_id !== bindingId ||
        typeof result.revision !== "string"
      )
        throw new Error("Invalid staged context response");
      const context = {
        id: result.context_id,
        app_id: appId,
        binding_id: bindingId,
        revision: result.revision,
        view_id: viewId,
        captured_at: result.captured_at,
        title: result.label,
        text: result.text,
      };
      if (!canStageAppContext(staged.current ?? [], context))
        throw new Error("Selected app context limit reached");
      dispatch(appContextStaged({ chatId, context }));
    };
    const subscriptions = new AppSubscriptions<AppViewIdentity>({
      identity: activeIdentity,
      visible: isVisible,
      fetch: (current, resource, options) =>
        callCapability("resource", { ...options, resource }, current),
      deliver: (subscription, update) =>
        bridge.notify("subscription", { subscription, ...update }),
    });
    endResource.current = (name) => subscriptions.revoke(name);
    const features = [
      "state",
      "events",
      "actions",
      "capture",
      "data",
      "tools",
      "resources",
      "subscribe",
      "present",
      ...(chatId && bindingId ? ["context", "agent"] : []),
    ];
    const bridge = new AppBridgeHost({
      getFrame: () => iframe.current,
      channel,
      generation: 1,
      onReady: () => {
        syncPresence();
        const snapshot = latestProjection.current;
        if (snapshot) receive.current?.(snapshot);
      },
      handlers: {
        ready: () => ({
          app_id: appId,
          binding_id: bindingId,
          chat_id: chatId,
          appearance: theme.current,
          tokens: tokens.current ?? readTokens(),
          state: stateRecord.current?.value,
          revision: stateRevision,
          features,
        }),
        "state.get": async () => readScopedState(),
        "state.set": async (params: unknown) => {
          if (!isAppRecord(params) || !("state" in params))
            throw new Error("Invalid state");
          const current = activeIdentity();
          return acceptState(
            await command({
              action: "state_set",
              app_id: appId,
              scope,
              chat_id: bindingId ? chatId : undefined,
              ...viewCredentials(current),
              expected_revision: stateRevision,
              value: params.state,
            }).unwrap(),
            current,
          );
        },
        "event.emit": async (params: unknown) => {
          if (!isAppRecord(params) || typeof params.name !== "string")
            throw new Error("Invalid event");
          return command({
            action: "event_emit",
            ...viewCredentials(),
            channel: params.name,
            data: params.payload,
          }).unwrap();
        },
        "action.request": async (params: unknown) => {
          if (!isAppRecord(params) || typeof params.name !== "string")
            throw new Error("Invalid action");
          return command({
            action: "action_request",
            ...viewCredentials(),
            request_id: uuidv4(),
            action_id: params.name,
            payload: params.payload,
          }).unwrap();
        },
        "context.stage": async ({ text, label }) => {
          await stageForReview(text, label);
          return { staged: true };
        },
        // Staged for the user's review in the composer; never sent by the app.
        "agent.request": async ({ prompt, context, label }) => {
          await stageForReview(
            context ? `${prompt}\n\n${context}` : prompt,
            label ?? "Agent request",
          );
          return { staged: true, sent: false };
        },
        capability: async ({ op, params }) => {
          const result = await callCapability(op, params);
          if (op !== "call") return result;
          const proposal = parseAppRecipeProposal(result);
          if (!proposal) {
            if (isAppRecord(result) && result.kind === "recipe_request")
              throw new AppBridgeError(
                "invalid_response",
                "Invalid recipe proposal",
              );
            return result;
          }
          // A proposal only: the native review dialog decides; the frame never runs it.
          try {
            const current = liveIdentity();
            recipe.current(
              proposal.recipe_id,
              Object.keys(proposal.arguments).length > 0,
              () => activeIdentity() === current,
            );
          } catch (error) {
            if (error instanceof AppBridgeError) throw error;
            throw new AppBridgeError(
              "unsupported",
              error instanceof Error ? error.message : "Recipes unavailable",
            );
          }
          return {
            ...proposal,
            status: "proposed",
            executed: false,
          };
        },
        subscribe: ({ resource, options, intervalMs }) =>
          subscriptions.open(resource, options, intervalMs),
        unsubscribe: ({ subscription }) => ({
          closed: subscriptions.close(subscription),
        }),
      },
    });
    bridgeRef.current = bridge;
    bridge.attach(window);
    refreshPresence.current = syncPresence;
    syncPresence();
    const presenceObserver = new MutationObserver(syncPresence);
    for (
      let node: HTMLElement | null = root.current;
      node;
      node = node.parentElement
    ) {
      presenceObserver.observe(node, {
        attributes: true,
        attributeFilter: ["hidden", "style", "class"],
      });
    }
    window.document.addEventListener("visibilitychange", syncPresence);
    window.addEventListener("focus", syncPresence, true);
    window.addEventListener("blur", syncPresence, true);
    const handleEvent = (event: AppViewEvent) => {
      const current = activeIdentity();
      if (!current || !isAppRecord(event.data)) return;
      if (
        event.kind === "view_request" &&
        event.data.view_id === current.view_id &&
        event.data.generation === current.generation
      ) {
        if (event.data.method === "focus") {
          controls.current.onFocus?.();
          iframe.current?.focus();
          syncPresence();
        } else if (event.data.method === "close") controls.current.onClose?.();
      }
      if (event.kind === "source") deliverSource(event.data);
      if (
        event.kind === "state_changed" &&
        event.data.app_id === appId &&
        isAppRecord(event.data.scope) &&
        ((bindingId !== undefined &&
          event.data.scope.type === "binding" &&
          event.data.scope.binding_id === bindingId) ||
          (!bindingId && event.data.scope.type === "standalone")) &&
        typeof event.data.revision === "number" &&
        Number.isSafeInteger(event.data.revision) &&
        event.data.revision > Math.max(requestedStateRevision, stateRevision)
      ) {
        requestedStateRevision = event.data.revision;
        replacementNeedsState.current = false;
        refreshScopedState(current);
      }
      if (
        event.kind === "view_request" &&
        event.data.view_id === current.view_id &&
        event.data.generation === current.generation &&
        event.data.method === "capture" &&
        typeof event.data.request_id === "string"
      ) {
        const requestId = event.data.request_id;
        const reject = (message: string) => {
          if (activeIdentity() !== current) return;
          setNotice({ text: `Screenshot failed: ${message}` });
          void command({
            action: "capture_response",
            ...viewCredentials(current),
            request_id: requestId,
            data_url: null,
            error: message.slice(0, 200),
          })
            .unwrap()
            .catch(() => undefined);
        };
        void bridge
          .request("capture", {}, 15000)
          .then(async (result: unknown) => {
            if (activeIdentity() !== current) return;
            const capture = parseAppCaptureResult(result);
            if (!capture) throw new Error("invalid app capture");
            const { dataUrl, ...metadata } = capture;
            try {
              await command({
                action: "capture_response",
                ...viewCredentials(current),
                request_id: requestId,
                data_url: dataUrl ?? null,
                metadata,
              }).unwrap();
            } catch {
              if (activeIdentity() === current)
                setNotice({ text: "Screenshot upload failed." });
            }
          })
          .catch((cause: unknown) =>
            reject(
              cause instanceof Error && cause.message
                ? cause.message
                : "capture failed or is unsupported",
            ),
          );
      }
      if (
        event.kind === "app_event" &&
        event.data.app_id === appId &&
        (event.data.binding_id ?? undefined) === bindingId
      ) {
        bridge.notify("data", { name: "event", payload: event.data });
        // Agent presentation arrives as a tool event (no originating view).
        if (
          event.data.channel === "present" &&
          (event.data.view_id ?? null) === null
        ) {
          const presentation = parseAppPresentation(event.data.data);
          if (presentation)
            bridge.notify("data", { name: "present", payload: presentation });
        }
      }
    };
    receive.current = (snapshot) => {
      if (!bridge.isReady || !activeIdentity()) return;
      for (const event of eventCursor.current.take(snapshot.events))
        handleEvent(event);
      for (const value of snapshot.sources) deliverSource(value);
    };
    refreshReplacementState.current = () => {
      const current = activeIdentity();
      if (!current || !replacementNeedsState.current) return;
      replacementNeedsState.current = false;
      refreshScopedState(current);
    };
    refreshReplacementState.current();
    return () => {
      active = false;
      endResource.current = undefined;
      subscriptions.dispose();
      presenceObserver.disconnect();
      window.document.removeEventListener("visibilitychange", syncPresence);
      window.removeEventListener("focus", syncPresence, true);
      window.removeEventListener("blur", syncPresence, true);
      receive.current = null;
      refreshPresence.current = null;
      refreshReplacementState.current = null;
      bridgeRef.current = null;
      bridge.detach();
    };
  }, [
    hasRegistered,
    documentReady,
    channel,
    appId,
    bindingId,
    chatId,
    hostChatId,
    command,
    dispatch,
    denied,
    store,
    viewId,
    revision,
  ]);
  let content;
  if (error !== undefined || failure !== null || denied || !variant)
    content = (
      <div role="alert" className={styles.feedback}>
        <Text>
          {failure ?? "This app is unavailable. Its binding is preserved."}
        </Text>
        <Button onClick={retry}>Retry</Button>
      </div>
    );
  else if (isLoading || !source)
    content = (
      <div role="status" className={styles.feedback}>
        Loading app…
      </div>
    );
  else
    content = (
      <div className={styles.surface}>
        {notice !== null && (
          <Flex role="status" align="center" gap="2" p="2" flexShrink="0">
            <Text size="1">{notice.text}</Text>
            {notice.reconnect && (
              <Button size="1" variant="soft" onClick={retry}>
                Reconnect
              </Button>
            )}
            <Button size="1" variant="ghost" onClick={() => setNotice(null)}>
              Dismiss
            </Button>
          </Flex>
        )}
        {bindingId && chatId && reviewGeneration && document && (
          <ResourceReview
            key={reviewGeneration}
            sources={document.sources}
            revision={revision}
            chatId={chatId}
            change={async (resource, allow) => {
              if (!allow) {
                deniedLocally.current.add(resource);
                accessEpoch.current.set(
                  resource,
                  (accessEpoch.current.get(resource) ?? 0) + 1,
                );
                endResource.current?.(resource);
              }
              const current = identity.current;
              if (
                !current ||
                current.generation !== reviewGeneration ||
                lease.current.suspended ||
                store.getState().eventBus.status !== "connected"
              )
                throw new Error("App view unavailable");
              const response = await command({
                action: "view_resource",
                resource,
                allow,
                expected_revision: revision,
                view_id: current.view_id,
                view_token: current.view_token,
                hostChatId: hostChatId ?? null,
              }).unwrap();
              if (
                identity.current !== current ||
                !isAppRecord(response) ||
                response.generation !== current.generation ||
                response.allowed !== allow ||
                response.resource !== resource
              )
                throw new Error("App view changed");
              if (allow) deniedLocally.current.delete(resource);
              setNotice(null);
              bridgeRef.current?.notify("data", {
                name: "access",
                payload: { resource, allow },
              });
            }}
          />
        )}
        {recipePrompt}
        <iframe
          ref={iframe}
          title={appId}
          className={styles.frame}
          sandbox={APP_IFRAME_SANDBOX}
          referrerPolicy="no-referrer"
          srcDoc={source}
        />
      </div>
    );
  return (
    <div ref={root} className={styles.root} data-app-surface={appId}>
      {content}
    </div>
  );
}
export function WorkspaceAppSurface({ surfaceKey }: { surfaceKey: string }) {
  const dispatch = useAppDispatch();
  const view = useAppSelector((state) => state.apps.views[surfaceKey]);
  return view ? (
    <AppSurface
      appId={view.appId}
      bindingId={view.bindingId}
      chatId={view.chatId}
      scopeChatId={view.scopeChatId}
      onFocus={() => dispatch(setActiveTab(surfaceKey))}
      onClose={() => dispatch(closeTab(surfaceKey))}
    />
  ) : (
    <div role="alert" className={styles.feedback}>
      App binding unavailable. Reopen its owning chat to restore it.
    </div>
  );
}
