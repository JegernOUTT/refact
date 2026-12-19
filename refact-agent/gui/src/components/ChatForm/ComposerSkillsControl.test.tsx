import type { act as DomAct } from "react-dom/test-utils";
import { act as rtlAct } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { describe, expect, it, vi } from "vitest";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import { provideSessionPermissions } from "../../features/Auth/AuthGate/authPermissions";
import { ChatThreadProvider } from "../../features/Chat/Thread/ChatThreadContext";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import type {
  StageMarketplaceSkillResponse,
  TemporarySkill,
} from "../../services/refact/extensionsMarketplace";
import type { ExtRegistryResponse } from "../../services/refact/extensions";
import { server } from "../../utils/mockServer";
import { render, screen } from "../../utils/test-utils";
import { ComposerSkillsControl } from "./ComposerSkillsControl";

const act = rtlAct as typeof DomAct;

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

const control = (chatId: string) => (
  <ChatThreadProvider chatId={chatId}>
    <ComposerSkillsControl />
  </ChatThreadProvider>
);

function mount(member = false) {
  const pane = control("pane-chat");
  const child = member
    ? provideSessionPermissions(
        {
          mode: "on",
          caller: {
            kind: "account",
            account: { id: "member", username: "Member", role: "user" },
          },
        },
        pane,
      )
    : pane;
  return render(child, {
    preloadedState: {
      config: {
        host: "web",
        themeProps: {},
        lspPort: 0,
        lspUrl: "http://fixture.test",
      },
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

  it("distinguishes current chat offers, active pins and slots from registry and old server counts", async () => {
    const legacy = {
      skills_available: 27,
      skills_enabled: true,
      skills_included: [],
      active_skill: "legacy",
    };
    const bus = catalogEventBus({ "chat.skills": legacy });
    server.use(
      http.get("*/v1/ext/registry", () => HttpResponse.json(registry)),
    );
    const { store, user } = mount();
    await user.click(trigger());
    expect(screen.getByText("Loading chat skills…")).toBeVisible();
    expect(screen.queryByText(/0 offered/)).toBeNull();
    act(() => {
      store.dispatch(startEventBus());
    });
    try {
      expect(await screen.findByText("legacy")).toBeVisible();
      expect(bus.controls[0].replace?.[0].scope).toMatchObject({
        chat_id: "pane-chat",
      });
      expect(
        screen.getByText("Offer and slot counts unavailable"),
      ).toBeVisible();
      expect(screen.queryByText(/27 offered|slots free/)).toBeNull();
      act(() => {
        bus.update("chat.skills", {
          ...legacy,
          automatic_context_off: true,
          skills_available: 9,
          skills_free_slots: 0,
          skills_slot_limit: 2,
          active_skills: ["build", "test"].map((id) => ({
            id,
            revision: "private",
            origin: "slash",
          })),
        });
      });
      expect(await screen.findByText("9 offered")).toBeVisible();
      expect(screen.getByText("Automatic context off")).toBeVisible();
      expect(screen.getByText("0 of 2 slots free")).toBeVisible();
      expect(screen.getByText("build, test")).toBeVisible();
      expect(screen.getByText("1 skill in registry")).toBeVisible();
      act(() => {
        bus.update("chat.skills", {
          ...legacy,
          skills_enabled: false,
          skills_available: 0,
          skills_free_slots: 2,
          skills_slot_limit: 2,
          active_skill: null,
          active_skills: [],
        });
      });
      expect(await screen.findByText("0 offered")).toBeVisible();
      expect(screen.getByText("No active skills")).toBeVisible();
      expect(screen.getByText("2 of 2 slots free")).toBeVisible();
      act(() => {
        bus.update("chat.skills", { code: "unavailable" }, "unavailable");
      });
      expect(
        await screen.findByText("Chat skill status unavailable"),
      ).toBeVisible();
      expect(screen.queryByText(/offered|slots free|build, test/)).toBeNull();
      expect(
        screen.getByRole("button", { name: "Manage Skills" }),
      ).toBeVisible();
    } finally {
      act(() => {
        store.dispatch(stopEventBus());
      });
    }
  });
});

const snapshot: TemporarySkill = {
  snapshot_id: "snapshot-id",
  name: "checks",
  revision: "v1",
  digest: "sha256:checks",
  saved: false,
  has_tools: true,
  tools_authorized: false,
};
const staged: StageMarketplaceSkillResponse = {
  stage_id: "save-review-id",
  review: {
    name: snapshot.name,
    origin: "fixture",
    provenance: { source: "fixture" },
    digest: snapshot.digest,
    compatibility_declared: false,
    inline_hooks: [],
    prerequisites: { checks: [] },
    inventory: { scripts: [], hooks: [], manifests: [], tools: [] },
    change: { kind: "install" },
  },
};

const temporaryPath = "*/v1/skills/temporary/pane-chat";
const button = (name: string) => screen.getByRole("button", { name });

function mountTemporarySkills(member = false) {
  let current = snapshot;
  const list = vi.fn(() => HttpResponse.json([current]));
  const actions: unknown[] = [];
  server.use(
    http.get("*/v1/ext/registry", () => HttpResponse.json(registry)),
    http.get(temporaryPath, list),
    http.post(`${temporaryPath}/:action`, async ({ params, request }) => {
      actions.push([params.action, await request.json()]);
      if (params.action === "stage-save") return HttpResponse.json(staged);
      if (params.action === "tools")
        current = { ...current, tools_authorized: true };
      if (params.action === "save") current = { ...current, saved: true };
      return HttpResponse.json(current);
    }),
  );
  return { ...mount(member), list, actions };
}

describe("Temporary skills", () => {
  it("keeps chat discovery available to members without querying or editing the project registry", async () => {
    const { user, actions } = mountTemporarySkills(true);
    const registryRead = vi.fn(() => HttpResponse.json(registry));
    server.use(http.get("*/v1/ext/registry", registryRead));
    await user.click(trigger());
    expect(screen.queryByText("Manage Skills")).toBeNull();
    await user.click(button("Temporary skills"));
    expect(await screen.findByText("checks")).toBeVisible();
    expect(screen.queryByText("Review for project")).toBeNull();
    expect(screen.queryByText("Save to project")).toBeNull();
    await user.click(button("Allow tool discovery"));
    expect(await screen.findByText("Tool discovery allowed")).toBeVisible();
    expect(actions).toEqual([
      ["tools", { stage_id: snapshot.snapshot_id, digest: snapshot.digest }],
    ]);
    expect(registryRead).not.toHaveBeenCalled();
  });

  it("allows dismissal while staging and never opens a late review in another chat", async () => {
    const { user, rerender } = mountTemporarySkills();
    let finish: () => void = () => undefined;
    const pending = new Promise<void>((resolve) => {
      finish = resolve;
    });
    const stage = vi.fn(async () => {
      await pending;
      return HttpResponse.json(staged);
    });
    server.use(
      http.post(`${temporaryPath}/stage-save`, stage),
      http.get("*/v1/skills/temporary/other", () => HttpResponse.json([])),
    );
    try {
      await user.click(trigger());
      await user.click(button("Temporary skills"));
      await user.click(
        await screen.findByRole("button", { name: "Review for project" }),
      );
      expect(await screen.findByText("Preparing review…")).toBeVisible();
      expect(button("Review for project")).toBeDisabled();
      await user.keyboard("{Escape}");
      expect(screen.queryByRole("dialog")).toBeNull();
      rerender(control("other"));
    } finally {
      finish();
    }
    await user.click(trigger());
    await user.click(button("Temporary skills"));
    expect(
      await screen.findByText("No temporary skills in this chat."),
    ).toBeVisible();
    expect(screen.queryByText("Save to project")).toBeNull();
    expect(stage).toHaveBeenCalledOnce();
  });

  it("only lists on demand, grants explicitly and saves only the reviewed stage", async () => {
    const { user, list, actions } = mountTemporarySkills();
    await user.click(trigger());
    expect(list).not.toHaveBeenCalled();
    await user.click(button("Temporary skills"));
    expect(await screen.findByText("checks")).toBeVisible();
    expect(actions).toEqual([]);
    expect(screen.queryByText("Save to project")).toBeNull();
    const request = { stage_id: snapshot.snapshot_id, digest: snapshot.digest };
    await user.click(button("Allow tool discovery"));
    expect(await screen.findByText("Tool discovery allowed")).toBeVisible();
    expect(actions).toEqual([["tools", request]]);
    await user.click(button("Review for project"));
    expect(
      await screen.findByText("Staged skill review: checks"),
    ).toBeVisible();
    expect(actions).toEqual([
      ["tools", request],
      ["stage-save", request],
    ]);
    await user.click(button("Save to project"));
    expect(await screen.findByText("Saved to project")).toBeVisible();
    expect(actions[2]).toEqual([
      "save",
      { stage_id: staged.stage_id, digest: staged.review.digest },
    ]);
    expect(screen.queryByText("Review for project")).toBeNull();
  });

  it("shows a rejected grant and discards a staged review when switching panes", async () => {
    const { user, rerender, actions } = mountTemporarySkills();
    server.use(
      http.post(`${temporaryPath}/tools`, () =>
        HttpResponse.json({ detail: "Grant denied" }, { status: 403 }),
      ),
      http.get("*/v1/skills/temporary/other", () => HttpResponse.json([])),
    );
    await user.click(trigger());
    await user.click(button("Temporary skills"));
    await user.click(
      await screen.findByRole("button", { name: "Allow tool discovery" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent("Grant denied");
    await user.click(
      await screen.findByRole("button", { name: "Review for project" }),
    );
    expect(
      await screen.findByText("Staged skill review: checks"),
    ).toBeVisible();
    rerender(control("other"));
    expect(screen.queryByText("Save to project")).toBeNull();
    await user.click(trigger());
    await user.click(button("Temporary skills"));
    expect(
      await screen.findByText("No temporary skills in this chat."),
    ).toBeVisible();
    expect(screen.queryByText(/checks|Grant denied/)).toBeNull();
    expect(actions).toHaveLength(1);
  });
});
