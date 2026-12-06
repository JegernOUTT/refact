import { fireEvent, render, screen } from "../utils/test-utils";
import { describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { server } from "../utils/mockServer";
import { Extensions } from "../features/Extensions/Extensions";
import { SkillEditor } from "../features/Extensions/components/SkillEditor";
import type { StageMarketplaceSkillResponse } from "../services/refact/extensionsMarketplace";

const config = {
  apiKey: "test",
  lspPort: 8001,
  themeProps: {},
  host: "vscode" as const,
};
const targetPath = "/worktree/.refact/skills/example";
const stage: StageMarketplaceSkillResponse = {
  stage_id: "different-server-review",
  review: {
    name: "example",
    origin: "example-source",
    inline_hooks: [],
    compatibility_declared: false,
    digest: "digest-of-reviewed-save",
    provenance: { source: "example-source", revision: "rev-1" },
    destination: { scope: "local", path: targetPath },
    prerequisites: { checks: [] },
    inventory: { scripts: [], hooks: [], manifests: [], tools: [] },
    change: { kind: "install" },
  },
};

describe("installed Skills UI", () => {
  it.each([
    [{ status: "pinned" }, /matches its pinned revision/],
    [{ status: "current" }, /already matches upstream/],
    [{ status: "no_tracked_source" }, /no tracked upstream source/],
    [
      { status: "upstream_unavailable", message: "not found" },
      /Upstream is unavailable: not found/,
    ],
    [{ status: "update_available" }, /Skill updated/],
  ])(
    "checks and presents $status, confirming destructive updates explicitly",
    async (outcome, message) => {
      const decide = vi.fn();
      server.use(
        http.get("*/v1/ext/registry", () =>
          HttpResponse.json({
            has_project_root: true,
            hooks: [],
            slash_commands: [],
            skills: [
              {
                name: "example",
                source: "project_refact",
                source_label: "Project (.refact)",
                scope: "local",
                read_only: false,
                kind: "installed",
                description: "Example",
              },
            ],
          }),
        ),
        http.post("*/v1/skills/update/stage", () =>
          HttpResponse.json({ ...stage, ...outcome }),
        ),
        http.post("*/v1/skills/update/decide", async ({ request }) => {
          decide(await request.json());
          return HttpResponse.json({ status: "updated" });
        }),
      );
      const { user } = render(
        <Extensions
          host="vscode"
          tabbed={false}
          backFromExtensions={vi.fn()}
        />,
        { preloadedState: { config } },
      );
      await user.click(
        await screen.findByRole("button", {
          name: "Update example from upstream",
        }),
      );
      await user.click(screen.getByRole("button", { name: "Check upstream" }));
      if (outcome.status === "update_available") {
        expect(
          await screen.findByText(
            /Local edits and paths absent upstream will be removed/,
          ),
        ).toBeVisible();
        expect(decide).not.toHaveBeenCalled();
        await user.click(
          screen.getByRole("button", { name: "Replace installed skill" }),
        );
        expect(decide).toHaveBeenCalledWith({
          stage_id: stage.stage_id,
          digest: stage.review.digest,
          confirmed: true,
        });
      }
      expect(await screen.findByText(message)).toBeVisible();
    },
  );

  it("preserves unedited raw bytes through structured edits and validates before writing", async () => {
    const raw =
      "---\nname: example\ndescription: Old # preserve comment\nmetadata:\n  version: '1.1' # preserve unknown fields\n---\nBody\n\n";
    const edited = raw.replace("Old", "New");
    const validateOrSave = vi.fn();
    server.use(
      http.get("*/v1/ext/skills/example", () =>
        HttpResponse.json({
          name: "example",
          source: "global_refact",
          scope: "global",
          raw_content: raw,
        }),
      ),
      http.put("*/v1/ext/skills/example", async ({ request }) => {
        const body = await request.json();
        validateOrSave(body);
        return HttpResponse.json({ warnings: ["Test warning"] });
      }),
    );
    const { user } = render(<SkillEditor name="example" onBack={vi.fn()} />, {
      preloadedState: { config },
    });
    fireEvent.change(await screen.findByDisplayValue("Old"), {
      target: { value: "New" },
    });
    await user.click(screen.getByRole("radio", { name: "Raw editor" }));
    expect(
      screen.getByRole("textbox", { name: "Raw skill Markdown" }),
    ).toHaveValue(edited);
    await user.click(
      screen.getByRole("button", { name: "Validate before saving" }),
    );
    expect(await screen.findByText("Test warning")).toBeVisible();
    expect(validateOrSave.mock.calls).toEqual([
      [{ scope: "global", raw_content: edited, validate_only: true }],
    ]);
    await user.click(screen.getByRole("button", { name: "Save skill" }));
    expect(validateOrSave).toHaveBeenCalledWith({
      scope: "global",
      raw_content: edited,
    });
  });
});
