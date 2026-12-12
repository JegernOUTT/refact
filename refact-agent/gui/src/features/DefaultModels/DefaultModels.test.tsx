import { describe, it, expect, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import React from "react";
import { Provider } from "react-redux";
import { configureStore } from "@reduxjs/toolkit";
import { reducer as configReducer } from "../Config/configSlice";

vi.mock("../../services/refact/providers", () => ({
  useGetDefaultsQuery: vi.fn(),
  useUpdateDefaultsMutation: vi.fn(),
  useGetProjectDefaultsQuery: vi.fn(),
  useUpdateProjectDefaultsMutation: vi.fn(),
}));

vi.mock("../../services/refact/caps", () => ({
  useGetCapsQuery: vi.fn(),
}));

vi.mock("../../services/refact/buddy", () => ({
  useGetDraftQuery: vi.fn(),
}));

vi.mock("../../components/Chat/ModelSelector", () => ({
  ModelSelector: ({
    onValueChange,
    value,
    allowUnset,
    unsetLabel,
    defaultValue,
  }: {
    onValueChange: (v: string) => void;
    value?: string;
    allowUnset?: boolean;
    unsetLabel?: string;
    showLabel?: boolean;
    compact?: boolean;
    defaultValue?: string;
  }) => (
    <>
      <button
        data-testid="model-selector"
        data-value={value ?? ""}
        onClick={() => onValueChange("changed-model")}
      >
        {value ?? defaultValue ? value ?? defaultValue : unsetLabel ?? "None"}
      </button>
      {allowUnset && value ? (
        <button onClick={() => onValueChange("")}>Clear model</button>
      ) : null}
    </>
  ),
}));

vi.mock("../../components/ModelSamplingParams", () => ({
  ModelSamplingParams: ({
    onChange,
    model,
  }: {
    onChange: (k: string, v: unknown) => void;
    model: string;
    values: object;
  }) => (
    <button
      data-testid="sampling-params"
      data-model={model}
      onClick={() => onChange("temperature", 0.8)}
    >
      sampling
    </button>
  ),
}));

vi.mock("../Buddy/BuddyDraftPreview", () => ({
  BuddyDraftPreview: () => <div data-testid="buddy-draft-preview" />,
}));

vi.mock("../../components/PageWrapper", () => ({
  PageWrapper: ({ children }: { children: React.ReactNode }) => (
    <div data-testid="page-wrapper">{children}</div>
  ),
}));

vi.mock("../../components/Spinner", () => ({
  Spinner: ({ spinning }: { spinning?: boolean }) =>
    spinning ? <div data-testid="spinner" /> : null,
}));

import { DefaultModels } from "./DefaultModels";
import {
  useGetDefaultsQuery,
  useGetProjectDefaultsQuery,
  useUpdateDefaultsMutation,
  useUpdateProjectDefaultsMutation,
} from "../../services/refact/providers";
import type {
  ProjectModelDefaults,
  ProviderDefaults,
} from "../../services/refact/providers";
import { useGetCapsQuery } from "../../services/refact/caps";
import { useGetDraftQuery } from "../../services/refact/buddy";

const baseDefaults = {
  chat: {},
  chat_model_2: {},
  task_planner_agent_model: {},
  chat_light: {},
  chat_thinking: {},
  chat_buddy: {},
};

const baseCaps = {
  chat_default_model: "gpt-4",
  chat_model_2: "",
  task_planner_agent_model: "",
  chat_light_model: "",
  chat_thinking_model: "",
  chat_buddy_model: "",
};

function setupMocks(
  overrides: {
    draftData?: unknown;
    defaults?: ProviderDefaults;
    projectAvailable?: boolean;
    projectDefaults?: ProjectModelDefaults;
  } = {},
) {
  const updateDefaults = vi
    .fn()
    .mockReturnValue({ unwrap: vi.fn().mockResolvedValue({}) });
  const updateProjectDefaults = vi
    .fn()
    .mockReturnValue({ unwrap: vi.fn().mockResolvedValue({}) });
  (useGetDefaultsQuery as ReturnType<typeof vi.fn>).mockReturnValue({
    data: overrides.defaults ?? baseDefaults,
    isLoading: false,
    isSuccess: true,
    isError: false,
    refetch: vi.fn(),
  });
  (useUpdateDefaultsMutation as ReturnType<typeof vi.fn>).mockReturnValue([
    updateDefaults,
    { isLoading: false },
  ]);
  (useGetProjectDefaultsQuery as ReturnType<typeof vi.fn>).mockReturnValue({
    data: {
      project_available: overrides.projectAvailable ?? false,
      project_root: overrides.projectAvailable === true ? "/work/repo" : null,
      path:
        overrides.projectAvailable === true ? "/work/repo/models.yaml" : null,
      defaults: overrides.projectDefaults ?? {},
    },
    isLoading: false,
  });
  (
    useUpdateProjectDefaultsMutation as ReturnType<typeof vi.fn>
  ).mockReturnValue([updateProjectDefaults, { isLoading: false }]);
  (useGetCapsQuery as ReturnType<typeof vi.fn>).mockReturnValue({
    data: baseCaps,
    refetch: vi.fn(),
  });
  (useGetDraftQuery as ReturnType<typeof vi.fn>).mockReturnValue({
    data: overrides.draftData ?? undefined,
    isLoading: false,
    error: undefined,
  });
  return { updateDefaults, updateProjectDefaults };
}

const defaultProps = {
  backFromDefaultModels: vi.fn(),
  host: "web" as const,
  tabbed: false as const,
};

function createTestStore() {
  return configureStore({ reducer: { config: configReducer } });
}

function renderWithStore(ui: React.ReactElement) {
  return render(<Provider store={createTestStore()}>{ui}</Provider>);
}

describe("DefaultModels — embedded", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("initial Chat tab is active (aria-selected)", () => {
    setupMocks();
    render(<DefaultModels {...defaultProps} embedded />);
    expect(screen.getByRole("tab", { name: "Chat" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
  });

  it("allows fixed max, but not chat-only modes, as a global default", () => {
    setupMocks({
      defaults: {
        ...baseDefaults,
        chat: { model: "custom/model", boost_reasoning: true },
      },
    });
    (useGetCapsQuery as ReturnType<typeof vi.fn>).mockReturnValue({
      data: {
        ...baseCaps,
        chat_models: {
          "custom/model": {
            reasoning_effort_options: ["medium", "max", "persistent", "ultra"],
          },
        },
      },
    });
    render(<DefaultModels {...defaultProps} embedded />);
    expect(screen.getByText("max")).toBeInTheDocument();
    expect(screen.queryAllByText(/^(persistent|ultra)$/i)).toHaveLength(0);
  });

  it("switches active tab when a different role tab is clicked", () => {
    setupMocks();
    render(<DefaultModels {...defaultProps} embedded />);
    fireEvent.mouseDown(screen.getByRole("tab", { name: "Light" }));
    expect(screen.getByRole("tab", { name: "Light" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    expect(screen.getByRole("tab", { name: "Chat" })).toHaveAttribute(
      "aria-selected",
      "false",
    );
  });

  it("Save button is disabled when no changes", () => {
    setupMocks();
    render(<DefaultModels {...defaultProps} embedded />);
    expect(screen.getByRole("button", { name: "Save Changes" })).toBeDisabled();
  });

  it("model change enables Save button", () => {
    setupMocks();
    render(<DefaultModels {...defaultProps} embedded />);
    fireEvent.click(screen.getAllByTestId("model-selector")[0]);
    expect(
      screen.getByRole("button", { name: "Save Changes" }),
    ).not.toBeDisabled();
  });

  it("Save button calls updateDefaults mutation", async () => {
    const { updateDefaults } = setupMocks();
    render(<DefaultModels {...defaultProps} embedded />);
    fireEvent.click(screen.getAllByTestId("model-selector")[0]);
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(updateDefaults).toHaveBeenCalledOnce());
  });

  it("starts with local memory and saves a dedicated model without changing chat", async () => {
    const { updateDefaults } = setupMocks();
    render(<DefaultModels {...defaultProps} embedded />);
    fireEvent.mouseDown(screen.getByRole("tab", { name: "Memory" }));
    fireEvent.click(screen.getByRole("button", { name: "Local search only" }));
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() =>
      expect(updateDefaults).toHaveBeenCalledWith({
        ...baseDefaults,
        chat_memory: { model: "changed-model" },
      }),
    );
  });

  it("does not send legacy completion or embedding defaults on save", async () => {
    const legacyDefaults = {
      ...baseDefaults,
      completion_model: "legacy/completion",
      embedding_model: "legacy/embedding",
    };
    const { updateDefaults } = setupMocks({ defaults: legacyDefaults });
    render(<DefaultModels {...defaultProps} embedded />);
    fireEvent.click(screen.getAllByTestId("model-selector")[0]);
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(updateDefaults).toHaveBeenCalledOnce());
    const payload = updateDefaults.mock.calls[0][0] as Record<string, unknown>;
    expect(payload).not.toHaveProperty("completion_model");
    expect(payload).not.toHaveProperty("embedding_model");
  });

  it("applies draft overrides and enables Save when draft is present", () => {
    setupMocks({
      draftData: {
        kind: "defaults_model",
        yaml_or_json: JSON.stringify({ chat: { model: "draft-model" } }),
      },
    });
    render(<DefaultModels {...defaultProps} embedded />);
    expect(screen.getByTestId("buddy-draft-preview")).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Save Changes" }),
    ).not.toBeDisabled();
  });
});

describe("DefaultModels — standalone (not embedded)", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("Back button calls backFromDefaultModels", () => {
    const onBack = vi.fn();
    setupMocks();
    renderWithStore(
      <DefaultModels {...defaultProps} backFromDefaultModels={onBack} />,
    );
    fireEvent.click(screen.getByRole("button", { name: /back/i }));
    expect(onBack).toHaveBeenCalledOnce();
  });

  it("model change enables Save in standalone mode", () => {
    setupMocks();
    renderWithStore(<DefaultModels {...defaultProps} />);
    fireEvent.click(screen.getAllByTestId("model-selector")[0]);
    expect(
      screen.getByRole("button", { name: "Save Changes" }),
    ).not.toBeDisabled();
  });

  it("Save mutation dispatched in standalone mode", async () => {
    const { updateDefaults } = setupMocks();
    renderWithStore(<DefaultModels {...defaultProps} />);
    fireEvent.click(screen.getAllByTestId("model-selector")[0]);
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(updateDefaults).toHaveBeenCalledOnce());
  });
});

describe("DefaultModels — configuration scope", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("renders the scope control with This project disabled when no project is available", () => {
    setupMocks();
    render(<DefaultModels {...defaultProps} embedded />);
    expect(screen.getByRole("radio", { name: "Global" })).toBeChecked();
    expect(screen.getByRole("radio", { name: "This project" })).toBeDisabled();
  });

  it("shows the override switch and inherited summary in project scope", () => {
    setupMocks({
      projectAvailable: true,
      defaults: { ...baseDefaults, chat: { model: "global-chat-model" } },
    });
    render(<DefaultModels {...defaultProps} embedded />);
    fireEvent.click(screen.getByRole("radio", { name: "This project" }));
    expect(
      screen.getByRole("switch", { name: "Override for this project" }),
    ).not.toBeChecked();
    expect(screen.getByText("Inherited from global")).toBeInTheDocument();
    expect(screen.getByText(/global-chat-model/)).toBeInTheDocument();
    expect(screen.getAllByText("Global").length).toBeGreaterThan(1);
  });

  it("enabling the override pre-fills from the global slot and enables Save", () => {
    setupMocks({
      projectAvailable: true,
      defaults: { ...baseDefaults, chat: { model: "global-chat-model" } },
    });
    render(<DefaultModels {...defaultProps} embedded />);
    fireEvent.click(screen.getByRole("radio", { name: "This project" }));
    fireEvent.click(
      screen.getByRole("switch", { name: "Override for this project" }),
    );
    expect(screen.getAllByTestId("model-selector")[0]).toHaveAttribute(
      "data-value",
      "global-chat-model",
    );
    expect(
      screen.getByRole("button", { name: "Save Changes" }),
    ).not.toBeDisabled();
  });

  it("saving in project scope calls updateProjectDefaults only", async () => {
    const { updateDefaults, updateProjectDefaults } = setupMocks({
      projectAvailable: true,
      defaults: { ...baseDefaults, chat: { model: "global-chat-model" } },
    });
    render(<DefaultModels {...defaultProps} embedded />);
    fireEvent.click(screen.getByRole("radio", { name: "This project" }));
    fireEvent.click(
      screen.getByRole("switch", { name: "Override for this project" }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() =>
      expect(updateProjectDefaults).toHaveBeenCalledWith({
        chat: { model: "global-chat-model" },
      }),
    );
    expect(updateDefaults).not.toHaveBeenCalled();
  });

  it("can disable the global memory model for just this project", async () => {
    const { updateDefaults, updateProjectDefaults } = setupMocks({
      projectAvailable: true,
      defaults: { ...baseDefaults, chat_memory: { model: "user/memory" } },
    });
    render(<DefaultModels {...defaultProps} embedded />);
    fireEvent.mouseDown(screen.getByRole("tab", { name: "Memory" }));
    fireEvent.click(screen.getByRole("radio", { name: "This project" }));
    fireEvent.click(
      screen.getByRole("switch", { name: "Override for this project" }),
    );
    expect(screen.getByRole("button", { name: "user/memory" })).toBeVisible();
    fireEvent.click(screen.getByRole("button", { name: "Clear model" }));
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() =>
      expect(updateProjectDefaults).toHaveBeenCalledWith({
        chat_memory: { model: "" },
      }),
    );
    expect(updateDefaults).not.toHaveBeenCalled();
  });

  it("shows the project override notice in global scope", () => {
    setupMocks({
      projectAvailable: true,
      projectDefaults: { chat: { model: "project-chat-model" } },
    });
    render(<DefaultModels {...defaultProps} embedded />);
    expect(
      screen.getByText(/This project overrides this slot with/),
    ).toBeInTheDocument();
  });
});

describe("DefaultModels — loading state", () => {
  it("shows spinner while loading defaults", () => {
    (useGetDefaultsQuery as ReturnType<typeof vi.fn>).mockReturnValue({
      data: undefined,
      isLoading: true,
      isSuccess: false,
      isError: false,
      refetch: vi.fn(),
    });
    (useUpdateDefaultsMutation as ReturnType<typeof vi.fn>).mockReturnValue([
      vi.fn(),
      { isLoading: false },
    ]);
    (useGetProjectDefaultsQuery as ReturnType<typeof vi.fn>).mockReturnValue({
      data: undefined,
      isLoading: true,
    });
    (
      useUpdateProjectDefaultsMutation as ReturnType<typeof vi.fn>
    ).mockReturnValue([vi.fn(), { isLoading: false }]);
    (useGetCapsQuery as ReturnType<typeof vi.fn>).mockReturnValue({
      data: undefined,
      refetch: vi.fn(),
    });
    (useGetDraftQuery as ReturnType<typeof vi.fn>).mockReturnValue({
      data: undefined,
      isLoading: false,
      error: undefined,
    });
    render(<DefaultModels {...defaultProps} embedded />);
    expect(screen.getByTestId("spinner")).toBeInTheDocument();
  });
});
