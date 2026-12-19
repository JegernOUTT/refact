import { expect, type Page } from "@playwright/test";
import { live } from "./ownedBrowser";

async function setup(
  page: Page,
  origin: string,
  template: string,
  bound = false,
) {
  const post = async (data: Record<string, unknown>, status = 200) => {
    const response = await page.request.post(`${origin}/v1/apps/commands`, {
      data,
      maxRedirects: 0,
    });
    expect(
      response.status(),
      `${String(data.action)}: ${response.status()}`,
    ).toBe(status);
    return (await response.json()) as {
      revision: string;
      manifest: { app_id: string };
      active_revision: string | null;
      files: Record<string, unknown>;
      error?: string;
    };
  };
  const created = await post({
    action: "create",
    name: "Live suite",
    slug: "live-suite",
  });
  const app_id = created.manifest.app_id;
  const draft = await post({
    action: "scaffold",
    app_id,
    expected_revision: created.revision,
    template,
  });
  expect(draft.active_revision).toBeNull();
  const scope = { app_id, expected_revision: draft.revision };
  expect(await post({ action: "validate", ...scope })).toMatchObject({
    valid: true,
    problems: [],
  });
  expect(await post({ action: "preview", ...scope })).toMatchObject({
    revision: draft.revision,
    html: expect.stringContaining("refactApp"),
  });
  expect((await post({ action: "get", app_id })).active_revision).toBeNull();
  await post({ action: "publish", ...scope });
  await page.goto(origin, { waitUntil: "domcontentloaded" });
  if (bound) {
    await page.getByRole("button", { name: "New Chat", exact: true }).click();
    await sendToChat(page, "Open an App workspace.");
    await expect(
      page.getByText("App chat ready.", { exact: true }),
    ).toBeVisible();
  }
  await page.getByRole("button", { name: "Apps", exact: true }).click();
  const open = page.getByRole("button", {
    name: "Open Live suite",
    exact: true,
  });
  await open.click();
  const frame = page.locator(`[data-app-surface="${app_id}"] iframe`);
  await expect(frame).toHaveAttribute("sandbox", "allow-scripts");
  return { post, scope, app: frame.contentFrame(), open };
}

live(
  "Test Explorer persists typed results and proposes rather than silently executing a recipe",
  async ({ page, origin }) => {
    const controls: string[] = [];
    page.on("request", (request) => {
      if (
        request.method() === "POST" &&
        request.url().includes("/scheduler/automation/")
      )
        controls.push(request.url());
    });
    const { app, post, scope, open } = await setup(
      page,
      origin,
      "test-explorer",
    );
    await expect(app.getByText(/No matching tests/)).toBeVisible();
    await app.getByText("Import results", { exact: true }).click();
    const input = app.getByLabel("Results JSON");
    const failure = {
      id: "checkout",
      suite: "cart",
      name: "midnight",
      status: "failed",
      message: "<img src=x>",
    };
    await input.fill(
      JSON.stringify([
        failure,
        { ...failure, id: "coupon", name: "discount", status: "passed" },
      ]),
    );
    await app.getByRole("button", { name: "Import tests" }).click();
    await expect(app.getByText(/2 of 2 tests/)).toBeVisible();
    const resultFilter = app.getByRole("combobox", {
      name: "Result",
      exact: true,
    });
    await expect(resultFilter).toBeEnabled();
    await resultFilter.selectOption("failed");
    await expect(app.getByText(/1 of 1 tests/)).toBeVisible();
    await app.getByText("failed · cart · midnight").click();
    await expect(app.getByText("<img src=x>")).toBeVisible();
    await expect(app.locator("img")).toHaveCount(0);
    await app.getByRole("button", { name: "Request test run" }).click();
    await expect(
      page.getByText("App request:", { exact: false }),
    ).toBeVisible();
    await page.getByRole("button", { name: "Dismiss", exact: true }).click();
    expect(controls).toEqual([]);
    await page.getByRole("button", { name: "Close Live suite" }).click();
    await open.click();
    await expect(app.getByText(/2 of 2 tests/)).toBeVisible();
    const exported = await post({ action: "export_package", ...scope });
    expect(exported).toHaveProperty("format", "refact.app-bundle");
    expect(JSON.stringify(exported.files)).not.toContain("<img src=x>");
    const refused = await post(
      {
        action: "capability",
        op: "query",
        params: { dataset: "tests" },
        ...scope,
      },
      403,
    );
    expect(refused).toMatchObject({
      code: "denied",
      error: "App view access denied",
    });
  },
);

live(
  "Test Explorer compares revisions and keeps a standalone selection out of chat",
  async ({ page, origin }) => {
    const { app } = await setup(page, origin, "test-explorer");
    const sample = {
      id: "a",
      suite: "cart",
      name: "payment",
      status: "passed",
    };
    await app.getByText("Import results", { exact: true }).click();
    const input = app.getByLabel("Results JSON");
    const record = async (status: string) => {
      await input.fill(JSON.stringify([{ ...sample, status }]));
      await app.getByRole("button", { name: "Import tests" }).click();
      await expect(
        app
          .locator("#rows summary")
          .filter({ hasText: `${status} · cart · payment` }),
      ).toBeVisible();
    };
    await record("passed");
    await app.getByText("Baseline comparison", { exact: true }).click();
    await app.getByRole("button", { name: "Save results as baseline" }).click();
    await expect(app.getByText(/Baseline saved from revision 1/)).toBeVisible();
    await record("failed");
    await app.getByRole("button", { name: "Compare with latest" }).click();
    await expect(app.getByText(/Regressed: 1/)).toBeVisible();
    await app.getByRole("button", { name: "Select regressions" }).click();
    await expect(app.getByLabel("Select cart · payment")).toBeChecked();
    await expect(
      app.getByRole("button", { name: "Stage review" }),
    ).toBeDisabled();
  },
);

live(
  "Notebook saves through the real App bridge; stale draft edits fail without changing published UI",
  async ({ page, origin }) => {
    const { app, scope, open, post } = await setup(page, origin, "notebook");
    const note = app.getByRole("textbox", { name: "Notes for this workspace" });
    await note.fill("Retain local data across reopen");
    await app.getByRole("button", { name: "Save" }).click();
    await expect(app.getByText("Saved", { exact: true })).toBeVisible();
    const changed = await post({
      action: "batch",
      ...scope,
      edits: [
        {
          op: "write",
          path: "ui/index.html",
          content: { text: "<p>Unpublished replacement</p>" },
        },
      ],
    });
    expect(changed.revision).not.toBe(scope.expected_revision);
    const stale = await post(
      {
        action: "batch",
        ...scope,
        edits: [
          { op: "write", path: "ui/index.html", content: { text: "wrong" } },
        ],
      },
      409,
    );
    expect(stale.error).toContain("conflict");
    await page.getByRole("button", { name: "Close Live suite" }).click();
    await open.click();
    await expect(note).toHaveValue("Retain local data across reopen");
    await expect(app.getByText("Unpublished replacement")).toHaveCount(0);
  },
);

live(
  "App Studio requires reviewing a validated draft before publishing and exporting",
  async ({ page, origin }) => {
    await page.goto(origin, { waitUntil: "domcontentloaded" });
    await page.getByRole("button", { name: "Apps", exact: true }).click();
    await page.getByTestId("apps-studio-new").click();
    const form = page.getByTestId("apps-studio-create-form");
    await form.getByLabel("Name", { exact: true }).fill("Release notes");
    await form.getByTestId("apps-studio-template-notebook").check();
    await form.getByTestId("apps-studio-create").click();
    const studio = page.getByTestId("apps-studio-panel");
    await expect(studio).toBeVisible();
    const preview = studio.getByTestId("apps-studio-preview-frame");
    await expect(preview).toHaveAttribute("sandbox", "allow-scripts");
    await expect(
      preview.contentFrame().getByRole("heading", { name: "Session Notebook" }),
    ).toBeVisible();
    await studio.getByRole("tab", { name: "Checks" }).click();
    await expect(preview).toBeHidden();
    await expect(studio.getByRole("tabpanel")).toHaveCount(1);
    const checks = studio.getByRole("tabpanel", { name: "Checks" });
    await checks.getByText("Narrow", { exact: true }).click();
    await expect(
      checks.getByRole("radio", { name: "Narrow 360 px" }),
    ).toBeChecked();
    await checks.getByText("Dark", { exact: true }).click();
    await expect(
      checks.getByRole("radio", { name: "Dark theme" }),
    ).toBeChecked();
    await studio.getByTestId("apps-studio-validate").click();
    await expect(
      studio.getByTestId("apps-studio-validation-result"),
    ).toContainText("Draft is valid");
    await studio
      .getByTestId("apps-studio-script")
      .fill(
        [
          'fill #note "A private draft"',
          "click #save",
          'expect text "Saved"',
          "expect count #note 1",
        ].join("\n"),
      );
    await studio.getByTestId("apps-studio-smoke").click();
    const checkFrame = studio.getByTestId("apps-studio-smoke-frame");
    await expect(checkFrame).toHaveAttribute("data-preview-appearance", "dark");
    await expect
      .poll(async () =>
        checkFrame
          .contentFrame()
          .locator("html")
          .evaluate((root) => root.clientWidth),
      )
      .toBe(360);
    await expect(studio.getByTestId("apps-studio-smoke-result")).toContainText(
      "All 4 steps passed.",
    );
    await expect(
      studio.getByTestId("apps-studio-smoke-evidence"),
    ).toContainText("not independent verification");
    await studio.getByRole("tab", { name: "Publish" }).click();
    const publish = studio.getByTestId("apps-studio-publish");
    await expect(publish).toBeDisabled();
    await studio.getByTestId("apps-studio-diff").click();
    await expect(studio.getByTestId("apps-studio-diff-result")).toContainText(
      "ui/index.html",
    );
    await expect(publish).toBeDisabled();
    await studio.getByTestId("apps-studio-confirm").check();
    await publish.click();
    await expect(
      studio.getByText(/Published revision .*Open it from the catalog/),
    ).toBeVisible();
    await studio.getByRole("tab", { name: "Package" }).click();
    await studio.getByTestId("apps-studio-export").click();
    await expect(studio.getByText("Package ready.")).toBeVisible();
  },
);

live(
  "Package browser clones a capability-reviewed publication into a distinct, unpublished draft",
  async ({ page, origin }) => {
    const { scope, post } = await setup(page, origin, "test-explorer");
    const actions: string[] = [];
    page.on("request", (request) => {
      if (
        request.method() === "POST" &&
        new URL(request.url()).pathname === "/v1/apps/commands"
      ) {
        const body = request.postDataJSON() as { action: string };
        actions.push(body.action);
      }
    });
    await page.getByRole("button", { name: "Browse packages" }).click();
    await page.getByLabel("Search packages").fill("Live suite");
    await page
      .getByRole("button", { name: "Review and clone Live suite" })
      .click();
    const capabilities = page.getByTestId("apps-capabilities");
    await expect(
      capabilities.getByRole("region", { name: "Tools" }),
    ).toContainText("list_tests");
    await expect(
      capabilities.getByRole("region", { name: "Recipes" }),
    ).toContainText("tests.run");
    await expect(
      capabilities.getByRole("region", { name: "Datasets" }),
    ).toContainText("tests");
    const clone = page.getByRole("button", { name: "Clone as new draft" });
    await clone.click();
    await expect(
      page.getByText("Confirm that you reviewed the declared capabilities."),
    ).toBeVisible();
    expect(actions).not.toContain("create");
    await page.getByTestId("apps-studio-clone-confirm").check();
    const imported = page.waitForResponse(
      (response) =>
        new URL(response.url()).pathname === "/v1/apps/commands" &&
        response.request().method() === "POST" &&
        (response.request().postDataJSON() as { action: string }).action ===
          "import_package",
    );
    await clone.click();
    const receipt = await imported;
    expect(receipt.status()).toBe(200);
    const draft = (await receipt.json()) as {
      manifest: { app_id: string; name: string };
      active_revision: string | null;
    };
    expect(draft.manifest.name).toBe("Live suite copy");
    expect(draft.manifest.app_id).not.toBe(scope.app_id);
    expect(draft.active_revision).toBeNull();
    await expect(
      page.getByRole("heading", { name: "Studio — Live suite copy" }),
    ).toBeVisible();
    expect(
      (await post({ action: "get", app_id: draft.manifest.app_id }))
        .active_revision,
    ).toBeNull();
    expect(
      (await post({ action: "get", app_id: scope.app_id })).active_revision,
    ).toBe(scope.expected_revision);
    expect(
      actions.filter((a) =>
        [
          "create",
          "import_package",
          "publish",
          "source_control",
          "view_resource",
        ].includes(a),
      ),
    ).toEqual(["create", "import_package"]);
  },
);

live.describe("Agent supervision", () => {
  live.use({ dialog: true });
  live(
    "Timeline shows a real parent and child exchange without leaking raw tool arguments",
    async ({ page, origin }) => {
      await page.goto(origin, { waitUntil: "domcontentloaded" });
      await page.getByRole("button", { name: "New Chat", exact: true }).click();
      await sendToChat(page, "Start the palette review.");
      await expect(
        page.getByText("Palette review complete.", { exact: true }),
      ).toBeVisible({ timeout: 60_000 });
      await page.getByRole("button", { name: "Agents", exact: true }).click();
      const dock = page.getByTestId("workspace-dock-section");
      await dock.getByText("Timeline", { exact: true }).click();
      await expect(dock.getByTestId("agents-timeline")).toBeVisible();
      const messages = dock.getByRole("region", { name: "Agent messages" });
      for (const [kind, body] of [
        ["Assignment", "Check the palette."],
        ["Question", "Which swatch should I use?"],
        ["Answer", "Use the cobalt swatch."],
        ["Result", "Cobalt confirmed in the palette."],
      ]) {
        const row = messages.getByRole("article", {
          name: new RegExp(`^${kind} from .+ to .+$`),
        });
        await expect(row).toContainText(body);
      }
      await expect(messages).not.toContainText("answer with agent_message");
      await expect(messages).not.toContainText("await subagent(");
      await expect(messages).toContainText("1 reply recorded");
    },
  );
});

async function sendToChat(page: Page, message: string) {
  await page.getByTestId("chat-form-textarea").fill(message);
  await page.getByRole("button", { name: "Send message", exact: true }).click();
}

live.describe("Bound Apps", () => {
  live.use({ appTools: true });

  live(
    "Test Explorer stages unsent context and a real tool suggests a selection",
    async ({ page, origin, engine, request }) => {
      if (!engine.callsUrl) throw new Error("Missing loopback App model");
      const { app, scope } = await setup(page, origin, "test-explorer", true);
      await expect(app.getByText(/No matching tests/)).toBeVisible();
      await app.getByText("Import results", { exact: true }).click();
      await app.getByLabel("Results JSON").fill(
        JSON.stringify([
          {
            id: "bound-check",
            name: "expiry",
            suite: "cart",
            status: "failed",
            message: "Untrusted receipt",
          },
          { id: "other-check", name: "tax", suite: "cart", status: "passed" },
        ]),
      );
      await app.getByRole("button", { name: "Import tests" }).click();
      await app.getByText("failed · cart · expiry").click();
      await app.getByRole("button", { name: "Stage investigation" }).click();
      await expect(
        app.getByText("Staged for review. Nothing sent."),
      ).toBeVisible();
      await page
        .getByRole("button", { name: "Preview app context: Test Explorer" })
        .click();
      const review = page.getByRole("dialog", { name: "Test Explorer" });
      await expect(review).toContainText("Untrusted app context");
      await expect(review).toContainText(scope.app_id);
      await expect(review).toContainText(scope.expected_revision);
      await expect(review).toContainText("Untrusted receipt");
      await page.keyboard.press("Escape");
      await page
        .getByRole("button", { name: "Remove app context: Test Explorer" })
        .click();
      await expect(page.getByTestId("app-context-tray")).toHaveCount(0);
      const before = await request.get(engine.callsUrl);
      expect(before.ok()).toBeTruthy();
      expect(await before.json()).toHaveLength(1);
      const prior = app.getByLabel("Select cart · tax");
      const proposed = app.getByLabel("Select cart · expiry");
      await prior.check();
      await sendToChat(page, "Inspect my bound test records.");
      await expect(
        page.getByText("App tool turn finished.", { exact: true }),
      ).toBeVisible({ timeout: 30_000 });
      const calls = await request.get(engine.callsUrl);
      expect(calls.ok()).toBeTruthy();
      const turns = (await calls.json()) as {
        messages: { role: string; content: unknown }[];
      }[];
      expect(
        turns
          .flatMap((t) => t.messages)
          .filter((m) => m.role === "tool")
          .map((m) => JSON.stringify(m.content))
          .join(" "),
      ).toContain("observed-test: bound-check");
      await expect(
        app.getByText("Inspect expiry", { exact: true }),
      ).toBeVisible();
      await expect(prior).toBeChecked();
      await expect(proposed).not.toBeChecked();
      await app.getByRole("button", { name: "Apply suggestion" }).click();
      await expect(proposed).toBeChecked();
      await expect(prior).not.toBeChecked();
    },
  );

  live(
    "Work Monitor requires both a source grant and live view consent, then stops on revoke",
    async ({ page, origin }) => {
      const { app, scope } = await setup(page, origin, "work-monitor", true);
      const review = page.getByRole("button", { name: /Review chat access/ });
      const allow = page.getByRole("button", { name: "Allow agents" });
      const done = page.getByRole("button", { name: "Done", exact: true });
      await expect(app.getByText(/Use Review chat access/)).toBeVisible();
      await review.click();
      await allow.click();
      await expect(page.getByText(/Access was not confirmed/)).toBeVisible();
      await done.click();
      await sendToChat(
        page,
        `Grant work source: ${scope.app_id} ${scope.expected_revision}`,
      );
      await expect(
        page.getByText("App tool turn finished.", { exact: true }),
      ).toBeVisible({ timeout: 30_000 });
      await expect(app.getByText(/Use Review chat access/)).toBeVisible();
      await review.click();
      await allow.click();
      const revoke = page.getByRole("button", { name: "Revoke agents" });
      await expect(revoke).toBeVisible();
      await done.click();
      await expect(app.getByText("No work reported")).toBeVisible();
      await review.click();
      await revoke.click();
      await expect(allow).toBeVisible();
      await done.click();
      await expect(app.getByText("Chat access revoked.")).toBeVisible();
      await expect(review).toContainText("0/1");
    },
  );
});
