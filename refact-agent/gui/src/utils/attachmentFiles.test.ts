import { afterEach, describe, expect, it, vi } from "vitest";
import {
  attachmentFileError,
  createDraftAttachment,
  createComposerContext,
  MAX_ATTACHMENT_FILE_SIZE,
  messageNeedsFile,
  stageMessageAttachments,
} from "./attachmentFiles";

const path = `attachment-${"a".repeat(64)}.bin`;
const config = { host: "ide" as const, lspPort: 8080 };
function engine() {
  const chunks: { url: URL; data: Blob; headers: Headers }[] = [];
  const fetch = vi.fn((input: string, init: RequestInit) => {
    const url = new URL(input);
    const data = init.body as Blob;
    chunks.push({ url, data, headers: new Headers(init.headers) });
    const q = url.searchParams;
    const next = Number(q.get("offset")) + data.size;
    return Promise.resolve(
      Response.json(
        next === Number(q.get("total"))
          ? { path, name: q.get("name"), mime: q.get("mime"), bytes: next }
          : { offset: next },
      ),
    );
  });
  vi.stubGlobal("fetch", fetch);
  return chunks;
}
function readText(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result));
    reader.onerror = reject;
    reader.readAsText(blob);
  });
}

describe("chat attachment staging", () => {
  afterEach(() => vi.unstubAllGlobals());
  it("uploads raw, sequential chunks to the authenticated engine and keeps only receipts in commands", async () => {
    const chunks = engine();
    const size = 4 * 1024 * 1024;
    const file = createDraftAttachment(
      new File([new Uint8Array(size + 2)], "space & ?.bin"),
    );
    const result = await stageMessageAttachments(
      "chat id",
      "",
      [file],
      { upload_model: "test/model" },
      config,
      "local-key",
      () => true,
    );
    expect(chunks.map((x) => x.data.size)).toEqual([size, 2]);
    expect(chunks.map((x) => x.url.searchParams.get("offset"))).toEqual([
      "0",
      String(size),
    ]);
    expect(
      new Set(chunks.map((x) => x.url.searchParams.get("upload_id"))).size,
    ).toBe(1);
    expect(chunks[0].url.pathname).toBe("/v1/chats/chat%20id/attachments");
    expect(chunks[0].headers.get("Authorization")).toBe("Bearer local-key");
    expect(chunks[0].headers.get("Content-Type")).toBe(
      "application/octet-stream",
    );
    expect(result).toEqual({
      content: "",
      attachments: [
        {
          name: file.name,
          mime: "application/octet-stream",
          type: "attachment",
          bytes: size + 2,
          path,
        },
      ],
    });
  });
  it("retains the original, stages its derivative separately, and applies a decision only to supported images", async () => {
    const chunks = engine();
    const file = createDraftAttachment(
      new File(["original"], "source.bmp", { type: "image/bmp" }),
      new File(["edit"], "result.png", { type: "image/png" }),
    );
    const empty = createDraftAttachment(new File([], "empty"));
    const result = await stageMessageAttachments(
      "chat",
      "hello",
      [file, empty],
      { link_only: true },
      config,
      undefined,
      () => true,
    );
    expect(await Promise.all(chunks.map((x) => readText(x.data)))).toEqual([
      "original",
      "edit",
      "",
    ]);
    expect(result.attachments[0]).toMatchObject({
      name: "source.bmp",
      edited: { name: "result.png", mime: "image/png" },
      link_only: true,
    });
    expect(result.attachments[1]).not.toHaveProperty("link_only");
    expect(chunks[2].url.searchParams.get("total")).toBe("0");
  });
  it("spills untrimmed Unicode text even when there are no other files", async () => {
    const text = `  ${"🌱".repeat(65000)}  `;
    expect(messageNeedsFile("🌱".repeat(64000))).toBe(false);
    const chunks = engine();
    const result = await stageMessageAttachments(
      "chat",
      text,
      [],
      undefined,
      config,
      undefined,
      () => true,
    );
    expect(result).toEqual({
      content: "",
      attachments: [
        {
          type: "attachment",
          as_message: true,
          name: "message.txt",
          mime: "text/plain",
          path,
          bytes: new TextEncoder().encode(text).length,
        },
      ],
    });
    expect(await readText(chunks[0].data)).toBe(text);
  });
  it("stages 50 selected files plus generated context and the unmodified message", async () => {
    const chunks = engine();
    const text = `  ${"x".repeat(65_000)}  `;
    const files = Array.from({ length: 50 }, (_, index) =>
      createDraftAttachment(new File([String(index)], `note-${index}.txt`)),
    );
    const context = createComposerContext("selection");
    const stage = (extra: typeof files) =>
      stageMessageAttachments(
        "chat",
        text,
        [...files, ...extra],
        undefined,
        config,
        undefined,
        () => true,
      );
    await expect(stage([context, context])).rejects.toThrow(/50 files/);
    expect(chunks).toHaveLength(0);
    const result = await stage([context]);
    expect(result.content).toBe("");
    expect(result.attachments.slice(0, 50).map((file) => file.name)).toEqual(
      files.map((file) => file.name),
    );
    expect(result.attachments.slice(50)).toEqual([
      expect.objectContaining({
        name: "composer-context.md",
        as_context: true,
      }),
      expect.objectContaining({ name: "message.txt", as_message: true }),
    ]);
    expect(await readText(chunks[50].data)).toBe("selection");
    expect(await readText(chunks[51].data)).toBe(text);
  });
  it("never continues on a bad offset, path, or stale connection", async () => {
    const file = createDraftAttachment(
      new File([new Uint8Array(5 * 1024 * 1024)], "doc"),
    );
    const fetch = vi.fn(() => Promise.resolve(Response.json({ offset: 2 })));
    vi.stubGlobal("fetch", fetch);
    const stage = (current: boolean) =>
      stageMessageAttachments(
        "chat",
        "",
        [file],
        undefined,
        config,
        undefined,
        () => current,
      );
    await expect(stage(false)).rejects.toThrow(/connection/);
    expect(fetch).not.toHaveBeenCalled();
    await expect(stage(true)).rejects.toThrow(/offset/);
    expect(fetch).toHaveBeenCalledOnce();
    fetch.mockImplementation(() =>
      Promise.resolve(
        Response.json({
          name: "bad",
          bytes: 0,
          path: "../outside",
          mime: "text/plain",
        }),
      ),
    );
    await expect(
      stageMessageAttachments(
        "chat",
        "",
        [createDraftAttachment(new File([], "bad"))],
        undefined,
        config,
        undefined,
        () => true,
      ),
    ).rejects.toThrow(/receipt/);
    expect(
      attachmentFileError({
        name: "too-large",
        size: MAX_ATTACHMENT_FILE_SIZE + 1,
      } as File),
    ).toMatch(/512 MiB/);
    await expect(
      stageMessageAttachments(
        "chat",
        "",
        Array.from({ length: 51 }, () => file),
        undefined,
        config,
        undefined,
        () => true,
      ),
    ).rejects.toThrow(/50 files/);
  });
});
