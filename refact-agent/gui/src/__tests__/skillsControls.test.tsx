import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "../utils/test-utils";
import { describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import { server } from "../utils/mockServer";
import { TemporarySkills } from "../components/ChatForm/TemporarySkills";
import { Extensions } from "../features/Extensions/Extensions";
import { SkillEditor } from "../features/Extensions/components/SkillEditor";
import {
  topicKeyId,
  type ProjectionFrame,
} from "../services/refact/eventBus/protocol";
import { busProjectionReceived } from "../services/refact/eventBus/store";
import type {
  StageMarketplaceSkillResponse,
  TemporarySkill,
} from "../services/refact/extensionsMarketplace";

const config = {
  apiKey: "test",
  lspPort: 8001,
  themeProps: {},
  host: "vscode" as const,
};
const base = "*/v1/skills/temporary/chat-7";
const targetPath = "/worktree/.refact/skills/example";
const snapshot: TemporarySkill = {
  snapshot_id: "server-snapshot-7",
  digest: "digest-snapshot-7",
  name: "example",
  source: "Source label",
  revision: "rev-1",
  saved: false,
  has_tools: false,
  tools_authorized: false,
};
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

function frame(
  seq: string,
  ids: string[],
  automaticOff = false,
): ProjectionFrame {
  return {
    v: 1,
    topic: "chat.skills",
    scope: { kind: "project", project_id: "test", chat_id: "chat-7" },
    epoch: "skills",
    seq,
    subscription_revision: 1,
    type: "snapshot",
    payload: {
      skills_available: 0,
      skills_enabled: false,
      skills_included: ids,
      active_skill: ids[0] ?? null,
      active_skills: ids.map((id) => ({ id, revision: "r1", origin: "slash" })),
      automatic_context_off: automaticOff,
    },
  };
}

function mountChat() {
  const projection = frame("0", ["temporary:example", "installed-skill"]);
  return render(<TemporarySkills chatId="chat-7" />, {
    preloadedState: {
      config,
      eventBus: {
        status: "connected",
        identity: { kind: "worker", project_id: "test", instance_id: "test" },
        byKey: { [topicKeyId(projection)]: { frame: projection } },
      },
    },
  });
}

describe("chat activation cards", () => {
  it("distinguishes Automatic Off and uses chat-scoped completions for manual picks", async () => {
    const projection = frame("0", [], true);
    const pick = vi.fn();
    const completion = vi.fn();
    server.use(
      http.get(base, () => HttpResponse.json([])),
      http.post("*/v1/at-command-completion", async ({ request }) => {
        completion(await request.json());
        return HttpResponse.json({
          completions: ["/pick-me", "/plain-command"],
          replace: [0, 1],
          is_cmd_executable: false,
          completion_details: {
            "/pick-me": {
              kind: "skill",
              description: "Example skill",
              argument_hint: "[target]",
              source: "project_refact",
            },
            "/plain-command": { kind: "command" },
          },
        });
      }),
    );
    const { user } = render(<TemporarySkills chatId="chat-7" onPick={pick} />, {
      preloadedState: {
        config,
        eventBus: {
          status: "connected",
          identity: { kind: "worker", project_id: "test", instance_id: "test" },
          byKey: { [topicKeyId(projection)]: { frame: projection } },
        },
      },
    });
    expect(screen.getByText(/Automatic skill context: Off/)).toBeVisible();
    for (const name of ["Add skills to this chat", "Pick a skill to invoke"]) {
      const details = screen.getByText(name).closest("details");
      if (!details) throw new Error("Missing disclosure");
      details.open = true;
      fireEvent(details, new Event("toggle"));
    }
    await user.click(await screen.findByRole("button", { name: "/pick-me" }));
    expect(completion).toHaveBeenCalledWith(
      expect.objectContaining({ query: "/", chat_id: "chat-7" }),
    );
    expect(screen.getByText("[target]")).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "/plain-command" }),
    ).not.toBeInTheDocument();
    expect(pick).toHaveBeenCalledWith("/pick-me");
  });

  it("binds save to the live server snapshot, then saves the exact destination review", async () => {
    let saved = false;
    const requests: unknown[] = [];
    server.use(
      http.get(base, () => HttpResponse.json([{ ...snapshot, saved }])),
      http.post(`${base}/stage-save`, async ({ request }) => {
        requests.push(await request.json());
        return HttpResponse.json(stage);
      }),
      http.post(`${base}/save`, async ({ request }) => {
        requests.push(await request.json());
        saved = true;
        return HttpResponse.json({ ...snapshot, saved });
      }),
    );
    const { user } = mountChat();
    const list = await screen.findByRole("list", { name: "Active skills" });
    expect(within(list).getByText("installed-skill")).toBeVisible();
    expect(
      within(list).queryByRole("button", { name: /save installed/i }),
    ).not.toBeInTheDocument();
    await user.click(
      await within(list).findByRole("button", {
        name: "Save example to project",
      }),
    );
    expect(requests).toEqual([
      { stage_id: snapshot.snapshot_id, digest: snapshot.digest },
    ]);
    expect(await screen.findAllByText(targetPath)).not.toHaveLength(0);
    await user.click(screen.getByRole("button", { name: "Save to project" }));
    expect(await screen.findByText("example saved to project.")).toBeVisible();
    expect(requests[1]).toEqual({
      stage_id: stage.stage_id,
      digest: stage.review.digest,
    });
    await waitFor(() =>
      expect(
        within(list).queryByRole("button", { name: /Save example/ }),
      ).not.toBeInTheDocument(),
    );
  });

  it.each([
    [
      "Skill destination already exists",
      /Save conflict.*Existing files were not replaced/,
    ],
    [
      "Save approval does not match a current review",
      /Snapshot or review expired/,
    ],
  ])(
    "explains %s and never reuses the failed review",
    async (detail, expected) => {
      const commits = vi.fn();
      server.use(
        http.get(base, () => HttpResponse.json([snapshot])),
        http.post(`${base}/stage-save`, () => HttpResponse.json(stage)),
        http.post(`${base}/save`, () => {
          commits();
          return HttpResponse.json({ detail }, { status: 409 });
        }),
      );
      const { user } = mountChat();
      await user.click(
        await screen.findByRole("button", { name: "Save example to project" }),
      );
      await user.click(
        await screen.findByRole("button", { name: "Save to project" }),
      );
      expect(await screen.findByRole("alert")).toHaveTextContent(expected);
      expect(
        screen.queryByRole("button", { name: "Save to project" }),
      ).not.toBeInTheDocument();
      expect(
        screen.getByRole("button", { name: "Save example to project" }),
      ).toBeEnabled();
      expect(commits).toHaveBeenCalledTimes(1);
    },
  );

  it("reviews a public search result by opaque IDs and keeps all active skills across projections", async () => {
    const second = {
      ...snapshot,
      snapshot_id: "next-snapshot",
      name: "second",
    };
    let active = [snapshot];
    const inspect = vi.fn();
    const review = vi.fn();
    server.use(
      http.get(base, () => HttpResponse.json(active)),
      http.get("*/v1/skills/marketplace/catalogs", () =>
        HttpResponse.json({
          providers: [],
          groups: [
            {
              primary: {
                source_id: "source",
                external_id: "second",
                name: "second",
                version: "1.1",
                catalog_id: "sk1_server",
              },
              alternatives: [],
            },
          ],
        }),
      ),
      http.post("*/v1/skills/marketplace/inspect", async ({ request }) => {
        inspect(await request.json());
        return HttpResponse.json({
          source: {
            kind: "bundle",
            url: "https://example.test/skills.zip",
            path: "",
          },
          source_label: "Source label",
          results: [
            {
              name: "second",
              revision: "r2",
              path: "",
              candidate_id: "exact-second",
              installed: false,
            },
          ],
        });
      }),
      http.post(`${base}/stage`, async ({ request }) => {
        review(await request.json());
        return HttpResponse.json({
          ...stage,
          review: { ...stage.review, name: "second", destination: undefined },
        });
      }),
      http.post(`${base}/enable`, () => {
        active = [...active, second];
        return HttpResponse.json(second);
      }),
    );
    const { user, store } = mountChat();
    const discovery = screen
      .getByText("Add skills to this chat")
      .closest("details");
    if (!discovery) throw new Error("Missing discovery panel");
    discovery.open = true;
    fireEvent(discovery, new Event("toggle"));
    const catalogs = (await screen.findByText("Public skill catalogs")).closest(
      "details",
    );
    if (!catalogs) throw new Error("Missing public catalogs");
    catalogs.open = true;
    await user.type(
      screen.getByRole("textbox", { name: "Search public skill catalogs" }),
      "second",
    );
    await user.click(screen.getByRole("button", { name: "Search catalogs" }));
    await user.click(
      await screen.findByRole("button", {
        name: "Inspect second for this chat",
      }),
    );
    expect(inspect).toHaveBeenCalledWith({
      source: "sk1_server",
      allow_network: true,
      chat_id: "chat-7",
    });
    await user.click(
      await screen.findByRole("button", {
        name: "Review second for this chat",
      }),
    );
    expect(review).toHaveBeenCalledWith({
      source: "sk1_server",
      allow_network: true,
      candidate_id: "exact-second",
    });
    await user.click(
      await screen.findByRole("button", { name: "Enable for this chat" }),
    );
    const list = screen.getByRole("list", { name: "Active skills" });
    expect(
      await within(list).findByRole("button", {
        name: "Save second to project",
      }),
    ).toBeVisible();
    const current = frame("2", [
      "temporary:example",
      "installed-skill",
      "temporary:second",
    ]);
    store.dispatch(
      busProjectionReceived({
        id: topicKeyId(current),
        projection: { frame: current },
      }),
    );
    expect(
      within(list).getByRole("button", { name: "Save example to project" }),
    ).toBeVisible();
    expect(
      within(list).getByRole("button", { name: "Save second to project" }),
    ).toBeVisible();
    expect(await within(list).findByText("installed-skill")).toBeVisible();
    expect(
      within(list).queryByRole("button", { name: /deactivate/i }),
    ).not.toBeInTheDocument();
  });
});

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
