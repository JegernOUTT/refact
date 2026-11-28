import { expect, test } from "@playwright/test";

type ShowcaseRequest = {
  path: string;
  method: string;
  body: unknown;
};

const privacySettingsPath =
  "/tests/e2e/route-showcase.html?route=settings&settings=privacy";

async function showcaseRequests(page: import("@playwright/test").Page) {
  return page.evaluate<ShowcaseRequest[]>(() =>
    (
      window as unknown as {
        __routeShowcaseRequests: ShowcaseRequest[];
      }
    ).__routeShowcaseRequests.slice(),
  );
}

test.describe("privacy surfaces", () => {
  test.beforeEach(async ({ page }) => {
    page.on("pageerror", (error) => {
      throw error;
    });
  });

  test("renders the zone grid and saves a destination toggle explicitly", async ({
    page,
  }) => {
    await page.goto(privacySettingsPath);

    await page.getByRole("button", { name: "Show matrix" }).click();

    const grid = page.getByRole("table", {
      name: "Zone destination permissions",
    });
    await expect(grid).toBeVisible();
    await expect(grid.getByRole("columnheader")).toHaveCount(3);
    await expect(
      grid.getByRole("columnheader", { name: /Trusted provider/ }),
    ).toBeVisible();
    await expect(
      grid.getByRole("columnheader", { name: /Build MCP/ }),
    ).toBeVisible();

    await page.getByRole("button", { name: /MCP servers/ }).click();
    await page.getByRole("button", { name: /Build MCP/ }).click();
    await page.getByLabel("Send secrets to Build MCP").click();
    await page.getByRole("button", { name: "Save changes" }).click();

    await expect
      .poll(async () => {
        const requests = await showcaseRequests(page);
        return requests.filter(
          (request) =>
            request.path === "/v1/privacy/policy" && request.method === "POST",
        ).length;
      })
      .toBe(1);

    const saveRequest = (await showcaseRequests(page)).find(
      (request) =>
        request.path === "/v1/privacy/policy" && request.method === "POST",
    );
    expect(saveRequest?.body).toEqual({
      blocked: ["*.blocked"],
      zones: [
        {
          name: "secrets",
          patterns: [".env*"],
          send_to: ["trusted", "build-mcp"],
        },
        {
          name: "normal",
          patterns: ["**"],
          send_to: ["*"],
        },
      ],
      tool_access: { providers: {} },
    });
  });

  test("keeps retired shell runtime observation controls out of filename privacy settings", async ({
    page,
  }) => {
    await page.goto(privacySettingsPath);

    await expect(
      page.getByRole("switch", { name: "Filter files by name or path" }),
    ).toBeVisible();
    await expect(page.getByText("Degraded attribution")).toHaveCount(0);
    await expect(page.getByText("PTRACE_TRACEME is unavailable")).toHaveCount(
      0,
    );
    await expect(page.getByLabel(/Shell read behavior/)).toHaveCount(0);
    await expect(page.getByText("Runtime active")).not.toBeVisible();
  });
});
