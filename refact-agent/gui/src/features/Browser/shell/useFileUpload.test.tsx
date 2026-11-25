import { delay, http, HttpResponse } from "msw";
import type { PropsWithChildren } from "react";
import { Provider } from "react-redux";
import { describe, expect, it } from "vitest";
import { setUpStore } from "../../../app/store";
import { server } from "../../../utils/mockServer";
import { act as rtlAct } from "@testing-library/react";
import { renderHook, waitFor } from "../../../utils/test-utils";
import {
  mentioning,
  recordedWrapper,
  recordingStore,
  type RecordedStore,
} from "./promptTestUtils";
import {
  CHUNK_RETRY_DELAYS_MS,
  fileUploadFailureMessage,
  fileUploadPercent,
  MAX_UPLOAD_FILES,
  useFileUpload,
  type FileUploadState,
} from "./useFileUpload";

const syncAct = rtlAct as unknown as (callback: () => void) => void;
const asyncAct = rtlAct as unknown as (
  callback: () => Promise<void>,
) => Promise<void>;

const ROUTE = "*/v1/browser/project/uploads";
const TARGET = {
  runtimeId: "runtime-a",
  tabId: "tab-1",
  chooserId: "chooser-1",
};

type Chunk = { index: number; offset: number; bytes: number[] };

type EngineOptions = {
  chunkBytes?: number;
  begin?: () => Response | Promise<Response>;
  chunk?: (
    call: number,
    chunk: Chunk,
    apply: (chunk: Chunk) => Response,
  ) => Response | Promise<Response | undefined> | undefined;
  commit?: () => Response | Promise<Response>;
};

function gate() {
  let open: () => void = () => undefined;
  const opened = new Promise<void>((resolve) => {
    open = () => resolve();
  });
  return { opened, open };
}

const refusal = (status: number, code: string, extra = {}) =>
  HttpResponse.json(
    { detail: `engine says ${code}`, code, ...extra },
    { status },
  );

function fakeEngine(options: EngineOptions = {}) {
  const wire = {
    begin: [] as unknown[],
    chunks: [] as Chunk[],
    chunkIds: [] as (string | null)[],
    commits: [] as unknown[],
    aborts: [] as unknown[],
    droppedRequests: 0,
  };
  const stored = new Map<number, number[]>();
  const apply = (chunk: Chunk) => {
    const have = stored.get(chunk.index) ?? [];
    if (chunk.offset !== have.length)
      return refusal(409, "bad_offset", { expected_offset: have.length });
    const next = [...have, ...chunk.bytes];
    stored.set(chunk.index, next);
    return HttpResponse.json({ received_bytes: next.length });
  };
  server.use(
    http.post(`${ROUTE}/begin`, async ({ request }) => {
      wire.begin.push(await request.json());
      return (
        options.begin?.() ??
        HttpResponse.json({
          upload_id: `up-${wire.begin.length}`,
          chunk_bytes: options.chunkBytes ?? 4,
          max_total_bytes: 1_000_000,
        })
      );
    }),
    http.post(`${ROUTE}/chunk`, async ({ request }) => {
      const query = new URL(request.url).searchParams;
      const chunk: Chunk = {
        index: Number(query.get("index")),
        offset: Number(query.get("offset")),
        bytes: Array.from(new Uint8Array(await request.arrayBuffer())),
      };
      wire.chunkIds.push(query.get("upload_id"));
      expect(request.headers.get("content-type")).toBe(
        "application/octet-stream",
      );
      request.signal.addEventListener("abort", () => {
        wire.droppedRequests += 1;
      });
      wire.chunks.push(chunk);
      return (
        (await options.chunk?.(wire.chunks.length, chunk, apply)) ??
        apply(chunk)
      );
    }),
    http.post(`${ROUTE}/commit`, async ({ request }) => {
      wire.commits.push(await request.json());
      return options.commit?.() ?? HttpResponse.json({ ok: true, files: 1 });
    }),
    http.post(`${ROUTE}/abort`, async ({ request }) => {
      wire.aborts.push(await request.json());
      return HttpResponse.json({ ok: true });
    }),
  );
  return { wire, stored };
}

function file(
  name: string,
  content: string,
  extra: { type?: string; relativePath?: string } = {},
) {
  const created = new File([content], name, { type: extra.type ?? "" });
  if (extra.relativePath)
    Object.defineProperty(created, "webkitRelativePath", {
      value: extra.relativePath,
    });
  return created;
}

const bytes = (text: string) => Array.from(new TextEncoder().encode(text));

const FAST_RETRIES = [1, 1, 1];

function renderUpload(
  options: {
    retryDelaysMs?: readonly number[];
    shippedDelays?: boolean;
    store?: RecordedStore;
  } = {},
) {
  const store = options.store ?? setUpStore();
  const history: FileUploadState[] = [];
  const view = renderHook(
    () => {
      const upload = useFileUpload(
        TARGET,
        options.shippedDelays
          ? undefined
          : { retryDelaysMs: options.retryDelaysMs ?? FAST_RETRIES },
      );
      history.push(upload.state);
      return upload;
    },
    {
      wrapper: options.store
        ? recordedWrapper(options.store)
        : ({ children }: PropsWithChildren) => (
            <Provider store={store}>{children}</Provider>
          ),
    },
  );
  return { ...view, history, store };
}

const retry = (view: ReturnType<typeof renderUpload>) =>
  asyncAct(async () => {
    await view.result.current.retry();
  });

async function upload(
  view: ReturnType<typeof renderUpload>,
  files: File[],
): Promise<void> {
  await asyncAct(async () => {
    await view.result.current.start(files);
  });
}

describe("useFileUpload chunking", () => {
  it("sends every file in the engine's chunk size and order, byte for byte, then commits", async () => {
    const { wire, stored } = fakeEngine();
    const view = renderUpload();
    await upload(view, [
      file("a.txt", "0123456789", { type: "text/plain" }),
      file("b.bin", "xyz"),
    ]);

    expect(wire.begin).toEqual([
      {
        runtime_id: "runtime-a",
        tab_id: "tab-1",
        chooser_id: "chooser-1",
        files: [
          { name: "a.txt", size: 10, type: "text/plain" },
          { name: "b.bin", size: 3 },
        ],
      },
    ]);
    expect(wire.chunks).toEqual([
      { index: 0, offset: 0, bytes: bytes("0123") },
      { index: 0, offset: 4, bytes: bytes("4567") },
      { index: 0, offset: 8, bytes: bytes("89") },
      { index: 1, offset: 0, bytes: bytes("xyz") },
    ]);
    expect(wire.chunkIds).toEqual(["up-1", "up-1", "up-1", "up-1"]);
    expect(stored.get(0)).toEqual(bytes("0123456789"));
    expect(stored.get(1)).toEqual(bytes("xyz"));
    expect(wire.commits).toEqual([{ upload_id: "up-1" }]);
    expect(wire.aborts).toEqual([]);
    expect(view.result.current.state).toEqual({ phase: "done" });
  });

  it("follows the chunk size the engine names, not a built-in one", async () => {
    const { wire } = fakeEngine({ chunkBytes: 7 });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123456789")]);
    expect(wire.chunks.map((chunk) => chunk.bytes.length)).toEqual([7, 3]);
  });

  it("reports progress after every chunk, then committing, then done", async () => {
    const chunkGates = [gate(), gate(), gate(), gate()];
    const commitGate = gate();
    const { wire } = fakeEngine({
      chunk: async (call) => {
        await chunkGates[call - 1].opened;
        return undefined;
      },
      commit: async () => {
        await commitGate.opened;
        return HttpResponse.json({ ok: true, files: 2 });
      },
    });
    const view = renderUpload();
    const state = () => view.result.current.state;
    let finished: Promise<void> | undefined;
    syncAct(() => {
      finished = view.result.current.start([
        file("a.txt", "0123456789"),
        file("b.bin", "xyz"),
      ]);
    });

    await waitFor(() => expect(wire.chunks).toHaveLength(1));
    expect(state()).toEqual({
      phase: "uploading",
      sentBytes: 0,
      totalBytes: 13,
      fileCount: 2,
    });
    for (const [call, sent] of [4, 8, 10].entries()) {
      chunkGates[call].open();
      await waitFor(() =>
        expect(state()).toMatchObject({ phase: "uploading", sentBytes: sent }),
      );
    }
    chunkGates[3].open();
    await waitFor(() => expect(state()).toEqual({ phase: "committing" }));
    commitGate.open();
    await finished;
    await waitFor(() => expect(state()).toEqual({ phase: "done" }));
  });

  it("measures progress in whole percent, full for empty files", () => {
    const uploading = (sentBytes: number, totalBytes: number) =>
      fileUploadPercent({
        phase: "uploading",
        sentBytes,
        totalBytes,
        fileCount: 1,
      });
    expect(uploading(0, 13)).toBe(0);
    expect(uploading(4, 13)).toBe(30);
    expect(uploading(13, 13)).toBe(100);
    expect(uploading(0, 0)).toBe(100);
  });

  it("sends one empty chunk for an empty file so the engine has the file", async () => {
    const { wire, stored } = fakeEngine();
    const view = renderUpload();
    await upload(view, [file("empty.txt", ""), file("b.bin", "xyz")]);
    expect(wire.chunks).toEqual([
      { index: 0, offset: 0, bytes: [] },
      { index: 1, offset: 0, bytes: bytes("xyz") },
    ]);
    expect(stored.get(0)).toEqual([]);
    expect(view.result.current.state).toEqual({ phase: "done" });
  });

  it("names a picked folder's files by their path inside it", async () => {
    const { wire } = fakeEngine();
    const view = renderUpload();
    await upload(view, [
      file("a.txt", "a", { relativePath: "photos/2024/a.txt" }),
    ]);
    expect(wire.begin).toMatchObject([
      {
        files: [{ name: "a.txt", size: 1, relative_path: "photos/2024/a.txt" }],
      },
    ]);
  });

  it("ignores a second start while one runs, and an empty pick", async () => {
    const { wire } = fakeEngine({
      chunk: async (call) => {
        if (call === 1) await delay(40);
        return undefined;
      },
    });
    const view = renderUpload();
    await asyncAct(async () => {
      const first = view.result.current.start([file("a.txt", "0123")]);
      await view.result.current.start([file("b.txt", "zzzz")]);
      await view.result.current.start([]);
      await first;
    });
    expect(wire.begin).toHaveLength(1);
    expect(wire.chunks).toHaveLength(1);
  });
});

describe("useFileUpload resume and retry", () => {
  it("resumes at the engine's offset when a reply is lost after the chunk was applied", async () => {
    const { wire, stored } = fakeEngine({
      chunk: (call, chunk, apply) => {
        if (call !== 2) return undefined;
        apply(chunk);
        return HttpResponse.error();
      },
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123456789")]);

    expect(wire.chunks.map(({ offset }) => offset)).toEqual([0, 4, 4, 8]);
    expect(stored.get(0)).toEqual(bytes("0123456789"));
    expect(wire.commits).toEqual([{ upload_id: "up-1" }]);
    expect(view.result.current.state).toEqual({ phase: "done" });
  });

  it("retries a chunk after a transient server failure", async () => {
    const { wire, stored } = fakeEngine({
      chunk: (call) =>
        call === 1
          ? HttpResponse.json({ detail: "busy" }, { status: 503 })
          : undefined,
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(wire.chunks).toHaveLength(2);
    expect(stored.get(0)).toEqual(bytes("0123"));
    expect(view.result.current.state).toEqual({ phase: "done" });
  });

  it("gives up after the last scheduled retry, four attempts in all, and releases the staged upload", async () => {
    const { wire } = fakeEngine({ chunk: () => HttpResponse.error() });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(wire.chunks).toHaveLength(4);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "failed",
    });
    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
    expect(wire.commits).toEqual([]);
  });

  it("does not retry a refusal that will not change", async () => {
    const { wire } = fakeEngine({
      chunk: () => refusal(404, "not_found"),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(wire.chunks).toHaveLength(1);
    expect(view.result.current.state).toEqual({ phase: "gone" });
  });

  it("fails when the engine keeps asking for the offset it just refused", async () => {
    const { wire } = fakeEngine({
      chunk: () => refusal(409, "bad_offset", { expected_offset: 0 }),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(wire.chunks).toHaveLength(1);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "failed",
    });
    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
  });

  it("fails when the engine keeps moving the offset around", async () => {
    let flip = 0;
    const { wire } = fakeEngine({
      chunk: () => refusal(409, "bad_offset", { expected_offset: ++flip % 2 }),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "01234567")]);
    expect(wire.chunks.length).toBeLessThanOrEqual(6);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "failed",
    });
  });

  it.each([
    ["no progress", { received_bytes: 0 }],
    ["more bytes than the file has", { received_bytes: 99 }],
    ["a fractional count", { received_bytes: 1.5 }],
  ])("fails on a reply with %s", async (_label, reply) => {
    const { wire } = fakeEngine({ chunk: () => HttpResponse.json(reply) });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "failed",
    });
    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
  });

  it("fails when the engine names no usable chunk size", async () => {
    const { wire } = fakeEngine({ chunkBytes: 0 });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(wire.chunks).toEqual([]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "failed",
    });
    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
  });
});

describe("useFileUpload failures", () => {
  it("names a begin too large for one request apart from the quota", async () => {
    const { wire } = fakeEngine({
      begin: () => refusal(413, "invalid_request"),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "request_too_large",
    });
    expect(fileUploadFailureMessage("request_too_large")).toBe(
      "Too many files or file paths are too long for one upload",
    );
    expect(wire.chunks).toEqual([]);
  });

  it("reports a quota refusal without sending anything", async () => {
    const { wire } = fakeEngine({
      begin: () => refusal(413, "quota_exceeded"),
    });
    const view = renderUpload();
    await upload(view, [file("big.bin", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "quota",
    });
    expect(wire.chunks).toEqual([]);
    expect(wire.aborts).toEqual([]);
  });

  it("refuses more files than the engine accepts before asking it", async () => {
    const { wire } = fakeEngine();
    const view = renderUpload();
    const many = Array.from({ length: MAX_UPLOAD_FILES + 1 }, (_, index) =>
      file(`f${index}.txt`, "x"),
    );
    await upload(view, many);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "too_many",
    });
    expect(wire.begin).toEqual([]);
  });

  it("treats a chooser that is already gone as nothing to report", async () => {
    fakeEngine({ begin: () => refusal(409, "stale_prompt") });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({ phase: "gone" });
  });

  it("reports a page field that disappeared before the commit, and releases the upload", async () => {
    const { wire } = fakeEngine({
      commit: () => refusal(410, "upload_target_gone"),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "target_gone",
    });
    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
  });

  it("reports an incomplete upload", async () => {
    fakeEngine({ commit: () => refusal(409, "upload_incomplete") });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "incomplete",
    });
  });

  it("keeps the staged files for a retry when the commit's outcome is unknown", async () => {
    const { wire } = fakeEngine({ commit: () => HttpResponse.error() });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "unconfirmed",
    });
    expect(wire.aborts).toEqual([]);
  });

  it("can start again after a failure", async () => {
    let calls = 0;
    const { wire } = fakeEngine({
      begin: () =>
        ++calls === 1
          ? refusal(413, "quota_exceeded")
          : HttpResponse.json({
              upload_id: "up-1",
              chunk_bytes: 4,
              max_total_bytes: 10,
            }),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toMatchObject({ phase: "failed" });
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({ phase: "done" });
    expect(wire.begin).toHaveLength(2);
  });

  it("has fixed copy for every failure that never carries engine text", () => {
    for (const reason of [
      "quota",
      "request_too_large",
      "too_many",
      "target_gone",
      "incomplete",
      "busy",
      "unconfirmed",
      "unavailable",
      "failed",
    ] as const) {
      expect(fileUploadFailureMessage(reason)).toMatch(/^[A-Z][^/\\]+[.]?$/);
    }
  });
});

describe("useFileUpload commit refused because the tab is busy", () => {
  const busy = () =>
    HttpResponse.json(
      {
        detail: "this tab is busy with the agent",
        code: "tab_busy",
        holder: "agent",
      },
      { status: 409 },
    );
  const busyTimes = (times: number) => {
    let calls = 0;
    return () =>
      ++calls <= times ? busy() : HttpResponse.json({ ok: true, files: 1 });
  };
  it("keeps the staged files and lets the user retry just the commit", async () => {
    const { wire } = fakeEngine({ commit: busyTimes(1) });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "busy",
    });
    expect(wire.aborts).toEqual([]);

    await retry(view);

    expect(view.result.current.state).toEqual({ phase: "done" });
    expect(wire.begin).toHaveLength(1);
    expect(wire.chunks).toHaveLength(1);
    expect(wire.commits).toEqual([
      { upload_id: "up-1" },
      { upload_id: "up-1" },
    ]);
    expect(wire.aborts).toEqual([]);
  });

  it("stays retryable for as long as the tab stays busy", async () => {
    const { wire } = fakeEngine({ commit: busyTimes(2) });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    await retry(view);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "busy",
    });
    await retry(view);
    expect(view.result.current.state).toEqual({ phase: "done" });
    expect(wire.commits).toHaveLength(3);
    expect(wire.aborts).toEqual([]);
  });

  it("releases the staged files when the user cancels instead", async () => {
    const { wire } = fakeEngine({ commit: busyTimes(1) });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);

    await asyncAct(async () => {
      await view.result.current.abort();
    });
    await retry(view);

    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
    expect(view.result.current.state).toEqual({ phase: "idle" });
    expect(wire.commits).toHaveLength(1);
  });

  it("releases the staged files when the component goes away", async () => {
    const { wire } = fakeEngine({ commit: busyTimes(1) });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);

    view.unmount();

    await waitFor(() => expect(wire.aborts).toEqual([{ upload_id: "up-1" }]));
  });

  it("releases the staged files when the user picks other files, and uploads those", async () => {
    const { wire } = fakeEngine({ commit: busyTimes(1) });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);

    await upload(view, [file("b.txt", "4567")]);

    expect(view.result.current.state).toEqual({ phase: "done" });
    expect(wire.begin).toHaveLength(2);
    await waitFor(() => expect(wire.aborts).toEqual([{ upload_id: "up-1" }]));
    expect(wire.chunkIds).toEqual(["up-1", "up-2"]);
    expect(wire.commits).toEqual([
      { upload_id: "up-1" },
      { upload_id: "up-2" },
    ]);
  });

  it("releases the upload when the user cancels while the commit is in flight and the commit is then refused", async () => {
    const commitGate = gate();
    const { wire } = fakeEngine({
      commit: async () => {
        await commitGate.opened;
        return busy();
      },
    });
    const view = renderUpload();
    let finished: Promise<void> | undefined;
    syncAct(() => {
      finished = view.result.current.start([file("a.txt", "0123")]);
    });
    await waitFor(() => expect(wire.commits).toHaveLength(1));
    await asyncAct(async () => {
      await view.result.current.abort();
    });
    expect(wire.aborts).toEqual([]);

    commitGate.open();
    await asyncAct(async () => {
      await finished;
    });

    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
    expect(view.result.current.state).toEqual({ phase: "idle" });
    await retry(view);
    expect(wire.commits).toHaveLength(1);
  });

  it("treats a busy refusal anywhere but the commit as an ordinary failure with nothing to retry", async () => {
    const { wire } = fakeEngine({ begin: busy });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "failed",
    });
    await retry(view);
    expect(wire.commits).toEqual([]);
  });

  it("has nothing to retry when no commit is waiting, or after a failure that was not a commit", async () => {
    const { wire } = fakeEngine({ chunk: () => HttpResponse.error() });
    const view = renderUpload();
    await retry(view);
    expect(wire.commits).toEqual([]);

    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "failed",
    });
    await retry(view);
    expect(wire.commits).toEqual([]);
  });
});

describe("useFileUpload commit with an unknown outcome", () => {
  const badGateway = () =>
    HttpResponse.json(
      {
        detail: "the browser did not confirm the files; they may have been set",
        code: "invalid_request",
      },
      { status: 502 },
    );
  const lost = () => HttpResponse.error();
  const failsOnce = (failure: () => Response) => {
    let calls = 0;
    return () =>
      ++calls === 1 ? failure() : HttpResponse.json({ ok: true, files: 1 });
  };

  it.each([
    ["a bad gateway", badGateway],
    ["a lost connection", lost],
  ])(
    "keeps the staged files after %s and lets the user retry just the commit",
    async (_label, failure) => {
      const { wire } = fakeEngine({ commit: failsOnce(failure) });
      const view = renderUpload();
      await upload(view, [file("a.txt", "0123")]);
      expect(view.result.current.state).toEqual({
        phase: "failed",
        reason: "unconfirmed",
      });
      expect(wire.aborts).toEqual([]);

      await retry(view);

      expect(view.result.current.state).toEqual({ phase: "done" });
      expect(wire.begin).toHaveLength(1);
      expect(wire.chunks).toHaveLength(1);
      expect(wire.commits).toEqual([
        { upload_id: "up-1" },
        { upload_id: "up-1" },
      ]);
      expect(wire.aborts).toEqual([]);
    },
  );

  it("stays retryable for as long as the commit keeps failing without an answer", async () => {
    let calls = 0;
    const { wire } = fakeEngine({
      commit: () =>
        ++calls <= 2 ? lost() : HttpResponse.json({ ok: true, files: 1 }),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    await retry(view);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "unconfirmed",
    });
    await retry(view);
    expect(view.result.current.state).toEqual({ phase: "done" });
    expect(wire.commits).toHaveLength(3);
    expect(wire.aborts).toEqual([]);
  });

  it("releases the staged files when the user cancels instead", async () => {
    const { wire } = fakeEngine({ commit: badGateway });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);

    await asyncAct(async () => {
      await view.result.current.abort();
    });
    await retry(view);

    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
    expect(view.result.current.state).toEqual({ phase: "idle" });
    expect(wire.commits).toHaveLength(1);
  });

  it("releases the staged files when the component goes away", async () => {
    const { wire } = fakeEngine({ commit: lost });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);

    view.unmount();

    await waitFor(() => expect(wire.aborts).toEqual([{ upload_id: "up-1" }]));
  });

  it("releases the staged files when the user picks other files, and uploads those", async () => {
    const { wire } = fakeEngine({ commit: failsOnce(badGateway) });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);

    await upload(view, [file("b.txt", "4567")]);

    expect(view.result.current.state).toEqual({ phase: "done" });
    await waitFor(() => expect(wire.aborts).toEqual([{ upload_id: "up-1" }]));
    expect(wire.chunkIds).toEqual(["up-1", "up-2"]);
    expect(wire.commits).toEqual([
      { upload_id: "up-1" },
      { upload_id: "up-2" },
    ]);
  });

  it("counts a stale answer to the retried commit as done, since the first commit may have gone through", async () => {
    let calls = 0;
    const { wire } = fakeEngine({
      commit: () => (++calls === 1 ? lost() : refusal(409, "stale_prompt")),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);

    await retry(view);

    expect(view.result.current.state).toEqual({ phase: "done" });
    expect(wire.commits).toHaveLength(2);
    expect(wire.aborts).toEqual([]);
  });

  it("still reports a chooser that went away when a stale answer follows a refusal that is known not to have committed", async () => {
    let calls = 0;
    fakeEngine({
      commit: () =>
        ++calls === 1
          ? HttpResponse.json(
              { detail: "busy", code: "tab_busy", holder: "agent" },
              { status: 409 },
            )
          : refusal(409, "stale_prompt"),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);

    await retry(view);

    expect(view.result.current.state).toEqual({ phase: "gone" });
  });

  it("does not park a refusal that is known not to have committed", async () => {
    const { wire } = fakeEngine({
      commit: () => refusal(409, "upload_incomplete"),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "incomplete",
    });
    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
    await retry(view);
    expect(wire.commits).toHaveLength(1);
  });

  it("reports a retried commit that finds the page field gone, and offers no further retry", async () => {
    let calls = 0;
    const { wire } = fakeEngine({
      commit: () =>
        ++calls === 1 ? lost() : refusal(410, "upload_target_gone"),
    });
    const view = renderUpload();
    await upload(view, [file("a.txt", "0123")]);
    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "unconfirmed",
    });

    await retry(view);

    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "target_gone",
    });
    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
    await retry(view);
    expect(wire.commits).toHaveLength(2);
  });
});

describe("useFileUpload chunk retries", () => {
  it("ships a short back-off between retries", () => {
    expect(CHUNK_RETRY_DELAYS_MS).toEqual([250, 1_000, 2_000]);
  });

  it("waits the scheduled delay before each retry of a chunk", async () => {
    const times: number[] = [];
    const { wire } = fakeEngine({
      chunk: (call) => {
        times.push(Date.now());
        return call <= 2 ? HttpResponse.error() : undefined;
      },
    });
    const view = renderUpload({ retryDelaysMs: [60, 120, 0] });
    await upload(view, [file("a.txt", "0123")]);

    expect(wire.chunks).toHaveLength(3);
    expect(times[1] - times[0]).toBeGreaterThanOrEqual(55);
    expect(times[2] - times[1]).toBeGreaterThanOrEqual(115);
    expect(view.result.current.state).toEqual({ phase: "done" });
  });

  it("uses the shipped schedule when none is given", async () => {
    const times: number[] = [];
    fakeEngine({
      chunk: (call) => {
        times.push(Date.now());
        return call === 1 ? HttpResponse.error() : undefined;
      },
    });
    const view = renderUpload({ shippedDelays: true });
    await upload(view, [file("a.txt", "0123")]);

    expect(times[1] - times[0]).toBeGreaterThanOrEqual(240);
    expect(view.result.current.state).toEqual({ phase: "done" });
  }, 15_000);

  it("stops waiting at once when the user cancels during a back-off, and releases the upload", async () => {
    const { wire } = fakeEngine({ chunk: () => HttpResponse.error() });
    const view = renderUpload({ retryDelaysMs: [30_000] });
    let finished: Promise<void> | undefined;
    syncAct(() => {
      finished = view.result.current.start([file("a.txt", "0123")]);
    });
    await waitFor(() => expect(wire.chunks).toHaveLength(1));

    await asyncAct(async () => {
      await view.result.current.abort();
    });
    await asyncAct(async () => {
      await finished;
    });

    expect(view.result.current.state).toEqual({ phase: "idle" });
    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
    expect(wire.chunks).toHaveLength(1);
  });

  it("leaves nothing behind when the component goes away during a back-off", async () => {
    const { wire } = fakeEngine({ chunk: () => HttpResponse.error() });
    const view = renderUpload({ retryDelaysMs: [30_000] });
    syncAct(() => {
      void view.result.current.start([file("a.txt", "0123")]);
    });
    await waitFor(() => expect(wire.chunks).toHaveLength(1));
    await new Promise((resolve) => setTimeout(resolve, 50));

    view.unmount();

    await waitFor(() => expect(wire.aborts).toEqual([{ upload_id: "up-1" }]));
    await new Promise((resolve) => setTimeout(resolve, 60));
    expect(wire.chunks).toHaveLength(1);
  });

  it("gives the resync budget back after every successful chunk, so lost replies spread over a long file do not fail it", async () => {
    const lostReplies = new Set([2, 5, 8, 11]);
    const content = "0123456789abcdefghijklmnopqrstuvwxyz";
    const { wire, stored } = fakeEngine({
      chunk: (call, chunk, apply) => {
        if (!lostReplies.has(call)) return undefined;
        apply(chunk);
        return HttpResponse.error();
      },
    });
    const view = renderUpload();
    await upload(view, [file("long.bin", content)]);

    expect(view.result.current.state).toEqual({ phase: "done" });
    expect(stored.get(0)).toEqual(bytes(content));
    expect(wire.chunks).toHaveLength(13);
    expect(wire.aborts).toEqual([]);
  });
});

describe("useFileUpload privacy of the file names", () => {
  const NAME = "tax-return-2024-secret.pdf";
  const FOLDER = "private-folder";

  it("sends the names to the engine but never lets them into a dispatched action or the store", async () => {
    const { wire } = fakeEngine();
    const { store, actions } = recordingStore();
    const view = renderUpload({ store });

    await upload(view, [
      file(NAME, "0123", { relativePath: `${FOLDER}/${NAME}` }),
    ]);

    expect(view.result.current.state).toEqual({ phase: "done" });
    expect(wire.begin).toMatchObject([
      { files: [{ name: NAME, relative_path: `${FOLDER}/${NAME}` }] },
    ]);
    expect(mentioning(actions, NAME, FOLDER)).toEqual([]);
    expect(JSON.stringify(store.getState())).not.toContain("secret.pdf");
  });

  it("begins through the engine address and authorization header every other browser request uses", async () => {
    fakeEngine();
    const seen: { url: string; authorization: string | null }[] = [];
    server.use(
      http.post(`${ROUTE}/begin`, ({ request }) => {
        seen.push({
          url: request.url,
          authorization: request.headers.get("authorization"),
        });
        return HttpResponse.json({
          upload_id: "up-1",
          chunk_bytes: 4,
          max_total_bytes: 10,
        });
      }),
    );
    const { store } = recordingStore({ apiKey: "key-123", lspPort: 8123 });
    const view = renderUpload({ store });

    await upload(view, [file("a.txt", "0123")]);

    expect(seen).toEqual([
      {
        url: "http://127.0.0.1:8123/v1/browser/project/uploads/begin",
        authorization: "Bearer key-123",
      },
    ]);
  });

  it("fails, releasing nothing, when begin names no upload", async () => {
    const { wire } = fakeEngine({
      begin: () => HttpResponse.json({ chunk_bytes: 4, max_total_bytes: 10 }),
    });
    const view = renderUpload();

    await upload(view, [file("a.txt", "0123")]);

    expect(view.result.current.state).toEqual({
      phase: "failed",
      reason: "failed",
    });
    expect(wire.chunks).toEqual([]);
    expect(wire.aborts).toEqual([]);
  });
});

describe("useFileUpload abort", () => {
  it("stops sending, cancels the open request and releases the staged upload", async () => {
    const { wire } = fakeEngine({
      chunk: async (call) => {
        if (call === 2) await delay("infinite");
        return undefined;
      },
    });
    const view = renderUpload();
    let finished: Promise<void> | undefined;
    syncAct(() => {
      finished = view.result.current.start([file("a.txt", "0123456789")]);
    });
    await waitFor(() => expect(wire.chunks).toHaveLength(2));

    await asyncAct(async () => {
      await view.result.current.abort();
    });
    await finished;

    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
    await waitFor(() => expect(wire.droppedRequests).toBe(1));
    expect(view.result.current.state).toEqual({ phase: "idle" });
    expect(wire.chunks).toHaveLength(2);
    expect(wire.commits).toEqual([]);
  });

  it("releases the staged upload when the component unmounts mid-upload", async () => {
    const { wire } = fakeEngine({
      chunk: async (call) => {
        if (call === 2) await delay("infinite");
        return undefined;
      },
    });
    const view = renderUpload();
    syncAct(() => {
      void view.result.current.start([file("a.txt", "0123456789")]);
    });
    await waitFor(() => expect(wire.chunks).toHaveLength(2));

    view.unmount();

    await waitFor(() => expect(wire.aborts).toEqual([{ upload_id: "up-1" }]));
    await waitFor(() => expect(wire.droppedRequests).toBe(1));
    expect(wire.commits).toEqual([]);
  });

  it("releases an upload the engine created after the user already cancelled", async () => {
    const beginGate = gate();
    const { wire } = fakeEngine({
      begin: async () => {
        await beginGate.opened;
        return HttpResponse.json({
          upload_id: "up-1",
          chunk_bytes: 4,
          max_total_bytes: 10,
        });
      },
    });
    const view = renderUpload();
    let finished: Promise<void> | undefined;
    syncAct(() => {
      finished = view.result.current.start([file("a.txt", "0123")]);
    });
    await waitFor(() => expect(wire.begin).toHaveLength(1));
    await asyncAct(async () => {
      await view.result.current.abort();
    });
    expect(wire.aborts).toEqual([]);

    beginGate.open();
    await asyncAct(async () => {
      await finished;
    });

    expect(wire.chunks).toEqual([]);
    expect(wire.aborts).toEqual([{ upload_id: "up-1" }]);
    expect(view.result.current.state).toEqual({ phase: "idle" });
  });

  it("leaves the staged files alone once the commit has started", async () => {
    const commitGate = gate();
    const { wire } = fakeEngine({
      commit: async () => {
        await commitGate.opened;
        return HttpResponse.json({ ok: true, files: 1 });
      },
    });
    const view = renderUpload();
    let finished: Promise<void> | undefined;
    syncAct(() => {
      finished = view.result.current.start([file("a.txt", "0123")]);
    });
    await waitFor(() => expect(wire.commits).toHaveLength(1));
    await asyncAct(async () => {
      await view.result.current.abort();
    });
    commitGate.open();
    await asyncAct(async () => {
      await finished;
    });

    expect(wire.aborts).toEqual([]);
    expect(view.result.current.state).toEqual({ phase: "idle" });
  });

  it("does nothing when nothing is running", async () => {
    const { wire } = fakeEngine();
    const view = renderUpload();
    await asyncAct(async () => {
      await view.result.current.abort();
    });
    expect(wire.aborts).toEqual([]);
    view.unmount();
    expect(wire.aborts).toEqual([]);
  });
});
