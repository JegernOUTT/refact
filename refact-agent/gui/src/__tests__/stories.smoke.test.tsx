import type { ComponentType } from "react";
import { cleanup, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { composeStories, setProjectAnnotations } from "@storybook/react";
import type { RequestHandler } from "msw";
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";

// preview.tsx initializes the browser-only MSW worker at module evaluation time.
// Hoisting this mock lets us reuse the real preview decorators/globalTypes in node;
// only the worker initialization and loader are replaced with node-safe no-ops.
vi.mock("msw-storybook-addon", () => ({
  initialize: vi.fn(),
  mswLoader: vi.fn(() => ({})),
}));

import * as previewAnnotations from "../../.storybook/preview";
import * as toolCardsFileOpsStories from "../components/ChatContent/ToolCardsFileOps.stories";
import * as toolCardsAgenticStories from "../components/ChatContent/ToolCardsAgentic.stories";
import * as transcriptElementsStories from "../components/ChatContent/TranscriptElements.stories";
import * as eventRowStories from "../components/ChatContent/EventRow/EventRow.stories";
import * as chatContentStories from "../components/ChatContent/ChatContent.stories";
import * as toolRunGroupsStories from "../components/ChatContent/ToolRunGroups.stories";
import * as chatFormStories from "../components/ChatForm/ChatForm.stories";
import * as taskProgressWidgetStories from "../components/TaskProgressWidget/TaskProgressWidget.stories";
import * as planBannerStories from "../components/ChatContent/PlanBanner/PlanBanner.stories";
import * as chatSettingsDropdownStories from "../components/ChatForm/ChatSettingsDropdown.stories";
import * as deletePopoverStories from "../components/DeletePopover/DeletePopover.stories";
import * as createWorktreeModalStories from "../features/Worktrees/CreateWorktreeModal.stories";
import * as mcpImportDialogStories from "../components/IntegrationsView/MCPImportDialog.stories";
import * as trajectoryStories from "../components/Trajectory/Trajectory.stories";
import * as threadInfoButtonStories from "../components/Buttons/ThreadInfoButton.stories";
import * as errorCalloutStories from "../components/Callout/ErrorCallout.stories";
import * as toolConfirmationStories from "../components/ChatForm/ToolConfirmation.stories";
import * as addCustomModelModalStories from "../features/Providers/ProviderForm/ProviderModelsList/AddCustomModelModal.stories";
import * as avatarStories from "../components/ui/Avatar/Avatar.stories";
import * as multiuserStories from "../features/Auth/Multiuser.stories";
import { server } from "../utils/mockServer";

setProjectAnnotations(previewAnnotations.default);

type AssertionTier = "non-empty" | "no-crash";

const COVERED_STORY_FILES = [
  "../components/Buttons/ThreadInfoButton.stories.tsx",
  "../components/Callout/ErrorCallout.stories.tsx",
  "../components/ChatContent/ChatContent.stories.tsx",
  "../components/ChatContent/EventRow/EventRow.stories.tsx",
  "../components/ChatContent/PlanBanner/PlanBanner.stories.tsx",
  "../components/ChatContent/ToolCardsAgentic.stories.tsx",
  "../components/ChatContent/ToolCardsFileOps.stories.tsx",
  "../components/ChatContent/ToolRunGroups.stories.tsx",
  "../components/ChatContent/TranscriptElements.stories.tsx",
  "../components/ChatForm/ChatForm.stories.tsx",
  "../components/ChatForm/ChatSettingsDropdown.stories.tsx",
  "../components/ChatForm/ToolConfirmation.stories.tsx",
  "../components/DeletePopover/DeletePopover.stories.tsx",
  "../components/DialogImage/DialogImage.stories.tsx",
  "../components/IntegrationsView/MCPImportDialog.stories.tsx",
  "../components/TaskProgressWidget/TaskProgressWidget.stories.tsx",
  "../components/Trajectory/Trajectory.stories.tsx",
  "../components/ui/Avatar/Avatar.stories.tsx",
  "../features/Auth/Multiuser.stories.tsx",
  "../features/Providers/ProviderForm/ProviderModelsList/AddCustomModelModal.stories.tsx",
  "../features/Worktrees/CreateWorktreeModal.stories.tsx",
] as const;

const EXCLUDED_STORY_FILES = [
  // Legacy primitive gallery; covered by focused component tests.
  "../components/Accordion/Accordion.stories.tsx",
  // Legacy primitive gallery; covered by focused component tests.
  "../components/Callout/Callout.stories.tsx",
  // Full application chat scenario is too broad for this smoke suite.
  "../components/Chat/Chat.stories.tsx",
  // Legacy primitive gallery; covered by focused component tests.
  "../components/ChatLinks/ChatLinks.stories.tsx",
  // Legacy primitive gallery; covered by focused component tests.
  "../components/Checkbox/Checkbox.stories.tsx",
  // Legacy primitive gallery; covered by focused component tests.
  "../components/Collapsible/Collapsible.stories.tsx",
  // Interactive combobox requires dedicated interaction coverage.
  "../components/ComboBox/ComboBox.stories.tsx",
  // Visual animation gallery is not useful in happy-dom.
  "../components/LogoAnimation/LogoAnimation.stories.tsx",
  // Legacy primitive gallery; covered by focused component tests.
  "../components/Reveal/Reveal.stories.tsx",
  // Layout-dependent scroll gallery is not stable in happy-dom.
  "../components/ScrollArea/ScrollArea.stories.tsx",
  // Layout-dependent scroll gallery is not stable in happy-dom.
  "../components/ScrollArea/ScrollAreaWithAnchor.stories.tsx",
  // Legacy primitive gallery; covered by focused component tests.
  "../components/Select/Select.stories.tsx",
  // Legacy primitive gallery; covered by focused component tests.
  "../components/Spinner/Spinner.stories.tsx",
  // Visual animation gallery is not useful in happy-dom.
  "../components/Text/AnimatedText.stories.tsx",
  // Legacy primitive gallery; covered by focused component tests.
  "../components/TextArea/TextArea.stories.tsx",
  // Usage displays depend on runtime token telemetry fixtures.
  "../components/UsageCounter/UsageCounter.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Badge/Badge.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Button/Button.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Card/Card.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Chip/Chip.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Combobox/Combobox.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/DataTable/DataTable.stories.tsx",
  // Aggregate design-system gallery is visual documentation.
  "../components/ui/DesignSystemOverview.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Dialog/Dialog.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/EditableTable/EditableTable.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/EmptyState/EmptyState.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/ErrorState/ErrorState.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Field/Field.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Icon/Icon.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/LoadingState/LoadingState.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Menu/Menu.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/ModelSelector/ModelSelector.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Popover/Popover.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/SegmentedControl/SegmentedControl.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Select/Select.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/SettingsListEditor/SettingsListEditor.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Sheet/Sheet.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Skeleton/Skeleton.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Slider/Slider.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/StatusDot/StatusDot.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Surface/Surface.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Switch/Switch.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Tabs/Tabs.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/ToolCard/ToolCard.stories.tsx",
  // UI-kit visual gallery is reviewed in Storybook.
  "../components/ui/Tooltip/Tooltip.stories.tsx",
  // Virtualized UI-kit gallery requires measurable browser layout.
  "../components/ui/VirtualList/VirtualList.stories.tsx",
  // Virtualized UI-kit gallery requires measurable browser layout.
  "../components/ui/VirtualizedGrid/VirtualizedGrid.stories.tsx",
  // Login page behavior is covered by feature-level tests.
  "../features/Login/LoginPage.stories.tsx",
] as const;

type SmokeStory = ComponentType & {
  parameters?: {
    msw?: {
      handlers?: unknown;
    };
  };
  play?: (context: { canvasElement: HTMLElement }) => void | Promise<void>;
};

type SmokeCase = {
  name: string;
  story: SmokeStory;
  assertion: AssertionTier;
};

function casesFrom(
  moduleName: string,
  composed: object,
  assertion: AssertionTier = "non-empty",
): SmokeCase[] {
  return Object.entries(composed).map(([storyName, story]) => ({
    name: `${moduleName}/${storyName}`,
    story: story as SmokeStory,
    assertion,
  }));
}

function flattenHandlers(value: unknown): RequestHandler[] {
  if (Array.isArray(value)) {
    return value.flatMap(flattenHandlers);
  }

  return value == null ? [] : [value as RequestHandler];
}

const multiuser = composeStories(multiuserStories);

const smokeCases: SmokeCase[] = [
  ...casesFrom("ToolCardsFileOps", composeStories(toolCardsFileOpsStories)),
  ...casesFrom("ToolCardsAgentic", composeStories(toolCardsAgenticStories)),
  ...casesFrom("TranscriptElements", composeStories(transcriptElementsStories)),
  ...casesFrom("EventRow", composeStories(eventRowStories)),
  // Portals and virtualized content may not populate the RTL container in
  // happy-dom. The no-crash tier still verifies composition, decorators,
  // effects, MSW setup, play calls, and that rendering leaves a body tree.
  ...casesFrom("ChatContent", composeStories(chatContentStories), "no-crash"),
  ...casesFrom(
    "ToolRunGroups",
    composeStories(toolRunGroupsStories),
    "no-crash",
  ),
  ...casesFrom("ChatForm", composeStories(chatFormStories)),
  ...casesFrom("TaskProgressWidget", composeStories(taskProgressWidgetStories)),
  ...casesFrom("PlanBanner", composeStories(planBannerStories)),
  ...casesFrom(
    "ChatSettingsDropdown",
    composeStories(chatSettingsDropdownStories),
  ),
  ...casesFrom("DeletePopover", composeStories(deletePopoverStories)),
  // Radix modal content is rendered into document.body through a portal, so
  // the RTL root container itself may remain empty even when rendering works.
  ...casesFrom(
    "CreateWorktreeModal",
    composeStories(createWorktreeModalStories),
    "no-crash",
  ),
  ...casesFrom(
    "MCPImportDialog",
    composeStories(mcpImportDialogStories),
    "no-crash",
  ),
  ...casesFrom(
    "AddCustomModelModal",
    composeStories(addCustomModelModalStories),
    "no-crash",
  ),
  ...casesFrom("Trajectory", composeStories(trajectoryStories)),
  ...casesFrom("ThreadInfoButton", composeStories(threadInfoButtonStories)),
  ...casesFrom("ErrorCallout", composeStories(errorCalloutStories)),
  ...casesFrom("ToolConfirmation", composeStories(toolConfirmationStories)),
  ...casesFrom("Avatar", composeStories(avatarStories)),
  ...casesFrom("Multiuser", multiuser),
];

describe("Storybook story smoke tests", () => {
  afterEach(() => {
    cleanup();
    server.resetHandlers();
  });

  it.each(smokeCases)("$name", async ({ name, story: Story, assertion }) => {
    const handlers = flattenHandlers(Story.parameters?.msw?.handlers);
    if (handlers.length > 0) {
      server.use(...handlers);
    }

    let rendered: ReturnType<typeof render> | undefined;
    expect(() => {
      rendered = render(<Story />);
    }, `${name} threw while rendering`).not.toThrow();
    if (!rendered) {
      throw new Error(`${name} did not return a render result`);
    }
    const { container } = rendered;

    if (assertion === "non-empty") {
      expect(
        container.childNodes.length,
        `${name} rendered an empty container`,
      ).toBeGreaterThan(0);
    } else {
      expect(
        document.body.childElementCount,
        `${name} rendered no document body children`,
      ).toBeGreaterThan(0);
    }

    if (Story.play) {
      try {
        await Story.play({ canvasElement: container });
      } catch (error: unknown) {
        const detail = error instanceof Error ? error.message : String(error);
        throw new Error(`${name} play function failed: ${detail}`);
      }
    }
  });

  it("classifies every story file for smoke coverage", () => {
    const storyModules = import.meta.glob("../**/*.stories.@(ts|tsx)", {
      eager: false,
    });
    const classified = new Set<string>([
      ...COVERED_STORY_FILES,
      ...EXCLUDED_STORY_FILES,
    ]);
    const unclassified = Object.keys(storyModules).filter(
      (path) => !classified.has(path),
    );

    expect(unclassified, "Unclassified Storybook story files").toEqual([]);
  });
});

describe("Multi-user stories", () => {
  const { Default, LoginError, Walkthrough } = multiuser;

  function preview() {
    const user = userEvent.setup();
    const href = window.location.href;
    const effects = [
      vi
        .spyOn(globalThis, "fetch")
        .mockRejectedValue(new Error("Unexpected request")),
      vi.spyOn(navigator.clipboard, "write"),
      vi.spyOn(navigator.clipboard, "writeText"),
      ...(["debug", "error", "info", "log", "warn"] as const).map((method) =>
        vi.spyOn(console, method),
      ),
    ];
    const prevented: boolean[] = [];
    function recordSubmit(event: Event) {
      prevented.push(event.defaultPrevented);
      event.preventDefault();
    }
    document.addEventListener("submit", recordSubmit);
    onTestFinished(() => {
      document.removeEventListener("submit", recordSubmit);
      for (const spy of effects) spy.mockRestore();
    });

    return {
      user,
      expectLocal: (submits: number) => {
        expect(prevented).toEqual(Array<boolean>(submits).fill(true));
        expect(window.location.href).toBe(href);
        for (const spy of effects) expect(spy).not.toHaveBeenCalled();
      },
    };
  }

  it.each([
    { name: "Default", Story: Default, failed: false },
    { name: "LoginError", Story: LoginError, failed: true },
  ])(
    "$name shows the real sign-in form but stops its POST",
    async ({ Story, failed }) => {
      const { user, expectLocal } = preview();
      render(<Story />);

      const main = screen.getByRole("main");
      expect(main).not.toContainElement(
        screen.getByText(
          "Storybook preview of the multi-user sign-in screen. This is not a login service.",
        ),
      );
      expect(
        within(main).getByRole("heading", {
          level: 1,
          name: "Sign in to Refact",
        }),
      ).toBeInTheDocument();
      const form = within(main).getByRole("form", {
        name: "Sign in to Refact",
      });
      expect(form).toHaveAttribute("action", "v1/auth/login");
      expect(form).toHaveAttribute("method", "post");
      const username = within(form).getByLabelText("Username");
      const password = within(form).getByLabelText("Password");
      const submit = within(form).getByRole("button", { name: "Sign in" });
      expect(username).toHaveValue("");
      expect(password).toHaveAttribute("type", "password");
      expect(submit).toHaveAttribute("type", "submit");
      expect(screen.queryByRole("status")).not.toBeInTheDocument();
      if (failed) {
        const alert = screen.getByRole("alert");
        expect(form).toContainElement(alert);
        expect(alert).toHaveTextContent(/^Wrong username or password\.$/);
      } else {
        expect(screen.queryByRole("alert")).not.toBeInTheDocument();
      }

      await user.type(username, "sample.user");
      await user.type(password, "sample-password");
      await user.click(submit);

      expectLocal(1);
      expect(screen.getByRole("status")).toHaveTextContent(
        "Preview only: sign-in was blocked. No account was checked and no request was submitted.",
      );
      expect(form).toBeInTheDocument();
      expect(document.body.textContent).not.toContain("sample.user");
      expect(document.body.textContent).not.toContain("sample-password");
    },
  );

  it("keeps invite and password reset submissions inside the walkthrough", async () => {
    const { user, expectLocal } = preview();
    render(<Walkthrough />);

    const join = screen.getByRole("form", { name: "Join Refact" });
    expect(join).toHaveAttribute("action", "v1/auth/invite/preview-invite");
    await user.type(within(join).getByLabelText("Username"), "sample.user");
    await user.type(within(join).getByLabelText("Password"), "sample-password");
    await user.click(
      within(join).getByRole("button", { name: "Create account and sign in" }),
    );
    const result = screen.getByRole("status", { name: "Preview result" });
    expect(result).toHaveTextContent("the form was stopped before sending");

    await user.click(screen.getByRole("button", { name: "Reset a password" }));
    expect(result).toBeEmptyDOMElement();
    const reset = screen.getByRole("form", { name: "Choose a new password" });
    expect(reset).toHaveAttribute("action", "v1/auth/reset/preview-reset");
    await user.type(
      within(reset).getByLabelText("New password"),
      "sample-password",
    );
    await user.click(
      within(reset).getByRole("button", { name: "Save new password" }),
    );
    expect(result).toHaveTextContent("the form was stopped before sending");
    expect(document.body.textContent).not.toContain("sample-password");
    await user.click(screen.getByRole("link", { name: "Back to sign in" }));
    expectLocal(2);
  });

  it("saves a named task grant separately from making and revoking a public chat link", async () => {
    const { user, expectLocal } = preview();
    render(<Walkthrough />);

    await user.click(screen.getByRole("button", { name: "Users and access" }));
    const accounts = within(screen.getByRole("table"));
    await user.click(
      accounts.getByRole("button", {
        name: "Manage access for casey.demo: 1 chat",
      }),
    );
    const access = within(screen.getByRole("dialog", { name: "casey.demo" }));
    await user.click(
      access.getByRole("checkbox", { name: "Task: Launch plan lynx-07" }),
    );
    await user.click(access.getByRole("button", { name: "Save access" }));
    expect(
      await accounts.findByRole("button", {
        name: "Manage access for casey.demo: 1 chat, 1 task",
      }),
    ).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Public link" }));
    await user.click(screen.getByRole("button", { name: "Share publicly…" }));
    const dialog = within(screen.getByRole("dialog", { name: "Public link" }));
    expect(dialog.getByRole("radio", { name: "Snapshot" })).toBeChecked();
    await user.click(dialog.getByRole("button", { name: "Create link" }));
    const link = await dialog.findByRole("textbox", { name: "Public link" });
    expect(link).toHaveValue("https://share.preview.invalid/chat/sample-1");
    expect(link).toHaveAttribute("readonly");
    expect(dialog.queryByRole("button", { name: "Copy link" })).toBeNull();
    await user.click(dialog.getByRole("button", { name: "Revoke link" }));
    expect(await dialog.findByRole("status")).toHaveTextContent(
      "Link revoked.",
    );
    expect(link).not.toBeInTheDocument();
    expectLocal(0);
  });
});
