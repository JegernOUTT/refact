import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";
import { setUpStore } from "../../../app/store";
import "../../../features/Browser/shell/testUtils";
import { server } from "../../../utils/mockServer";
import {
  boundedClipboardPaste,
  CLIPBOARD_BODY_MAX_BYTES,
  CLIPBOARD_PASTE_MAX_CHARS,
  CLIPBOARD_REQUEST_DEADLINE_MS,
  clipboardRequest,
  parseClipboardPaste,
  scalarPrefix,
} from "./clipboard";

const target = {
  runtime_id: "runtime-a",
  tab_id: "tab-a",
  spatial_revision: "rev-1",
};
const bytes = (body: unknown) =>
  new TextEncoder().encode(JSON.stringify(body)).length;

describe("boundedClipboardPaste", () => {
  it("keeps text and html that fit the engine's caps", () => {
    expect(boundedClipboardPaste(target, "hello", "<b>hello</b>")).toEqual({
      request: { ...target, text: "hello", html: "<b>hello</b>" },
      reduced: false,
    });
  });

  it("sends formatted-only content as html with empty text", () => {
    expect(boundedClipboardPaste(target, "", "<i>only</i>")).toEqual({
      request: { ...target, text: "", html: "<i>only</i>" },
      reduced: false,
    });
  });

  it("drops html over the 60 000 character cap even when the body would fit 64 KiB", () => {
    const html = "a".repeat(CLIPBOARD_PASTE_MAX_CHARS + 1);
    expect(bytes({ ...target, text: "x", html })).toBeLessThan(
      CLIPBOARD_BODY_MAX_BYTES,
    );
    expect(boundedClipboardPaste(target, "x", html)).toEqual({
      request: { ...target, text: "x" },
      reduced: true,
    });
    expect(boundedClipboardPaste(target, "", html)).toEqual({ reduced: true });
  });

  it("shortens text to whole scalars within both limits and reports it", () => {
    const long = boundedClipboardPaste(target, "b".repeat(70_000));
    expect(long).toEqual({
      request: { ...target, text: "b".repeat(CLIPBOARD_PASTE_MAX_CHARS) },
      reduced: true,
    });
    const wide = boundedClipboardPaste(target, "漢".repeat(30_000));
    expect(wide.reduced).toBe(true);
    const text = wide.request?.text ?? "";
    expect(bytes(wide.request)).toBeLessThanOrEqual(CLIPBOARD_BODY_MAX_BYTES);
    expect(bytes({ ...target, text: text + "漢" })).toBeGreaterThan(
      CLIPBOARD_BODY_MAX_BYTES,
    );
    expect(text).toBe("漢".repeat(text.length));
  });
});

describe("scalarPrefix", () => {
  it("counts whole scalars and stops before a lone surrogate", () => {
    expect(scalarPrefix("a🙂b", 2)).toEqual({
      end: 3,
      count: 2,
      complete: false,
    });
    expect(scalarPrefix("ab\ud800cd", 10)).toEqual({
      end: 2,
      count: 2,
      complete: false,
    });
    expect(scalarPrefix("abc", 3)).toEqual({
      end: 3,
      count: 3,
      complete: true,
    });
  });
});

describe("clipboardRequest", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("posts the route without dispatching anything to the store", async () => {
    const bodies: unknown[] = [];
    server.use(
      http.post("*/v1/browser/project/clipboard/paste", async ({ request }) => {
        bodies.push(await request.json());
        return HttpResponse.json({ mode: "paste_event" });
      }),
    );
    const store = setUpStore();
    const dispatch = vi.spyOn(store, "dispatch");
    const result = await clipboardRequest(
      store,
      "clipboard/paste",
      { ...target, text: "secret clipboard text" },
      parseClipboardPaste,
    );
    expect(result).toEqual({ ok: true, data: { mode: "paste_event" } });
    expect(bodies).toEqual([{ ...target, text: "secret clipboard text" }]);
    expect(dispatch).not.toHaveBeenCalled();
    expect(JSON.stringify(store.getState())).not.toContain(
      "secret clipboard text",
    );
  });

  it("gives up after its deadline and when its signal aborts", async () => {
    server.use(
      http.post(
        "*/v1/browser/project/clipboard/paste",
        () => new Promise<Response>(() => undefined),
      ),
    );
    const store = setUpStore();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const late = clipboardRequest(
      store,
      "clipboard/paste",
      { ...target, text: "late" },
      parseClipboardPaste,
    );
    await vi.advanceTimersByTimeAsync(CLIPBOARD_REQUEST_DEADLINE_MS);
    expect(await late).toMatchObject({
      ok: false,
      timedOut: true,
      cancelled: false,
    });
    vi.useRealTimers();
    const controller = new AbortController();
    const cancelled = clipboardRequest(
      store,
      "clipboard/paste",
      { ...target, text: "cancelled" },
      parseClipboardPaste,
      { signal: controller.signal },
    );
    controller.abort();
    expect(await cancelled).toMatchObject({
      ok: false,
      timedOut: false,
      cancelled: true,
    });
  });
});
