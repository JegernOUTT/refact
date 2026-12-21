import {
  chromium,
  expect,
  test,
  type APIRequestContext,
  type Locator,
  type Page,
} from "@playwright/test";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { restrictToEngine } from "./ownedBrowser";

// Live Python `browser`, `feeds` and `desktop` suite. Every test owns a fresh loopback engine
// started by tests/live/automation_provider.py: pinned refact-lsp and GUI bundle, isolated
// HOME/config/cache, the actual Refact checkout (never one with prior .refact/ state), a
// deterministic loopback model that emits genuine Python programs, and a loopback fixture
// page whose errors the test fires without a model turn. How to run: see
// playwright.automation.config.ts.

type Harness = {
  origin: string;
  provider: string;
  fixture: string;
  workspace: string;
  checkout: boolean;
  desktop: string | null;
  evidence: string;
};

type FeedPart = {
  id: string;
  state: string;
  m_type?: string;
  m_content?: string;
  media_id?: string;
  reason?: string;
};

type FeedItem = {
  seq: number;
  revision: number;
  kind: string;
  summary: string;
  data: unknown;
  state: string;
  parts: FeedPart[];
  repeats: number;
};

type Feed = {
  id: string;
  name: string;
  state: string;
  chat: string;
  model: string;
  matched: number;
  emitted: number;
  dropped: number;
  last_seq: number | null;
  items: FeedItem[];
};

type Automation = {
  desktop: { enabled: boolean; available: boolean; reason?: string };
  feeds: Feed[];
  progress?: {
    run_id?: string;
    label: string;
    done: number;
    total: number | null;
    controls: Record<string, unknown>;
  };
};

type ModelRecord = {
  n: number;
  kind: string;
  scenario: string | null;
  nonce: string | null;
  labels: string[];
  notes: string[];
  /** Follow-up only: evidence that arrived after the previous answer (feed context). */
  fresh_labels?: string[];
  fresh_notes?: string[];
  result?: string;
  error?: string;
  prompt?: string;
};

type FixtureState = {
  acks: { label: string; kind: string }[];
  payments: { holder: string; label: string }[];
  pending: number;
};

type DialogState = {
  running: boolean;
  returncode: number | null;
  stdout: string;
  stderr: string;
};

const TURN_MS = 120_000;
// Bounded window for "nothing else happens" checks after a page event was confirmed.
const QUIET_MS = 4_000;
const TERMINAL_PARTS = [
  "ready",
  "partial",
  "failed",
  "unavailable",
  "cancelled",
];
const isolatedDesktop = process.env.REFACT_AUTOMATION_DESKTOP === "1";

const live = test.extend<{
  workspaceMode: "checkout" | "temp";
  privateDesktop: boolean;
  syntheticVoice: boolean;
  harness: Harness;
}>({
  workspaceMode: ["checkout", { option: true }],
  privateDesktop: [false, { option: true }],
  syntheticVoice: [false, { option: true }],
  harness: async (
    { context, workspaceMode, privateDesktop, syntheticVoice },
    use,
    info,
  ) => {
    const chrome =
      process.env.REFACT_TEST_CHROME ??
      process.env.REFACT_TEST_CHROMIUM ??
      chromium.executablePath();
    const child = spawn(
      "python3",
      [
        resolve("tests/live/automation_provider.py"),
        "--evidence",
        info.outputPath("harness"),
        "--workspace",
        workspaceMode,
        "--chrome",
        chrome,
        ...(privateDesktop ? ["--desktop"] : []),
        ...(syntheticVoice ? ["--synthetic-voice"] : []),
      ],
      {
        stdio: ["pipe", "pipe", "inherit"],
        env: { ...process.env, PYTHONDONTWRITEBYTECODE: "1" },
      },
    );
    const exited = new Promise<number | null>((done, reject) => {
      child.once("error", reject);
      child.once("exit", done);
    });
    try {
      const lines = createInterface({ input: child.stdout })[
        Symbol.asyncIterator
      ]();
      const line = await lines.next();
      if (line.done) throw new Error("automation harness did not start");
      const harness = JSON.parse(line.value) as Harness;
      expect(harness.origin).toMatch(/^http:\/\/127\.0\.0\.1:\d+$/);
      expect(harness.provider).toMatch(/^http:\/\/127\.0\.0\.1:\d+$/);
      await restrictToEngine(context, harness.origin);
      await use(harness);
    } finally {
      child.stdin.end();
      expect(await exited, "automation harness teardown").toBe(0);
    }
  },
});

const newNonce = () => randomBytes(5).toString("hex");
const token = (label: string, id: string) => `AUTOMATION_E2E_${label}_${id}`;
const mentions = (item: FeedItem, needle: string) =>
  `${item.summary} ${JSON.stringify(item.data)}`.includes(needle);

function itemWith(feed: Feed, needle: string): FeedItem {
  const item = feed.items.find((candidate) => mentions(candidate, needle));
  if (!item) throw new Error(`feed ${feed.name} has no item with ${needle}`);
  return item;
}

const hasReadyImage = (item: FeedItem) =>
  item.parts.some(
    (part) =>
      part.state === "ready" && (part.m_type ?? "").startsWith("image/"),
  );

const feedCard = (page: Page, name: string) =>
  page.locator(`[data-testid="feed-card"][data-feed-name="${name}"]`);

const feedRow = (card: Locator, item: FeedItem) =>
  card.locator(`[data-testid="feed-item"][data-seq="${item.seq}"]`);

/** Thread-mode rows are <details>; media renders only while a row is open. */
async function expand(row: Locator) {
  const details = row.locator("details").first();
  if ((await details.count()) === 0) return;
  if (!(await details.evaluate((element: HTMLDetailsElement) => element.open)))
    await row.locator("summary").first().click();
  await expect(details).toHaveJSProperty("open", true);
}

async function openChat(page: Page, origin: string) {
  await page.goto(origin, { waitUntil: "domcontentloaded" });
  await page.getByRole("button", { name: "New Chat", exact: true }).click();
}

/** Sends a composer message and returns the server chat id it was posted to. */
async function send(page: Page, text: string): Promise<string> {
  const command = page.waitForRequest(
    (request) =>
      request.method() === "POST" &&
      /^\/v1\/chats\/[^/]+\/commands$/.test(new URL(request.url()).pathname),
  );
  await page.getByTestId("chat-form-textarea").fill(text);
  await page.getByRole("button", { name: "Send message", exact: true }).click();
  return decodeURIComponent(
    new URL((await command).url()).pathname.split("/")[3],
  );
}

/** Waits for the model's end of a scenario turn and fails with the script error if any. */
async function finished(
  page: Page,
  scenario: string,
  id: string,
  timeout = TURN_MS,
) {
  const outcome = page
    .locator("[data-assistant-prose]")
    .getByText(
      new RegExp(
        `^(Scenario ${scenario} ready|Automation script failed) ${id}`,
      ),
    )
    .first();
  await expect(outcome).toBeVisible({ timeout });
  await expect(outcome).toHaveText(`Scenario ${scenario} ready ${id}.`);
}

async function expectScript(page: Page, description: string) {
  const card = page.getByTestId("script-card").filter({ hasText: description });
  const folded = page.locator(
    '[data-testid="tool-run-toggle"][aria-expanded="false"][aria-label*="chrome"]',
  );
  await expect(card.or(folded).first()).toBeVisible();
  if (!(await card.isVisible())) await folded.click();
  await expect(card).toBeVisible();
}

async function automation(
  page: Page,
  origin: string,
  chat: string,
): Promise<Automation> {
  const response = await page.request.get(
    `${origin}/v1/chats/${encodeURIComponent(chat)}/automation`,
  );
  expect(response.status(), await response.text()).toBe(200);
  return (await response.json()) as Automation;
}

async function control(
  page: Page,
  origin: string,
  chat: string,
  op: string,
  args: Record<string, unknown>,
) {
  const response = await page.request.post(
    `${origin}/v1/chats/${encodeURIComponent(chat)}/automation`,
    { data: { op, args } },
  );
  const text = await response.text();
  return {
    status: response.status(),
    text,
    body: response.ok() ? (JSON.parse(text) as Automation) : null,
  };
}

async function feed(
  page: Page,
  origin: string,
  chat: string,
  name: string,
  until: (feed: Feed) => boolean = () => true,
  timeout = 30_000,
): Promise<Feed> {
  let found: Feed | undefined;
  await expect
    .poll(
      async () => {
        found = (await automation(page, origin, chat)).feeds.find(
          (candidate) => candidate.name === name,
        );
        return found !== undefined && until(found);
      },
      { timeout, message: `feed ${name} did not reach the expected state` },
    )
    .toBe(true);
  if (!found) throw new Error(`feed ${name} disappeared`);
  return found;
}

async function modelLog(
  request: APIRequestContext,
  harness: Harness,
  id: string,
): Promise<ModelRecord[]> {
  const response = await request.get(
    `${harness.provider}/test/log?nonce=${id}`,
  );
  expect(response.ok()).toBeTruthy();
  return (await response.json()) as ModelRecord[];
}

const unprompted = (log: ModelRecord[]) =>
  log.filter(
    (record) => record.kind === "wake" || record.kind === "unprompted",
  );

async function fire(
  request: APIRequestContext,
  harness: Harness,
  id: string,
  label: string,
  action: "exception" | "http503" = "exception",
) {
  const response = await request.post(`${harness.provider}/test/fire`, {
    data: { nonce: id, label, action },
  });
  expect(response.ok(), await response.text()).toBeTruthy();
}

async function fixtureState(
  request: APIRequestContext,
  harness: Harness,
  id: string,
): Promise<FixtureState> {
  const response = await request.get(
    `${harness.provider}/test/fixture?nonce=${id}`,
  );
  expect(response.ok()).toBeTruthy();
  return (await response.json()) as FixtureState;
}

/** The page reported that the fired event really happened in the engine's browser. */
async function happened(
  request: APIRequestContext,
  harness: Harness,
  id: string,
  label: string,
) {
  await expect
    .poll(
      async () =>
        (await fixtureState(request, harness, id)).acks.map((ack) => ack.label),
      { timeout: 20_000, message: `page event ${label} was not observed` },
    )
    .toContain(label);
}

async function trajectory(
  page: Page,
  origin: string,
  id: string,
): Promise<string | null> {
  const response = await page.request.get(
    `${origin}/v1/trajectories/${encodeURIComponent(id)}`,
  );
  return response.ok() ? await response.text() : null;
}

const storesImage = (body: string | null) =>
  /"image\/(png|jpeg|webp)"/.test(body ?? "");

async function expectTooltip(page: Page, text: string) {
  const hint = page.getByRole("tooltip", { name: text, exact: true });
  await expect(hint).toHaveText(text);
}

async function screenshot(page: Page, name: string) {
  await test.info().attach(name, {
    body: await page.screenshot({
      fullPage: true,
      path: test.info().outputPath(`${name}.png`),
    }),
    contentType: "image/png",
  });
}

live(
  "browser actions arm a passive exception feed before navigation; the card's Pause, Resume, delivery and Stop act on the live page",
  async ({ page, request, harness }) => {
    const id = newNonce();
    const name = `errors-${id}`;
    await openChat(page, harness.origin);
    const chat = await send(page, `AUTOMATION watch ${id}`);
    await finished(page, "watch", id);

    // Real page effects: Python typed into the form, the fixture server received that
    // payment, and the program read the page's own result back.
    const paid = await fixtureState(request, harness, id);
    expect(paid.payments.map((payment) => payment.holder)).toContain(
      `Ada ${id}`,
    );
    const final = (await modelLog(request, harness, id)).find(
      (record) => record.kind === "final",
    );
    expect(final?.result).toContain(`status: Payment 503 for Ada ${id}`);
    await expectScript(page, "Watch the fixture checkout");
    await expect
      .poll(
        async () => storesImage(await trajectory(page, harness.origin, chat)),
        {
          message: "page.capture().show() did not reach the chat",
        },
      )
      .toBe(true);

    // Armed before navigation: the error thrown while the page loaded is one item, observed
    // once, with a real still; the 503 response is its own item.
    const card = feedCard(page, name);
    await expect(card).toBeVisible();
    await expect(card).toHaveAttribute("data-feed-state", "running");
    await expect(card).toHaveAttribute("data-feed-chat", "thread");
    await expect(card).toHaveAttribute("data-feed-model", "next");
    const armed = await feed(
      page,
      harness.origin,
      chat,
      name,
      (current) =>
        current.items.some(
          (item) => mentions(item, token("BOOT", id)) && hasReadyImage(item),
        ) &&
        current.items.some((item) =>
          /\b503\b/.test(`${item.summary} ${JSON.stringify(item.data)}`),
        ),
    );
    const boot = armed.items.filter((item) =>
      mentions(item, token("BOOT", id)),
    );
    expect(boot).toHaveLength(1);
    expect(boot[0].repeats).toBe(1);
    const bootRow = feedRow(card, boot[0]);
    await expect(bootRow).toBeVisible();
    // Older thread items start collapsed; stills load when scrolled near.
    await expand(bootRow);
    await bootRow.scrollIntoViewIfNeeded();
    const still = bootRow
      .locator('[data-testid="feed-part"][data-part-state="ready"] img')
      .first();
    await expect(still).toBeVisible();
    expect(
      await still.evaluate((image: HTMLImageElement) => image.naturalWidth),
    ).toBeGreaterThan(0);
    await screenshot(page, "armed");

    // Passive delivery: an item that arrives while the chat is idle is shown at once,
    // starts no model request, and is part of the next request the user makes.
    await fire(request, harness, id, "PASSIVE");
    await happened(request, harness, id, "PASSIVE");
    const passive = await feed(page, harness.origin, chat, name, (current) =>
      current.items.some((item) => mentions(item, token("PASSIVE", id))),
    );
    await expect(
      feedRow(card, itemWith(passive, token("PASSIVE", id))),
    ).toBeVisible();
    await page.waitForTimeout(QUIET_MS);
    expect(unprompted(await modelLog(request, harness, id))).toEqual([]);
    await send(page, `AUTOMATION follow-up ${id}`);
    await expect(
      page.getByText(new RegExp(`^Follow-up ${id} saw:`)),
    ).toBeVisible({ timeout: TURN_MS });
    const followUps = (await modelLog(request, harness, id)).filter(
      (record) => record.kind === "follow-up",
    );
    expect(followUps).toHaveLength(1);
    expect(followUps[0].fresh_labels).toContain("PASSIVE");

    // Pause stops admitting events from the live page.
    await card.getByRole("button", { name: "Pause feed" }).click();
    await expect(card).toHaveAttribute("data-feed-state", "paused");
    const paused = await feed(
      page,
      harness.origin,
      chat,
      name,
      (current) => current.state === "paused",
    );
    await fire(request, harness, id, "PAUSED");
    await happened(request, harness, id, "PAUSED");
    await page.waitForTimeout(QUIET_MS);
    const held = await feed(page, harness.origin, chat, name);
    expect(
      held.items.filter((item) => mentions(item, token("PAUSED", id))),
    ).toEqual([]);
    expect(held.emitted).toBe(paused.emitted);

    // Resume, then make the feed actionable from the card: the next event wakes the agent once.
    await card.getByRole("button", { name: "Resume feed" }).click();
    await expect(card).toHaveAttribute("data-feed-state", "running");
    const delivery = card.getByRole("radiogroup", { name: "Agent delivery" });
    await expect(
      delivery.getByRole("radio", { name: "Next request" }),
    ).toBeChecked();
    const wake = delivery.locator("label").filter({
      has: page.getByRole("radio", { name: "Wake agent" }),
    });
    await wake.hover();
    await expectTooltip(page, "Wake agent");
    await wake.click();
    await expect(
      delivery.getByRole("radio", { name: "Wake agent" }),
    ).toBeChecked();
    await expect(card).toHaveAttribute("data-feed-model", "wake");
    expect((await feed(page, harness.origin, chat, name)).model).toBe("wake");
    await fire(request, harness, id, "RESUMED");
    await expect(
      page.getByText(new RegExp(`^Wake handled ${id}:`)),
    ).toBeVisible({
      timeout: TURN_MS,
    });
    const wakes = (await modelLog(request, harness, id)).filter(
      (record) => record.kind === "wake",
    );
    expect(wakes).toHaveLength(1);
    expect(wakes[0].labels).toContain("RESUMED");
    expect(wakes[0].labels).not.toContain("PAUSED");

    // Stop ends the source: a later page error is not admitted and a repeated stop is harmless.
    await card.getByRole("button", { name: "Stop feed" }).click();
    await expect(card).toHaveAttribute("data-feed-state", "ended", {
      timeout: 30_000,
    });
    await fire(request, harness, id, "STOPPED");
    await happened(request, harness, id, "STOPPED");
    await page.waitForTimeout(QUIET_MS);
    const ended = await feed(page, harness.origin, chat, name);
    expect(ended.state).toBe("ended");
    expect(
      ended.items.filter((item) => mentions(item, token("STOPPED", id))),
    ).toEqual([]);
    const again = await control(page, harness.origin, chat, "stop", {
      id: ended.id,
    });
    expect(again.status, again.text).toBeLessThan(300);
    expect(
      again.body?.feeds.find((candidate) => candidate.id === ended.id)?.state,
    ).toBe("ended");
    const log = await modelLog(request, harness, id);
    expect(log.filter((record) => record.kind === "wake")).toHaveLength(1);
    expect(
      log.filter((record) => ["unprompted", "failed"].includes(record.kind)),
    ).toEqual([]);
    await screenshot(page, "stopped");
  },
);

live(
  "browser forms: a false when= sends nothing, a named until= race dispatches once, pages keep their tab and session identity, and a keyed table reads back",
  async ({ page, request, harness }) => {
    const id = newNonce();
    await openChat(page, harness.origin);
    await send(page, `AUTOMATION forms ${id}`);
    await finished(page, "forms", id);
    const result =
      (await modelLog(request, harness, id)).find(
        (record) => record.kind === "final",
      )?.result ?? "";
    for (const line of [
      "skipped: skipped skipped",
      "raced: declined confirmed 503",
      "rows: A-100=Paid/12.50;A-101=Overdue/40.00;A-102=Failed/7.25",
      "review: Ada|A-102|Grace",
      "popup: confirmed True",
      "tabs distinct: True",
      `tab a holder: Ada ${id}`,
      "tab b holder: ''",
      `shared remembered: Ada ${id}`,
      "qa remembered: ''",
    ])
      expect(result).toContain(line);
    // Even after the popup hides the opener, it must receive exactly one click.
    await happened(request, harness, id, "REMEMBER");
    const state = await fixtureState(request, harness, id);
    expect(state.acks.filter((ack) => ack.label === "REMEMBER")).toEqual([
      expect.objectContaining({ kind: "a" }),
    ]);
    expect(state.payments).toEqual([
      expect.objectContaining({ holder: `Ada ${id}`, label: "PAY" }),
    ]);
    await expectScript(page, "Exercise forms, races, tabs and tables");
  },
);

live(
  "a wake feed answers one incident once; its still and later page errors start no other turn",
  async ({ page, request, harness }) => {
    const id = newNonce();
    const name = `wake-${id}`;
    await openChat(page, harness.origin);
    const chat = await send(page, `AUTOMATION wake ${id}`);
    await finished(page, "wake", id);
    const card = feedCard(page, name);
    await expect(card).toHaveAttribute("data-feed-model", "wake");
    await expect(card).toHaveAttribute("data-feed-state", "running");
    expect(unprompted(await modelLog(request, harness, id))).toEqual([]);

    await fire(request, harness, id, "WAKE");
    await expect(
      page.getByText(`Wake handled ${id}: WAKE`, { exact: true }),
    ).toBeVisible({ timeout: TURN_MS });
    const done = await feed(
      page,
      harness.origin,
      chat,
      name,
      (current) =>
        current.state === "ended" &&
        current.items.some(
          (item) => mentions(item, token("WAKE", id)) && hasReadyImage(item),
        ),
      60_000,
    );
    expect(
      done.items.filter((item) => mentions(item, token("WAKE", id))),
    ).toHaveLength(1);
    await expect(card).toHaveAttribute("data-feed-state", "ended");
    const wakeRow = feedRow(card, itemWith(done, token("WAKE", id)));
    await expand(wakeRow);
    await wakeRow.scrollIntoViewIfNeeded();
    await expect(
      wakeRow.locator('[data-testid="feed-part"] img').first(),
    ).toBeVisible();

    await fire(request, harness, id, "AFTER");
    await happened(request, harness, id, "AFTER");
    await page.waitForTimeout(QUIET_MS);
    const log = await modelLog(request, harness, id);
    expect(log.filter((record) => record.kind === "wake")).toHaveLength(1);
    expect(log.filter((record) => record.kind === "unprompted")).toEqual([]);
    expect(
      (await feed(page, harness.origin, chat, name)).items.filter((item) =>
        mentions(item, token("AFTER", id)),
      ),
    ).toEqual([]);
    await screenshot(page, "woken");
  },
);

live(
  "a chat-only Python channel shows each note, lets Python read its own items and never reaches the model",
  async ({ page, request, harness }) => {
    const id = newNonce();
    const name = `triage-${id}`;
    await openChat(page, harness.origin);
    const chat = await send(page, `AUTOMATION channel ${id}`);
    await finished(page, "channel", id);
    const final = (await modelLog(request, harness, id)).find(
      (record) => record.kind === "final",
    );
    expect(final?.result).toMatch(/first seq: \d+/);

    const notes = await feed(page, harness.origin, chat, name, (current) =>
      [1, 2, 3].every((step) =>
        current.items.some((item) =>
          mentions(item, `CHANNEL_NOTE_${step}_${id}`),
        ),
      ),
    );
    expect(notes.model).toBe("off");
    expect(notes.emitted).toBe(3);
    const card = feedCard(page, name);
    const reply = page
      .getByTestId("chat-virtuoso-item")
      .filter({ hasText: `AUTOMATION channel ${id}` })
      .getByRole("button", { name: "Reply in thread", exact: true });
    const pause = card.getByRole("button", { name: "Pause feed" });
    const stop = card.getByRole("button", { name: "Stop feed" });
    const delivery = card.getByRole("radiogroup", { name: "Agent delivery" });
    for (const width of [1500, 380]) {
      await page.setViewportSize({ width, height: 950 });
      await expect(delivery).toHaveText("");
      await expect(delivery.locator("svg")).toHaveCount(3);
      for (const action of [reply, pause, stop]) {
        await expect(action).toHaveText("");
        await expect(action.locator("svg")).toBeVisible();
        await action.click({ trial: true });
      }
      await expect
        .poll(() => card.evaluate((el) => el.scrollWidth <= el.clientWidth))
        .toBe(true);
      await page.mouse.move(1, 1);
      await screenshot(page, `icons-${width}`);
      await pause.hover();
      await expectTooltip(page, "Pause feed");
      await page.mouse.move(1, 1);
      await reply.scrollIntoViewIfNeeded();
      await reply.focus();
      await expectTooltip(page, "Reply in thread");
      await reply.press("Enter");
      const thread = page.getByRole("region", { name: "Thread", exact: true });
      const box = thread.getByRole("combobox", { name: "Thread reply" });
      await expect(box).toBeFocused();
      await box.press("Escape");
      await expect(reply).toBeFocused();
      await reply.blur();
    }
    await page.setViewportSize({ width: 1500, height: 950 });
    await expect(card).toHaveAttribute("data-feed-model", "off");
    await expect(card).toHaveAttribute("data-feed-chat", "thread");
    for (const step of [1, 2, 3])
      await expect(
        feedRow(card, itemWith(notes, `CHANNEL_NOTE_${step}_${id}`)),
      ).toContainText(`CHANNEL_NOTE_${step}_${id}`);

    await send(page, `AUTOMATION follow-up ${id}`);
    await expect(
      page
        .locator("[data-assistant-prose]")
        .getByText(`Follow-up ${id} saw: nothing`, { exact: true }),
    ).toBeVisible({ timeout: TURN_MS });
    // model="off": no request ever received the notes as feed context.
    const log = await modelLog(request, harness, id);
    const followUp = log.filter((record) => record.kind === "follow-up");
    expect(followUp).toHaveLength(1);
    expect(followUp[0].fresh_notes).toEqual([]);
    expect(unprompted(log)).toEqual([]);

    await card.getByRole("button", { name: "Stop feed" }).click();
    await expect(card).toHaveAttribute("data-feed-state", "ended", {
      timeout: 30_000,
    });
  },
);

live(
  "Python drives the Refact GUI itself in the engine's browser: a real project line typed there becomes a persisted chat",
  async ({ page, request, harness }) => {
    expect(harness.checkout, "this scenario opens the actual checkout").toBe(
      true,
    );
    const id = newNonce();
    const line = readFileSync(
      join(harness.workspace, "docs/rust-test-policy.md"),
      "utf8",
    )
      .split("\n")[0]
      .trim();
    expect(line).toMatch(/^# \S/);
    const message = `Hello from automation ${id} | ${line}`;
    await openChat(page, harness.origin);
    const chat = await send(page, `AUTOMATION gui ${id}`);
    await expect
      .poll(
        async () =>
          (await modelLog(request, harness, id)).some(
            (record) => record.kind === "final" || record.kind === "failed",
          ),
        { timeout: 240_000 },
      )
      .toBe(true);
    const sourceTab = page.locator(
      `[data-pane-tab-key="chat:${chat}"] [role="tab"]`,
    );
    await sourceTab.click();
    await expect(sourceTab).toHaveAttribute("aria-selected", "true");
    await finished(page, "gui", id);

    const log = await modelLog(request, harness, id);
    expect(log.filter((record) => record.kind === "arm")).toHaveLength(1);
    const typed = log.filter((record) => record.kind === "gui-chat");
    expect(typed).toHaveLength(1);
    expect(typed[0].prompt).toContain(message);
    expect(log.find((record) => record.kind === "final")?.result).toContain(
      `project line: ${line}`,
    );

    // The automated GUI created and persisted a second chat with the real exchange.
    await expect
      .poll(
        async () => {
          const listed = await page.request.get(
            `${harness.origin}/v1/trajectories/all`,
          );
          if (!listed.ok()) return `list failed: ${listed.status()}`;
          const data = (await listed.json()) as
            | { id: string }[]
            | { items?: { id: string }[]; trajectories?: { id: string }[] };
          const metas = Array.isArray(data)
            ? data
            : data.items ?? data.trajectories ?? [];
          for (const meta of metas) {
            if (meta.id === chat || meta.id.startsWith("subchat-")) continue;
            const body = await trajectory(page, harness.origin, meta.id);
            if (
              body?.includes(message) &&
              body.includes(`GUI target reply ${id}`)
            )
              return "persisted";
          }
          return "missing";
        },
        { timeout: 30_000, message: "the GUI-driven chat was not persisted" },
      )
      .toBe("persisted");
    await expect
      .poll(async () =>
        storesImage(await trajectory(page, harness.origin, chat)),
      )
      .toBe(true);
    await screenshot(page, "gui-target");
  },
);

live(
  "an exception feed attaches a still and a loadable clip to the same item",
  async ({ page, request, harness }) => {
    const id = newNonce();
    const name = `media-${id}`;
    await openChat(page, harness.origin);
    const chat = await send(page, `AUTOMATION media ${id}`);
    await finished(page, "media", id);
    // The clip asks for two seconds before the event; give the ring buffer that much.
    await page.waitForTimeout(3_000);
    await fire(request, harness, id, "CLIP");
    await happened(request, harness, id, "CLIP");
    const media = await feed(
      page,
      harness.origin,
      chat,
      name,
      (current) => {
        const item = current.items.find((candidate) =>
          mentions(candidate, token("CLIP", id)),
        );
        return (
          item !== undefined &&
          item.parts.length >= 2 &&
          item.parts.every((part) => TERMINAL_PARTS.includes(part.state))
        );
      },
      90_000,
    );
    expect(media.chat).toBe("latest");
    expect(media.model).toBe("off");
    const item = itemWith(media, token("CLIP", id));
    const parts = JSON.stringify(
      item.parts.map((part) => ({ ...part, m_content: undefined })),
    );
    const image = item.parts.find((part) =>
      (part.m_type ?? "").startsWith("image/"),
    );
    const clip = item.parts.find((part) =>
      (part.m_type ?? "").startsWith("video/"),
    );
    expect(image?.state, parts).toBe("ready");
    expect(clip?.state, parts).toBe("ready");
    const mediaId = clip?.media_id ?? "";
    expect(mediaId, parts).not.toBe("");

    // The clip is a real encoded video the engine serves for this chat.
    const video = await page.request.get(
      `${harness.origin}/v1/chats/${encodeURIComponent(
        chat,
      )}/automation?media_id=${encodeURIComponent(mediaId)}`,
    );
    expect(video.status()).toBe(200);
    const mime = video.headers()["content-type"].split(";")[0];
    expect(mime).toMatch(/^video\//);
    const bytes = await video.body();
    expect(bytes.length).toBeGreaterThan(1_000);
    const webm = bytes
      .subarray(0, 4)
      .equals(Buffer.from([0x1a, 0x45, 0xdf, 0xa3]));
    const mp4 = bytes.subarray(4, 8).toString("latin1") === "ftyp";
    expect(webm || mp4, `clip bytes are not WebM or MP4 (${mime})`).toBe(true);
    await test.info().attach("clip", { body: bytes, contentType: mime });

    // Latest mode shows only the newest item; the card loads the clip on demand.
    const card = feedCard(page, name);
    await expect(card.locator('[data-testid="feed-item"]')).toHaveCount(1);
    const row = feedRow(card, item);
    await row.scrollIntoViewIfNeeded();
    await expect(
      row.locator('[data-testid="feed-part"] img').first(),
    ).toBeVisible();
    await row.getByRole("button", { name: "Load clip" }).click();
    const player = row.locator("video").first();
    await expect(player).toBeVisible();
    const playable = await player.evaluate(
      (element: HTMLVideoElement, type: string) => element.canPlayType(type),
      mime,
    );
    if (playable) {
      await expect
        .poll(() =>
          player.evaluate((element: HTMLVideoElement) => element.readyState),
        )
        .toBeGreaterThanOrEqual(1);
      expect(
        await player.evaluate((element: HTMLVideoElement) => element.duration),
      ).toBeGreaterThan(0);
    } else {
      test.info().annotations.push({
        type: "clip",
        description: `${mime} is not playable in this Chromium build; container bytes verified`,
      });
    }
    await screenshot(page, "clip");
  },
);

live(
  "a Python loop publishes progress in the dock and reads the steering the user applies in the GUI",
  async ({ page, request, harness }) => {
    const id = newNonce();
    const label = `Triage ${id}`;
    await openChat(page, harness.origin);
    const chat = await send(page, `AUTOMATION workflow ${id}`);
    const progress = page.getByTestId("automation-progress");
    await expect(progress).toHaveAttribute("aria-label", label, {
      timeout: TURN_MS,
    });
    await expect(progress).toHaveAttribute("aria-valuenow", "1");
    await expect(progress).toHaveAttribute("aria-valuemax", "3");
    expect(
      (await automation(page, harness.origin, chat)).progress,
    ).toMatchObject({ label, done: 1, total: 3, controls: { branch: "all" } });
    await expect(
      page.locator(
        '[data-testid="automation-control"][data-control-key="branch"]',
      ),
    ).toBeVisible();
    await page
      .getByTestId("automation-dock")
      .getByLabel("branch", { exact: true })
      .fill("main");
    await page
      .getByRole("button", { name: "Apply changes", exact: true })
      .click();
    await finished(page, "workflow", id);
    const final = (await modelLog(request, harness, id)).find(
      (record) => record.kind === "final",
    );
    expect(final?.result).toContain("branches: all all main main");
    await expect
      .poll(
        async () =>
          (await automation(page, harness.origin, chat)).progress ?? null,
      )
      .toBeNull();
  },
);

live.describe("Computer Use without an isolated display", () => {
  live.skip(
    isolatedDesktop,
    "REFACT_AUTOMATION_DESKTOP=1 runs the private-display scenario instead",
  );

  live(
    "the desktop is declared unavailable and the composer control is disabled",
    async ({ page, harness }) => {
      expect(harness.desktop).toBeNull();
      const id = newNonce();
      await openChat(page, harness.origin);
      const chat = await send(page, `AUTOMATION follow-up ${id}`);
      await expect(
        page
          .locator("[data-assistant-prose]")
          .getByText(`Follow-up ${id} saw: nothing`, { exact: true }),
      ).toBeVisible({ timeout: TURN_MS });
      const { desktop } = await automation(page, harness.origin, chat);
      expect(desktop.available).toBe(false);
      expect(desktop.enabled).toBe(false);
      expect(desktop.reason ?? "").not.toBe("");
      await expect(page.getByTestId("computer-use-toggle")).toBeDisabled();
      await expect(page.getByTestId("desktop-unavailable")).toHaveText(/\S/);
      test.info().annotations.push({
        type: "desktop",
        description: `not exercised without an isolated display: ${
          desktop.reason ?? ""
        }`,
      });
    },
  );
});

// Only replace the audio devices and WebRTC peer. The engine owns the real
// call stream, voice request, status reply and automation operations.
function syntheticMedia() {
  const sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n";
  const source = new AudioContext();
  const stream = source.createMediaStreamDestination().stream;
  Object.defineProperty(navigator.mediaDevices, "getUserMedia", {
    value: () => Promise.resolve(stream),
  });
  class LocalPeer {
    localDescription = { type: "offer", sdp };
    iceGatheringState = "complete";
    connectionState = "new";
    onconnectionstatechange?: () => void;
    addTrack(track: MediaStreamTrack) {
      if (track !== stream.getAudioTracks()[0])
        throw new Error("Unexpected microphone");
    }
    createDataChannel() {
      return { close: () => undefined };
    }
    createOffer() {
      return Promise.resolve(this.localDescription);
    }
    setLocalDescription() {
      return Promise.resolve();
    }
    setRemoteDescription(answer: RTCSessionDescriptionInit) {
      if (answer.type !== "answer" || answer.sdp !== sdp)
        throw new Error("Unexpected answer");
      this.connectionState = "connected";
      this.onconnectionstatechange?.();
      return Promise.resolve();
    }
    close() {
      void source.close();
    }
  }
  Object.defineProperty(window, "RTCPeerConnection", { value: LocalPeer });
  Object.defineProperty(window, "fixtureMic", {
    value: stream.getAudioTracks()[0],
  });
}

live.describe("Voice with a synthetic peer", () => {
  live.use({ syntheticVoice: true });
  live(
    "voice sends a spoken request to chat on its own and reads back the finished answer",
    async ({ page, harness }) => {
      await page.addInitScript(syntheticMedia);
      await openChat(page, harness.origin);
      await page.getByRole("button", { name: "Voice", exact: true }).click();
      await page
        .getByRole("button", { name: "Start voice", exact: true })
        .click();
      const call = page.getByRole("group", { name: "Voice call" });
      await expect(call).toHaveAttribute("data-status", "Listening");
      const answer = "Automation fixture idle.";
      await expect(
        page.locator("[data-assistant-prose]").getByText(answer),
      ).toBeVisible({ timeout: TURN_MS });
      await expect(call.getByText(answer, { exact: true })).toBeVisible();
      await expect(page.getByTestId("voice-request")).toHaveCount(0);
      await call.getByRole("button", { name: "End voice" }).click();
      await expect(call).toHaveCount(0);
    },
  );
});

live.describe("Computer Use on a private display", () => {
  live.skip(
    !isolatedDesktop,
    "set REFACT_AUTOMATION_DESKTOP=1 to run against the harness-owned Xvfb display",
  );
  live.use({ privateDesktop: true });

  live.describe("with a synthetic voice peer", () => {
    live.use({ syntheticVoice: true });
    live(
      "voice reports live watch counts, steers work and stops the task, desktop and call independently",
      async ({ page, request, harness }) => {
        const id = newNonce();
        const name = `triage-${id}`;
        await page.addInitScript(syntheticMedia);
        await openChat(page, harness.origin);
        const mic = () =>
          page.evaluate(() => {
            const { fixtureMic } = window as Window & {
              fixtureMic?: MediaStreamTrack;
            };
            return fixtureMic?.readyState;
          });
        expect(await mic()).toBe("live");
        const toggle = page.getByTestId("computer-use-toggle");
        await toggle.click();
        await expect(toggle).toHaveAttribute("data-desktop-enabled", "true");
        const chat = await send(page, `AUTOMATION channel ${id}`);
        await finished(page, "channel", id);
        const watched = await feed(
          page,
          harness.origin,
          chat,
          name,
          (f) => f.state === "running",
        );
        const job = newNonce();
        expect(await send(page, `AUTOMATION workflow ${job}`)).toBe(chat);
        await expect
          .poll(
            async () =>
              (await automation(page, harness.origin, chat)).progress?.done ??
              null,
            { timeout: TURN_MS },
          )
          .toBe(1);
        await page.getByRole("button", { name: "Voice", exact: true }).click();
        await page
          .getByRole("button", { name: "Start voice", exact: true })
          .click();
        const call = page.getByRole("group", { name: "Voice call" });
        await expect(call).toHaveAttribute("data-status", "Listening");
        await expect(page.getByTestId("automation-dock")).toHaveCount(0);
        const voiceRequest = page.getByTestId("voice-request");
        await expect(voiceRequest).toContainText("Report automation status");
        await expect(voiceRequest.getByRole("status")).toContainText(
          "The reply will be read aloud if it can be shared.",
        );
        const progress = page.getByTestId("voice-automation-progress");
        await expect(progress).toHaveAccessibleName(
          `Triage ${job}, 1 of 3, task options`,
        );
        const watches = page.getByTestId("voice-automation-feeds");
        await expect(watches).toHaveAccessibleName("1 watch, watch options");
        await watches.click();
        const row = page.getByTestId("voice-automation-feed");
        await expect(row).toHaveAttribute("data-feed-id", watched.id);
        await expect(row.getByRole("radiogroup")).toHaveText("");
        await expect(row.getByRole("button", { name: "Pause" })).toHaveText("");
        await expect(row.getByRole("button", { name: "Stop" })).toHaveText("");
        await screenshot(page, "voice-watch");
        await row.getByTestId("voice-automation-feed-pause").click();
        await feed(
          page,
          harness.origin,
          chat,
          name,
          (f) => f.state === "paused",
        );
        await page.getByRole("button", { name: "Close watches" }).click();
        await expect(page.getByTestId("voice-request-context")).toContainText(
          "1 watch (1 paused) · computer use on",
        );
        await page.getByTestId("voice-request-status").click();
        const spoken =
          "Refact status for this chat: workflow 1 of 3 done; watches: 0 running, 1 paused; computer use: on.";
        await expect(call.getByText(spoken, { exact: true })).toBeVisible();
        await screenshot(page, "voice");
        await progress.click();
        await page.getByTestId("voice-automation-control").fill("main");
        await page.getByTestId("voice-automation-apply").click();
        await finished(page, "workflow", job);
        const log = await modelLog(request, harness, job);
        expect(log.find((r) => r.kind === "final")?.result).toContain(
          "branches: all all main main",
        );
        expect(unprompted(log)).toEqual([]);
        await watches.click();
        await row.getByTestId("voice-automation-feed-resume").click();
        await feed(
          page,
          harness.origin,
          chat,
          name,
          (f) => f.state === "running",
        );
        await page.getByRole("button", { name: "Close watches" }).click();

        const stopped = newNonce();
        expect(await send(page, `AUTOMATION workflow ${stopped}`)).toBe(chat);
        await expect(progress).toHaveAccessibleName(
          `Triage ${stopped}, 1 of 3, task options`,
          { timeout: TURN_MS },
        );
        await page.getByTestId("voice-automation-stop-task").click();
        await expect
          .poll(
            async () =>
              (await automation(page, harness.origin, chat)).progress ?? null,
          )
          .toBeNull();
        await expect(progress).toHaveCount(0);
        await expect(call).toHaveAttribute("data-status", "Listening");
        expect(
          (await automation(page, harness.origin, chat)).desktop.enabled,
        ).toBe(true);
        await page.getByTestId("voice-automation-desktop-stop").click();
        await expect(toggle).toHaveAttribute("data-desktop-enabled", "false");
        expect(
          (await automation(page, harness.origin, chat)).desktop.enabled,
        ).toBe(false);
        await expect(call).toHaveAttribute("data-status", "Listening");
        await toggle.click();
        await expect(
          page.getByTestId("voice-automation-desktop"),
        ).toBeVisible();
        await call.getByRole("button", { name: "End voice" }).click();
        await expect(call).toHaveCount(0);
        expect(await mic()).toBe("ended");
        await expect(page.getByTestId("desktop-status")).toBeVisible();
        await page.waitForTimeout(QUIET_MS);
        expect(
          (await automation(page, harness.origin, chat)).desktop.enabled,
        ).toBe(true);
        await toggle.click();
        await expect(toggle).toHaveAttribute("data-desktop-enabled", "false");
        const current = await feed(page, harness.origin, chat, name);
        expect(current).toMatchObject({
          id: watched.id,
          state: "running",
          emitted: 3,
        });
        expect(
          (await modelLog(request, harness, stopped)).map((r) => r.kind),
        ).toEqual(["arm"]);
        await feedCard(page, name)
          .getByRole("button", { name: "Stop feed" })
          .click();
        await feed(
          page,
          harness.origin,
          chat,
          name,
          (f) => f.state === "ended",
        );
      },
    );
  });

  live(
    "a user-started desktop lets Python fill a native dialog, and Stop desktop ends it",
    async ({ page, request, harness }) => {
      expect(harness.desktop).toMatch(/^:\d+$/);
      const id = newNonce();
      const title = `Refact automation ${id}`;
      await openChat(page, harness.origin);
      const toggle = page.getByTestId("computer-use-toggle");
      await expect(toggle).toBeEnabled();
      await expect(toggle).toHaveAttribute("data-desktop-enabled", "false");
      await expect(toggle).toHaveAccessibleName("Start desktop");
      await toggle.click();
      await expect(toggle).toHaveAttribute("data-desktop-enabled", "true");
      await expect(toggle).toHaveAccessibleName("Stop desktop");
      const status = page.getByTestId("desktop-status");
      await expect(status).toContainText("Computer use on");
      await expect(
        status.getByRole("button", { name: "End computer use" }),
      ).toBeVisible();

      const opened = await request.post(`${harness.provider}/test/dialog`, {
        data: { title },
      });
      expect(opened.ok(), await opened.text()).toBeTruthy();
      expect(((await opened.json()) as { mapped: boolean }).mapped).toBe(true);
      const chat = await send(page, `AUTOMATION desktop ${id}`);
      await finished(page, "desktop", id);
      await expect
        .poll(async () => {
          const response = await request.get(
            `${harness.provider}/test/dialog?title=${encodeURIComponent(
              title,
            )}`,
          );
          const state = (await response.json()) as DialogState;
          return { code: state.returncode, value: state.stdout.trim() };
        })
        .toEqual({ code: 0, value: `desktop-ok-${id}` });
      expect(
        (await automation(page, harness.origin, chat)).desktop,
      ).toMatchObject({ available: true, enabled: true });
      await screenshot(page, "desktop");

      await toggle.click();
      await expect(toggle).toHaveAttribute("data-desktop-enabled", "false");
      await expect
        .poll(
          async () =>
            (await automation(page, harness.origin, chat)).desktop.enabled,
        )
        .toBe(false);
    },
  );
});
