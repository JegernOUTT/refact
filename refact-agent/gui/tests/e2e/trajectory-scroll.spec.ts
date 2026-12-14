import {
  expect,
  test,
  type Locator,
  type Page,
  type Route,
} from "@playwright/test";

const scroller = (page: Page) => page.locator("[data-virtuoso-scroller]");
const follow = (page: Page) =>
  page.getByRole("button", { name: "Follow stream" });
const row = (page: Page, key: string) =>
  page.locator(`[data-chat-scroll-anchor-key="${key}"]`);
const gap = (page: Page) =>
  scroller(page).evaluate(
    (el) => el.scrollHeight - el.scrollTop - el.clientHeight,
  );

async function open(page: Page, scenario = "") {
  const delayed: Route[] = [];
  await page.route("**/v1/**", async (route) => {
    const { pathname } = new URL(route.request().url());
    if (
      pathname === "/v1/artifacts/resolve" ||
      pathname.startsWith("/v1/chats/scroll/history") ||
      pathname.startsWith("/v1/chats/scroll/messages/")
    )
      delayed.push(route);
    else await route.fulfill({ json: {} });
  });
  await page.route("**/late-diagram.svg", (route) => {
    delayed.push(route);
  });
  await page.goto(`/tests/e2e/trajectory-scroll.html?${scenario}`, {
    waitUntil: "domcontentloaded",
  });
  await expect(row(page, "tail")).toBeInViewport();
  await expect.poll(() => gap(page)).toBeLessThan(2);
  return async () => {
    await expect.poll(() => delayed.length).toBeGreaterThan(0);
    return delayed.shift()!;
  };
}

async function stream(page: Page, count: number) {
  await page.evaluate(async (n) => {
    for (let i = 0; i < n; ++i) {
      await new Promise(requestAnimationFrame);
      window.dispatchEvent(new Event("stream"));
    }
  }, count);
}

async function monitor(page: Page, target?: Locator) {
  const samples = await scroller(page).evaluateHandle(
    (el, item) => {
      // Drive a resize of an isolated box each frame. Its observer runs after the
      // list's resize callbacks but before paint. A plain rAF would sample
      // Virtuoso's temporary prepend margin before its scroll correction.
      const probe = document.createElement("div");
      probe.style.cssText =
        "position:fixed;left:0;top:0;visibility:hidden;contain:strict";
      document.body.append(probe);
      const measure = () => {
        if (!item) return el.scrollHeight - el.clientHeight - el.scrollTop;
        return item.isConnected ? item.getBoundingClientRect().top : NaN;
      };
      const offsets = [measure()];
      const observer = new ResizeObserver(() => offsets.push(measure()));
      observer.observe(probe);
      let frame = 0;
      const tick = () => {
        probe.style.width = probe.style.width === "1px" ? "2px" : "1px";
        frame = requestAnimationFrame(tick);
      };
      tick();
      return () => {
        cancelAnimationFrame(frame);
        observer.disconnect();
        probe.remove();
        return offsets;
      };
    },
    target ? await target.elementHandle() : null,
  );
  return async () => {
    const values = await samples.evaluate(async (finish) => {
      await new Promise(requestAnimationFrame);
      await new Promise(requestAnimationFrame);
      return finish();
    });
    expect(values.length).toBeGreaterThan(2);
    const peak = Math.max(...values.map((v) => Math.abs(v - values[0])));
    console.log(
      `peak ${peak}px / ${values.length} frames ${JSON.stringify([
        ...new Set(values),
      ])}`,
    );
    expect(peak).toBeLessThan(2);
  };
}

test("bottom follow, wheel hold and keyboard navigation during live deltas", async ({
  page,
}) => {
  await open(page);
  const pin = await monitor(page);
  await page.setViewportSize({ width: 1280, height: 600 });
  await expect.poll(() => gap(page)).toBeLessThan(2);
  await page.setViewportSize({ width: 1280, height: 720 });
  await stream(page, 16);
  await expect(
    page.getByText("Batch 17 passed.", { exact: true }),
  ).toBeInViewport();
  await pin();
  await scroller(page).hover();
  await page.mouse.wheel(0, -320);
  await expect.poll(() => gap(page)).toBeGreaterThan(300);
  await expect(follow(page)).toBeVisible();
  const hold = await monitor(page, row(page, "tail"));
  await stream(page, 16);
  await expect(
    page.getByText("Batch 33 passed.", { exact: true }),
  ).toBeAttached();
  await hold();
  await scroller(page).press("End");
  await expect.poll(() => gap(page)).toBeLessThan(2);
  await expect(follow(page)).toBeHidden();
  await scroller(page).press("PageUp");
  await expect.poll(() => gap(page)).toBeGreaterThan(300);
  await expect(follow(page)).toBeVisible();
  await follow(page).click();
  await expect.poll(() => gap(page)).toBeLessThan(2);
  await expect(page.getByTestId("trajectory-tail")).toBeInViewport({
    ratio: 1,
  });
});

test("small upward wheel steps are not undone by concurrent deltas at phone width", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 740 });
  await open(page);
  await stream(page, 28);
  const line = page.getByText("Batch 20 passed.", { exact: true });
  await expect(line).toBeInViewport();
  await scroller(page).hover();
  const top = () => line.evaluate((el) => el.getBoundingClientRect().top);
  const before = await top();
  // One delta per incoming wheel gesture while reading the same long reply.
  await scroller(page).evaluate((el) =>
    el.addEventListener(
      "wheel",
      () => {
        window.dispatchEvent(new Event("stream"));
      },
      { passive: true },
    ),
  );
  for (const amount of [32, 16, 8, 1]) {
    const previous = await top();
    await page.mouse.wheel(0, -amount);
    await expect.poll(top).toBe(previous + amount);
  }
  await expect(follow(page)).toBeVisible();
  await expect(
    page.getByText("Batch 33 passed.", { exact: true }),
  ).toBeAttached();
  const hold = await monitor(page, line);
  await stream(page, 12);
  await hold();
  expect(await top()).toBe(before + 57);
  await page.mouse.wheel(0, 2000);
  await expect(
    page.getByText("Batch 46 passed.", { exact: true }),
  ).toBeAttached();
  await expect.poll(() => gap(page)).toBeLessThan(2);
  await expect(follow(page)).toBeHidden();
});

test("an unavailable artifact does not move the last reply on a late 404", async ({
  page,
}) => {
  const pending = await open(page, "missing-artifact");
  const resolve = await pending();
  const card = page.getByTestId("artifact-card");
  await expect(card).toHaveAttribute("data-state", "loading");
  const hold = await monitor(page, row(page, "tail"));
  await resolve.fulfill({ status: 404 });
  await expect(card).toHaveAttribute("data-state", "error");
  await expect(card.getByRole("button", { name: "Retry" })).toBeVisible();
  await hold();
  await expect.poll(() => gap(page)).toBeLessThan(2);
});

test("landing at the bottom during a pending prepend never offsets the last reply", async ({
  page,
}) => {
  const pending = await open(page, "paged");
  const list = scroller(page);
  const tail = row(page, "tail");
  const baseline = await tail.evaluate(
    (el) => el.getBoundingClientRect().bottom,
  );
  await list.hover();
  await page.mouse.wheel(0, -10000);
  const batch = await pending();
  await expect(row(page, "row-0")).toBeInViewport();
  const samples = await list.evaluateHandle((el) => {
    const list = el.querySelector<HTMLElement>("[data-chat-virtualized-rows]")!;
    const frames: number[][] = [];
    const take = () => {
      const last = el.querySelector('[data-chat-scroll-anchor-key="tail"]');
      frames.push([
        el.scrollHeight - el.clientHeight - el.scrollTop,
        last?.getBoundingClientRect().bottom ?? -1,
        parseFloat(list.style.marginTop) || 0,
      ]);
      if (frames.length < 24) requestAnimationFrame(take);
    };
    const observer = new MutationObserver(() => {
      if (!(parseFloat(list.style.marginTop) > 0)) return;
      observer.disconnect();
      // Land inside Virtuoso's two-frame prepend, before its queued scrollBy.
      el.dispatchEvent(
        new WheelEvent("wheel", { deltaY: 50000, bubbles: true }),
      );
      el.scrollTop = el.scrollHeight;
      requestAnimationFrame(take);
    });
    observer.observe(list, { attributeFilter: ["style"] });
    return frames;
  });
  await batch.fulfill({
    json: {
      start: 216,
      revision: "qa",
      messages: Array.from({ length: 48 }, (_, i) => ({
        role: i % 2 ? "assistant" : "user",
        message_id: `archive-${i}`,
        content: `Message ${i}`.repeat((i % 3) + 1),
      })),
    },
  });
  await expect.poll(() => samples.evaluate((frames) => frames.length)).toBe(24);
  const frames = await samples.jsonValue();
  const first = frames.findIndex(([, bottom]) => bottom >= 0);
  expect(first, JSON.stringify(frames)).toBeGreaterThanOrEqual(0);
  const drift = frames
    .slice(first)
    .map(([gap, bottom]) =>
      Math.max(Math.abs(gap), Math.abs(bottom - baseline)),
    );
  expect(Math.max(...drift), JSON.stringify({ baseline, frames })).toBeLessThan(
    2,
  );
  await expect(follow(page)).toBeHidden();
});

test("fast wheel burst returns to the original edge while the live tail grows", async ({
  page,
}) => {
  await open(page, "rewrite");
  await scroller(page).hover();
  await page.mouse.wheel(0, -900);
  await expect.poll(() => gap(page)).toBe(900);
  await expect(follow(page)).toBeVisible();
  await page.mouse.wheel(0, 150);
  await stream(page, 6);
  await expect(
    page.getByText("Batch 7 passed.", { exact: true }),
  ).toBeAttached();
  for (let i = 0; i < 5; i++) await page.mouse.wheel(0, 150);
  await expect.poll(() => gap(page)).toBeLessThan(2);
  await expect(follow(page)).toBeHidden();
  const pin = await monitor(page);
  await stream(page, 8);
  await pin();
});

test("a fast wheel to the bottom stays pinned as delayed detail expands above", async ({
  page,
}) => {
  const request = await open(page, "detail=49");
  const detail = await request();
  await scroller(page).hover();
  await page.mouse.wheel(0, -600);
  await expect.poll(() => gap(page)).toBe(600);
  await page.mouse.wheel(0, 300);
  await expect.poll(() => gap(page)).toBe(300);
  await expect(follow(page)).toBeVisible();
  const placeholder = row(page, "row-49");
  await expect(placeholder).toContainText("Loading message");
  await Promise.all([
    page.mouse.wheel(0, 300),
    detail.fulfill({
      json: {
        role: "assistant",
        message_id: "row-49",
        content: "Loaded detail.\n\n".repeat(15),
      },
    }),
  ]);
  await expect(placeholder).toContainText("Loaded detail.");
  await expect.poll(() => gap(page)).toBeLessThan(2);
  await expect(follow(page)).toBeHidden();
  const pin = await monitor(page);
  await stream(page, 8);
  await pin();
});

for (const index of [49, 55]) {
  test(`deferred row ${index} above the reader expands while stream grows below`, async ({
    page,
  }) => {
    const request = await open(page, `detail=${index}`);
    const detail = await request();
    await scroller(page).hover();
    await page.mouse.wheel(0, -200);
    await expect.poll(() => gap(page)).toBeGreaterThan(190);
    const placeholder = row(page, `row-${index}`);
    await expect(placeholder).toContainText("Loading message");
    if (index === 49) await expect(placeholder).not.toBeInViewport();
    else await expect(placeholder).toBeInViewport();
    await expect(row(page, "row-60")).toBeInViewport();
    const hold = await monitor(page, row(page, "row-60"));
    await detail.fulfill({
      json: {
        role: "assistant",
        message_id: `row-${index}`,
        content: "Loaded detail.\n\n".repeat(15),
      },
    });
    await stream(page, 12);
    await expect(placeholder).toContainText("Loaded detail.");
    await hold();
    await expect(follow(page)).toBeVisible();
  });
}

for (const reducedMotion of ["reduce", "no-preference"] as const) {
  test(`late image inside a tall streaming message; explicit follow (${reducedMotion})`, async ({
    page,
  }) => {
    await page.emulateMedia({ reducedMotion });
    const request = await open(page, "long");
    const diagram = await request();
    await scroller(page).hover();
    await page.mouse.wheel(0, -450);
    await expect.poll(() => gap(page)).toBeGreaterThan(440);
    const paragraph = page.getByText("Paragraph 50:", { exact: false });
    await expect(paragraph).toBeInViewport();
    const hold = await monitor(page, paragraph);
    await diagram.fulfill({
      contentType: "image/svg+xml",
      body: '<svg xmlns="http://www.w3.org/2000/svg" width="300" height="260"/>',
    });
    await expect
      .poll(() =>
        page
          .getByAltText("Coverage")
          .evaluate((el) => el.getBoundingClientRect().height),
      )
      .toBe(260);
    await stream(page, 10);
    await hold();
    await follow(page).click();
    if (reducedMotion === "reduce") expect(await gap(page)).toBeLessThan(2);
    await expect.poll(() => gap(page)).toBeLessThan(2);
    await expect(page.getByTestId("trajectory-tail")).toBeInViewport({
      ratio: 1,
    });
    await expect(follow(page)).toBeHidden();
  });
}

test("switching from deep inside a reply shows its shorter JSON record then restores the original offset", async ({
  page,
}) => {
  await open(page, "deep");
  const reply = row(page, "row-53");
  await scroller(page).hover();
  await page.mouse.wheel(0, -1750);
  await expect(reply).toBeInViewport();
  const top = () => reply.evaluate((node) => node.getBoundingClientRect().top);
  await expect.poll(top).toBeLessThan(-1000);
  const before = await top();
  const options = page.getByRole("button", { name: "Chat options" });
  await options.click();
  await page.getByRole("menuitem", { name: "Trace" }).click();
  await expect(reply.locator("pre[data-trace-message]")).toBeInViewport();
  await options.click();
  await page.getByRole("menuitem", { name: "Conversation" }).click();
  await expect(reply.locator("[data-assistant-prose]")).toBeInViewport();
  await expect
    .poll(async () => Math.abs((await top()) - before))
    .toBeLessThan(2);
});

test("automatic regrouping waits until the reader releases a visible turn", async ({
  page,
}) => {
  await open(page, "regroup");
  await scroller(page).hover();
  await page.mouse.wheel(0, -200);
  await expect.poll(() => gap(page)).toBeGreaterThan(190);
  const phase = row(page, "row-59");
  await expect(phase).toBeInViewport();
  const hold = await monitor(page, phase);
  await page.evaluate(() => window.dispatchEvent(new Event("regroup")));
  await expect(phase).toBeInViewport();
  await expect(phase).toContainText("Reviewing phase 59.");
  await hold();
  await follow(page).click();
  await expect(
    page.getByText("Later turn 7.", { exact: true }),
  ).toBeInViewport();
  await expect(row(page, "run:row-53")).toBeAttached();
  await expect.poll(() => gap(page)).toBeLessThan(2);
});

test("updating a repeated status never seeks to the first copy higher in the report", async ({
  page,
}) => {
  await open(page, "rewrite&repeat");
  await scroller(page).hover();
  await page.mouse.wheel(0, -450);
  await expect.poll(() => gap(page)).toBeGreaterThan(440);
  const before = await scroller(page).evaluate((el) => el.scrollTop);
  const hold = await monitor(page);
  await page.evaluate(() => window.dispatchEvent(new Event("rewrite-prose")));
  const current = page.getByText("Complete 6.", { exact: true });
  await expect(current).toBeAttached();
  await hold();
  await expect(current).toBeInViewport();
  expect(await scroller(page).evaluate((el) => el.scrollTop)).toBe(before);
});

for (const variant of ["rewrite", "rewrite&balanced"])
  test(`a server rewrite inside a multi-screen reply keeps the same visible paragraph (${variant})`, async ({
    page,
  }) => {
    await open(page, variant);
    await scroller(page).hover();
    await page.mouse.wheel(0, -450);
    await expect.poll(() => gap(page)).toBeGreaterThan(440);
    const paragraph = page.getByText("Paragraph 50:", { exact: false });
    await expect(paragraph).toBeInViewport();
    const before = await paragraph.evaluate(
      (el) => el.getBoundingClientRect().top,
    );
    const samples = await page.evaluate(async () => {
      const ys: number[] = [];
      window.dispatchEvent(new Event("rewrite-prose"));
      for (let frame = 0; frame < 24; frame++) {
        await new Promise(requestAnimationFrame);
        await new Promise((resolve) => setTimeout(resolve, 0));
        const match = Array.from(document.querySelectorAll("p")).find(
          (el) => el.textContent?.startsWith("Paragraph 50:"),
        );
        ys.push(match?.getBoundingClientRect().top ?? -1);
      }
      return ys;
    });
    await expect(
      page.getByText("Earlier context.", { exact: true }),
    ).toHaveCount(12);
    expect(
      Math.max(...samples.map((y) => Math.abs(y - before))),
      JSON.stringify({ before, samples }),
    ).toBeLessThan(2);
    await expect(follow(page)).toBeVisible();
  });

test("a changed server revision reloads the visible archive in place without showing stale rows", async ({
  page,
}) => {
  const request = await open(page, "paged");
  const messages = Array.from({ length: 264 }, (_, i) => ({
    role: i % 2 ? "assistant" : "user",
    message_id: `archive-${i}`,
    content: `Archived ${i}.`,
  }));
  await scroller(page).press("Home");
  await (
    await request()
  ).fulfill({ json: { start: 0, revision: "qa", messages } });
  await expect(row(page, "history:264:263:archive-263")).toBeAttached();
  await scroller(page).hover();
  await page.mouse.wheel(0, -800);
  const item = row(page, "history:264:258:archive-258");
  await expect(item).toBeInViewport();
  await expect(item).toContainText("Archived 258.");
  const hold = await monitor(page, item);
  await page.evaluate(() => window.dispatchEvent(new Event("revise-archive")));
  await expect(item.locator("[data-history-placeholder]")).toBeInViewport();
  await expect(item).not.toContainText("Archived 258.");
  const next = await request();
  expect(new URL(next.request().url()).searchParams.get("revision")).toBe(
    "qa-2",
  );
  messages[258].content = "Revised 258.";
  await stream(page, 4);
  await next.fulfill({ json: { start: 0, revision: "qa-2", messages } });
  await expect(item).toContainText("Revised 258.");
  await hold();
  await expect(follow(page)).toBeVisible();
});

for (const reducedMotion of ["reduce", "no-preference"] as const)
  test(`new tools fold with motion only while streaming (${reducedMotion})`, async ({
    page,
  }) => {
    await page.emulateMedia({ reducedMotion });
    await open(page, "paged");
    await page.evaluate(() => {
      const seen: string[] = [];
      Object.assign(window, { folds: seen });
      document.addEventListener("animationstart", (e) => {
        if (
          e.target instanceof Element &&
          e.target.closest('[data-testid="tool-run-row"]') &&
          e.animationName.includes("foldIn")
        )
          seen.push(e.animationName);
      });
    });
    for (let n = 0; n < 3; n++) {
      await page.evaluate(() => window.dispatchEvent(new Event("fold-tool")));
      await expect(row(page, `work-${65 + n}`)).toBeInViewport();
      await expect.poll(() => gap(page)).toBeLessThan(2);
    }
    const group = page.getByTestId("tool-run-group").last();
    await expect(group.locator("[data-tool-run-count]")).toHaveText("2 calls");
    await expect
      .poll(() =>
        page.evaluate(
          () => (window as Window & { folds: string[] }).folds.length,
        ),
      )
      .toBe(reducedMotion === "reduce" ? 0 : 2);
  });

test("a fast upward wheel holds the first visible item on every frame across compact prepends", async ({
  page,
}) => {
  const request = await open(page, "paged");
  await scroller(page).hover();
  await page.mouse.wheel(0, -10000);
  const batch = await request();
  const target = row(page, "row-0");
  await expect(target).toBeInViewport();
  const frames = await target.evaluateHandle((node) => {
    const values: number[] = [];
    let raf = 0;
    const sample = () => {
      values.push(node.isConnected ? node.getBoundingClientRect().top : NaN);
      raf = requestAnimationFrame(sample);
    };
    sample();
    return () => {
      cancelAnimationFrame(raf);
      return values;
    };
  });
  await batch.fulfill({
    json: {
      start: 262,
      revision: "qa",
      messages: [
        {
          role: "event",
          message_id: "first",
          source: "agents.progress",
          subkind: "system_notice",
          content: "First",
        },
        {
          role: "event",
          message_id: "last",
          source: "agents.progress",
          subkind: "system_notice",
          content: "Last",
        },
      ],
    },
  });
  await expect(page.getByTestId("tool-run-toggle").first()).toBeAttached();
  for (let n = 1; n <= 3; n++) {
    const more = await request();
    const before = Number(
      new URL(more.request().url()).searchParams.get("before"),
    );
    await more.fulfill({
      json: {
        start: before - 2,
        revision: "qa",
        messages: [
          {
            role: "event",
            message_id: `note-${n}`,
            source: "agents.progress",
            subkind: "system_notice",
            content: "Note",
          },
          { role: "user", message_id: `request-${n}`, content: `Request ${n}` },
        ],
      },
    });
    await expect(
      page.getByText(`Request ${n}`, { exact: true }),
    ).toBeAttached();
  }
  const samples = await frames.evaluate(async (stop) => {
    for (let n = 0; n < 8; n++) await new Promise(requestAnimationFrame);
    return stop();
  });
  expect(
    Math.max(...samples.map((v) => Math.abs(v - samples[0]))),
    JSON.stringify(samples),
  ).toBeLessThan(2);
});

test("delayed history prepend, eviction and rehydration", async ({ page }) => {
  const request = await open(page, "paged&evict");
  const history = {
    start: 0,
    revision: "qa",
    messages: Array.from({ length: 264 }, (_, index) => ({
      role: index % 2 ? "assistant" : "user",
      message_id: `archive-${index}`,
      content: `Archived ${index}. ` + "Check the build. ".repeat(index % 4),
    })),
  };
  const home = async () => {
    await scroller(page).press("Home");
    await expect
      .poll(() => scroller(page).evaluate((el) => el.scrollTop))
      .toBeLessThan(2);
    return request();
  };
  const prepend = await home();
  await expect(row(page, "row-0")).toBeInViewport();
  const hold = await monitor(page, row(page, "row-0"));
  await stream(page, 4);
  await prepend.fulfill({ json: history });
  await expect(row(page, "history:264:263:archive-263")).toBeAttached();
  await hold();
  await follow(page).click();
  await expect.poll(() => gap(page)).toBeLessThan(2);
  const reload = await home();
  const first = row(page, "history:264:0:archive-0");
  await expect(first.locator("[data-history-placeholder]")).toBeInViewport();
  const placeholder = first.locator("[data-history-placeholder]");
  await expect(placeholder).toHaveClass(/rf-shimmer/);
  expect(
    await placeholder.evaluate(
      (el) => getComputedStyle(el, "::after").animationName,
    ),
  ).not.toBe("none");
  await page.emulateMedia({ reducedMotion: "reduce" });
  expect(
    await placeholder.evaluate(
      (el) => getComputedStyle(el, "::after").animationName,
    ),
  ).toBe("none");
  const restored = await monitor(page, first);
  await reload.fulfill({ json: history });
  await expect(first).toContainText("Archived 0.");
  await restored();
  await page.getByRole("button", { name: "Find or jump" }).click();
  await page.getByRole("button", { name: "Jump to latest" }).click();
  await expect(
    page.getByText("Batch 5 passed.", { exact: true }),
  ).toBeInViewport();
  await expect.poll(() => gap(page)).toBeLessThan(2);
});
