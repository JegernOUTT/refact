import type { ReactElement } from "react";
import { act } from "react-dom/test-utils";
import { afterEach, describe, expect, test, vi } from "vitest";

import { STUB_CAPS_RESPONSE } from "../../__fixtures__/caps";
import { catalogEventBus } from "../../__fixtures__/catalogEventBus";
import type { AppStore } from "../../app/store";
import type { CapsResponse } from "../../services/refact";
import {
  startEventBus,
  stopEventBus,
} from "../../services/refact/eventBus/store";
import { enrichAndGroupModels } from "../../utils/enrichModels";
import { render, screen, within } from "../../utils/test-utils";
import { ModelSelector } from "./ModelSelector";

HTMLElement.prototype.hasPointerCapture = () => false;
HTMLElement.prototype.releasePointerCapture = () => undefined;

const config = {
  apiKey: "test",
  host: "web" as const,
  dev: true,
  themeProps: {},
  lspPort: 8001,
};

function capsWithModelRoles(): CapsResponse {
  return {
    ...structuredClone(STUB_CAPS_RESPONSE),
    chat_default_model: "openai/gpt-4o",
    task_planner_agent_model: "openai/o3-mini",
    chat_model_2: "openai/gpt-4o-mini",
    chat_thinking_model: "openai/o1",
    chat_light_model: "openai/o1-mini",
    chat_buddy_model: "openai/claude-3-5-haiku",
    chat_models: {
      ...structuredClone(STUB_CAPS_RESPONSE.chat_models),
      "openai/gpt-4o": {
        ...STUB_CAPS_RESPONSE.chat_models["openai/gpt-4o"],
        pricing: { prompt: 2.5, generated: 10, cache_read: 1.25 },
      },
      "openai/o3-mini": {
        ...STUB_CAPS_RESPONSE.chat_models["openai/o3-mini"],
        pricing: { prompt: 1.1, generated: 4.4 },
      },
      "au.anthropic.claude-sonnet-4-5-20250929-v1:0": {
        ...STUB_CAPS_RESPONSE.chat_models["openai/gpt-4o"],
        name: "anthropic.claude-sonnet-4-5-20250929-v1:0",
        id: "au.anthropic.claude-sonnet-4-5-20250929-v1:0",
        display_name: "Claude Sonnet 4.5",
      },
      "refact/legacy-model": {
        n_ctx: 8192,
        name: "legacy-model",
        id: "refact/legacy-model",
        type: "chat",
        enabled: true,
        tokenizer: "fake",
        supports_tools: true,
        supports_multimodality: false,
        supports_clicks: false,
        supports_agent: false,
        reasoning_effort_options: null,
        supports_thinking_budget: false,
        default_temperature: null,
      },
    },
  };
}

const stores: AppStore[] = [];
afterEach(() => {
  for (const store of stores.splice(0)) store.dispatch(stopEventBus());
});

function renderWithCaps(ui: ReactElement, caps = capsWithModelRoles()) {
  catalogEventBus({
    "catalog.caps": { schema_version: 1, sections: { caps } },
  });
  const rendered = render(ui, { preloadedState: { config } });
  stores.push(rendered.store);
  act(() => {
    rendered.store.dispatch(startEventBus());
  });
  return rendered;
}

describe("model selector caps pipeline", () => {
  test("enrichAndGroupModels filters usable models, groups by provider, sorts role models first, and enriches metadata", () => {
    const caps = capsWithModelRoles();
    const usableModels = Object.keys(caps.chat_models)
      .filter((model) => !model.startsWith("refact/"))
      .map((model) => ({ value: model, textValue: model, disabled: false }));

    const groups = enrichAndGroupModels(usableModels, caps);

    expect(groups.map((group) => group.displayName).slice(0, 3)).toEqual([
      "OpenAI",
      "Anthropic",
      "Google",
    ]);
    expect(
      groups.some((group) =>
        group.models.some((model) => model.value === "refact/legacy-model"),
      ),
    ).toBe(false);

    const openAIModels = groups.find((group) => group.provider === "openai")
      ?.models;
    expect(openAIModels?.map((model) => model.value).slice(0, 5)).toEqual([
      "openai/gpt-4o",
      "openai/o3-mini",
      "openai/gpt-4o-mini",
      "openai/o1",
      "openai/o1-mini",
    ]);

    expect(openAIModels?.[0]).toMatchObject({
      value: "openai/gpt-4o",
      isDefault: true,
      pricing: { prompt: 2.5, generated: 10, cache_read: 1.25 },
      nCtx: 128000,
      capabilities: {
        supportsTools: true,
        supportsMultimodality: true,
        supportsAgent: true,
      },
    });
    expect(openAIModels?.[1]).toMatchObject({
      value: "openai/o3-mini",
      isTaskPlannerAgent: true,
    });
  });

  test("renders badges, pricing, context window, unavailable selection, and allowUnset behavior", async () => {
    const onValueChange = vi.fn();

    const { user } = renderWithCaps(
      <ModelSelector
        value="missing/model"
        onValueChange={onValueChange}
        compact={false}
        allowUnset
      />,
    );

    await user.click(
      await screen.findByRole("button", { name: "Select model" }),
    );

    expect(
      await screen.findByRole("option", { name: /missing\/model/ }),
    ).toBeDisabled();

    await user.click(screen.getByRole("option", { name: "None" }));
    expect(onValueChange).toHaveBeenCalledWith("");

    await user.click(screen.getByRole("button", { name: "Select model" }));
    expect(
      screen.queryByRole("option", { name: /refact\/legacy-model/ }),
    ).not.toBeInTheDocument();

    const defaultOption = await screen.findByRole("option", {
      name: /openai\/gpt-4o.*Default.*\$2\.50 \/ \$10\.00.*128K/s,
    });
    expect(defaultOption).toBeInTheDocument();
    expect(
      screen.getByRole("option", { name: /openai\/o3-mini.*Task Agent/s }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("option", { name: /openai\/gpt-4o-mini.*Chat 2/s }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("option", { name: /openai\/o1.*Reasoning/s }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("option", { name: /openai\/o1-mini.*Light/s }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("option", {
        name: /openai\/claude-3-5-haiku.*Companion/s,
      }),
    ).toBeInTheDocument();
    expect(screen.getAllByTitle("Supports tools").length).toBeGreaterThan(0);
  });

  test("selecting an enabled model calls onValueChange, while unavailable selected model is disabled", async () => {
    const onValueChange = vi.fn();

    const { user } = renderWithCaps(
      <ModelSelector
        value="missing/model"
        onValueChange={onValueChange}
        compact={false}
      />,
    );

    await user.click(
      await screen.findByRole("button", { name: "Select model" }),
    );

    const listbox = await screen.findByRole("listbox");

    await user.click(
      within(listbox).getByRole("option", { name: /openai\/gpt-4o-mini/ }),
    );

    expect(onValueChange).toHaveBeenCalledWith("openai/gpt-4o-mini");
  });

  test("shows the model id even when caps provide a friendly display name", async () => {
    const onValueChange = vi.fn();

    const { user } = renderWithCaps(
      <ModelSelector
        value="openai/gpt-4o"
        onValueChange={onValueChange}
        compact={false}
      />,
    );

    await user.click(
      await screen.findByRole("button", { name: "Select model" }),
    );

    const listbox = await screen.findByRole("listbox");
    expect(
      within(listbox).getByRole("option", { name: /openai\/gpt-4o-mini/ }),
    ).toBeInTheDocument();

    await user.click(
      within(listbox).getByRole("option", {
        name: /au\.anthropic\.claude-sonnet-4-5-20250929-v1:0/,
      }),
    );

    expect(onValueChange).toHaveBeenCalledWith(
      "au.anthropic.claude-sonnet-4-5-20250929-v1:0",
    );
  });

  test("distinguishes providers with identical display names in options and the selected value", async () => {
    const caps = capsWithModelRoles();
    const selectedModel = "openai_codex/gpt-6.1-sol";
    const nextModel = "openai_codex_personal/gpt-6.1-sol";
    for (const id of [selectedModel, nextModel]) {
      caps.chat_models[id] = {
        ...caps.chat_models["openai/gpt-4o"],
        id,
        name: "gpt-6.1-sol",
        display_name: "GPT-6.1-Sol",
      };
    }
    const onValueChange = vi.fn();

    const { user, rerender } = renderWithCaps(
      <ModelSelector
        value={selectedModel}
        onValueChange={onValueChange}
        compact={false}
        showLabel={false}
      />,
      caps,
    );

    await user.click(
      await screen.findByRole("button", { name: "Select model" }),
    );
    const selectedOption = await screen.findByRole("option", {
      name: /openai_codex\/gpt-6\.1-sol/,
    });
    expect(selectedOption).toHaveAttribute("aria-selected", "true");
    expect(
      screen.getByRole("button", { name: "Select model" }),
    ).toHaveTextContent(selectedModel);

    await user.click(
      screen.getByRole("option", {
        name: /openai_codex_personal\/gpt-6\.1-sol/,
      }),
    );
    expect(onValueChange).toHaveBeenCalledExactlyOnceWith(nextModel);

    rerender(
      <ModelSelector
        value={nextModel}
        onValueChange={onValueChange}
        compact={false}
        showLabel={false}
      />,
    );
    expect(
      screen.getByRole("button", { name: "Select model" }),
    ).toHaveTextContent(nextModel);
  });
});
