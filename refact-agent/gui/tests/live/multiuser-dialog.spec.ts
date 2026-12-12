import { expect, type Page } from "@playwright/test";
import { live } from "./ownedBrowser";

live.use({ dialog: true });

const exchange = [
  ["Assignment", "Check the palette."],
  ["Question", "Which swatch should I use?"],
  ["Answer", "Use the cobalt swatch."],
  ["Result", "Cobalt confirmed in the palette."],
] as const;

async function checkDialog(page: Page, child: boolean) {
  const pane = page.getByRole("tabpanel");
  const labels: string[] = [];
  for (const [index, [kind, text]] of exchange.entries()) {
    const row = pane.getByRole("article", {
      name: new RegExp(`^${kind} from .+ to .+$`),
    });
    await expect(row).toBeVisible();
    await expect(row).toHaveAttribute(
      "data-direction",
      (index % 2 === 1) === child ? "outgoing" : "incoming",
    );
    await expect(row).toContainText(text);
    const label = await row.getAttribute("aria-label");
    if (!label) throw new Error(`Missing ${kind} route`);
    labels.push(label.slice(kind.length + 1));
  }
  expect(labels[0]).not.toContain("chat ");
  expect(labels[0]).toBe(labels[2]);
  expect(labels[1]).toBe(labels[3]);
  const [sender, recipient] = labels[0].slice("from ".length).split(" to ");
  expect(sender).not.toBe(recipient);
  expect(labels[1]).toBe(`from ${recipient} to ${sender}`);
  return labels;
}

live(
  "real parent and child dialogs agree on every exchange with accounts off",
  async ({ page, request, engine }) => {
    const { origin, callsUrl } = engine;
    if (!callsUrl) throw new Error("Missing loopback dialog provider");
    await page.goto(origin, { waitUntil: "domcontentloaded" });
    const who = await request.get(`${origin}/v1/auth/whoami`);
    expect(who.ok()).toBe(true);
    expect(await who.json()).toMatchObject({ mode: "off" });
    await page.getByRole("button", { name: "New Chat", exact: true }).click();
    await page
      .getByTestId("chat-form-textarea")
      .fill("Start the palette review.");
    await page
      .getByRole("button", { name: "Send message", exact: true })
      .click();
    await expect(
      page.getByText("Palette review complete.", { exact: true }),
    ).toBeVisible({ timeout: 60_000 });
    const parent = await checkDialog(page, false);
    const calls = await request.get(callsUrl);
    expect(calls.ok()).toBe(true);
    const history = (await calls.json()) as {
      model: string;
      messages: { role: string; content: unknown }[];
    }[];
    const getHistory = (model: string) =>
      history
        .filter((c) => c.model === model)
        .flatMap((c) => c.messages)
        .filter((m) => m.role !== "assistant" && m.role !== "tool")
        .map((m) => JSON.stringify(m.content))
        .join("\n");
    const parentHistory = getHistory("foreground-smoke");
    expect(parentHistory).toContain("[subagent question]");
    expect(parentHistory).toContain("[background subagent finished]");
    expect(parentHistory).toContain("small_name:");
    expect(getHistory("dialog-child")).toContain("Use the cobalt swatch.");
    const childId = /child_chat_id: (subchat-[a-f0-9-]+)/u.exec(
      parentHistory,
    )?.[1];
    if (!childId) throw new Error("No real child ID in the completion notice");
    await page.goto(`${origin}/?chat=${childId}`, {
      waitUntil: "domcontentloaded",
    });
    expect(await checkDialog(page, true)).toEqual(parent);
  },
);
