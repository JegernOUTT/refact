import { http, HttpResponse } from "msw";
import { describe, expect, it, vi } from "vitest";
import type { ExtRegistryResponse } from "../../services/refact/extensions";
import { server } from "../../utils/mockServer";
import { render, screen } from "../../utils/test-utils";
import { ComposerSkillsControl } from "./ComposerSkillsControl";

const registry: ExtRegistryResponse = {
  skills: [
    {
      name: "review",
      description: "Review code for issues",
      source: "project_refact",
      source_label: "Project .refact",
      scope: "local",
      file_path: "/worktree/.refact/skills/review/SKILL.md",
      read_only: false,
    },
  ],
  slash_commands: [],
  hooks: [],
  has_project_root: true,
};

function mount() {
  return render(<ComposerSkillsControl />, {
    preloadedState: {
      config: { host: "vscode", themeProps: {}, lspPort: 8001 },
    },
  });
}

const trigger = () => screen.getByRole("button", { name: "Skills" });

describe("ComposerSkillsControl", () => {
  it("looks up the project registry only when opened and keeps a neutral label", async () => {
    const readRegistry = vi.fn(() => HttpResponse.json(registry));
    server.use(http.get("*/v1/ext/registry", readRegistry));
    const { user } = mount();
    expect(readRegistry).not.toHaveBeenCalled();
    await user.click(trigger());
    expect(await screen.findByText("1 skill in registry")).toBeVisible();
    expect(screen.getByText("Type / to find invocable skills")).toBeVisible();
    expect(trigger()).toHaveAccessibleName("Skills");
    expect(readRegistry).toHaveBeenCalledOnce();
  });

  it.each([
    ["No skills in registry", HttpResponse.json({ ...registry, skills: [] })],
    ["Skill registry unavailable", new HttpResponse(null, { status: 503 })],
  ])("distinguishes a pending lookup from %s", async (label, response) => {
    let finishRequest: () => void = () => undefined;
    const pending = new Promise<void>((resolve) => {
      finishRequest = resolve;
    });
    const readRegistry = vi.fn(async () => {
      await pending;
      return response;
    });
    server.use(http.get("*/v1/ext/registry", readRegistry));
    const { user } = mount();
    expect(readRegistry).not.toHaveBeenCalled();
    await user.click(trigger());
    try {
      expect(screen.getByText("Loading skill registry…")).toBeVisible();
    } finally {
      finishRequest();
    }
    expect(await screen.findByText(label)).toBeVisible();
    expect(trigger()).toHaveAccessibleName("Skills");
  });
});
