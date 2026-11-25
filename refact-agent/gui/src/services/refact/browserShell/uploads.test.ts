import { http, HttpResponse } from "msw";
import { describe, expect, it } from "vitest";
import { setUpStore } from "../../../app/store";
import { server } from "../../../utils/mockServer";
import { expectedUploadOffset, uploadsApi } from "./uploads";

type SeenChunk = {
  method: string;
  query: Record<string, string>;
  contentType: string | null;
  bytes: number[];
};

function chunkRoute(reply: () => Response | Promise<Response>) {
  const seen: SeenChunk[] = [];
  server.use(
    http.post("*/v1/browser/project/uploads/chunk", async ({ request }) => {
      const url = new URL(request.url);
      seen.push({
        method: request.method,
        query: Object.fromEntries(url.searchParams),
        contentType: request.headers.get("content-type"),
        bytes: Array.from(new Uint8Array(await request.arrayBuffer())),
      });
      return reply();
    }),
  );
  return seen;
}

describe("uploads chunk transport", () => {
  it("sends the raw bytes as octet-stream with the ids in the query, never JSON", async () => {
    const seen = chunkRoute(() => HttpResponse.json({ received_bytes: 7 }));
    const store = setUpStore();
    const file = new File([new Uint8Array([1, 2, 3, 4, 5, 6, 7])], "a.bin");

    const reply = await store
      .dispatch(
        uploadsApi.endpoints.uploadChunk.initiate(
          {
            upload_id: "up-1",
            index: 2,
            offset: 4,
            body: file.slice(0, 7, "application/octet-stream"),
          },
          { track: false },
        ),
      )
      .unwrap();

    expect(reply).toEqual({ received_bytes: 7 });
    expect(seen).toEqual([
      {
        method: "POST",
        query: { upload_id: "up-1", index: "2", offset: "4" },
        contentType: "application/octet-stream",
        bytes: [1, 2, 3, 4, 5, 6, 7],
      },
    ]);
  });

  it("sends an empty chunk as an empty body", async () => {
    const seen = chunkRoute(() => HttpResponse.json({ received_bytes: 0 }));
    const store = setUpStore();

    await store
      .dispatch(
        uploadsApi.endpoints.uploadChunk.initiate(
          {
            upload_id: "up-1",
            index: 0,
            offset: 0,
            body: new Blob([], { type: "application/octet-stream" }),
          },
          { track: false },
        ),
      )
      .unwrap();

    expect(seen[0].bytes).toEqual([]);
    expect(seen[0].contentType).toBe("application/octet-stream");
  });

  it("keeps chunk payloads out of the store", async () => {
    chunkRoute(() => HttpResponse.json({ received_bytes: 3 }));
    const store = setUpStore();

    await store
      .dispatch(
        uploadsApi.endpoints.uploadChunk.initiate(
          {
            upload_id: "up-1",
            index: 0,
            offset: 0,
            body: new Blob([new Uint8Array([9, 9, 9])]),
          },
          { track: false },
        ),
      )
      .unwrap();

    expect(JSON.stringify(store.getState().browserShellApi)).not.toContain(
      "up-1",
    );
  });
});

describe("expectedUploadOffset", () => {
  const refusal = (data: unknown, status = 409) => ({ status, data });

  it("reads the engine's expected offset from a bad_offset refusal", () => {
    expect(
      expectedUploadOffset(
        refusal({
          detail: "bad offset",
          code: "bad_offset",
          expected_offset: 8,
        }),
      ),
    ).toBe(8);
    expect(
      expectedUploadOffset(
        refusal({
          detail: "bad offset",
          code: "bad_offset",
          expected_offset: 0,
        }),
      ),
    ).toBe(0);
  });

  it.each([
    ["another 409 code", refusal({ code: "stale_prompt", expected_offset: 8 })],
    ["a missing offset", refusal({ code: "bad_offset" })],
    ["a negative offset", refusal({ code: "bad_offset", expected_offset: -1 })],
    [
      "a fractional offset",
      refusal({ code: "bad_offset", expected_offset: 1.5 }),
    ],
    ["a string offset", refusal({ code: "bad_offset", expected_offset: "8" })],
    ["a transport failure", { status: "FETCH_ERROR", error: "x" }],
    ["no error object", undefined],
  ])("rejects %s", (_label, error) => {
    expect(expectedUploadOffset(error)).toBeNull();
  });
});
