/* eslint-disable @typescript-eslint/naming-convention */
import * as http from "http";
import { connect } from "http2";
import type { Readable } from "stream";

export const BUS_HEADERS_TIMEOUT_MS = 10_000;
export const BUS_CONTROL_TIMEOUT_MS = 10_000;
const MAX_CONTROL_RESPONSE_BYTES = 64 * 1024;

export type BusEndpoint = {
    streamUrl: string;
    controlUrl: string;
    authToken?: string;
    /** "project": a project-scoped feed (daemon- or worker-served) whose hello names the project; "daemon": the global feed. */
    expect: "project" | "daemon";
};

export interface BusStreamHandle {
    chunks: Promise<AsyncIterable<Buffer | string>>;
    close(): void;
}

export type BusControlResponse = { status: number; body: string };

export interface BusControlHandle {
    response: Promise<BusControlResponse>;
    cancel(): void;
}

export interface BusTransport {
    openStream(endpoint: BusEndpoint): BusStreamHandle;
    postControl(endpoint: BusEndpoint, body: string): BusControlHandle;
}

export class BusHttpError extends Error {
    constructor(readonly status: number, message?: string) {
        super(message ?? `Event bus returned HTTP ${status}`);
        this.name = "BusHttpError";
    }
}

export class BusUnsupportedError extends Error {
    constructor(message: string) {
        super(message);
        this.name = "BusUnsupportedError";
    }
}

export type BusStatusClass = "auth" | "unsupported" | "rejected" | "retry";

export function classifyBusStatus(status: number): BusStatusClass {
    if (status === 401 || status === 403) { return "auth"; }
    if (status === 404 || status === 405 || status === 410 || status === 501) { return "unsupported"; }
    if (status === 400 || status === 409 || status === 413 || status === 422) { return "rejected"; }
    return "retry";
}

function parseBusUrl(raw: string): URL {
    const url = new URL(raw);
    if (url.username || url.password || (url.protocol !== "http:" && url.protocol !== "http2:")) {
        throw new BusUnsupportedError("Unsupported event bus URL");
    }
    return url;
}

function requestHeaders(endpoint: BusEndpoint, extra: Record<string, string>): Record<string, string> {
    const headers: Record<string, string> = { ...extra };
    const token = endpoint.authToken?.trim();
    if (token) { headers.authorization = `Bearer ${token}`; }
    return headers;
}

/** Streams the event bus with Bearer auth; never follows redirects, so credentials stay on one origin. */
export function openNodeBusStream(endpoint: BusEndpoint): BusStreamHandle {
    const url = parseBusUrl(endpoint.streamUrl);
    const headers = requestHeaders(endpoint, { accept: "text/event-stream", "cache-control": "no-store" });
    let destroyTransport: (() => void) | undefined;
    let rejectHeaders: ((error: unknown) => void) | undefined;
    let headerTimer: ReturnType<typeof setTimeout> | undefined;
    let closed = false;
    const close = () => {
        if (closed) { return; }
        closed = true;
        clearTimeout(headerTimer);
        rejectHeaders?.(new Error("Event bus stream closed"));
        rejectHeaders = undefined;
        destroyTransport?.();
    };
    const chunks = new Promise<Readable>((resolve, reject) => {
        rejectHeaders = reject;
        const fail = (error: unknown) => {
            if (!rejectHeaders) { return; }
            rejectHeaders = undefined;
            reject(error);
            close();
        };
        const disconnected = () => fail(new Error("Event bus stream closed before response headers"));
        const receive = (status: number, type: string | undefined, body: Readable) => {
            if (closed) { body.destroy(); return; }
            const contentType = type?.split(";", 1)[0].trim().toLowerCase();
            if (status !== 200) {
                fail(new BusHttpError(status));
            } else if (contentType !== "text/event-stream") {
                fail(new BusUnsupportedError("Event bus stream returned an unexpected content type"));
            } else {
                clearTimeout(headerTimer);
                rejectHeaders = undefined;
                resolve(body);
            }
        };
        headerTimer = setTimeout(() => fail(new Error("Timed out waiting for event bus response headers")), BUS_HEADERS_TIMEOUT_MS);
        try {
            if (url.protocol === "http2:") {
                const session = connect(`http://${url.host}`);
                destroyTransport = () => { session.destroy(); };
                session.on("error", fail).once("close", disconnected);
                const stream = session.request({ ...headers, ":method": "GET", ":path": url.pathname + url.search }, { endStream: true });
                stream.on("error", fail).once("close", disconnected).once("response", response => {
                    const type = response["content-type"];
                    receive(response[":status"] ?? 0, Array.isArray(type) ? type[0] : type, stream);
                });
            } else {
                const request = http.get(url, { headers, agent: false }, response => {
                    response.on("error", fail);
                    receive(response.statusCode ?? 0, response.headers["content-type"], response);
                });
                destroyTransport = () => { request.destroy(); };
                request.on("error", fail).once("close", disconnected);
            }
        } catch (error) {
            fail(error);
        }
    });
    return { chunks, close };
}

/** One bounded JSON POST on the bus control route; the committed revision comes back in the body. */
export function postNodeBusControl(endpoint: BusEndpoint, body: string): BusControlHandle {
    const url = parseBusUrl(endpoint.controlUrl);
    const payload = Buffer.from(body, "utf8");
    const headers = requestHeaders(endpoint, {
        accept: "application/json",
        "content-type": "application/json",
        "content-length": String(payload.length),
    });
    let destroyTransport: (() => void) | undefined;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let settled = false;
    let rejectResponse: ((error: unknown) => void) | undefined;
    const finish = () => {
        settled = true;
        clearTimeout(timer);
    };
    const response = new Promise<BusControlResponse>((resolve, reject) => {
        rejectResponse = reject;
        const fail = (error: unknown) => {
            if (settled) { return; }
            finish();
            reject(error);
            destroyTransport?.();
        };
        const collect = (status: number, source: Readable) => {
            const parts: Buffer[] = [];
            let size = 0;
            source.on("data", (part: Buffer | string) => {
                const buffer = typeof part === "string" ? Buffer.from(part) : part;
                size += buffer.length;
                if (size > MAX_CONTROL_RESPONSE_BYTES) { fail(new Error("Event bus control response too large")); return; }
                parts.push(buffer);
            });
            source.once("error", fail);
            source.once("end", () => {
                if (settled) { return; }
                finish();
                resolve({ status, body: Buffer.concat(parts).toString("utf8") });
                destroyTransport?.();
            });
        };
        timer = setTimeout(() => fail(new Error("Timed out waiting for event bus control response")), BUS_CONTROL_TIMEOUT_MS);
        try {
            if (url.protocol === "http2:") {
                const session = connect(`http://${url.host}`);
                destroyTransport = () => { session.destroy(); };
                session.on("error", fail);
                const stream = session.request({ ...headers, ":method": "POST", ":path": url.pathname + url.search });
                stream.on("error", fail).once("response", head => collect(head[":status"] ?? 0, stream));
                stream.end(payload);
            } else {
                const request = http.request(url, { method: "POST", headers, agent: false }, res => collect(res.statusCode ?? 0, res));
                destroyTransport = () => { request.destroy(); };
                request.on("error", fail);
                request.end(payload);
            }
        } catch (error) {
            fail(error);
        }
    });
    return {
        response,
        cancel: () => {
            if (settled) { return; }
            finish();
            rejectResponse?.(new Error("Event bus control cancelled"));
            destroyTransport?.();
        },
    };
}

export const nodeBusTransport: BusTransport = {
    openStream: openNodeBusStream,
    postControl: postNodeBusControl,
};
