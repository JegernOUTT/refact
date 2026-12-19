import {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import { useConfig } from "../../../hooks/useConfig";
import { getEngineEndpointIdentity } from "../../../services/refact/apiUrl";
import type {
  AttentionEntry,
  AttentionQueue,
} from "../../../services/refact/attentionTypes";
import {
  accountKey,
  watchEventBusAccount,
} from "../../../services/refact/eventBus/account";
import type { BusStatus } from "../../../services/refact/eventBus/client";
import { openSupervision } from "../WorkPanel/supervisionNavigation";
import { setDockOpen, setDockSection } from "../workspaceSlice";
import {
  admitSnapshot,
  alertCopy,
  alertPermission,
  decisionKey,
  type AlertPermission,
} from "./attentionNotifications";

/**
 * Whether the queue on screen is current. "stale" means the shared event bus
 * is not connected, so what is shown is the last snapshot this client got.
 */
export type QueueFreshness = "live" | "refreshing" | "stale";

export function queueFreshness(
  status: BusStatus,
  isFetching: boolean,
): QueueFreshness {
  if (status !== "connected") return "stale";
  return isFetching ? "refreshing" : "live";
}

export type AttentionAlerts = {
  /** What this device allows, re-read on focus and before every alert. */
  permission: AlertPermission;
  /** Opted in on this device, for the current identity, and permitted. */
  enabled: boolean;
  requesting: boolean;
  /** Why the last attempt to ask or alert failed, kept visible. */
  failure?: string;
  /** How many new decisions the latest alert covered. */
  lastAlertCount?: number;
  /** The reader came back through an alert; nothing was answered. */
  returned: boolean;
  /** Only call from a user gesture: it may ask for permission. */
  enable: () => Promise<void>;
  disable: () => void;
};

type Shown = { close: () => void };
type NotificationConstructor = new (
  title: string,
  options?: { body?: string; tag?: string },
) => Shown & { onclick: ((event: Event) => unknown) | null };

const notificationApi = () =>
  (window as unknown as { Notification?: NotificationConstructor })
    .Notification;

function backgrounded(): boolean {
  return document.visibilityState === "hidden" || !document.hasFocus();
}

const describe = (cause: unknown) =>
  cause instanceof Error ? cause.message : String(cause);

/** Alerted decisions the queue still holds as waiting, in rank order. */
function stillWaiting(
  alerted: readonly AttentionEntry[],
  queue: AttentionQueue | undefined,
): AttentionEntry[] {
  if (!queue) return [];
  const waiting = new Map(
    queue.waiting.map((entry) => [decisionKey(entry), entry]),
  );
  return alerted
    .flatMap((entry) => waiting.get(decisionKey(entry)) ?? [])
    .sort((left, right) => left.rank - right.rank);
}

/**
 * Who this queue belongs to. Alerts opted in for one engine, credential,
 * workspace, bus identity or signed-in account never carry over to another.
 * A bus that only lost its identity while reconnecting keeps the last one.
 */
function useAlertIdentity(): symbol {
  const config = useConfig();
  const bus = useAppSelector((state) => state.eventBus.identity);
  const account = useSyncExternalStore(
    watchEventBusAccount,
    () => accountKey(""),
    () => accountKey(""),
  );
  const lastBus = useRef<string>();
  if (bus) lastBus.current = JSON.stringify([bus.instance_id, bus.project_id]);
  const endpoint = getEngineEndpointIdentity(config);
  const instance = lastBus.current;
  const scope = useMemo(
    () => ({
      endpoint,
      credential: config.apiKey,
      workspace: config.currentWorkspaceName,
      instance,
      account,
      generation: Symbol("attention"),
    }),
    [endpoint, config.apiKey, config.currentWorkspaceName, instance, account],
  );
  return scope.generation;
}

/**
 * Opt-in desktop alerts for new decisions in the operator attention queue.
 *
 * Built only on the queue this client already reads: no service worker, no
 * push subscription and no server side notification state. Alerts belong to
 * this device and this open Attention view, fire only while the tab is in
 * the background, and say how many decisions are new, never what they are.
 * Clicking one brings this tab back to the Attention view through the
 * existing supervision route; it never opens a prompt or answers anything.
 */
export function useAttentionNotifications({
  queue,
  error,
  freshness,
}: {
  queue: AttentionQueue | undefined;
  error: unknown;
  freshness: QueueFreshness;
}): AttentionAlerts {
  const dispatch = useAppDispatch();
  const host = useConfig().host;
  const identity = useAlertIdentity();
  const tag = `refact-attention-${useId()}`;
  const [permission, setPermission] = useState(() => alertPermission(host));
  const [optedIn, setOptedIn] = useState<symbol | null>(null);
  const [requesting, setRequesting] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [lastAlertCount, setLastAlertCount] = useState<number>();
  const [returned, setReturned] = useState(false);
  const enabled = optedIn === identity && permission === "granted";

  const seen = useRef<Set<string>>();
  const unacknowledged = useRef<AttentionEntry[]>([]);
  const shown = useRef<Shown | null>(null);
  /** The one alert whose click may still act; any other click is stale. */
  const clickable = useRef<Shown | null>(null);
  const mounted = useRef(true);
  const current = useRef({ queue, error, freshness, identity, host, enabled });
  current.current = { queue, error, freshness, identity, host, enabled };

  /** The reader is back: close the alert, it has served its purpose. */
  const dismiss = useCallback(() => {
    unacknowledged.current = [];
    const open = shown.current;
    shown.current = null;
    open?.close();
  }, []);

  /** Turned off, another identity, lost queue or unmount: nothing may act. */
  const withdraw = useCallback(() => {
    clickable.current = null;
    dismiss();
  }, [dismiss]);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      withdraw();
    };
  }, [withdraw]);

  // A different identity starts over: nothing it already holds is new, and
  // an alert raised for the previous one is withdrawn.
  const lastIdentity = useRef(identity);
  useEffect(() => {
    if (lastIdentity.current === identity) return;
    lastIdentity.current = identity;
    seen.current = undefined;
    setReturned(false);
    setLastAlertCount(undefined);
    withdraw();
  }, [identity, withdraw]);

  useEffect(() => {
    setPermission(alertPermission(host));
  }, [host]);

  const deliver = useCallback(
    (fresh: AttentionEntry[], queue: AttentionQueue) => {
      const now = alertPermission(current.current.host);
      setPermission(now);
      const Api = notificationApi();
      if (now !== "granted" || !Api) return;
      // Only decisions still waiting count: one settled elsewhere since the
      // previous alert is neither counted nor focused.
      const keys = new Set(
        [...unacknowledged.current, ...fresh].map(decisionKey),
      );
      const pending = queue.waiting.filter((entry) =>
        keys.delete(decisionKey(entry)),
      );
      const { title, body } = alertCopy(pending);
      withdraw();
      let notification: InstanceType<NotificationConstructor>;
      try {
        notification = new Api(title, { body, tag });
      } catch (cause) {
        setFailure(
          `This browser refused to show a desktop alert: ${describe(
            cause,
          )}. New decisions still appear here.`,
        );
        return;
      }
      unacknowledged.current = pending;
      shown.current = notification;
      clickable.current = notification;
      setFailure(undefined);
      setLastAlertCount(pending.length);
      notification.onclick = () => {
        notification.close();
        // A replaced alert, or one withdrawn by turning alerts off, a change
        // of identity or a lost queue, does nothing at all.
        if (!mounted.current || clickable.current !== notification) return;
        clickable.current = null;
        const ranked = stillWaiting(pending, current.current.queue);
        const target = ranked.length > 0 ? ranked[0].question_id : undefined;
        dismiss();
        window.focus();
        setReturned(true);
        dispatch(setDockSection("agents"));
        dispatch(setDockOpen(true));
        openSupervision("attention", target);
      };
    },
    [dispatch, dismiss, withdraw, tag],
  );

  useEffect(() => {
    if (error !== undefined) {
      // Losing the queue (access, policy or transport) ends what this device
      // knew: the next snapshot is a fresh baseline, never a burst of alerts.
      seen.current = undefined;
      withdraw();
      return;
    }
    if (!queue || freshness === "stale") return;
    if (unacknowledged.current.length > 0) {
      unacknowledged.current = stillWaiting(unacknowledged.current, queue);
      // Everything the alert reported was settled elsewhere: it is obsolete.
      if (unacknowledged.current.length === 0) withdraw();
    }
    const admitted = admitSnapshot(seen.current, queue, !backgrounded());
    seen.current = admitted.seen;
    if (admitted.fresh.length > 0 && enabled) deliver(admitted.fresh, queue);
  }, [queue, error, freshness, identity, enabled, deliver, withdraw]);

  useEffect(() => {
    const refresh = () => {
      const latest = current.current;
      setPermission(alertPermission(latest.host));
      if (backgrounded()) return;
      // The reader is back: what is on screen is accounted for, and an alert
      // about it has served its purpose.
      if (
        latest.queue &&
        latest.error === undefined &&
        latest.freshness !== "stale"
      )
        seen.current = admitSnapshot(seen.current, latest.queue, true).seen;
      dismiss();
    };
    document.addEventListener("visibilitychange", refresh);
    window.addEventListener("focus", refresh);
    return () => {
      document.removeEventListener("visibilitychange", refresh);
      window.removeEventListener("focus", refresh);
    };
  }, [dismiss]);

  const enable = useCallback(async () => {
    const { host: from, identity: asked } = current.current;
    const before = alertPermission(from);
    setFailure(undefined);
    setPermission(before);
    if (before === "unsupported" || before === "denied") return;
    let after: AlertPermission = before;
    const Api = notificationApi() as unknown as {
      requestPermission: () => Promise<string> | undefined;
    };
    if (before === "default") {
      setRequesting(true);
      try {
        const answer = await Api.requestPermission();
        const reread = alertPermission(from);
        after =
          reread === "default" && (answer === "granted" || answer === "denied")
            ? answer
            : reread;
      } catch (cause) {
        if (mounted.current)
          setFailure(
            `The browser could not ask for permission: ${describe(cause)}.`,
          );
        return;
      } finally {
        if (mounted.current) setRequesting(false);
      }
    }
    if (!mounted.current) return;
    setPermission(after);
    // Permission granted for one identity is not consent for another.
    if (after === "granted" && current.current.identity === asked)
      setOptedIn(asked);
  }, []);

  const disable = useCallback(() => {
    setOptedIn(null);
    setReturned(false);
    setLastAlertCount(undefined);
    withdraw();
  }, [withdraw]);

  return {
    permission,
    enabled,
    requesting,
    failure,
    lastAlertCount,
    returned,
    enable,
    disable,
  };
}
