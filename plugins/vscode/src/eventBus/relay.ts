/* eslint-disable @typescript-eslint/naming-convention */
import type { BusOwner, BusPort } from "./owner";
import { isRecord, parseControlMessage, type WireRecord } from "./protocol";

export const BUS_READY_MESSAGE = "eventBus/ready";
export const BUS_CANCEL_OPEN_MESSAGE = "eventBus/cancelOpen";
export const BUS_DISPOSE_MESSAGE = "eventBus/dispose";
export const BUS_CONTROL_MESSAGE = "eventBus/control";
export const BUS_OPENED_MESSAGE = "eventBus/opened";
export const BUS_FRAME_MESSAGE = "eventBus/frame";
export const BUS_ATTACHMENT_MESSAGE = "eventBus/attachment";

type Session = { openId: number; sessionId: number; attachmentGeneration: number };
export type BusBridgeMessage =
    | ({ type: typeof BUS_OPENED_MESSAGE } & Session)
    | ({ type: typeof BUS_FRAME_MESSAGE; payload: WireRecord } & Session)
    | { type: typeof BUS_ATTACHMENT_MESSAGE; attachmentGeneration: number };

export function isBusRequest(type: unknown): boolean {
    return type === BUS_READY_MESSAGE || type === BUS_CANCEL_OPEN_MESSAGE ||
        type === BUS_CONTROL_MESSAGE || type === BUS_DISPOSE_MESSAGE;
}

function isThenable(value: unknown): value is PromiseLike<unknown> {
    return typeof value === "object" && value !== null && typeof (value as { then?: unknown }).then === "function";
}

let nextSessionId = 0;

type Open = { session: Session; port?: BusPort; connectionId?: string };

export class ViewRelay {
    private current?: Open;
    private highestOpenId = 0;
    private readonly cancelled = new Set<number>();
    private disposed = false;
    private readonly unsubscribe: () => void;

    constructor(
        private readonly owner: BusOwner,
        private readonly post: (message: BusBridgeMessage) => unknown,
        private readonly log: (message: string) => void = () => {},
        private readonly name = "webview",
    ) {
        this.unsubscribe = owner.onAttachmentChanged(attachmentGeneration => {
            this.retire();
            this.send({ type: BUS_ATTACHMENT_MESSAGE, attachmentGeneration });
        });
    }

    handleMessage(message: unknown): boolean {
        if (!isRecord(message) || !isBusRequest(message.type)) { return false; }
        const openId = message.openId;
        if (this.disposed || typeof openId !== "number" || !Number.isSafeInteger(openId) || openId < 1) { return true; }
        if (message.type === BUS_CANCEL_OPEN_MESSAGE) {
            if (openId > this.highestOpenId) { this.cancelled.add(openId); }
            if (this.current?.session.openId === openId) { this.retire(); }
            return true;
        }
        if (message.type === BUS_READY_MESSAGE) {
            if (openId <= this.highestOpenId || this.cancelled.has(openId) || this.owner.status() === "disposed") { return true; }
            this.highestOpenId = openId;
            for (const id of this.cancelled) { if (id <= openId) { this.cancelled.delete(id); } }
            this.retire();
            const active: Open = { session: { openId, sessionId: ++nextSessionId, attachmentGeneration: this.owner.attachmentGeneration() } };
            this.current = active;
            this.send({ type: BUS_OPENED_MESSAGE, ...active.session });
            if (this.current === active) { this.openPort(active, true); }
            return true;
        }
        const active = this.current;
        if (!active || active.session.openId !== openId || message.sessionId !== active.session.sessionId ||
            message.attachmentGeneration !== active.session.attachmentGeneration) { return true; }
        if (message.type === BUS_DISPOSE_MESSAGE) { this.retire(); return true; }
        if (!active.connectionId || message.connectionId !== active.connectionId ||
            this.owner.currentHello()?.connection_id !== active.connectionId) { return true; }
        try {
            active.port?.control(parseControlMessage(message.payload));
        } catch (error) {
            this.log(`event bus control from the webview was rejected: ${error instanceof Error ? error.message : String(error)}`);
        }
        return true;
    }

    private openPort(active: Open, replay: boolean): void {
        const port = this.owner.openPort({ name: this.name, view: true, onFrame: frame => {
            if (this.current !== active || active.port !== port) { return; }
            if (frame.topic === "_bus" && frame.type === "hello") {
                const id = frame.payload.connection_id;
                if (active.connectionId !== undefined && active.connectionId !== id) {
                    port.dispose();
                    this.openPort(active, false);
                }
                active.connectionId = id;
            }
            this.send({ type: BUS_FRAME_MESSAGE, ...active.session, payload: frame });
        } });
        active.port = port;
        if (replay) { port.markReady(); }
        else { port.ready = true; }
    }

    private retire(): void {
        const active = this.current;
        this.current = undefined;
        active?.port?.dispose();
    }

    dispose(): void {
        if (this.disposed) { return; }
        this.disposed = true;
        this.unsubscribe();
        this.retire();
    }

    private send(message: BusBridgeMessage): void {
        if (this.disposed) { return; }
        try {
            const result = this.post(message);
            if (isThenable(result)) {
                result.then(undefined, error => this.log(`event bus message could not be posted: ${error instanceof Error ? error.message : String(error)}`));
            }
        } catch (error) {
            this.log(`event bus message could not be posted: ${error instanceof Error ? error.message : String(error)}`);
        }
    }
}
