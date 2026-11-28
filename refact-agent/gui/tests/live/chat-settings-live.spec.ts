import { expect } from "@playwright/test";
import { live } from "./ownedBrowser";

type Completion = {
  model: string;
  max_tokens: number;
  messages: {
    role: string;
    content: string | { type: string; text?: string }[] | null;
  }[];
};

function hasText(message: Completion["messages"][number], text: string) {
  const { content } = message;
  return (
    (typeof content === "string" && content.includes(text)) ||
    (Array.isArray(content) &&
      content.some((part) => part.type === "text" && part.text?.includes(text)))
  );
}

live.use({ chatSettings: true });

live(
  "uses the selected model and output limit on the first and next turns",
  async ({ page, request, engine }) => {
    const { origin, callsUrl } = engine;
    if (!callsUrl) throw new Error("Expected the loopback completion provider");
    let creations = 0;
    const sends: string[] = [];
    page.on("request", (request) => {
      const url = new URL(request.url());
      if (url.origin !== origin || request.method() !== "POST") return;
      if (url.pathname === "/v1/chats") creations += 1;
      const chat = /^\/v1\/chats\/([^/]+)\/commands$/.exec(url.pathname);
      if (!chat) return;
      const command = request.postDataJSON() as { type?: string } | null;
      if (command?.type === "user_message") {
        sends.push(chat[1]);
      }
    });
    await page.goto(origin, { waitUntil: "domcontentloaded" });
    await page.getByRole("button", { name: "New Chat", exact: true }).click({
      timeout: 12_000,
    });

    const composer = page.getByTestId("chat-form-textarea");
    await expect(composer).toBeVisible();
    const send = page.getByRole("button", {
      name: "Send message",
      exact: true,
    });
    const chooseModelAndOpenLimits = async (current: string, next: string) => {
      await page.getByTitle(`localstub/${current}`, { exact: true }).click();
      const model = page.getByRole("option", { name: new RegExp(next) });
      await model.click();
      await expect(model).toHaveAttribute("aria-selected", "true");
      await page
        .getByRole("button", { name: "Token limits", exact: true })
        .click();
      return page.getByRole("slider", { name: "Max output tokens" });
    };

    const calls = async (): Promise<Completion[]> => {
      const response = await request.get(callsUrl);
      expect(response.ok()).toBeTruthy();
      return (await response.json()) as Completion[];
    };
    const reply = page.getByText("first-turn-receipt-acknowledged", {
      exact: true,
    });
    const settings = ({ model, max_tokens }: Completion) => ({
      model,
      max_tokens,
    });

    const first = "Check the settings on the first turn.";
    const second = "Check the changed settings on the next turn.";
    await composer.fill(first);
    const initialLimit = await chooseModelAndOpenLimits(
      "foreground-smoke",
      "settings-first",
    );
    await initialLimit.press("Home");
    await expect(initialLimit).toHaveAttribute("aria-valuenow", "1024");
    await initialLimit.press("Escape");
    expect(creations).toBe(0);
    expect(sends).toHaveLength(0);
    const created = page.waitForResponse(
      (response) =>
        response.url() === `${origin}/v1/chats` &&
        response.request().method() === "POST",
    );
    const [receipt] = await Promise.all([created, send.click()]);
    expect(receipt.ok()).toBe(true);
    const { chat_id: chatId } = (await receipt.json()) as { chat_id: string };
    await expect(reply).toHaveCount(1);
    const firstSettings = { model: "settings-first", max_tokens: 1024 };
    const initialCalls = await calls();
    expect(initialCalls.map(settings)).toEqual([firstSettings]);
    expect(
      initialCalls[0].messages.some(
        (message) => message.role === "user" && hasText(message, first),
      ),
    ).toBe(true);
    expect(sends).toEqual([chatId]);

    await composer.fill(second);
    const changedLimit = await chooseModelAndOpenLimits(
      "settings-first",
      "settings-second",
    );
    await changedLimit.press("End");
    await changedLimit.press("ArrowLeft");
    await expect(changedLimit).toHaveAttribute("aria-valuenow", "3072");
    await changedLimit.press("Escape");
    await send.click();
    await expect(reply).toHaveCount(2);
    expect(creations).toBe(1);
    expect(sends).toEqual([chatId, chatId]);
    const completions = await calls();
    expect(completions.map(settings)).toEqual([
      firstSettings,
      { model: "settings-second", max_tokens: 3072 },
    ]);
    const [, followup] = completions;
    expect(
      followup?.messages.some(
        (message) => message.role === "user" && hasText(message, second),
      ),
    ).toBe(true);
    expect(
      followup?.messages.some(
        (message) => message.role === "user" && hasText(message, first),
      ),
    ).toBe(true);
    expect(followup?.messages).toContainEqual(
      expect.objectContaining({
        role: "assistant",
        content: "first-turn-receipt-acknowledged",
      }),
    );
  },
);
