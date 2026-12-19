import {
  BusProtocolError,
  HEARTBEAT_DEADLINE_MS,
  MAX_SNAPSHOT_BYTES,
  type Ack,
  type BusFrame,
  type ControlRequest,
  type Cursor,
  type DataEnvelope,
  type FrameAck,
  type Hello,
  type Identity,
  type ProjectionFrame,
  type TopicError,
  type TopicKey,
  supportsCredits,
  topicKeyId,
} from "./protocol";
import { BusTransportError, type BusTransport } from "./transport";

export type BusStatus =
  | "idle"
  | "connecting"
  | "connected"
  | "reconnecting"
  | "failed";
export type BusError = { message: string; code?: string; status?: number };
type Observer = {
  status: (state: BusStatus, error?: BusError) => void;
  hello: (identity: Identity) => void;
  frame: (id: string, frame: ProjectionFrame) => void;
  topicError: (id: string, error: BusError) => void;
  invalidate: (id?: string) => void;
  refreshing?: (id: string) => void;
  deferInterest?: (key: TopicKey, committed: boolean) => boolean;
};
type Pending = {
  request: ControlRequest;
  ids: Map<string, TopicKey>;
  freshAdds: string[];
  openedWhileAdding: Set<string>;
  timeout: ReturnType<typeof setTimeout>;
};
type Chunk = {
  cursor: Cursor;
  buffer: Uint8Array;
  bytes: number;
  nextIndex: number;
  count: number;
};

type AckLane = { inFlight: number; newest?: FrameAck };

export const FRAME_CREDITS = 1;
export const MAX_FRAME_ACKS_IN_FLIGHT = 4;
export const FRAME_ACK_TIMEOUT_MS = 5_000;
const RETAINED_CURSOR_LIMIT = 256;
const CLIENT_SNAPSHOT_BUDGET = MAX_SNAPSHOT_BYTES;
const CONTROL_TIMEOUT_MS = 10_000;

export const isReviewProjection = (topic: string) =>
  topic === "review.status" || topic === "review.deliveries";

export function cacheBusProjection({ topic, scope }: TopicKey): boolean {
  if (topic === "history.list")
    return scope.kind === "project" && scope.variant !== undefined;
  return ![
    "chat.thread",
    "chat.settings",
    "chat.submission",
    "chat.persistence",
    "chat.collaboration",
    "agents.status",
    "tasks.list",
    "notifications",
    "buddy.state",
    "exec.process",
    "browser.frame",
  ].includes(topic);
}

export class EventBusClient {
  private desired = new Map<string, TopicKey>();
  private blocked = new Map<string, TopicError["code"]>();
  private sourceErrors = new Map<string, TopicError["code"]>();
  private committed = new Map<string, TopicKey>();
  private cursors = new Map<string, Cursor>();
  private chunks = new Map<string, Chunk>();
  private deferred = new Set<string>();
  private ignoredChunks = new Map<string, Cursor>();
  private resetKeys = new Set<string>();
  private awaitingSnapshot = new Set<string>();
  private pending?: Pending;
  private fresh = new Set<string>();
  private remounts = new Map<string, number>();
  private ackLanes = new Map<string, AckLane>();
  private revision = 0;
  private nextRequest = 1;
  private helloGeneration = 0;
  private identity?: Identity;
  private hello?: Hello;
  private attempt?: AbortController;
  private retry?: ReturnType<typeof setTimeout>;
  private deadline?: ReturnType<typeof setTimeout>;
  private healthyAfter?: number;
  private failures = 0;
  private onlineRetryUsed = false;
  private visible = false;
  private running = false;
  private scheduled = false;
  private admitted = false;
  private unwatchAttachment?: () => void;
  private readonly snapshotDecoder = new TextDecoder("utf-8", { fatal: true });

  constructor(
    private readonly transport: BusTransport,
    private readonly observer: Observer,
    private readonly random = Math.random,
  ) {}

  start() {
    if (this.running) return;
    this.running = true;
    if (typeof window !== "undefined") {
      this.visible = document.visibilityState === "visible";
      window.addEventListener("online", this.onOnline);
      window.addEventListener("offline", this.onOffline);
      document.addEventListener("visibilitychange", this.onVisibilityChange);
    }
    this.unwatchAttachment ??= this.transport.watchAttachment?.(
      (retainPendingOpen) => {
        this.cancelRetry();
        this.failures = 0;
        this.onlineRetryUsed = false;
        this.helloGeneration++;
        if (!retainPendingOpen) this.stopAttempt();
        this.identity = undefined;
        this.cursors.clear();
        this.replace([]);
        this.running = true;
        this.observer.invalidate();
        if (!retainPendingOpen) this.connect();
      },
    );
    this.connect();
  }

  stop() {
    this.running = false;
    if (typeof window !== "undefined") {
      window.removeEventListener("online", this.onOnline);
      window.removeEventListener("offline", this.onOffline);
      document.removeEventListener("visibilitychange", this.onVisibilityChange);
    }
    this.cancelRetry();
    this.onlineRetryUsed = false;
    this.stopAttempt();
    this.unwatchAttachment?.();
    this.unwatchAttachment = undefined;
  }

  notifyReady() {
    if (this.running && !this.attempt && !this.isOffline()) {
      this.cancelRetry();
      this.connect();
    }
  }

  private isOffline() {
    return (
      !this.transport.connectWhileBrowserOffline &&
      typeof navigator !== "undefined" &&
      Object.is(navigator.onLine, false)
    );
  }

  private readonly onOnline = () => {
    if (
      this.transport.connectWhileBrowserOffline === true ||
      this.onlineRetryUsed ||
      !this.running ||
      this.attempt !== undefined ||
      this.isOffline()
    )
      return;
    this.onlineRetryUsed = true;
    this.notifyReady();
  };

  private readonly onOffline = () => {
    if (!this.running || !this.isOffline()) return;
    this.onlineRetryUsed = false;
    if (!this.attempt) this.suspendOffline();
  };

  private readonly onVisibilityChange = () => {
    const wasVisible = this.visible;
    this.visible = document.visibilityState === "visible";
    if (this.visible && !wasVisible) this.notifyReady();
  };

  private cancelRetry() {
    if (this.retry !== undefined) clearTimeout(this.retry);
    this.retry = undefined;
  }

  private suspendOffline() {
    this.cancelRetry();
    this.onlineRetryUsed = false;
    this.observer.status("reconnecting", {
      message: "Waiting for browser to come online",
    });
  }

  replace(keys: TopicKey[]) {
    const next = new Map(keys.map((key) => [topicKeyId(key), key]));
    for (const [id, key] of this.desired) {
      if (next.has(id)) continue;
      this.resetKeys.delete(id);
      this.awaitingSnapshot.delete(id);
      this.chunks.delete(id);
      this.ignoredChunks.delete(id);
      this.deferred.delete(id);
      this.blocked.delete(id);
      this.sourceErrors.delete(id);
      if (!cacheBusProjection(key)) this.cursors.delete(id);
    }
    this.desired = next;
    this.retryDeferred();
    this.schedule();
  }

  forget(id: string) {
    this.cursors.delete(id);
    if (
      this.desired.has(id) &&
      (this.committed.has(id) || this.pending?.ids.has(id))
    )
      this.fresh.add(id);
    this.schedule();
  }

  retire(id: string) {
    this.desired.delete(id);
    this.cursors.delete(id);
    this.chunks.delete(id);
    this.ignoredChunks.delete(id);
    this.deferred.delete(id);
    this.blocked.delete(id);
    this.sourceErrors.delete(id);
    this.resetKeys.delete(id);
    this.awaitingSnapshot.delete(id);
    this.fresh.delete(id);
    if (this.committed.has(id) || this.pending?.ids.has(id))
      this.remounts.set(id, this.nextRequest);
  }

  canResetAfterOpen(key: TopicKey) {
    const blocked = this.blocked.get(topicKeyId(key));
    return this.running && (blocked === undefined || blocked === "not_found");
  }

  pinConnection() {
    const attempt = this.attempt;
    const generation = this.helloGeneration;
    return () =>
      attempt !== undefined &&
      this.attempt === attempt &&
      this.helloGeneration === generation;
  }

  reset(key: TopicKey, afterOpen = false) {
    const id = topicKeyId(key);
    if (!this.desired.has(id)) return;
    if (afterOpen) {
      if (!this.canResetAfterOpen(key)) return;
      const pending = this.pending;
      if (
        pending?.request.replace &&
        pending.ids.has(id) &&
        !this.committed.has(id)
      )
        pending.openedWhileAdding.add(id);
    }
    this.blocked.delete(id);
    this.sourceErrors.delete(id);
    this.requireSnapshot(id);
  }

  private connect() {
    if (!this.running || this.attempt) return;
    if (this.isOffline()) {
      this.suspendOffline();
      return;
    }
    const attempt = new AbortController();
    this.attempt = attempt;
    this.observer.status(
      this.everAdmitted() || this.failures > 0 ? "reconnecting" : "connecting",
    );
    if (this.attempt !== attempt) return;
    this.armDeadline(attempt);
    void this.transport
      .open(attempt.signal, (frame) => {
        if (this.attempt !== attempt) return;
        this.armDeadline(attempt);
        this.receive(frame);
      })
      .then(
        () => {
          this.failed(attempt, new Error("Event bus disconnected"));
        },
        (error: unknown) => {
          this.failed(attempt, error);
        },
      );
  }

  private everAdmitted() {
    return this.identity !== undefined;
  }

  private armDeadline(attempt: AbortController) {
    clearTimeout(this.deadline);
    this.deadline = setTimeout(() => {
      this.failed(attempt, new Error("Event bus heartbeat deadline elapsed"));
    }, HEARTBEAT_DEADLINE_MS);
  }

  private stopAttempt() {
    const attempt = this.attempt;
    this.attempt = undefined;
    if (this.deadline !== undefined) clearTimeout(this.deadline);
    this.deadline = undefined;
    this.clearConnection();
    attempt?.abort();
  }

  private clearConnection() {
    if (this.pending) clearTimeout(this.pending.timeout);
    this.healthyAfter = undefined;
    // Each connection takes a fresh thread and collaboration cut; their cursors never carry over.
    for (const [id, key] of this.desired)
      if (key.topic === "chat.thread" || key.topic === "chat.collaboration")
        this.cursors.delete(id);
    this.pending = undefined;
    this.hello = undefined;
    this.admitted = false;
    this.revision = 0;
    this.nextRequest = 1;
    this.committed.clear();
    this.chunks.clear();
    this.ignoredChunks.clear();
    this.deferred.clear();
    this.resetKeys.clear();
    this.awaitingSnapshot.clear();
    this.blocked.clear();
    this.sourceErrors.clear();
    this.fresh.clear();
    this.remounts.clear();
    this.ackLanes = new Map();
  }

  private failed(attempt: AbortController, error: unknown) {
    if (attempt !== this.attempt) return;
    const status =
      error instanceof BusTransportError ? error.status : undefined;
    const auth =
      status === 401 ||
      (status === 403 &&
        error instanceof BusTransportError &&
        error.phase === "open");
    const terminal =
      auth ||
      (error instanceof BusProtocolError && error.terminal) ||
      (error instanceof BusTransportError &&
        error.phase === "open" &&
        [404, 406, 426].includes(error.status));
    this.stopAttempt();
    if (terminal) {
      this.running = false;
      this.cursors.clear();
      this.observer.invalidate();
      this.observer.status("failed", {
        message: error instanceof Error ? error.message : "Event bus failed",
        status,
        code: auth ? "unauthorized" : "unsupported_protocol",
      });
      return;
    }
    if (this.isOffline()) {
      this.suspendOffline();
      return;
    }
    const cap = Math.min(30_000, 400 * 2 ** Math.min(this.failures++, 8));
    this.retry = setTimeout(
      () => {
        this.retry = undefined;
        this.connect();
      },
      Math.floor(cap * (0.5 + this.random() * 0.5)),
    );
    this.observer.status("reconnecting", {
      message: "Waiting to reconnect to event bus",
    });
  }

  private receive(frame: BusFrame) {
    if (frame.topic === "_bus") {
      if (frame.type === "hello") {
        if (this.hello?.connection_id === frame.payload.connection_id) return;
        if (this.hello) this.helloGeneration++;
        if (this.admitted) this.observer.status("reconnecting");
        this.clearConnection();
        const identityChanged =
          JSON.stringify(this.identity) !==
          JSON.stringify(frame.payload.identity);
        if (identityChanged) {
          this.cursors.clear();
          this.observer.invalidate();
        }
        this.hello = frame.payload;
        this.identity = frame.payload.identity;
        this.observer.hello(frame.payload.identity);
        if (!identityChanged) {
          for (const [id, key] of this.desired) {
            if (isReviewProjection(key.topic)) this.requireSnapshot(id);
          }
        }
        this.schedule();
        return;
      }
      if (frame.type === "closing" && this.attempt) {
        if (
          frame.payload.code === "unauthorized" ||
          frame.payload.code === "revoked"
        ) {
          this.failed(this.attempt, new BusTransportError(403, "open"));
          return;
        }
        this.failed(this.attempt, new Error("Event bus session closed"));
        return;
      }
      if (!this.hello)
        throw new BusProtocolError("Event bus did not start with hello");
      if (
        frame.type === "heartbeat" &&
        this.healthyAfter !== undefined &&
        performance.now() >= this.healthyAfter
      ) {
        this.healthyAfter = undefined;
        this.failures = 0;
        this.onlineRetryUsed = false;
      }
      if (frame.type === "subscription_ack") this.acknowledge(frame.payload);
      if (frame.type === "topic_error") this.rejectTopic(frame.payload);
      return;
    }
    if (!this.hello)
      throw new BusProtocolError("Event bus did not start with hello");
    if (frame.type === "snapshot" || frame.type === "snapshot_end")
      this.ackFrame(frame, this.hello.connection_id);
    if (frame.subscription_revision < this.revision) return;
    if (frame.subscription_revision > this.revision)
      throw new BusProtocolError(
        "Event bus frame arrived before subscription acknowledgment",
      );
    const id = topicKeyId(frame);
    if (
      !this.committed.has(id) ||
      !this.desired.has(id) ||
      this.blocked.has(id) ||
      this.fresh.has(id) ||
      this.remounts.has(id)
    )
      return;
    this.accept(id, frame);
  }

  private acknowledge(ack: Ack) {
    if (!this.pending) {
      if (ack.subscription_revision <= this.revision) return;
      throw new BusProtocolError("Unexpected event bus acknowledgment");
    }
    if (
      ack.request_id < this.pending.request.request_id &&
      ack.subscription_revision <= this.revision
    )
      return;
    if (
      ack.request_id !== this.pending.request.request_id ||
      ack.subscription_revision <= this.revision
    )
      throw new BusProtocolError(
        "Event bus acknowledgment did not advance the subscription",
      );
    const { request, ids, freshAdds, timeout } = this.pending;
    this.revision = ack.subscription_revision;
    for (const id of this.committed.keys()) {
      if (ids.has(id)) continue;
      this.chunks.delete(id);
      this.ignoredChunks.delete(id);
    }
    const resetIds = new Set<string>();
    for (const key of request.reset ?? []) {
      const id = topicKeyId(key);
      resetIds.add(id);
      this.chunks.delete(id);
      this.ignoredChunks.delete(id);
    }
    for (const id of freshAdds) this.resetKeys.delete(id);
    for (const [id, earliest] of this.remounts) {
      if (
        !ids.has(id) ||
        (request.request_id >= earliest &&
          (resetIds.has(id) ||
            (request.replace !== undefined && !this.committed.has(id))))
      )
        this.remounts.delete(id);
    }
    this.committed = ids;
    clearTimeout(timeout);
    this.pending = undefined;
    if (!this.admitted) {
      this.admitted = true;
      if (this.hello && (this.failures > 0 || this.onlineRetryUsed))
        this.healthyAfter =
          performance.now() + this.hello.heartbeat_interval_ms;
      this.observer.status("connected");
    }
    this.schedule();
  }

  private rejectTopic(error: TopicError) {
    const id = topicKeyId(error);
    const matchesPending =
      this.pending?.request.request_id === error.request_id &&
      error.request_id !== undefined;
    const remount = this.remounts.get(id);
    if (
      !this.desired.has(id) ||
      (remount !== undefined &&
        error.request_id !== undefined &&
        error.request_id < remount)
    ) {
      if (matchesPending) this.completeRejectedControl();
      return;
    }
    const blocked = this.blocked.get(id);
    if (
      error.code === "not_found" &&
      (blocked === "revoked" || blocked === "unauthorized")
    ) {
      if (matchesPending) this.completeRejectedControl();
      return;
    }
    if (
      matchesPending &&
      error.code === "not_found" &&
      this.pending?.openedWhileAdding.has(id)
    ) {
      this.completeRejectedControl();
      return;
    }
    const outOfBand = error.request_id === undefined;
    const transient = outOfBand && error.code === "unavailable";
    if (outOfBand) {
      if (this.sourceErrors.get(id) === error.code) return;
      this.sourceErrors.set(id, error.code);
      if (error.code === "revoked") {
        this.committed.delete(id);
        this.pending?.ids.delete(id);
      }
    }
    if (!transient) this.blocked.set(id, error.code);
    else this.awaitingSnapshot.add(id);
    this.cursors.delete(id);
    this.chunks.delete(id);
    this.deferred.delete(id);
    this.ignoredChunks.delete(id);
    if (!transient) this.awaitingSnapshot.delete(id);
    this.resetKeys.delete(id);
    this.pending?.openedWhileAdding.delete(id);
    this.observer.invalidate(id);
    this.observer.topicError(id, {
      code: error.code,
      message: `Event bus topic unavailable (${error.code})`,
      status:
        error.code === "not_found"
          ? 404
          : ["unauthorized", "revoked"].includes(error.code)
            ? 403
            : undefined,
    });
    if (matchesPending) this.completeRejectedControl();
    else this.schedule();
  }

  private completeRejectedControl() {
    if (!this.pending) return;
    clearTimeout(this.pending.timeout);
    for (const key of this.pending.request.reset ?? []) {
      const id = topicKeyId(key);
      if (
        this.desired.has(id) &&
        !this.blocked.has(id) &&
        this.awaitingSnapshot.has(id)
      )
        this.resetKeys.add(id);
    }
    this.pending = undefined;
    this.schedule();
  }

  private schedule() {
    if (this.scheduled || !this.running) return;
    this.scheduled = true;
    queueMicrotask(() => {
      this.scheduled = false;
      if (!this.attempt) return;
      try {
        this.updateControl(this.attempt);
      } catch (error) {
        this.failed(this.attempt, error);
      }
    });
  }

  private updateControl(attempt: AbortController) {
    if (!this.hello || this.pending) return;
    for (const id of this.fresh) {
      if (this.desired.has(id) && this.committed.has(id))
        this.requireSnapshot(id);
    }
    this.fresh.clear();
    const ids = new Map(
      [...this.desired].filter(
        ([id, key]) =>
          !this.blocked.has(id) &&
          !this.observer.deferInterest?.(key, this.committed.has(id)),
      ),
    );
    const replace =
      !this.admitted ||
      ids.size !== this.committed.size ||
      [...ids.keys()].some((id) => !this.committed.has(id));
    const resets = replace
      ? []
      : [...new Set([...this.resetKeys, ...this.remounts.keys()])].filter(
          (id) => ids.has(id) && this.committed.has(id),
        );
    const resetTopics = resets.flatMap((id) => {
      const key = ids.get(id);
      return key ? [key] : [];
    });
    const freshAdds = replace
      ? [...this.resetKeys].filter(
          (id) => ids.has(id) && !this.committed.has(id),
        )
      : [];
    if (!replace && resets.length === 0) return;
    const request: ControlRequest = {
      connection_id: this.hello.connection_id,
      request_id: this.nextRequest++,
    };
    if (replace)
      request.replace = [...ids].map(([id, key]) => ({
        ...key,
        cursor: this.committed.has(id) ? undefined : this.cursors.get(id),
        ...(this.transport.ack && supportsCredits(key.topic)
          ? { credits: FRAME_CREDITS }
          : {}),
      }));
    if (resetTopics.length > 0) request.reset = resetTopics;
    for (const id of resets) this.resetKeys.delete(id);
    const timeout = setTimeout(() => {
      this.failed(attempt, new Error("Event bus control deadline elapsed"));
    }, CONTROL_TIMEOUT_MS);
    this.pending = {
      request,
      ids,
      freshAdds,
      openedWhileAdding: new Set(),
      timeout,
    };
    void this.transport
      .control(request, attempt.signal)
      .catch((error: unknown) => {
        if (
          this.attempt !== attempt ||
          this.hello?.connection_id !== request.connection_id
        )
          return;
        if (this.pending?.request !== request) return;
        if (
          error instanceof BusTransportError &&
          [400, 403, 404, 422].includes(error.status)
        )
          return;
        this.failed(attempt, error);
      });
  }

  private ackFrame({ topic, scope, seq }: DataEnvelope, connectionId: string) {
    if (!this.transport.ack || !supportsCredits(topic)) return;
    const id = topicKeyId({ topic, scope });
    const lanes = this.ackLanes;
    const lane = lanes.get(id) ?? { inFlight: 0 };
    lanes.set(id, lane);
    const ack = { connection_id: connectionId, topic, scope, seq };
    if (lane.inFlight >= MAX_FRAME_ACKS_IN_FLIGHT) lane.newest = ack;
    else this.sendAck(lanes, id, lane, ack);
  }

  private sendAck(
    lanes: Map<string, AckLane>,
    id: string,
    lane: AckLane,
    ack: FrameAck,
  ) {
    if (!this.transport.ack) return;
    lane.inFlight++;
    const request = new AbortController();
    const timer = setTimeout(() => {
      request.abort();
    }, FRAME_ACK_TIMEOUT_MS);
    const settle = () => {
      clearTimeout(timer);
      lane.inFlight--;
      const next = lane.newest;
      lane.newest = undefined;
      if (next && lanes === this.ackLanes) this.sendAck(lanes, id, lane, next);
      else if (lane.inFlight === 0 && lanes.get(id) === lane) lanes.delete(id);
    };
    let sent: Promise<void>;
    try {
      sent = this.transport.ack(ack, request.signal);
    } catch (error) {
      sent = Promise.reject(error);
    }
    void sent.catch(() => undefined).finally(settle);
  }

  private retryDeferred() {
    if (this.chunks.size > 0) return;
    const next = this.deferred.values().next();
    if (next.done) return;
    this.deferred.delete(next.value);
    this.requireSnapshot(next.value);
  }

  private requireSnapshot(id: string) {
    this.chunks.delete(id);
    this.cursors.delete(id);
    if (!this.awaitingSnapshot.has(id)) this.observer.refreshing?.(id);
    this.awaitingSnapshot.add(id);
    this.resetKeys.add(id);
    this.schedule();
  }

  private accepted(id: string, frame: ProjectionFrame) {
    if (frame.type !== "unavailable") {
      this.cursors.delete(id);
      this.cursors.set(id, { epoch: frame.epoch, seq: frame.seq });
      if (this.cursors.size > RETAINED_CURSOR_LIMIT) {
        for (const oldId of this.cursors.keys()) {
          if (!this.desired.has(oldId)) {
            this.cursors.delete(oldId);
            break;
          }
        }
      }
    }
    if (frame.type === "snapshot") this.sourceErrors.delete(id);
    if (frame.type === "snapshot" || frame.type === "unavailable") {
      this.deferred.delete(id);
      this.awaitingSnapshot.delete(id);
      this.resetKeys.delete(id);
    }
    this.observer.frame(id, frame);
    this.retryDeferred();
  }

  private accept(id: string, frame: DataEnvelope) {
    if (
      this.resetKeys.has(id) ||
      this.pending?.request.reset?.some((key) => topicKeyId(key) === id)
    )
      return;
    if (frame.type === "gap") {
      this.requireSnapshot(id);
      return;
    }
    if (frame.type === "unavailable") {
      this.chunks.delete(id);
      this.cursors.delete(id);
      this.accepted(id, frame);
      return;
    }
    const last = this.cursors.get(id);
    if (
      (frame.type === "snapshot" || frame.type === "snapshot_begin") &&
      !this.awaitingSnapshot.has(id) &&
      last?.epoch === frame.epoch &&
      BigInt(frame.seq) <= BigInt(last.seq)
    ) {
      if (frame.type === "snapshot_begin")
        this.ignoredChunks.set(id, { epoch: frame.epoch, seq: frame.seq });
      return;
    }
    if (frame.type === "snapshot_begin") {
      this.ignoredChunks.delete(id);
      if (last && last.epoch !== frame.epoch) this.observer.refreshing?.(id);
      const active = [...this.chunks].reduce(
        (sum, [key, chunk]) =>
          key === id ? sum : sum + chunk.buffer.byteLength,
        0,
      );
      if (active + frame.payload.byte_length > CLIENT_SNAPSHOT_BUDGET) {
        this.chunks.delete(id);
        this.deferred.add(id);
        this.observer.refreshing?.(id);
        return;
      }
      this.deferred.delete(id);
      this.chunks.set(id, {
        cursor: { epoch: frame.epoch, seq: frame.seq },
        buffer: new Uint8Array(frame.payload.byte_length),
        bytes: 0,
        nextIndex: 0,
        count: frame.payload.chunk_count,
      });
      return;
    }
    if (this.deferred.has(id)) {
      if (frame.type === "snapshot_end") this.retryDeferred();
      return;
    }
    if (frame.type === "snapshot_chunk" || frame.type === "snapshot_end") {
      const ignored = this.ignoredChunks.get(id);
      if (ignored?.epoch === frame.epoch && ignored.seq === frame.seq) {
        if (frame.type === "snapshot_end") this.ignoredChunks.delete(id);
        return;
      }
      const chunk = this.chunks.get(id);
      if (
        !chunk ||
        chunk.cursor.epoch !== frame.epoch ||
        chunk.cursor.seq !== frame.seq
      ) {
        this.requireSnapshot(id);
        return;
      }
      if (frame.type === "snapshot_chunk") {
        if (
          frame.payload.index !== chunk.nextIndex ||
          chunk.nextIndex >= chunk.count
        ) {
          this.requireSnapshot(id);
          return;
        }
        try {
          const part = atob(frame.payload.data);
          if (chunk.bytes + part.length > chunk.buffer.byteLength) {
            this.requireSnapshot(id);
            return;
          }
          for (let i = 0; i < part.length; i++)
            chunk.buffer[chunk.bytes + i] = part.charCodeAt(i);
          chunk.bytes += part.length;
          chunk.nextIndex++;
        } catch {
          this.requireSnapshot(id);
        }
      } else {
        this.chunks.delete(id);
        if (
          frame.payload.chunk_count !== chunk.count ||
          chunk.nextIndex !== chunk.count ||
          chunk.bytes !== chunk.buffer.byteLength
        ) {
          this.requireSnapshot(id);
          return;
        }
        try {
          const payload: unknown = JSON.parse(
            this.snapshotDecoder.decode(chunk.buffer),
          );
          this.accepted(id, { ...frame, type: "snapshot", payload });
        } catch {
          this.requireSnapshot(id);
        }
      }
      return;
    }
    if (frame.type === "snapshot") {
      this.chunks.delete(id);
      this.accepted(id, frame);
      return;
    }
    if (this.awaitingSnapshot.has(id)) return;
    const cursor = this.cursors.get(id);
    if (
      this.chunks.has(id) ||
      !cursor ||
      frame.epoch !== cursor.epoch ||
      BigInt(frame.seq) > BigInt(cursor.seq) + 1n
    ) {
      this.requireSnapshot(id);
      return;
    }
    if (BigInt(frame.seq) > BigInt(cursor.seq)) this.accepted(id, frame);
  }
}
