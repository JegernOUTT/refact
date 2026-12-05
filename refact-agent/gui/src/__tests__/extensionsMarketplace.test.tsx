import { describe, expect, it } from "vitest";
import { fireEvent, render, screen } from "../utils/test-utils";
import { http, HttpResponse } from "msw";
import { server } from "../utils/mockServer";
import { MarketplaceHub } from "../features/MarketplaceHub";
import { SkillsMarketplace } from "../features/SkillsMarketplace";
import { CommandsMarketplace } from "../features/CommandsMarketplace";
import { marketplacePageToTab } from "../features/MarketplaceHub";
import type { Page } from "../features/Pages/pagesSlice";

const PRELOADED_STATE = {
  config: {
    apiKey: "test",
    lspPort: 8001,
    themeProps: {},
    host: "vscode" as const,
  },
};

const REGISTRY = {
  skills: [
    {
      name: "existing-skill",
      description: "Existing",
      source: "global_refact",
      source_label: "Global",
      scope: "local",
      read_only: false,
      file_path: "/tmp/skill",
    },
  ],
  slash_commands: [],
  hooks: [],
  has_project_root: true,
};

const SOURCES = [
  {
    id: "refact-starter-skills",
    label: "Refact Starter Skills",
    description: "Bundled starter skills",
    enabled: true,
    builtin: true,
    removable: false,
    source_kind: "builtin_embedded",
    supported_kinds: ["skill"],
    parser_mode: "scan",
    item_count: 1,
  },
];

describe("marketplace routes", () => {
  it.each<[Page, string]>([
    [{ name: "marketplace hub" }, "skills"],
    [{ name: "skills marketplace" }, "skills"],
    [{ name: "commands marketplace" }, "commands"],
    [{ name: "subagents marketplace" }, "subagents"],
    [{ name: "mcp marketplace" }, "mcp"],
    [{ name: "marketplace hub", tab: "extensions" }, "extensions"],
  ])("maps %s to the matching marketplace tab", (page, expected) => {
    expect(marketplacePageToTab(page)).toBe(expected);
  });
});

describe("MarketplaceHub", () => {
  it("renders legacy skills marketplace deep-links inside the tabbed shell", async () => {
    server.use(
      http.get("*/v1/ext/registry", () => HttpResponse.json(REGISTRY)),
      http.get("*/v1/skills/marketplace", () =>
        HttpResponse.json({
          items: [
            {
              id: "code-review",
              name: "code-review",
              description: "Review code",
              tags: ["review"],
              publisher: "Refact",
              kind: "skill",
              source_id: "refact-starter-skills",
              source_label: "Refact Starter Skills",
              path: "skills/code-review",
              installed_scopes: [],
            },
          ],
          sources: SOURCES,
        }),
      ),
    );

    render(
      <MarketplaceHub
        host="vscode"
        tabbed={false}
        back={() => undefined}
        page={{ name: "skills marketplace" }}
      />,
      { preloadedState: PRELOADED_STATE },
    );

    expect(screen.getByRole("tab", { name: "Skills" })).toHaveAttribute(
      "data-state",
      "active",
    );
    expect(await screen.findByText("code-review")).toBeDefined();
    expect(screen.queryByRole("button", { name: "Back" })).toBeDefined();
  });

  it("uses change for tab switches so marketplace history stays in one page", async () => {
    server.use(
      http.get("*/v1/ext/registry", () => HttpResponse.json(REGISTRY)),
      http.get("*/v1/skills/marketplace", () =>
        HttpResponse.json({ items: [], sources: SOURCES }),
      ),
      http.get("*/v1/commands/marketplace", () =>
        HttpResponse.json({ items: [], sources: [] }),
      ),
    );

    const { store, user } = render(
      <MarketplaceHub
        host="vscode"
        tabbed={false}
        back={() => undefined}
        page={{ name: "marketplace hub" }}
      />,
      { preloadedState: PRELOADED_STATE },
    );

    await user.click(screen.getByRole("tab", { name: "Commands" }));

    await screen.findByRole("tab", { name: "Commands" });
    const pages = store.getState().pages;
    expect(pages).toHaveLength(1);
    expect(pages[0]).toEqual({ name: "commands marketplace" });
  });
});

describe("SkillsMarketplace", () => {
  it("searches public catalogs only on submit and shows setup and alternative provenance", async () => {
    const searches: (string | null)[] = [];
    server.use(
      http.get("*/v1/ext/registry", () => HttpResponse.json(REGISTRY)),
      http.get("*/v1/skills/marketplace", () =>
        HttpResponse.json({ items: [], sources: SOURCES }),
      ),
      http.get("*/v1/skills/marketplace/catalogs", ({ request }) => {
        searches.push(new URL(request.url).searchParams.get("q"));
        return HttpResponse.json({
          providers: [
            {
              id: "skills-sh",
              label: "Skills.sh",
              state: "setup-required",
              reason: "Configure an authorized Vercel token.",
              diagnostics: [],
            },
            {
              id: "skillsmp",
              label: "SkillsMP",
              state: "enabled",
              reason: null,
              diagnostics: [],
            },
            {
              id: "openai-plugins",
              label: "OpenAI Plugins",
              state: "enabled",
              reason: null,
              diagnostics: [],
            },
          ],
          groups: [
            {
              primary: {
                source_id: "skillsmp",
                external_id: "notes",
                name: "Meeting Notes",
                description: "Format meeting notes",
                version: null,
              },
              alternatives: [
                { source_id: "openai-plugins", external_id: "notes" },
              ],
            },
          ],
        });
      }),
    );
    const { user } = render(
      <SkillsMarketplace
        host="vscode"
        tabbed={false}
        backFromMarketplace={() => undefined}
      />,
      { preloadedState: PRELOADED_STATE },
    );
    expect(await screen.findByText("Skills Marketplace")).toBeDefined();
    await user.click(screen.getByText("Public skill catalogs"));
    await user.type(
      screen.getByRole("textbox", { name: "Search public skill catalogs" }),
      "notes",
    );
    expect(searches).toEqual([]);
    await user.click(screen.getByRole("button", { name: "Search catalogs" }));
    expect(await screen.findByText("Meeting Notes")).toBeDefined();
    expect(screen.getByText(/also listed by OpenAI Plugins/i)).toBeDefined();
    expect(
      screen.getByText(/configure an authorized Vercel token/i),
    ).toBeDefined();
    expect(
      screen.queryByRole("button", { name: /install/i }),
    ).not.toBeInTheDocument();
    expect(searches).toEqual(["notes"]);
  });

  it("opens source settings dialog", async () => {
    server.use(
      http.get("*/v1/ext/registry", () => HttpResponse.json(REGISTRY)),
      http.get("*/v1/skills/marketplace", () =>
        HttpResponse.json({ items: [], sources: SOURCES }),
      ),
    );

    render(
      <SkillsMarketplace
        host="vscode"
        tabbed={false}
        backFromMarketplace={() => undefined}
      />,
      { preloadedState: PRELOADED_STATE },
    );

    expect(await screen.findByText("Skills Marketplace")).toBeDefined();
    fireEvent.click(screen.getByTitle("Manage marketplace sources"));
    expect(await screen.findByText("Marketplace Sources")).toBeDefined();
  });
});

describe("CommandsMarketplace", () => {
  it("renders commands from API", async () => {
    server.use(
      http.get("*/v1/ext/registry", () => HttpResponse.json(REGISTRY)),
      http.get("*/v1/commands/marketplace", () =>
        HttpResponse.json({
          items: [
            {
              id: "review",
              name: "review",
              description: "Run review",
              tags: ["review"],
              publisher: "Refact",
              kind: "command",
              source_id: "refact-starter-commands",
              source_label: "Refact Starter Commands",
              path: "commands/review.md",
              installed_scopes: ["global"],
            },
          ],
          sources: [
            {
              id: "refact-starter-commands",
              label: "Refact Starter Commands",
              description: "Bundled starter commands",
              enabled: true,
              builtin: true,
              removable: false,
              source_kind: "builtin_embedded",
              supported_kinds: ["command"],
              parser_mode: "scan",
              item_count: 1,
            },
          ],
        }),
      ),
    );

    render(
      <CommandsMarketplace
        host="vscode"
        tabbed={false}
        backFromMarketplace={() => undefined}
      />,
      { preloadedState: PRELOADED_STATE },
    );

    expect(await screen.findByText("Commands Marketplace")).toBeDefined();
    expect(await screen.findByText("Run review")).toBeDefined();
    expect(screen.getByText("Installed: global")).toBeDefined();
  });
});
