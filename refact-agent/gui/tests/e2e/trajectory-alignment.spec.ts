import { expect, test } from "@playwright/test";

// Keep the entire sample mounted: compare *different* virtual rows in the same frame.
test.use({ viewport: { width: 1024, height: 3600 }, timezoneId: "UTC" });

test("conversation, work and live controls share tracks before and after expansion", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto("/tests/e2e/trajectory-alignment.html");
  const scroller = page.locator("[data-virtuoso-scroller]");
  const group = scroller.getByTestId("tool-run-toggle");
  await expect(
    scroller.getByTestId("trajectory-tail").getByTestId("logo-animation"),
  ).toBeVisible();
  await expect(
    scroller
      .locator('[data-trajectory-tool="active"]')
      .getByTestId("logo-animation"),
  ).toBeVisible();
  await expect(group).toHaveAttribute("aria-expanded", "false");
  await expect(scroller.locator("[data-message-author]")).toHaveCount(7);
  await expect(scroller.locator("article[data-direction]")).toHaveCount(2);
  await expect(scroller.getByTestId("reasoning-content")).toBeVisible();
  await expect(
    scroller.getByRole("button", { name: "Stop", exact: true }),
  ).toHaveCount(1);
  await expect(scroller.getByTestId("transcript-timing").first()).toBeVisible();
  await page.evaluate(() => document.fonts.ready);
  for (const open of [false, true]) {
    if (open) {
      await page.setViewportSize({ width: 1024, height: 3600 });
      await group.click();
      await expect(scroller.getByTestId("skill-activated-card")).toHaveCount(2);
      await expect(scroller.getByTestId("event-row")).toHaveCount(2);
      await expect(scroller.locator("[data-tool-run-details]")).toBeVisible();
      const scripts = scroller.getByRole("button", {
        name: "Script and output",
      });
      await expect(scripts).toHaveCount(4);
      for (const script of await scripts.all()) await script.click();
      await expect(
        scroller.getByRole("button", { name: "Details", exact: true }),
      ).toHaveCount(4);
      await expect(scroller.locator("[data-nested-call-id]")).toHaveCount(12);
      await scroller
        .getByTestId("reasoning-content")
        .getByTestId("transcript-toggle")
        .click();
      await scroller
        .getByTestId("event-row")
        .first()
        .getByTestId("transcript-toggle")
        .click();
      await expect(scroller.locator("[data-section] h4").first()).toBeVisible();
    }
    for (const width of [1024, 501, 500, 390, 361, 360, 320, 301, 300, 240]) {
      await page.setViewportSize({ width, height: 3600 });
      const issues = await scroller.evaluate(measureTracks, width);
      expect.soft(issues, `open=${open}, width=${width}`).toEqual([]);
    }
  }
});

// A single browser evaluation avoids scrolling or sampling different frames.
function measureTracks(root: Element, width: number) {
  const [avatar, gutter, indent, action, clock, tick] =
    width > 500 ? [22, 32, 20, 26, 82, 4] : [20, 27, 14, 24, 64, 2];
  const problems: string[] = [];
  const all = (selector: string, host = root) =>
    Array.from(host.querySelectorAll(selector));
  const one = (host: Element, selector: string) => {
    const e = host.querySelector(selector);
    if (!e)
      throw Error(`Missing ${selector} in ${host.textContent?.slice(0, 30)}`);
    return e;
  };
  const box = (e: Element) => e.getBoundingClientRect();
  const cy = (r: DOMRect) => r.y + r.height / 2;
  const cx = (r: DOMRect) => r.x + r.width / 2;
  const ink = (el: Element) => {
    const r = document.createRange();
    r.selectNodeContents(el);
    return r;
  };
  function near(actual: number, expected: number, label: string) {
    if (Math.abs(actual - expected) > 0.75)
      problems.push(`${label}: ${actual} vs ${expected}`);
  }
  function fits(el: Element) {
    if (
      el.scrollWidth > el.clientWidth + 1 ||
      el.scrollHeight > el.clientHeight + 1 ||
      !el.clientWidth
    )
      problems.push(
        `clipped ${el.textContent?.slice(0, 25)} (${el.clientWidth}/${
          el.scrollWidth
        } x ${el.clientHeight}/${el.scrollHeight})`,
      );
  }
  function separate(a: Element, b: Element, gap = 0) {
    const x = box(a),
      y = box(b);
    if (x.top < y.bottom && x.bottom > y.top && x.right + gap > y.left + 0.01)
      problems.push(
        `overlap ${a.textContent} / ${
          b.getAttribute("aria-label") ?? b.textContent
        }`,
      );
  }
  const { left, right } = box(one(root, '[data-testid="tool-run-row"]'));
  const timerEnd = right - action;
  const timerStart = timerEnd - clock;
  const origin = (el: Element) =>
    left + (el.closest("[data-member-key]") ? indent : 0);
  function timing(el: Element, center: number) {
    near(box(el).width, clock, "clock width");
    near(cy(box(el)), center, "clock center");
    near(
      ink(el).getBoundingClientRect().right,
      timerEnd - tick,
      `clock ${el.textContent}`,
    );
  }
  function chevron(el: Element, center: number) {
    near(cx(box(el)), right - action / 2, "chevron x");
    near(cy(box(el)), center, "chevron y");
  }
  if (root.scrollWidth > root.clientWidth + 1)
    problems.push("horizontal scroll");
  for (const author of all("[data-message-author]")) {
    const user = author.closest("[data-user-message]");
    const agent = author.closest("article");
    const lane = user ?? agent ?? author.parentElement!.parentElement!;
    const name = one(author, "bdi");
    const time = one(lane, "time");
    const icon = box(author.firstElementChild!);
    const body = box(
      one(
        user ?? agent ?? lane.parentElement!,
        user || agent ? "p" : "[data-assistant-prose] p",
      ),
    );
    near(icon.width, avatar, "avatar");
    near(icon.left, user ? body.left : left, "avatar start");
    near(box(name).left, icon.left + gutter, "sender");
    near(cy(ink(name).getClientRects()[0]), cy(icon), "sender first line");
    near(cy(box(time)), cy(icon), "byline time");
    separate(name, time);
    if (user) near(box(user).right, right, "bubble edge");
    else near(body.left, left + gutter, "body");
    const end = user ? body.right : right;
    near(
      ink(time).getBoundingClientRect().right,
      end - action - tick,
      "time end",
    );
    const button = (agent?.parentElement ?? lane).querySelector(
      '[aria-label="Message actions"]',
    );
    if (!button && agent?.getAttribute("data-direction") !== "incoming")
      problems.push("missing byline menu");
    if (button) {
      near(box(button).right, end, "action end");
      near(cy(box(button)), cy(icon), "action center");
    }
    if (agent) {
      for (const part of all("bdi, [data-message-author] ~ *", agent))
        separate(part, time);
      near(
        box(one(agent, "summary").parentElement!.parentElement!).left,
        left + gutter,
        "receipt",
      );
    }
  }
  for (const row of all("[data-transcript-row]")) {
    const title = one(
      row,
      '[data-testid="transcript-title"],[data-testid="tool-run-summary"]',
    );
    const icon = box(title.previousElementSibling!);
    const center = cy(icon);
    near(icon.left, origin(row), "work icon");
    near(icon.width, avatar, "work icon slot");
    near(
      box(title).left,
      origin(row) + gutter,
      `work title ${title.textContent}`,
    );
    near(cy(box(title)), center, "title center");
    if (box(title).width < 20)
      problems.push(`lost title ${title.textContent} (${box(title).width})`);
    chevron(one(row, ":scope > svg"), center);
    const clockLabel = row.querySelector(
      '[data-testid="transcript-timing"],[data-testid="tool-run-duration"]',
    );
    if (clockLabel) timing(clockLabel, center);
    else if (
      row.parentElement!.matches(
        "[data-python-run-id],[data-subkind],[data-merged]",
      )
    )
      problems.push("missing duration");
    const menu = row.parentElement!.nextElementSibling?.querySelector(
      '[aria-label="Message actions"]',
    );
    if (!menu && row.parentElement!.hasAttribute("data-python-run-id"))
      problems.push("missing script menu");
    if (menu) {
      near(box(menu).right, timerStart, "tool menu end");
      near(cy(box(menu)), center, "tool menu center");
    }
    const labels = all(
      '[data-testid="transcript-meta"],[data-tool-run-count],[data-testid="transcript-status-pill"]',
      row,
    );
    const controls = all(
      'button[aria-label="Stop"],button[aria-label="Details"]',
      row,
    );
    for (const label of labels) {
      if (label.hasAttribute("data-tool-run-count") && width <= 500) {
        if (box(label).width !== 0) problems.push("group count not compact");
        continue;
      }
      fits(label);
      separate(title, label);
      if (!label.hasAttribute("data-tone"))
        near(cy(box(label)), center, "count center");
      if (menu) separate(label, menu, tick);
      for (const control of controls) {
        if (label.hasAttribute("data-tone")) separate(control, label);
        else separate(label, control, tick);
      }
    }
    for (const control of controls) {
      separate(title, control);
      if (menu) separate(control, menu);
    }
  }
  for (const actionButton of all(
    '[aria-label="Message actions"],button[aria-label="Stop"],button[aria-label="Details"]',
  )) {
    near(box(actionButton).width, action, "button width");
    near(box(actionButton).height, action, "button height");
  }
  for (const row of all("[data-nested-call-id] > button")) {
    const [text, tags, clockLabel, arrow] = Array.from(row.children);
    const center = cy(box(text));
    const compact = row.closest('[data-testid="transcript-preview"]');
    const label = compact ? text.firstElementChild! : text.children[2];
    near(box(label).left, origin(row) + gutter + indent, "nested tool name");
    if (!compact) fits(label);
    if (tags.textContent) fits(tags);
    separate(text, tags);
    timing(clockLabel, center);
    chevron(arrow, center);
  }
  for (const item of all(
    '[data-testid="transcript-preview"] > button,[data-tool-run-details]',
  )) {
    near(
      ink(item).getClientRects()[0].left,
      origin(item) + gutter + indent,
      "disclosure/details",
    );
    if (item.tagName === "BUTTON") chevron(one(item, "svg"), cy(box(item)));
  }
  for (const heading of all("[data-section] > h4"))
    near(box(heading).left, origin(heading) + gutter, "section");
  for (const logo of all('[data-testid="logo-animation"]')) {
    const label = one(
      logo.closest('[data-transcript-row],[data-testid="trajectory-tail"]')!,
      '[data-testid="transcript-title"],[role="status"]',
    );
    near(cx(box(logo)), left + avatar / 2, "live indicator");
    near(cy(box(logo)), cy(box(label)), "live center");
    near(box(label).left, left + gutter, "live label");
  }
  return problems;
}

test.describe("touch", () => {
  test.use({
    isMobile: true,
    hasTouch: true,
    viewport: { width: 390, height: 844 },
  });
  test("the live thought and its menu share the script and footer tracks", async ({
    page,
  }) => {
    await page.goto("/tests/e2e/trajectory.html?thinking");
    const thought = page.getByTestId("reasoning-content");
    const active = thought.getByTestId("logo-animation");
    const clock = thought.getByTestId("transcript-timing");
    const menu = page
      .locator('[data-assistant-lead] ~ [data-overlay="true"] button')
      .last();
    await expect(active).toBeInViewport();
    await expect(clock).toBeVisible();
    await expect(menu).toBeVisible();
    const header = await thought.getByTestId("transcript-row").boundingBox();
    const action = await menu.boundingBox();
    const indicator = await active.boundingBox();
    const tail = await page
      .getByTestId("trajectory-tail")
      .getByTestId("logo-animation")
      .boundingBox();
    const timer = await clock.boundingBox();
    const script = await page
      .locator('[data-trajectory-tool="recheck"]')
      .first()
      .getByTestId("transcript-timing")
      .boundingBox();
    if (!header || !action || !indicator || !tail || !timer || !script)
      throw Error("Missing live tracks");
    expect(indicator.x).toBe(tail.x);
    expect(timer.x).toBe(script.x);
    expect(action.width).toBe(24);
    expect(action.x + action.width).toBe(timer.x);
    expect(action.y + action.height / 2).toBeCloseTo(
      header.y + header.height / 2,
      0,
    );
    await menu.tap();
    await expect(
      page.getByRole("group", { name: "Message actions" }),
    ).toBeVisible();
  });
});
