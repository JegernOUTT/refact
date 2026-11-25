import { test, expect, type Page } from "@playwright/test";
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { resolve } from "node:path";
import { randomUUID } from "node:crypto";
import { EventBusClient } from "../../src/services/refact/eventBus/client";
import { fetchBusTransport } from "../../src/services/refact/eventBus/transport";

type BoardSnapshot = {
  cards: {
    id: string;
    target_files?: string[];
    comments?: { body: string }[];
  }[];
};

// REFACT_TEST_BINARY, REFACT_TEST_BINARY_SHA256, REFACT_TEST_GUI_SHA256 are mandatory.
// From gui: playwright test -c playwright.planner.config.ts
const live = test.extend<{ origin: string }>({
  origin: async ({ context }, use) => {
    const child = spawn("python3", [resolve("tests/live/planner_engine.py")], {
      stdio: ["pipe", "pipe", "inherit"],
    });
    const exited = new Promise<number | null>((done, reject) => {
      child.once("error", reject);
      child.once("exit", done);
    });
    try {
      const { value, done } = await createInterface({ input: child.stdout })
        [Symbol.asyncIterator]()
        .next();
      expect(done, "owned engine failed to start").toBeFalsy();
      const { origin } = JSON.parse(value as string) as { origin: string };
      expect(origin).toMatch(/^http:\/\/127\.0\.0\.1:\d+$/);
      await context.route("**/*", (route) =>
        new URL(route.request().url()).origin === origin
          ? route.continue()
          : route.abort(),
      );
      await use(origin);
    } finally {
      child.stdin.end();
      expect(await exited).toBe(0);
    }
  },
});

live(
  "a third physical HTTP/1.1 page hydrates without closing either sibling",
  async ({ context, request, origin }, info) => {
    const chats = Array.from({ length: 3 }, () => randomUUID());
    for (const id of chats) {
      const now = new Date().toISOString();
      const response = await request.put(`${origin}/v1/trajectories/${id}`, {
        data: {
          id,
          title: `Fixture ${id}`,
          created_at: now,
          updated_at: now,
          mode: "AGENT",
          tool_use: "agent",
          model: "localstub/foreground-smoke",
          messages: [
            { role: "user", content: `Question ${id}` },
            { role: "assistant", content: `Answer ${id}` },
          ],
        },
      });
      expect(response.ok(), await response.text()).toBeTruthy();
    }
    const evidence: { id: string; ms: number }[] = [];
    const visit = async (page: Page, id: string) => {
      const started = Date.now();
      await page.goto(`${origin}/#/chat/${id}`, {
        waitUntil: "commit",
        timeout: 12_000,
      });
      const panel = page.getByRole("tabpanel");
      await expect(
        panel.getByText(`Question ${id}`, { exact: true }),
      ).toBeVisible();
      await expect(
        panel.getByText(`Answer ${id}`, { exact: true }),
      ).toBeVisible();
      for (const other of chats.filter((chat) => chat !== id))
        await expect(
          panel.getByText(`Answer ${other}`, { exact: true }),
        ).toHaveCount(0);
      expect(
        await page.evaluate(() =>
          performance
            .getEntriesByType("navigation")
            .map(
              (entry) => (entry as PerformanceNavigationTiming).nextHopProtocol,
            ),
        ),
      ).toEqual(["http/1.1"]);
      evidence.push({ id, ms: Date.now() - started });
    };
    const first = await context.newPage();
    await visit(first, chats[0]);
    const second = await context.newPage();
    await visit(second, chats[1]);
    const third = await context.newPage();
    await visit(third, chats[2]);
    await second.close();
    await third.reload({ waitUntil: "commit" });
    await expect(
      third
        .getByRole("tabpanel")
        .getByText(`Answer ${chats[2]}`, { exact: true }),
    ).toBeVisible();
    await third.close();
    const pair = await Promise.all([context.newPage(), context.newPage()]);
    await Promise.all(pair.map((page, i) => visit(page, chats[i + 1])));
    await first.close();
    await pair[0].bringToFront();
    await expect(
      pair[0]
        .getByRole("tabpanel")
        .getByText(`Answer ${chats[1]}`, { exact: true }),
    ).toBeVisible();
    await info.attach("hydration-ms", {
      body: JSON.stringify(evidence),
      contentType: "application/json",
    });
  },
);

live(
  "task.board pushes blank targets and sibling comments; filters distinguish an empty collection",
  async ({ page, context, origin }) => {
    const boardReads: string[] = [];
    await context.route(
      /\/v1\/tasks\/[^/]+\/board(?:\?.*)?$/,
      async (route) => {
        if (route.request().method() === "GET") {
          boardReads.push(route.request().url());
          await route.abort();
        } else {
          await route.fallback();
        }
      },
    );
    await page.goto(origin, { waitUntil: "domcontentloaded" });
    const button = (p: Page, name: string) =>
      p.getByRole("button", { name, exact: true });
    const card = (p: Page, id: string) =>
      p.getByRole("button", { name: new RegExp(`^Open card ${id}:`) });
    await button(page, "More new actions").click();
    await page.getByRole("menuitem", { name: "New Task", exact: true }).click();
    await expect(button(page, "Create card")).toBeVisible();
    const taskId = page.url().split("/").pop();
    if (!taskId) throw new Error("New Task did not navigate to a task");
    const boardUrl = `${origin}/v1/tasks/${taskId}/board`;
    const create = async (id: string, files?: string) => {
      await button(page, "Create card").click();
      const dialog = page.getByRole("dialog");
      await dialog.getByLabel("Card ID", { exact: true }).fill(id);
      await dialog.getByLabel("Title", { exact: true }).fill(`Fixture ${id}`);
      await dialog
        .getByLabel("Instructions", { exact: true })
        .fill("Disposable UI fixture");
      if (files)
        await dialog.getByLabel("Target files", { exact: true }).fill(files);
      const confirm = dialog.getByRole("button", {
        name: "Create card",
        exact: true,
      });
      const updated = dialog.getByRole("button", { name: /Use revision/ });
      if (await updated.isVisible()) await updated.click();
      const response = page.waitForResponse(
        (r) => r.url() === boardUrl && r.request().method() === "POST",
      );
      await confirm.click();
      const parsed = (await (await response).json()) as BoardSnapshot;
      expect(parsed.cards.find((c) => c.id === id)?.target_files).toEqual(
        files ? [files] : [],
      );
      await expect(card(page, id)).toBeVisible();
    };
    await create("CONTROL", "README.md");
    const observer = await context.newPage();
    await observer.goto(page.url());
    await expect(card(observer, "CONTROL")).toBeVisible();
    let board: BoardSnapshot | undefined;
    const bus = new EventBusClient(
      fetchBusTransport(`${origin}/v1/event-bus`),
      {
        hello(identity) {
          if (identity.kind !== "worker")
            throw new Error("Expected owned worker");
          bus.replace([
            {
              topic: "task.board",
              scope: {
                kind: "project",
                project_id: identity.project_id,
                resource_id: taskId,
              },
            },
          ]);
        },
        frame(_id, frame) {
          if (frame.type === "snapshot" && frame.topic === "task.board") {
            board = frame.payload as BoardSnapshot;
          }
        },
        status() {},
        topicError() {},
        invalidate() {
          board = undefined;
        },
      },
    );
    bus.start();
    try {
      await expect
        .poll(() => board?.cards.some((c) => c.id === "CONTROL"))
        .toBe(true);
      await create("BLANK");
      await expect(card(observer, "BLANK")).toBeVisible();
      await card(observer, "CONTROL").click();
      await observer
        .getByPlaceholder("Add a comment...")
        .fill("Comment beside blank target");
      await button(observer, "Comment").click();
      await expect(
        observer
          .getByRole("dialog")
          .getByText("Comment beside blank target", { exact: true }),
      ).toBeVisible();
      await card(page, "CONTROL").click();
      await expect(
        page
          .getByRole("dialog")
          .getByText("Comment beside blank target", { exact: true }),
      ).toBeVisible();
      await button(page, "Close").click();
      await expect
        .poll(
          () =>
            board?.cards
              .find((c) => c.id === "CONTROL")
              ?.comments?.map((c) => c.body),
        )
        .toContain("Comment beside blank target");
      expect(board?.cards.find((c) => c.id === "BLANK")).toHaveProperty(
        "target_files",
        [],
      );
    } finally {
      bus.stop();
    }
    await observer.close();
    await page.reload();
    await expect(card(page, "BLANK")).toBeVisible();
    await page.getByRole("tab", { name: "Documents", exact: true }).click();
    await expect(page.getByText("0 documents", { exact: true })).toBeVisible();
    await expect(page.getByText(/No documents yet/)).toBeVisible();
    await button(page, "New").click();
    const editor = page.getByRole("dialog");
    await editor.getByLabel("Slug").fill("fixture");
    await editor.getByLabel("Name").fill("Unpinned document");
    await editor.getByLabel("Content").fill("Reference only");
    await editor.getByRole("button", { name: "Save", exact: true }).click();
    await expect(page.getByTestId("document-row-fixture")).toBeVisible();
    await expect(page.getByText("1 document", { exact: true })).toBeVisible();
    await page.getByRole("checkbox", { name: "Pinned only" }).click();
    await expect(
      page.getByText("0 of 1 document", { exact: true }),
    ).toBeVisible();
    await expect(
      page.getByText("No documents match the current filters."),
    ).toBeVisible();
    await expect(page.getByText(/No documents yet/)).toHaveCount(0);
    await page.getByRole("checkbox", { name: "Pinned only" }).click();
    await expect(page.getByTestId("document-row-fixture")).toBeVisible();
    await page.setViewportSize({ width: 390, height: 680 });
    await page.goto(`${origin}/#/settings/general`);
    const sections = page.getByRole("combobox", { name: "Settings sections" });
    await expect(sections).toHaveText(/General/);
    await sections.click();
    await page.getByRole("option", { name: "Limits & Budgets" }).click();
    await expect(
      page.getByRole("heading", { name: "Agent coordination" }),
    ).toBeVisible();
    await sections.click();
    await page.getByRole("option", { name: "General", exact: true }).click();
    await expect(
      page.getByText("Theme preview", { exact: true }),
    ).toBeVisible();
    expect(boardReads, "retired GET /v1/tasks/:id/board was attempted").toEqual(
      [],
    );
  },
);
