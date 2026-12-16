import {
  expect,
  test,
  type Locator,
  type Page,
  type Route,
} from "@playwright/test";

const scroller = (page: Page) =>
  page.locator('[data-virtuoso-scroller="true"]');

async function checkWidth(page: Page, content: Locator) {
  for (const locator of [page.locator("html"), scroller(page), content]) {
    const width = await locator.evaluate(
      (el) => el.scrollWidth - el.clientWidth,
    );
    expect(width).toBeLessThanOrEqual(1);
  }
}

// Observe the transition too: a late restoration to zero can hide a jump.
async function watchGrowth(page: Page) {
  const peak = await scroller(page).evaluateHandle((el) => {
    let max = el.scrollTop;
    const sample = () => {
      max = Math.max(max, el.scrollTop);
    };
    el.addEventListener("scroll", sample);
    return () => {
      el.removeEventListener("scroll", sample);
      return Math.max(max, el.scrollTop);
    };
  });
  return async () => {
    await expect
      .poll(() =>
        scroller(page).evaluate((el) => {
          const row = el.querySelector("[data-known-size]");
          return (
            row &&
            row.clientHeight > el.clientHeight &&
            Math.abs(
              Number(row.getAttribute("data-known-size")) - row.clientHeight,
            ) < 1
          );
        }),
      )
      .toBe(true);
    expect(await peak.evaluate((stop) => stop())).toBeLessThanOrEqual(1);
    await peak.dispose();
  };
}

async function scrollAcross(wide: Locator) {
  await wide.scrollIntoViewIfNeeded();
  const offset = await wide.evaluate((el) => {
    el.scrollLeft = el.scrollWidth;
    return el.scrollLeft;
  });
  expect(offset).toBeGreaterThan(0);
  await expect(wide).toHaveCSS("overflow-x", "auto");
}

for (const width of [360, 1440]) {
  test.describe(`${width}px`, () => {
    test.use({ viewport: { width, height: 800 }, colorScheme: "dark" });
    test.beforeEach(async ({ page }) => {
      await page.route("**/v1/**", (route) =>
        route.fulfill({ json: { links: [], users: [] } }),
      );
    });
    test("very long user message expands in place and folds back", async ({
      page,
    }) => {
      await page.goto("/tests/e2e/trajectory-large.html?case=user");
      const bubble = page.locator("[data-user-message]");
      const more = bubble.getByRole("button", { name: "Show more" });
      const less = bubble.getByRole("button", { name: "Show less" });
      const start = bubble.getByText("Request start", { exact: true });
      const end = bubble.getByText("Request end", { exact: true });
      await expect(more).toBeInViewport();
      await expect(start).toBeInViewport();
      await expect(end).toHaveCount(0);
      await expect(more).toHaveAttribute("data-message-preview", "bounded");
      const initial = await bubble.evaluate((el) => el.clientHeight);
      const checkGrowth = await watchGrowth(page);
      await more.click();
      await expect(less).toHaveAttribute("aria-expanded", "true");
      await expect(less).toBeFocused();
      await expect(bubble).toHaveCSS("outline-style", "none");
      await expect(bubble.locator("strong")).toHaveCount(256);
      await checkGrowth();
      await checkWidth(page, bubble);
      await expect(start).toBeInViewport();
      await page.mouse.move(width / 2, 400);
      await page.mouse.wheel(0, 200000);
      await expect(less).toBeInViewport();
      await expect(end).toBeInViewport();
      await less.click();
      await expect(more).toHaveAttribute("aria-expanded", "false");
      await expect(bubble).toHaveCSS("outline-style", "none");
      const menu = bubble.getByRole("button", { name: "Message actions" });
      await menu.click();
      await expect(
        page.getByRole("group", { name: "Message actions" }),
      ).toBeVisible();
      await page.keyboard.press("Escape");
      await expect(menu).toBeFocused();
      await expect(bubble).toHaveCSS("outline-style", "none");
      await expect(more).toBeInViewport();
      await expect(end).toHaveCount(0);
      expect(await bubble.evaluate((el) => el.clientHeight)).toBe(initial);
      await checkWidth(page, bubble);
      await expect(page.getByTestId("trajectory-follow")).toHaveCount(0);
    });

    test("search reveals selectable text beyond a folded request preview", async ({
      page,
    }) => {
      await page.goto("/tests/e2e/trajectory-large.html?case=user");
      const bubble = page.locator("[data-user-message]");
      const end = bubble.getByText("Request end", { exact: true });
      await expect(
        bubble.getByRole("button", { name: "Show more" }),
      ).toBeVisible();
      await expect(end).toHaveCount(0);
      await page.keyboard.press("/");
      const input = page.getByRole("combobox", {
        name: "Search the conversation",
      });
      await input.fill("Request end");
      await expect(page.getByRole("option")).toHaveCount(1);
      await input.press("Enter");
      await expect(end).toBeFocused();
      await expect(end).toBeInViewport();
      // The preview toggle's anchor restoration must not undo the search jump.
      const drift = await end.evaluate(async (el) => {
        const top = el.getBoundingClientRect().top;
        let peak = 0;
        for (let i = 0; i < 20; i++) {
          await new Promise(requestAnimationFrame);
          peak = Math.max(peak, Math.abs(el.getBoundingClientRect().top - top));
        }
        return peak;
      });
      expect(drift).toBeLessThanOrEqual(1);
      await end.selectText();
      expect(await page.evaluate(() => window.getSelection()?.toString())).toBe(
        "Request end",
      );
    });

    for (const needle of ["MatchClipped", "MatchInProse", "MatchInCode"])
      test(`search scrolls to the actual line and column of ${needle}`, async ({
        page,
      }) => {
        await page.goto(
          `/tests/e2e/trajectory-large.html?case=${
            needle === "MatchClipped" ? "clipped" : "matches"
          }`,
        );
        const bubble = page.locator("[data-user-message]");
        await expect(
          bubble.getByRole("button", { name: "Show more" }),
        ).toBeVisible();
        await page.keyboard.press("/");
        const input = page.getByRole("combobox", {
          name: "Search the conversation",
        });
        await input.fill(needle);
        await expect(page.getByRole("option")).toHaveCount(1);
        await input.press("Enter");
        await expect(
          bubble.locator("[data-trajectory-highlight]"),
        ).toBeFocused();
        const visible = () =>
          bubble.evaluate((el, term) => {
            const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
            for (let node = walker.nextNode(); node; node = walker.nextNode()) {
              const index = node.textContent?.indexOf(term) ?? -1;
              if (index < 0) continue;
              const range = document.createRange();
              range.setStart(node, index);
              range.setEnd(node, index + term.length);
              const bounds = el
                .closest("[data-virtuoso-scroller]")!
                .getBoundingClientRect();
              const clip =
                node.parentElement?.closest("pre")?.getBoundingClientRect() ??
                bounds;
              const rect = range.getBoundingClientRect();
              return (
                rect.top >= Math.max(bounds.top, clip.top) - 1 &&
                rect.bottom <= Math.min(bounds.bottom, clip.bottom) + 1 &&
                rect.left >= Math.max(bounds.left, clip.left) - 1 &&
                rect.right <= Math.min(bounds.right, clip.right) + 1
              );
            }
            return false;
          }, needle);
        await expect.poll(visible).toBe(true);
        await checkWidth(page, bubble);
      });

    test("large markdown keeps all paragraphs, tokens, table and code accessible", async ({
      page,
    }) => {
      await page.goto("/tests/e2e/trajectory-large.html?case=assistant");
      const prose = page.locator("[data-assistant-prose]");
      await expect(
        prose.getByText("Report end", { exact: true }),
      ).toBeInViewport();
      const token = "x".repeat(8192);
      const unbroken = prose
        .getByText(token, { exact: true })
        .and(prose.locator("p"));
      await checkWidth(page, unbroken);
      await expect(prose.locator("strong")).toHaveCount(256);
      const inline = prose.locator("p code");
      await expect(inline).toHaveText(token);
      const glyphBounds = await inline.evaluate((el) => {
        const range = document.createRange();
        range.selectNodeContents(el);
        const text = range.getBoundingClientRect();
        const box = el.parentElement!.getBoundingClientRect();
        return { left: text.left - box.left, right: box.right - text.right };
      });
      expect(glyphBounds.right).toBeGreaterThanOrEqual(0);
      expect(glyphBounds.left).toBeGreaterThanOrEqual(0);
      await expect(prose.getByRole("cell")).toHaveCount(800);
      expect(await prose.locator("pre code").textContent()).toBe(
        `${"const value = 42;\n".repeat(3000)}// ${token} END`,
      );
      await scrollAcross(prose.locator("pre"));
      await scrollAcross(prose.getByRole("region", { name: "Table" }));
      const lastCell = prose.getByText("EndOfRow39");
      await lastCell.scrollIntoViewIfNeeded();
      await expect(lastCell).toBeInViewport();
      const heading = prose.getByRole("heading", { name: "Report start" });
      await heading.scrollIntoViewIfNeeded();
      await expect(heading).toBeInViewport();
    });

    for (const scenario of ["deferred", "positional"]) {
      test(`${scenario} row is requested only on approach and retains the entire result`, async ({
        page,
      }) => {
        const requests: Route[] = [];
        await page.route("**/v1/chats/large/**", (route) => {
          requests.push(route);
        });
        await page.goto(`/tests/e2e/trajectory-large.html?case=${scenario}`);
        const latest = page.getByText("Recent turn 99", { exact: true });
        await expect(latest).toBeVisible();
        await expect(page.getByTestId("chat-loading")).toHaveCount(0);
        await expect(latest).toBeInViewport();
        await expect(
          page.getByText("Recent turn 0", { exact: true }),
        ).toHaveCount(0);
        expect(requests).toHaveLength(0);
        await page.mouse.move(width / 2, 400);
        await page.mouse.wheel(0, -20000);
        const placeholder = page.getByText("Loading message…");
        await expect(placeholder).toBeInViewport();
        await expect.poll(() => requests.length).toBe(1);
        const url = new URL(requests[0].request().url());
        const positional = scenario === "positional";
        expect(url.pathname).toBe(
          positional
            ? "/v1/chats/large/history/message"
            : "/v1/chats/large/messages/detail",
        );
        if (positional) {
          expect(url.searchParams.get("index")).toBe("0");
          expect(url.searchParams.get("revision")).toBe("original");
        }
        const token = "z".repeat(131072);
        const prefix = positional
          ? '<img src="/ignored">\n**literal**\t[link](/ignored)'
          : "Detail start";
        const content = `${prefix}\n\n${token}\n\nDetail end`;
        const checkGrowth = positional ? null : await watchGrowth(page);
        await requests[0].fulfill({
          json: {
            role: positional ? "tool" : "assistant",
            tool_call_id: "call",
            message_id: "detail",
            content,
          },
        });
        await expect(placeholder).toHaveCount(0);
        const detail = page.locator(
          positional ? "pre" : "[data-assistant-prose]",
        );
        await expect(detail).toBeVisible();
        if (positional) {
          expect(await detail.textContent()).toBe(content);
          await expect(detail.locator("img, a, strong")).toHaveCount(0);
          await scrollAcross(detail);
        } else {
          await checkGrowth?.();
          await expect(detail.getByText("Detail start")).toBeInViewport();
          expect(await detail.locator("p").allTextContents()).toEqual([
            "Detail start",
            token,
            "Detail end",
          ]);
          const end = detail.getByText("Detail end", { exact: true });
          await end.scrollIntoViewIfNeeded();
          await expect(end).toBeInViewport();
        }
        await checkWidth(
          page,
          page.locator("[data-chat-scroll-anchor-item]").first(),
        );
        expect(requests).toHaveLength(1);
      });
    }
  });
}
