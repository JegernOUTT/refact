import { readFileSync } from "node:fs";
import { afterEach, describe, expect, test, vi } from "vitest";
import { act as testingAct, waitFor, within } from "@testing-library/react";
import type { act as domAct } from "react-dom/test-utils";
import { provideSessionPermissions } from "../../features/Auth/AuthGate/authPermissions";
import { setApiKey } from "../../features/Config/configSlice";
import { render, screen } from "../../utils/test-utils";
import { createDraftAttachment } from "../../utils/attachmentFiles";
import {
  decodeChatAttachment,
  type ChatAttachment,
} from "../../services/refact/types";
import { UserInput } from "./UserInput";
import { ChatAttachmentCard, DraftAttachmentCard } from "./ChatAttachmentCard";
import {
  previewFormat,
  readAttachmentBytes,
  TEXT_PREVIEW_BYTES,
} from "./attachmentPreview";
import { workbookExcerpt } from "./attachmentWorkbook";

const act = testingAct as typeof domAct;
const html = "<b>Not rendered as HTML</b>";
const file: ChatAttachment = {
  type: "attachment",
  name: "index.html",
  mime: "text/html",
  bytes: html.length,
  path: `attachment-${"a".repeat(64)}.html`,
};
const part = (item: unknown) => ({
  m_type: "attachment",
  m_content: JSON.stringify(item),
});
const fetchMock = vi.fn<typeof fetch>();
afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  fetchMock.mockReset();
});

const image: ChatAttachment = {
  ...file,
  name: "screenshot.png",
  path: `attachment-${"b".repeat(64)}.png`,
  mime: "image/png",
  bytes: 4,
};
const engine = {
  host: "web" as const,
  lspPort: 0,
  lspUrl: "https://engine.test",
  apiKey: "fixture",
  themeProps: {},
};

function showAttachments(visible = true) {
  const observers = new Set<(value: boolean) => void>();
  vi.stubGlobal(
    "IntersectionObserver",
    class {
      constructor(private readonly callback: IntersectionObserverCallback) {}
      notify?: (value: boolean) => void;
      observe(target: Element) {
        this.notify = (isIntersecting) =>
          this.callback(
            [{ target, isIntersecting } as IntersectionObserverEntry],
            this as unknown as IntersectionObserver,
          );
        observers.add(this.notify);
        this.notify(visible);
      }
      disconnect() {
        if (this.notify) observers.delete(this.notify);
      }
    },
  );
  return (value: boolean) =>
    act(() => observers.forEach((notify) => notify(value)));
}

describe("sent attachment previews", () => {
  test("does not fetch offscreen and cancels a pending request when scrolled away", () => {
    const visible = showAttachments(false);
    vi.stubGlobal(
      "fetch",
      fetchMock.mockImplementation(() => new Promise(() => undefined)),
    );
    render(<UserInput chatId="chat">{[part(image)]}</UserInput>, {
      preloadedState: { config: engine },
    });
    expect(fetchMock).not.toHaveBeenCalled();
    visible(true);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const signal = fetchMock.mock.calls[0][1]?.signal;
    expect(signal?.aborted).toBe(false);
    visible(false);
    expect(signal?.aborted).toBe(true);
  });

  test("loads the edited screenshot only, clearing it on account, key and session changes", async () => {
    showAttachments();
    vi.stubGlobal(
      "fetch",
      fetchMock
        .mockResolvedValueOnce(new Response("edit"))
        .mockImplementation(() => new Promise(() => undefined)),
    );
    const create = vi
      .spyOn(URL, "createObjectURL")
      .mockReturnValue("blob:edit");
    const release = vi
      .spyOn(URL, "revokeObjectURL")
      .mockImplementation(() => undefined);
    const message = (
      <UserInput chatId="chat A">
        {[part({ ...file, edited: image })]}
      </UserInput>
    );
    const account = (id: string) =>
      provideSessionPermissions(
        {
          mode: "on",
          caller: {
            kind: "account",
            account: { id, username: id, role: "user" },
          },
        },
        message,
      );
    const view = render(account("first"), {
      preloadedState: { config: engine },
    });
    const trigger = screen.getByRole("button", { name: "Preview index.html" });
    await waitFor(() =>
      expect(trigger.querySelector("img")).toHaveAttribute("src", "blob:edit"),
    );
    expect(trigger).toHaveTextContent(file.name);
    expect(create.mock.calls[0][0]).toMatchObject({
      type: image.mime,
      size: image.bytes,
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenCalledWith(
      `https://engine.test/v1/chats/chat%20A/attachments/${image.path}`,
      expect.objectContaining({
        headers: { Authorization: "Bearer fixture" },
        redirect: "error",
        cache: "no-store",
      }),
    );
    view.rerender(account("second"));
    expect(release).toHaveBeenCalledWith("blob:edit");
    expect(view.container.querySelector("img")).toBeNull();
    const pending = fetchMock.mock.calls[1][1]?.signal;
    expect(pending?.aborted).toBe(false);
    act(() => {
      view.store.dispatch(setApiKey("other"));
    });
    expect(pending?.aborted).toBe(true);
    expect(fetchMock.mock.calls[2][1]?.headers).toEqual({
      Authorization: "Bearer other",
    });
    view.rerender(
      provideSessionPermissions(
        { mode: "on", caller: { kind: "unauthenticated" } },
        message,
      ),
    );
    expect(fetchMock.mock.calls[2][1]?.signal?.aborted).toBe(true);
    expect(
      screen.queryByRole("button", { name: "Preview index.html" }),
    ).toBeNull();
    expect(fetchMock).toHaveBeenCalledTimes(3);
  });

  test("renders only a short inert snippet; leaves large, risky, and composer files on demand", async () => {
    showAttachments();
    const text = html + "x".repeat(1000) + "omitted";
    vi.stubGlobal("fetch", fetchMock.mockResolvedValue(new Response(text)));
    const view = render(
      <>
        <ChatAttachmentCard chatId="draft" attachment={image} />
        <UserInput chatId="chat">
          {[
            part({ ...file, bytes: text.length }),
            part({ ...file, bytes: TEXT_PREVIEW_BYTES + 1 }),
            part({ ...image, bytes: 16 * 1024 * 1024 }),
            ...[
              "application/pdf",
              "video/mp4",
              "audio/ogg",
              "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            ].map((mime) => part({ ...file, mime })),
          ]}
        </UserInput>
      </>,
      { preloadedState: { config: engine } },
    );
    const content = await screen.findByText(/Not rendered as HTML/);
    expect(content).toHaveTextContent(html);
    expect(content).not.toHaveTextContent("omitted");
    expect(
      view.container.querySelector("button b,iframe,video,audio"),
    ).toBeNull();
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  test("keeps the full dialog usable after an inline size mismatch", async () => {
    showAttachments();
    vi.stubGlobal(
      "fetch",
      fetchMock
        .mockResolvedValueOnce(new Response("bad"))
        .mockResolvedValueOnce(new Response(html)),
    );
    const view = render(<UserInput chatId="chat">{[part(file)]}</UserInput>, {
      preloadedState: { config: engine },
    });
    await screen.findByText("Preview unavailable");
    await view.user.click(
      screen.getByRole("button", { name: "Preview index.html" }),
    );
    const dialog = await screen.findByRole("dialog", { name: file.name });
    expect(await within(dialog).findByText(html)).toBeVisible();
    expect(
      within(dialog).getByRole("button", { name: "Download" }),
    ).toBeEnabled();
  });
});

describe("chat attachment references", () => {
  test("uses the existing filename chip and a single local thumbnail for an edited image", async () => {
    vi.stubGlobal("fetch", fetchMock);
    const create = vi
      .spyOn(URL, "createObjectURL")
      .mockReturnValueOnce("blob:thumbnail")
      .mockReturnValue("blob:dialog");
    const release = vi
      .spyOn(URL, "revokeObjectURL")
      .mockImplementation(() => undefined);
    const source = new File(["source"], "image.png", { type: "image/png" });
    const edited = new File(["edit"], "edited.jpg", { type: "image/jpeg" });
    const local = createDraftAttachment(source, edited);
    const view = render(<DraftAttachmentCard attachment={local} />);
    const chip = screen.getByRole("button", { name: "Preview image.png" });
    expect(chip).toHaveAttribute("aria-haspopup", "dialog");
    expect(chip).toHaveTextContent(/^image\.png$/);
    expect(chip.querySelector("img")).toHaveAttribute("src", "blob:thumbnail");
    expect(create).toHaveBeenCalledWith(edited);
    expect(screen.queryByRole("button", { name: "Download" })).toBeNull();
    expect(screen.queryByRole("dialog")).toBeNull();
    await view.user.click(chip);
    const dialog = await screen.findByRole("dialog", { name: "image.png" });
    expect(dialog).toHaveTextContent("Original");
    expect(dialog).toHaveTextContent("Edited version");
    expect(await screen.findByAltText("edited.jpg")).toBeVisible();
    expect(screen.getAllByRole("button", { name: "Download" })).toHaveLength(2);
    await view.user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(release).toHaveBeenCalledWith("blob:dialog");
    expect(release).not.toHaveBeenCalledWith("blob:thumbnail");
    expect(fetchMock).not.toHaveBeenCalled();
    view.unmount();
    expect(release).toHaveBeenCalledWith("blob:thumbnail");
  });

  test("opens the shared chip for binary details without previewing, downloading, or editing", async () => {
    vi.stubGlobal("fetch", fetchMock);
    const onEdit = vi.fn();
    const binary = {
      ...file,
      name: "data.bin",
      mime: "application/octet-stream",
    };
    const view = render(
      <UserInput chatId="chat" messageId="row" onEdit={onEdit}>
        {[part(binary)]}
      </UserInput>,
    );
    const chip = screen.getByRole("button", {
      name: "Attachment details: data.bin",
    });
    expect(chip).toHaveTextContent(/^data\.bin$/);
    expect(chip.querySelector("img")).toBeNull();
    await view.user.click(chip);
    expect(
      await screen.findByRole("dialog", { name: "data.bin" }),
    ).toBeVisible();
    expect(screen.queryByRole("button", { name: "Preview" })).toBeNull();
    expect(screen.getByRole("button", { name: "Download" })).toHaveTextContent(
      /^$/,
    );
    await view.user.click(screen.getByRole("button", { name: "Close" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(onEdit).not.toHaveBeenCalled();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  test("uses named icons for preview, download, and cancelling a pending load", async () => {
    vi.stubGlobal(
      "fetch",
      fetchMock.mockImplementation(() => new Promise(() => undefined)),
    );
    const view = render(<UserInput chatId="chat">{[part(file)]}</UserInput>);
    const action = (name: string) => {
      const button = screen.getByRole("button", { name });
      expect(button).toHaveTextContent(/^$/);
      expect(button.querySelector("svg")).toBeInTheDocument();
      expect(button).toHaveAttribute("type", "button");
      return button;
    };
    expect(fetchMock).not.toHaveBeenCalled();
    await view.user.click(
      screen.getByRole("button", { name: "Preview index.html" }),
    );
    const preview = action("Preview");
    expect(preview).toHaveAttribute("aria-expanded", "false");
    const download = action("Download");
    expect(preview).toBeDisabled();
    expect(download).toBeDisabled();
    const signal = fetchMock.mock.calls[0]?.[1]?.signal;
    expect(signal?.aborted).toBe(false);
    await view.user.click(action("Cancel loading"));
    expect(signal?.aborted).toBe(true);
    expect(preview).toBeEnabled();
    expect(download).toBeEnabled();
    await view.user.click(preview);
    const next = fetchMock.mock.calls[1]?.[1]?.signal;
    expect(next?.aborted).toBe(false);
    await view.user.click(action("Close"));
    expect(next?.aborted).toBe(true);
  });

  test("opens an authenticated, inert dialog even without an intersection notification", async () => {
    vi.stubGlobal("fetch", fetchMock.mockResolvedValue(new Response(html)));
    const view = render(<UserInput chatId="chat A">{[part(file)]}</UserInput>, {
      preloadedState: {
        config: engine,
      },
    });
    expect(screen.getByText(file.name)).toBeVisible();
    expect(fetchMock).not.toHaveBeenCalled();
    await view.user.click(
      screen.getByRole("button", { name: "Preview index.html" }),
    );
    const dialog = screen.getByRole("dialog", { name: file.name });
    const content = await within(dialog).findByText(html);
    expect(content).toBeVisible();
    expect(content.tagName).toBe("PRE");
    expect(dialog.querySelector("pre b")).toBeNull();
    expect(fetchMock).toHaveBeenCalledWith(
      `https://engine.test/v1/chats/chat%20A/attachments/${file.path}`,
      expect.objectContaining({
        headers: { Authorization: "Bearer fixture" },
        redirect: "error",
      }),
    );
    view.rerender(<UserInput chatId="chat B">{[part(file)]}</UserInput>);
    expect(screen.queryByText(html)).toBeNull();
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  test("rejects unsafe paths in original and edited files without making any request", () => {
    vi.stubGlobal("fetch", fetchMock);
    expect(
      decodeChatAttachment(part({ ...file, path: "../outside" })),
    ).toBeNull();
    render(
      <UserInput chatId="chat">
        {[
          part({
            ...file,
            edited: { ...file, path: "https://outside.invalid" },
          }),
        ]}
      </UserInput>,
    );
    expect(screen.getByText("Attachment unavailable")).toBeVisible();
    expect(screen.queryByRole("button", { name: "Download" })).toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  test("aborts pending loads and revokes opened preview URLs on chat switch", async () => {
    const image = { ...file, name: "image.png", mime: "image/png", bytes: 1 };
    const src = vi
      .spyOn(URL, "createObjectURL")
      .mockReturnValue("blob:testimage");
    const revoke = vi
      .spyOn(URL, "revokeObjectURL")
      .mockImplementation(() => undefined);
    vi.stubGlobal(
      "fetch",
      fetchMock
        .mockResolvedValueOnce(new Response("x"))
        .mockImplementationOnce(() => new Promise(() => undefined)),
    );
    const view = render(<UserInput chatId="one">{[part(image)]}</UserInput>);
    await view.user.click(
      screen.getByRole("button", { name: "Preview image.png" }),
    );
    expect(await screen.findByAltText("image.png")).toHaveAttribute(
      "src",
      "blob:testimage",
    );
    view.rerender(<UserInput chatId="two">{[part(image)]}</UserInput>);
    expect(revoke).toHaveBeenCalledWith("blob:testimage");
    await view.user.click(
      screen.getByRole("button", { name: "Preview image.png" }),
    );
    const signal = fetchMock.mock.calls[1]?.[1]?.signal;
    view.unmount();
    expect(signal?.aborted).toBe(true);
    expect(src).toHaveBeenCalledTimes(1);
  });

  test("opens only the edited preview and downloads either file by its own name and path", async () => {
    const edited = {
      name: "edited.png",
      mime: "image/png",
      bytes: 4,
      path: `attachment-${"b".repeat(64)}.png`,
    };
    vi.stubGlobal(
      "fetch",
      fetchMock
        .mockResolvedValueOnce(new Response("edit"))
        .mockResolvedValueOnce(new Response(html))
        .mockResolvedValueOnce(new Response("edit")),
    );
    vi.spyOn(URL, "createObjectURL").mockReturnValue("blob:download");
    const saved: string[] = [];
    vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (
      this: HTMLAnchorElement,
    ) {
      expect(this.href).toBe("blob:download");
      saved.push(this.download);
    });
    const view = render(
      <UserInput chatId="chat">{[part({ ...file, edited })]}</UserInput>,
    );
    expect(screen.queryByText(edited.name)).toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
    await view.user.click(
      screen.getByRole("button", { name: "Preview index.html" }),
    );
    expect(await screen.findByAltText(edited.name)).toBeVisible();
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls[0][0]).toContain(edited.path);
    for (const [label, item] of [
      ["Original", file],
      ["Edited version", edited],
    ] as const) {
      const region = screen.getByRole("region", {
        name: `${label}: ${item.name}`,
      });
      await view.user.click(
        within(region).getByRole("button", { name: "Download" }),
      );
      expect(fetchMock.mock.calls.at(-1)?.[0]).toContain(item.path);
    }
    expect(saved).toEqual([file.name, edited.name]);
  });

  test("previews a staged local file without an engine request", async () => {
    vi.stubGlobal("fetch", fetchMock);
    const local = createDraftAttachment(new File([html], "example.ts"));
    const view = render(<DraftAttachmentCard attachment={local} />);
    await view.user.click(
      screen.getByRole("button", { name: "Preview example.ts" }),
    );
    expect(await screen.findByText(html)).toBeVisible();
    const close = screen.getByRole("button", { name: "Close preview" });
    expect(close).toHaveTextContent(/^$/);
    expect(close.querySelector("svg")).toBeInTheDocument();
    expect(close).toHaveAttribute("aria-expanded", "true");
    await view.user.click(close);
    expect(screen.queryByText(html)).toBeNull();
    expect(screen.getByRole("button", { name: "Preview" })).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    expect(fetchMock).not.toHaveBeenCalled();
  });

  test("bounds text prefixes, rejects an oversized response and leaves oversized media download-only", async () => {
    const size = TEXT_PREVIEW_BYTES * 4;
    const body = new Uint8Array(size);
    expect(
      (await readAttachmentBytes(new Response(body), size, TEXT_PREVIEW_BYTES))
        .size,
    ).toBe(TEXT_PREVIEW_BYTES);
    await expect(
      readAttachmentBytes(new Response(body), size - 1),
    ).rejects.toThrow("recorded size");
    expect(
      previewFormat({
        ...file,
        bytes: 32 * 1024 * 1024 + 1,
        mime: "video/mp4",
      }),
    ).toBeNull();
    expect(previewFormat({ ...file, mime: "image/svg+xml" })).toEqual({
      kind: "text",
      mime: "text/plain",
    });
  });

  test("reads a real XLSX sheet excerpt as text cells", async () => {
    const bytes = readFileSync("src/__fixtures__/file-viewer.xlsx");
    const rows = await workbookExcerpt(new Blob([new Uint8Array(bytes)]));
    expect(rows.flat()).toContain("42");
    expect(rows.flat()).toContain("  apples  ");
  });
});
