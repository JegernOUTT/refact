import { expect, test, type Page } from "@playwright/test";
import type { setUpStore } from "../../src/app/store";

const CHAT_ID = "showcase-chat";
const ARTIFACTS_DIR = `/home/user/.refact/chats/${CHAT_ID}/artifacts`;
const PNG_BASE64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

const HTML = `<!doctype html><html><body style="margin:0;font-family:sans-serif">
<header style="background:#2f6fde;color:white;padding:24px 32px"><h1 style="margin:0">Quarterly revenue</h1></header>
<main style="padding:24px 32px"><p>Revenue grew 18% quarter over quarter.</p>
<div style="display:flex;gap:12px;align-items:flex-end;height:160px">
<div style="background:#2f6fde;width:60px;height:60px"></div>
<div style="background:#2f6fde;width:60px;height:100px"></div>
<div style="background:#2f6fde;width:60px;height:140px"></div>
</div></main></body></html>`;
const CSV =
  "region,quarter,revenue,growth\nNorth,Q3,1204000,0.12\nSouth,Q3,983000,0.08\nEast,Q3,1530000,0.21\nWest,Q3,770500,0.04\n";
const MARKDOWN =
  "# Analysis notes\n\nThe **east** region outperformed every other region.\n\n- Seasonality removed\n- Currency normalized\n";

type FileEntry = {
  content: string;
  bytes: number;
  binary?: boolean;
  image?: string;
};

const FILES: Record<string, FileEntry> = {
  "reports/quarterly-revenue-dashboard.html": { content: HTML, bytes: 18_432 },
  "charts/revenue-by-region.png": {
    content: "",
    bytes: 68,
    binary: true,
    image: PNG_BASE64,
  },
  "data/revenue_by_region_q3_2026_final_cleaned_export.csv": {
    content: CSV,
    bytes: 1_572_864,
  },
  "notes/analysis.md": { content: MARKDOWN, bytes: 512 },
  "inline/summary.txt": { content: "Summary of the run\n", bytes: 19 },
};

const link = (relPath: string, title: string) =>
  `[${title}](refact://artifact/${CHAT_ID}/${relPath})`;

const MESSAGE = [
  "Here is everything the analysis produced:",
  "",
  link("reports/quarterly-revenue-dashboard.html", "Revenue dashboard"),
  "",
  link("charts/revenue-by-region.png", "Revenue by region chart"),
  "",
  link(
    "data/revenue_by_region_q3_2026_final_cleaned_export.csv",
    "revenue_by_region_q3_2026_final_cleaned_export.csv",
  ),
  "",
  link("notes/analysis.md", "Analysis notes"),
  "",
  link("missing/deleted-report.pdf", "Deleted report"),
  "",
  `The short ${link(
    "inline/summary.txt",
    "summary.txt",
  )} file sums it up in one paragraph.`,
].join("\n");

async function mockArtifacts(page: Page, reads: string[]) {
  await page.route("**/v1/artifacts/resolve?**", async (route) => {
    const url = new URL(route.request().url());
    const relPath = url.searchParams.get("path") ?? "";
    const file = FILES[relPath];
    await route.fulfill({
      json: {
        chat_id: url.searchParams.get("chat_id"),
        rel_path: relPath,
        path: `${ARTIFACTS_DIR}/${relPath}`,
        artifacts_dir: ARTIFACTS_DIR,
        exists: file !== undefined,
        bytes: file ? file.bytes : null,
        modified_at_ms: file ? 1_790_000_000_000 : null,
      },
    });
  });
  const fulfillRead = async (
    route: Parameters<Parameters<Page["route"]>[1]>[0],
    path: string,
  ) => {
    reads.push(path);
    const file = path.startsWith(`${ARTIFACTS_DIR}/`)
      ? FILES[path.slice(ARTIFACTS_DIR.length + 1)]
      : undefined;
    if (!file) {
      await route.fulfill({ status: 404, json: { detail: "File not found" } });
      return;
    }
    await route.fulfill({
      json: {
        path,
        content: file.content,
        language: null,
        size: file.bytes,
        truncated: false,
        line_start: null,
        line_end: null,
        mtime_ms: 1,
        binary: file.binary ?? false,
        can_edit: false,
        ...(file.image
          ? { image_mime: "image/png", image_data: file.image }
          : {}),
      },
    });
  };
  await page.route("**/v1/files/read?**", async (route) => {
    const url = new URL(route.request().url());
    await fulfillRead(route, url.searchParams.get("path") ?? "");
  });
  await page.route("**/v1/files/open", async (route) => {
    const body = route.request().postDataJSON() as { path?: string };
    await fulfillRead(route, body.path ?? "");
  });
}

async function renderArtifactMessage(
  page: Page,
  message = MESSAGE,
  theme = "dark",
) {
  await page.goto(
    `/tests/e2e/route-showcase.html?route=chat-dnd&toolbar_alignment&unsplit&active=0&theme=${theme}`,
  );
  await page.evaluate(
    ({ chatId, content }) => {
      const store = (
        window as unknown as {
          __toolbarAlignmentStore: ReturnType<typeof setUpStore>;
        }
      ).__toolbarAlignmentStore;
      const thread = store.getState().chat.threads[chatId]!.thread;
      store.dispatch({
        type: "chatThread/applyChatEvent",
        payload: {
          type: "snapshot",
          chat_id: chatId,
          seq: "1",
          thread,
          runtime: {
            state: "idle",
            paused: false,
            error: null,
            queue_size: 0,
            pause_reasons: [],
            queued_items: [],
          },
          messages: [
            {
              role: "user",
              message_id: "artifact-user",
              content: "Analyse the revenue data",
            },
            {
              role: "assistant",
              message_id: "artifact-assistant",
              content,
            },
          ],
          background_agents: [],
        },
      });
    },
    { chatId: CHAT_ID, content: message },
  );
}

test("renders artifact cards and chips and opens the resolved absolute path", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1200, height: 900 });
  const reads: string[] = [];
  await mockArtifacts(page, reads);
  await renderArtifactMessage(page);

  const cards = page.getByTestId("artifact-card");
  await expect(cards).toHaveCount(5);
  for (const index of [0, 1, 2, 3, 4]) {
    await cards.nth(index).scrollIntoViewIfNeeded();
  }
  await expect(cards.nth(0)).toContainText("Revenue dashboard");
  await expect(cards.nth(0)).toContainText(
    "HTML · 18 KB · reports/quarterly-revenue-dashboard.html",
  );
  await expect(cards.nth(1)).toContainText("Revenue by region chart");
  await expect(cards.nth(1)).toContainText(
    "PNG · 68 B · charts/revenue-by-region.png",
  );
  await expect(cards.nth(2)).toContainText(
    "CSV · 1.5 MB · data/revenue_by_region_q3_2026_final_cleaned_export.csv",
  );
  await expect(cards.nth(3)).toContainText(
    "Markdown · 512 B · notes/analysis.md",
  );
  await expect(cards.nth(4)).toContainText(
    "File not found · missing/deleted-report.pdf",
  );

  await expect(
    page
      .frameLocator('iframe[title="Preview of Revenue dashboard"]')
      .getByText("Quarterly revenue"),
  ).toBeVisible();
  await expect(
    cards.nth(1).getByTestId("artifact-preview-image"),
  ).toHaveAttribute("src", `data:image/png;base64,${PNG_BASE64}`);
  await expect(
    cards.nth(2).getByTestId("artifact-preview-table"),
  ).toContainText("revenue");
  await expect(cards.nth(3).getByTestId("artifact-preview-text")).toContainText(
    "outperformed",
  );

  const chip = page.getByTestId("artifact-chip");
  await expect(chip).toHaveCount(1);
  await expect(chip).toHaveText("summary.txt");
  await expect(chip.locator("xpath=..")).toContainText(
    "The short summary.txt file sums it up in one paragraph.",
  );

  const missing = page.getByRole("button", {
    name: "Open Deleted report",
    exact: true,
  });
  await expect(missing).toBeDisabled();
  await expect(cards.nth(4)).toHaveAttribute("data-state", "missing");

  const htmlPath = `${ARTIFACTS_DIR}/reports/quarterly-revenue-dashboard.html`;
  const readsBeforeOpen = reads.length;
  await page
    .getByRole("button", { name: "Open Revenue dashboard", exact: true })
    .click();
  await expect.poll(() => reads.slice(readsBeforeOpen)).toContain(htmlPath);
  await expect(
    page.getByRole("tab", { name: /quarterly-revenue-dashboard\.html/ }),
  ).toBeVisible();
  expect(reads.every((path) => path.startsWith(`${ARTIFACTS_DIR}/`))).toBe(
    true,
  );
});

const mixedReply = [
  "## Rendered answer",
  "First paragraph.",
  "Second paragraph with `inline code` and [the reference](https://example.org/docs).",
  "| Kind | Count |\n| --- | ---: |\n| Snapshots with full transparency retained in the downloaded image | 42 |",
  '```ts\nconst key = "' + "wide-".repeat(32) + '";\n```',
  "```mermaid\nflowchart LR\n  Parse --> Render --> Preview\n```",
  '```svg\n<svg viewBox="0 0 120 20" xmlns="http://www.w3.org/2000/svg"><title>Plot</title><path stroke="currentColor" d="M0 10H120"/></svg>\n```',
  "```html\n<button onclick=\"this.textContent='Done'\">Try it</button>\n```",
  `![Sample](data:image/png;base64,${PNG_BASE64})`,
].join("\n\n");

for (const [width, theme] of [
  [375, "light"],
  [1280, "dark"],
] as const) {
  test(`mixed Markdown keeps actions off the content at ${width}px in ${theme}`, async ({
    page,
  }) => {
    test.setTimeout(60_000);
    await page.setViewportSize({ width, height: 1400 });
    await page.emulateMedia({ reducedMotion: "reduce", colorScheme: theme });
    await renderArtifactMessage(page, mixedReply, theme);
    const answer = page
      .getByRole("heading", { name: "Rendered answer" })
      .locator("..");
    const canvas = answer.getByTestId("mermaid-canvas");
    await expect(canvas).toBeVisible({ timeout: 30_000 });
    const block = answer.locator("pre");
    await expect(block).toHaveCount(1);
    await expect(answer.locator("pre pre, pre iframe, pre button")).toHaveCount(
      0,
    );
    await expect(answer.getByText("HTML Preview", { exact: true })).toHaveCount(
      0,
    );
    await expect(answer.getByRole("cell", { name: "42" })).toHaveCSS(
      "text-align",
      "right",
    );
    const table = answer.getByRole("region", { name: "Table" });
    expect(
      await table.evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
    ).toBe(true);
    await expect(answer.getByRole("img", { name: "Sample" })).toBeVisible();
    await expect(
      answer.locator("svg title").filter({ hasText: "Plot" }),
    ).toHaveCount(1);
    expect(
      await answer.evaluate((el) => {
        const [first, second] = el.querySelectorAll("p");
        return (
          second.getBoundingClientRect().top >
            first.getBoundingClientRect().bottom &&
          el.scrollWidth <= el.clientWidth
        );
      }),
    ).toBe(true);
    expect(await block.evaluate((el) => el.scrollWidth > el.clientWidth)).toBe(
      true,
    );
    expect(
      await canvas.evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
    ).toBe(true);
    await canvas.hover();
    await expect(answer.getByRole("button", { name: "Zoom in" })).toBeVisible();
    await canvas.focus();
    await page.keyboard.press("Tab");
    const zoom = answer.getByRole("button", { name: "Zoom in" });
    await expect(zoom).toBeFocused();
    await expect(zoom.locator("..")).toHaveCSS("opacity", "1");
    const diagram = await canvas.boundingBox();
    const controls = await zoom.locator("..").boundingBox();
    if (!diagram || !controls) throw new Error("Missing diagram controls");
    expect(
      controls.x >= diagram.x + diagram.width - 1 ||
        controls.y >= diagram.y + diagram.height - 1,
    ).toBe(true);
    await zoom.press("Enter");
    await expect(answer.getByText("140%")).toBeVisible();
    await answer.getByRole("button", { name: "Reset zoom to 100%" }).click();
    await expect(answer.getByText("100%")).toBeVisible();
    const source = zoom
      .locator("..")
      .getByRole("button", { name: "Show source" });
    await source.click();
    const back = answer.getByRole("button", { name: "Show diagram" });
    await expect(back).toBeFocused();
    const code = answer.locator("pre").filter({ hasText: "Parse --> Render" });
    await expect(code).toBeVisible();
    if (width === 1280) {
      const sourceBox = await code.boundingBox();
      const backBox = await back.boundingBox();
      if (!sourceBox || !backBox) throw new Error("Missing source or toggle");
      expect(backBox.y).toBeLessThan(sourceBox.y + sourceBox.height);
    }
    await back.press("Enter");
    await expect(canvas).toBeVisible();
    const frame = answer.locator('iframe[title="HTML Preview"]');
    await expect(frame).toHaveAttribute("sandbox", "allow-scripts");
    await frame.contentFrame().getByRole("button", { name: "Try it" }).click();
    await expect(
      frame.contentFrame().getByRole("button", { name: "Done" }),
    ).toBeVisible();
    await expect
      .poll(() => frame.evaluate((el) => el.clientHeight))
      .toBeLessThan(100);
    await answer.getByRole("button", { name: "Collapse preview" }).focus();
    await page.keyboard.press("Enter");
    const expand = answer.getByRole("button", { name: "Expand preview" });
    await expect(expand).toBeFocused();
    await expect(frame).toHaveCount(0);
    await expand.press("Enter");
    await expect(frame).toBeVisible();
  });
}

test.describe("touch input", () => {
  test.use({
    hasTouch: true,
    isMobile: true,
    viewport: { width: 320, height: 1200 },
  });

  test("exposes preview actions without hover and keeps tiny images tappable", async ({
    page,
  }) => {
    await renderArtifactMessage(
      page,
      [
        "```html\n<button>Try it</button>\n```",
        `![Sample](data:image/png;base64,${PNG_BASE64})`,
      ].join("\n\n"),
    );
    const collapse = page.getByRole("button", { name: "Collapse preview" });
    const picture = page.getByRole("button", { name: "Open image: Sample" });
    await expect(collapse.locator("..")).toHaveCSS("opacity", "1");
    for (const button of [picture, collapse]) {
      const size = await button.boundingBox();
      if (!size) throw new Error("Missing touch target");
      expect(Math.min(size.width, size.height)).toBeGreaterThanOrEqual(28);
    }
    await collapse.tap();
    await expect(page.getByTitle("HTML Preview")).toHaveCount(0);
    await page.getByRole("button", { name: "Expand preview" }).tap();
    await expect(page.getByTitle("HTML Preview")).toBeVisible();
    const opened = page.context().waitForEvent("page");
    await page.getByRole("button", { name: "Open in new tab" }).tap();
    const tab = await opened;
    await expect(tab.locator("iframe")).toBeVisible();
    expect(await tab.evaluate(() => innerWidth)).toBe(320);
    await tab.close();
    await picture.tap();
    await expect(page.getByRole("dialog", { name: "Sample" })).toBeVisible();
  });
});

test("opens HTML in a sandboxed tab without starting an unsolicited download", async ({
  page,
  context,
}) => {
  const downloads: string[] = [];
  page.on("download", (download) =>
    downloads.push(download.suggestedFilename()),
  );
  await renderArtifactMessage(
    page,
    [
      "```html",
      '<p id="result">Waiting</p>',
      `<script>document.getElementById("result").textContent = "Ready";</script>`,
      "```",
    ].join("\n"),
  );
  const open = page.getByRole("button", {
    name: "Open in new tab",
    exact: true,
  });
  await open.focus();
  const opened = context.waitForEvent("page");
  await open.press("Enter");
  const tab = await opened;
  const frame = tab.locator("iframe");
  await expect(frame).toHaveAttribute("sandbox", "allow-scripts");
  await expect(frame).toHaveAttribute("referrerpolicy", "no-referrer");
  await expect(frame.contentFrame().getByText("Ready")).toBeVisible();
  await expect(tab.locator("body > script, body > p")).toHaveCount(0);
  expect(await tab.evaluate(() => window.opener === null)).toBe(true);
  expect(downloads).toEqual([]);
  await tab.close();
  const requested = page.waitForEvent("download");
  await page.getByRole("button", { name: "Download HTML file" }).press("Enter");
  expect((await requested).suggestedFilename()).toBe("artifact.html");
});
