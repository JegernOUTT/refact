import { http, HttpResponse } from "msw";
import { describe, expect, it, vi } from "vitest";
import {
  topicKeyId,
  type ProjectionFrame,
} from "../../services/refact/eventBus/protocol";
import type { ExtRegistryResponse } from "../../services/refact/extensions";
import type { SkillsStatusResponse } from "../../services/refact/skillsStatus";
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

function mount(overrides: Partial<SkillsStatusResponse> = {}) {
  const chatId = "chat-skills";
  const payload: SkillsStatusResponse = {
    skills_available: 0,
    skills_enabled: false,
    skills_included: [],
    active_skill: null,
    ...overrides,
  };
  const projection: ProjectionFrame = {
    v: 1,
    topic: "chat.skills",
    scope: { kind: "project", project_id: "test", chat_id: chatId },
    epoch: "skills",
    seq: "0",
    subscription_revision: 1,
    type: "snapshot",
    payload,
  };
  return render(<ComposerSkillsControl chatId={chatId} />, {
    preloadedState: {
      config: { host: "vscode", themeProps: {}, lspPort: 8001 },
      eventBus: {
        status: "connected",
        identity: { kind: "worker", project_id: "test", instance_id: "test" },
        byKey: { [topicKeyId(projection)]: { frame: projection, ready: true } },
      },
    },
  });
}

const trigger = () => screen.getByTestId("composer-skills-control");

describe("ComposerSkillsControl", () => {
  it("keeps registry skills and a real manual pin visible with Automatic Off", async () => {
    server.use(
      http.get("*/v1/ext/registry", () => HttpResponse.json(registry)),
    );
    const { user } = mount({
      automatic_context_off: true,
      active_skill: "manually-invoked",
    });
    await user.click(trigger());
    expect(await screen.findByText("1 skill in registry")).toBeVisible();
    expect(screen.getByText("Automatic context off")).toBeVisible();
    expect(screen.getByText("active")).toBeVisible();
    expect(trigger()).toHaveTextContent("manually-invoked");
    expect(trigger()).toHaveAccessibleName(
      "Skills: manually-invoked is active · Automatic context off · 1 skill in registry",
    );
  });

  it.each([
    [2, "2 skills available"],
    [0, "No eligible skills in this chat"],
  ])(
    "reports %i eligible skills without treating index-only context as activation",
    async (count, label) => {
      const readRegistry = vi.fn(() => HttpResponse.json(registry));
      server.use(http.get("*/v1/ext/registry", readRegistry));
      const { user } = mount({
        automatic_context_off: false,
        skills_available: count,
        skills_enabled: count > 0,
      });
      await user.click(trigger());
      expect(screen.getByText(label)).toBeVisible();
      expect(screen.getByText("No active skill")).toBeVisible();
      expect(readRegistry).not.toHaveBeenCalled();
    },
  );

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
    expect(trigger()).toHaveAccessibleName("Skills: No active skill");
    expect(readRegistry).not.toHaveBeenCalled();
    await user.click(trigger());
    try {
      expect(screen.getByText("Loading skill registry…")).toBeVisible();
    } finally {
      finishRequest();
    }
    expect(await screen.findByText(label)).toBeVisible();
    expect(screen.getByText("No active skill")).toBeVisible();
  });
});
