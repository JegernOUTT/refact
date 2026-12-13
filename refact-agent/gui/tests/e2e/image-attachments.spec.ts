import { test, expect, type Page } from "@playwright/test";
const check = expect.configure({ timeout: 30000 });
test.setTimeout(60000);
test.beforeEach(async ({ page, baseURL }) => {
  await page.route("**/*", (route) =>
    new URL(route.request().url()).origin === new URL(baseURL!).origin
      ? route.continue()
      : route.abort(),
  );
});
async function ingress(page: Page, method: string, mixed = false) {
  const png = Buffer.from(
    await page.evaluate(() => {
      const c = document.createElement("canvas");
      c.width = 40;
      c.height = 30;
      c.getContext("2d")!.fillRect(0, 0, 40, 30);
      return c.toDataURL("image/png").split(",")[1];
    }),
    "base64",
  );
  if (method === "upload") {
    await page
      .locator('input[type="file"]')
      .first()
      .setInputFiles({ name: "test.png", mimeType: "image/png", buffer: png });
    return;
  }
  await page
    .locator("textarea")
    .first()
    .evaluate(
      (node, args) => {
        const bytes = Uint8Array.from(atob(args.png), (c) => c.charCodeAt(0));
        const data = new DataTransfer();
        data.items.add(new File([bytes], "test.png", { type: "image/png" }));
        if (args.mixed) data.setData("text/plain", "new\ntext");
        if (args.method === "paste")
          node.dispatchEvent(
            new ClipboardEvent("paste", {
              bubbles: true,
              cancelable: true,
              clipboardData: data,
            }),
          );
        else
          node.dispatchEvent(
            new DragEvent("drop", {
              bubbles: true,
              cancelable: true,
              dataTransfer: data,
            }),
          );
      },
      { png: png.toString("base64"), method, mixed },
    );
}
for (const method of ["upload", "drop", "paste"])
  test(`${method}: Cancel discards, Apply attaches without sending`, async ({
    page,
  }) => {
    await page.goto("/tests/e2e/image-attachments.html");
    await check(page.locator("textarea").first()).toBeVisible();
    await check(
      page.getByRole("button", { name: /gpt-5.5/ }).first(),
    ).toBeVisible();
    await ingress(page, method);
    await check(page.getByRole("dialog")).toBeVisible();
    await page
      .getByRole("dialog")
      .getByRole("button", { name: "Cancel / Discard", exact: true })
      .click();
    await check(page.getByRole("dialog")).toHaveCount(0);
    const count = () =>
      page.evaluate(
        () =>
          (
            window as unknown as {
              __toolbarAlignmentStore: {
                getState: () => {
                  chat: {
                    threads: Record<string, { attached_files?: unknown[] }>;
                  };
                };
              };
            }
          ).__toolbarAlignmentStore.getState().chat.threads["showcase-chat"]
            .attached_files?.length ?? 0,
      );
    expect(await count()).toBe(0);
    await ingress(page, method);
    await check(page.getByRole("dialog")).toBeVisible();
    await page
      .getByRole("dialog")
      .getByRole("button", { name: "Apply", exact: true })
      .click();
    await expect.poll(count).toBe(1);
    expect(
      await page.evaluate(
        () =>
          (
            window as unknown as { __routeShowcaseCommands: unknown[] }
          ).__routeShowcaseCommands.filter(
            (command) => (command as { type?: string }).type === "user_message",
          ).length,
      ),
    ).toBe(0);
  });
test("Enter attaches the image without sending or clearing the draft", async ({
  page,
}) => {
  await page.goto("/tests/e2e/image-attachments.html");
  const draft = page.getByTestId("chat-form-textarea");
  await check(draft).toBeVisible();
  await check(
    page.getByRole("button", { name: /gpt-5.5/ }).first(),
  ).toBeVisible();
  await draft.fill("Keep this draft");
  await ingress(page, "paste");
  const editor = page.getByRole("dialog", { name: "Edit image" });
  await check(editor).toBeVisible();
  await check(
    editor.getByRole("group", { name: "Annotation tools" }),
  ).toBeVisible();
  await check(
    editor.getByRole("button", { name: "Apply", exact: true }),
  ).toBeEnabled();
  await check(editor).toBeFocused();
  await page.keyboard.press("Enter");
  await check(page.getByRole("dialog")).toHaveCount(0);
  await expect
    .poll(() =>
      page.evaluate(() => {
        const state = (
          window as unknown as {
            __toolbarAlignmentStore: {
              getState: () => {
                chat: {
                  threads: Record<
                    string,
                    { attached_files?: { name: string; mime: string }[] }
                  >;
                };
              };
            };
          }
        ).__toolbarAlignmentStore.getState();
        return state.chat.threads["showcase-chat"].attached_files?.map(
          (image) => ({
            name: image.name,
            png: image.mime === "image/png" && !("content" in image),
          }),
        );
      }),
    )
    .toEqual([{ name: "test.png", png: true }]);
  const chip = page.getByRole("button", { name: "Preview test.png" });
  await check(chip).toHaveText("test.png");
  await check(chip.locator("img")).toHaveJSProperty("naturalWidth", 40);
  await check(
    page.getByRole("button", { name: "Download", exact: true }),
  ).toHaveCount(0);
  await chip.press("Enter");
  const preview = page.getByRole("dialog", { name: "test.png" });
  await check(preview.getByRole("img")).toBeVisible();
  await check(preview).toBeFocused();
  await check(
    preview.getByRole("button", { name: "Download", exact: true }).first(),
  ).toHaveText("");
  await page.keyboard.press("Escape");
  await check(preview).toHaveCount(0);
  await check(chip).toBeFocused();
  await check(draft).toHaveValue("Keep this draft");
  expect(
    await page.evaluate(() =>
      (
        window as unknown as { __routeShowcaseCommands: { type?: string }[] }
      ).__routeShowcaseCommands.filter(
        (command) => command.type === "user_message",
      ),
    ),
  ).toEqual([]);
});

test("Retry mixed clipboard text/caret survives editor Cancel", async ({
  page,
}) => {
  await page.goto("/tests/e2e/image-attachments.html?retry=1");
  const textarea = page.getByTestId("chat-form-textarea");
  await textarea.fill("Keep this draft");
  await page.getByText("before OLD after", { exact: true }).click();
  await check(textarea).toHaveValue("before OLD after");
  await check(textarea).toBeFocused();
  await check(page.getByRole("button", { name: "Attach files" })).toBeVisible();
  await textarea.evaluate((n) => n.setSelectionRange(7, 10));
  await ingress(page, "paste", true);
  await check(page.getByRole("dialog")).toBeVisible();
  await check(textarea).toHaveValue("before new\ntext after");
  expect(
    await textarea.evaluate((n) => [n.selectionStart, n.selectionEnd]),
  ).toEqual([15, 15]);
  await page
    .getByRole("dialog")
    .getByRole("button", { name: "Cancel / Discard", exact: true })
    .click();
  await check(textarea).toHaveValue("before new\ntext after");
  const submit = page.getByRole("button", { name: "Submit", exact: true });
  await check(submit).toBeEnabled();
  await submit.click();
  await expect
    .poll(() =>
      page.evaluate(() =>
        (
          window as unknown as { __routeShowcaseCommands: { type?: string }[] }
        ).__routeShowcaseCommands.find(
          (command) => command.type === "retry_from_index",
        ),
      ),
    )
    .toMatchObject({
      expected_message_id: "edit-with-paste",
      content: "before new\ntext after",
    });
});

test("submits a historical image without requiring text", async ({ page }) => {
  await page.goto("/tests/e2e/image-attachments.html?retry=image-only");
  const actions = page.getByRole("button", { name: "Message actions" });
  await actions.focus();
  await page.keyboard.press("Enter");
  await check(
    page.getByRole("button", { name: "Edit message" }),
  ).toBeAttached();
  await page.getByRole("button", { name: "Edit message" }).focus();
  await page.keyboard.press("Enter");
  const textarea = page.getByTestId("chat-form-textarea");
  await check(textarea).toBeFocused();
  await check(textarea).toHaveValue("");
  await check(
    page.getByRole("button", { name: "Preview Image 1" }),
  ).toBeAttached();
  await page.getByRole("button", { name: "Submit", exact: true }).click();
  await expect
    .poll(() =>
      page.evaluate(() =>
        (
          window as unknown as { __routeShowcaseCommands: { type?: string }[] }
        ).__routeShowcaseCommands.find(
          (command) => command.type === "retry_from_index",
        ),
      ),
    )
    .toMatchObject({
      expected_message_id: "edit-with-paste",
      content: [
        {
          type: "image_url",
          image_url: { url: expect.stringMatching(/^data:image\/png;base64,/) },
        },
      ],
    });
});

test("model scope change discards a pending edit without cross-thread attachment", async ({
  page,
}) => {
  await page.goto("/tests/e2e/image-attachments.html");
  await check(
    page.getByRole("button", { name: /gpt-5.5/ }).first(),
  ).toBeVisible();
  await ingress(page, "paste");
  await check(page.getByRole("dialog")).toBeVisible();
  await page.evaluate(() => {
    const store = (
      window as unknown as {
        __toolbarAlignmentStore: { dispatch: (action: unknown) => void };
      }
    ).__toolbarAlignmentStore;
    store.dispatch({
      type: "chatThread/setChatModel",
      payload: { chatId: "showcase-chat", model: "unsupported-model" },
    });
  });
  await check(page.getByRole("dialog")).toHaveCount(0);
  const counts = await page.evaluate(() =>
    Object.values(
      (
        window as unknown as {
          __toolbarAlignmentStore: {
            getState: () => {
              chat: { threads: Record<string, { attached_files?: unknown[] }> };
            };
          };
        }
      ).__toolbarAlignmentStore.getState().chat.threads,
    ).map((thread) => thread.attached_files?.length ?? 0),
  );
  expect(counts.every((count) => count === 0)).toBe(true);
});

test("the paperclip accepts arbitrary binaries and submits file-only turns on a text-only model", async ({
  page,
}) => {
  await page.goto("/tests/e2e/image-attachments.html");
  const picker = page.getByRole("button", { name: "Attach files" });
  await check(picker).toBeVisible();
  await page.evaluate(() => {
    const fixture = window as unknown as {
      __toolbarAlignmentStore: { dispatch: (action: unknown) => void };
      __chunkBytes: number[][];
      __sentBody?: unknown;
    };
    fixture.__toolbarAlignmentStore.dispatch({
      type: "chatThread/setChatModel",
      payload: { chatId: "showcase-chat", model: "text-only/model" },
    });
    fixture.__chunkBytes = [];
    const baseFetch = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      const url = new URL(
        input instanceof Request ? input.url : String(input),
        location.origin,
      );
      if (url.pathname.endsWith("/attachments")) {
        const chunk = init?.body as Blob;
        fixture.__chunkBytes.push(
          Array.from(new Uint8Array(await chunk.arrayBuffer())),
        );
        return Response.json({
          name: url.searchParams.get("name"),
          mime: url.searchParams.get("mime"),
          bytes: chunk.size,
          path: `attachment-${"a".repeat(64)}.bin`,
        });
      }
      if (
        url.pathname.endsWith("/commands") &&
        typeof init?.body === "string"
      ) {
        const body = JSON.parse(init.body) as {
          type?: string;
          client_request_id?: string;
        };
        if (body.type === "user_message") {
          fixture.__sentBody = body;
          return Response.json(
            { status: "queued", client_request_id: body.client_request_id },
            { status: 202 },
          );
        }
      }
      return baseFetch(input, init);
    };
  });
  const choosing = page.waitForEvent("filechooser");
  await picker.click();
  await (
    await choosing
  ).setFiles({
    name: "sample.bin",
    mimeType: "application/octet-stream",
    buffer: Buffer.from([0, 255, 3]),
  });
  const chip = page.getByRole("region", { name: "Attachment: sample.bin" });
  await check(chip).toBeVisible();
  await check(chip).toHaveText("sample.bin");
  await chip
    .getByRole("button", { name: "Attachment details: sample.bin" })
    .click();
  const details = page.getByRole("dialog", { name: "sample.bin" });
  await check(details.getByRole("button", { name: "Preview" })).toHaveCount(0);
  await check(details.getByRole("button", { name: "Download" })).toBeEnabled();
  await details.getByRole("button", { name: "Close", exact: true }).click();
  await check(details).toHaveCount(0);
  expect(
    await page.evaluate(
      () => (window as unknown as { __chunkBytes: unknown[] }).__chunkBytes,
    ),
  ).toEqual([]);
  await page.getByRole("button", { name: "Send message" }).click();
  await check
    .poll(() =>
      page.evaluate(
        () => (window as unknown as { __sentBody: unknown }).__sentBody,
      ),
    )
    .toMatchObject({
      type: "user_message",
      content: "",
      attachments: [
        {
          type: "attachment",
          name: "sample.bin",
          mime: "application/octet-stream",
          bytes: 3,
          path: `attachment-${"a".repeat(64)}.bin`,
        },
      ],
    });
  expect(
    await page.evaluate(
      () => (window as unknown as { __chunkBytes: unknown[] }).__chunkBytes,
    ),
  ).toEqual([[0, 255, 3]]);
  await check(chip).toHaveCount(0);
});
