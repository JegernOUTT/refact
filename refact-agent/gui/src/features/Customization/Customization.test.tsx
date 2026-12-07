import { http, HttpResponse } from "msw";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  fireEvent,
  render as renderWithStore,
  screen,
  waitFor,
} from "../../utils/test-utils";
import { server } from "../../utils/mockServer";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { coreBusFixture } from "../../__tests__/coreBusFixture";
import { Customization } from "./Customization";
import type { ConfigItem } from "../../services/refact/customization";

const CONFIG_STATE = {
  config: {
    apiKey: "test",
    lspPort: 8001,
    themeProps: {},
    host: "web" as const,
    engineServed: true,
  },
};

let stopBus: (() => void) | undefined;
afterEach(() => {
  stopBus?.();
  stopBus = undefined;
});

function render(...args: Parameters<typeof renderWithStore>) {
  const view = renderWithStore(...args);
  view.store.dispatch(startEventBus());
  stopBus = () => {
    view.store.dispatch(stopEventBus());
  };
  return view;
}

function configItem(
  kind: string,
  id: string,
  title: string,
  scope: "global" | "local" = "global",
): ConfigItem {
  return {
    id,
    kind,
    title,
    specific: false,
    scope,
    global_revision: scope === "global" ? "rev-1" : null,
    local_revision: scope === "local" ? "rev-1" : null,
  };
}

const registry = {
  modes: [configItem("modes", "legacy_mode", "Agent Mode")],
  subagents: [
    configItem("subagents", "review_subagent_with_a_long_identifier", "Review"),
    configItem("subagents", "planner_subagent", "Planner"),
  ],
  toolbox_commands: [
    configItem("toolbox_commands", "summarize_command", "Summarize"),
  ],
  code_lens: [configItem("code_lens", "explain_code_lens", "Explain Code")],
  error_count: 0,
  has_project_root: true,
  project_revision: "workspace-1",
};

function modeDetail(id: string, revision: string) {
  return {
    config: {
      schema_version: 1,
      id,
      title: "Agent Mode",
      description: "Mode for testing",
      prompt: "Prompt",
    },
    file_path: `/tmp/${id}.yaml`,
    raw_yaml: `id: ${id}\ntitle: Agent Mode\nprompt: Prompt\n`,
    scope: "global",
    revision,
    version: "expected-content-digest",
  };
}

function setupHandlers() {
  const bus = coreBusFixture([
    { topic: "catalog.customization", payload: { registry } },
  ]);
  let revision = "rev-1";
  const rawRead = vi.fn();
  server.use(
    ...bus.handlers,
    http.get("*/v1/customization/subagents/:id", ({ params }) => {
      rawRead();
      return HttpResponse.json(modeDetail(String(params.id), revision));
    }),
  );
  return {
    rawRead,
    changeMode: (changedRevision: string) => {
      revision = changedRevision;
      const subagents = registry.subagents.map((mode) => ({
        ...mode,
        global_revision: revision,
      }));
      bus.push({
        topic: "catalog.customization",
        payload: { registry: { ...registry, subagents } },
      });
    },
  };
}

function setupSaveHandler(onSave: (body: unknown) => void) {
  const { rawRead } = setupHandlers();
  server.use(
    http.put("*/v1/customization/subagents/:id", async ({ request }) => {
      onSave(await request.json());
      return HttpResponse.json({
        ok: true,
        file_path: "/tmp/saved.yaml",
        scope: "global",
        errors: [],
      });
    }),
  );
  return rawRead;
}

function setupDeleteHandler(onDelete: () => void) {
  setupHandlers();
  server.use(
    http.delete("*/v1/customization/subagents/:id", () => {
      onDelete();
      return HttpResponse.json({ ok: true, scope: "global", errors: [] });
    }),
  );
}

describe("Customization", () => {
  it("renders the canonical tabs with preserved count badges", async () => {
    const { rawRead } = setupHandlers();

    render(
      <Customization
        embedded
        host="web"
        tabbed={false}
        backFromCustomization={vi.fn()}
      />,
      { preloadedState: CONFIG_STATE },
    );

    await screen.findByRole("heading", { name: "Customization" });

    expect(
      screen.queryByRole("tab", { name: /Modes/i }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByRole("tab", { name: /Subagents\s*2/i }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("tab", { name: /Toolbox\s*1/i }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("tab", { name: /Code Lens\s*1/i }),
    ).toBeInTheDocument();
    expect(rawRead).not.toHaveBeenCalled();
  });

  it("uses accessible segmented controls for editor and scope toggles", async () => {
    setupHandlers();

    render(
      <Customization
        embedded
        host="web"
        tabbed={false}
        initialKind="subagents"
        initialConfigId="review_subagent_with_a_long_identifier"
        backFromCustomization={vi.fn()}
      />,
      { preloadedState: CONFIG_STATE },
    );

    expect(
      await screen.findByText("review_subagent_with_a_long_identifier"),
    ).toBeInTheDocument();
    expect(
      await screen.findByRole("radiogroup", { name: "Editor view" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "Form editor" })).toBeChecked();
    expect(
      screen.getByRole("radio", { name: "YAML editor" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("radiogroup", { name: "Save scope" }),
    ).toBeInTheDocument();
    expect(screen.getByRole("radio", { name: "Global scope" })).toBeChecked();
    expect(
      screen.getByRole("radio", { name: "Project scope" }),
    ).toBeInTheDocument();
  });

  it("saves the latest YAML edit when Save is clicked immediately", async () => {
    let savedBody: unknown;
    const rawRead = setupSaveHandler((body) => {
      savedBody = body;
    });

    const { container, user } = render(
      <Customization
        embedded
        host="web"
        tabbed={false}
        initialKind="subagents"
        initialConfigId="review_subagent_with_a_long_identifier"
        backFromCustomization={vi.fn()}
      />,
      { preloadedState: CONFIG_STATE },
    );

    expect(
      await screen.findByText("review_subagent_with_a_long_identifier"),
    ).toBeInTheDocument();
    await user.click(screen.getByRole("radio", { name: "YAML editor" }));
    const textarea = container.querySelector("textarea");
    expect(textarea).not.toBeNull();
    if (!textarea) throw new Error("expected YAML textarea");

    fireEvent.change(textarea, {
      target: {
        value:
          "id: review_subagent_with_a_long_identifier\ntitle: Agent Mode\nprompt: Updated Prompt\n",
      },
    });
    await user.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => {
      expect(savedBody).toMatchObject({
        config: { prompt: "Updated Prompt" },
        expected_version: "expected-content-digest",
      });
    });
    expect(rawRead).toHaveBeenCalledOnce();
  });

  it("invalidates the edited file without fetching until Reload file is clicked", async () => {
    const { rawRead, changeMode } = setupHandlers();
    const { user } = render(
      <Customization
        embedded
        host="web"
        tabbed={false}
        initialConfigId="review_subagent_with_a_long_identifier"
        backFromCustomization={vi.fn()}
      />,
      { preloadedState: CONFIG_STATE },
    );
    expect(await screen.findByRole("button", { name: "Save" })).toBeEnabled();
    changeMode("rev-2");
    const reload = await screen.findByRole("button", { name: "Reload file" });
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
    expect(rawRead).toHaveBeenCalledOnce();
    await user.click(reload);
    await waitFor(() =>
      expect(screen.getByRole("button", { name: "Save" })).toBeEnabled(),
    );
    expect(rawRead).toHaveBeenCalledTimes(2);
  });

  it("closes a delete confirmation instead of retargeting after a catalog epoch change", async () => {
    const bus = coreBusFixture([
      { topic: "catalog.customization", payload: { registry } },
    ]);
    const remove = vi.fn();
    server.use(
      ...bus.handlers,
      http.delete("*/v1/customization/subagents/:id", () => {
        remove();
        return HttpResponse.json({ ok: true, scope: "global", errors: [] });
      }),
    );
    const { user } = render(
      <Customization
        embedded
        host="web"
        tabbed={false}
        backFromCustomization={vi.fn()}
      />,
      { preloadedState: CONFIG_STATE },
    );
    await user.click(
      await screen.findByLabelText(
        "Delete review_subagent_with_a_long_identifier",
      ),
    );
    expect(
      await screen.findByText(
        /Delete review_subagent_with_a_long_identifier from/,
      ),
    ).toBeInTheDocument();
    bus.push({
      topic: "catalog.customization",
      epoch: "new-workspace",
      payload: { registry },
    });
    await waitFor(() =>
      expect(
        screen.queryByRole("heading", { name: "Delete configuration?" }),
      ).not.toBeInTheDocument(),
    );
    expect(remove).not.toHaveBeenCalled();
  });

  it("uses an in-app confirmation before deleting a config", async () => {
    const confirmSpy = vi.spyOn(window, "confirm");
    const onDelete = vi.fn();
    setupDeleteHandler(onDelete);

    const { user } = render(
      <Customization
        embedded
        host="web"
        tabbed={false}
        backFromCustomization={vi.fn()}
      />,
      { preloadedState: CONFIG_STATE },
    );

    await screen.findByRole("heading", { name: "Customization" });
    await user.click(
      screen.getByLabelText("Delete review_subagent_with_a_long_identifier"),
    );

    expect(confirmSpy).not.toHaveBeenCalled();
    expect(onDelete).not.toHaveBeenCalled();
    expect(
      await screen.findByRole("heading", { name: "Delete configuration?" }),
    ).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Delete" }));

    await waitFor(() => expect(onDelete).toHaveBeenCalledOnce());
    confirmSpy.mockRestore();
  });
});
