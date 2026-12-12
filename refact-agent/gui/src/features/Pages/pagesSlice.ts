import { createSlice, PayloadAction } from "@reduxjs/toolkit";

export interface HistoryList {
  name: "history";
}

export interface ChatPage {
  name: "chat";
}

export interface LoginPage {
  name: "login page";
}

export interface ProvidersPage {
  name: "providers page";
}

export interface TasksListPage {
  name: "tasks list";
}

export interface TaskWorkspacePage {
  name: "task workspace";
  taskId: string;
  cardId?: string;
}

export interface TaskAgentPage {
  name: "task agent";
  taskId: string;
  agentId: string;
  chatId: string;
}

export interface SchedulerPage {
  name: "scheduler";
  taskId?: string;
}

export interface UsersPage {
  name: "users";
}

export interface KnowledgeGraphPage {
  name: "knowledge graph";
}

export interface CodeIntelPage {
  name: "code intel";
}

export interface CustomizationPage {
  name: "customization";
  kind?: "subagents" | "toolbox_commands" | "code_lens";
  configId?: string;
  draftId?: string;
}

export interface DefaultModelsPage {
  name: "default models";
  draftId?: string;
}

export interface StatsDashboardPage {
  name: "stats dashboard";
}

export interface PerformancePage {
  name: "performance";
}

export interface RefactDaemonPage {
  name: "refact daemon";
}

export interface BugReportPage {
  name: "bug report";
}

export interface ExtensionsPage {
  name: "extensions";
  tab?: "skills" | "commands" | "hooks";
  itemId?: string;
  draftId?: string;
}

export interface MCPMarketplacePage {
  name: "mcp marketplace";
}

export interface SkillsMarketplacePage {
  name: "skills marketplace";
}

export interface CommandsMarketplacePage {
  name: "commands marketplace";
}

export interface SubagentsMarketplacePage {
  name: "subagents marketplace";
}

export interface MarketplaceHubPage {
  name: "marketplace hub";
  tab?: "skills" | "commands" | "subagents" | "mcp" | "extensions";
}

export interface GeneralSettingsPage {
  name: "general settings";
}

export interface PrivacySettingsPage {
  name: "privacy settings";
}

export interface ShellSettingsPage {
  name: "shell settings";
}

export interface IndexingSettingsPage {
  name: "indexing settings";
}

export interface BrowserSettingsPage {
  name: "browser settings";
}

export interface LimitsSettingsPage {
  name: "limits settings";
}

export interface BuddyPage {
  name: "buddy";
  draftId?: string;
  workId?: string;
  workProjectId?: string;
}

export interface IntegrationsSetupPage {
  name: "integrations page";
  projectPath?: string;
  integrationName?: string;
  integrationPath?: string;
  shouldIntermediatePageShowUp?: boolean;
  wasOpenedThroughChat?: boolean;
}

export type Page =
  | ChatPage
  | HistoryList
  | IntegrationsSetupPage
  | ProvidersPage
  | LoginPage
  | TasksListPage
  | TaskWorkspacePage
  | TaskAgentPage
  | SchedulerPage
  | UsersPage
  | KnowledgeGraphPage
  | CodeIntelPage
  | CustomizationPage
  | DefaultModelsPage
  | StatsDashboardPage
  | PerformancePage
  | RefactDaemonPage
  | BugReportPage
  | ExtensionsPage
  | MCPMarketplacePage
  | SkillsMarketplacePage
  | CommandsMarketplacePage
  | SubagentsMarketplacePage
  | MarketplaceHubPage
  | BuddyPage
  | GeneralSettingsPage
  | PrivacySettingsPage
  | ShellSettingsPage
  | IndexingSettingsPage
  | { name: "web search settings" }
  | BrowserSettingsPage
  | LimitsSettingsPage;

export function isIntegrationSetupPage(
  page: Page,
): page is IntegrationsSetupPage {
  return page.name === "integrations page";
}

export function isExtensionsPage(page: Page): page is ExtensionsPage {
  return page.name === "extensions";
}

export type PageSliceState = Page[];

const initialState: PageSliceState = [{ name: "login page" }];

export const pagesSlice = createSlice({
  name: "pages",
  initialState,
  reducers: {
    pop: (state) => {
      state.pop();
    },
    push: (state, action: PayloadAction<Page>) => {
      state.push(action.payload);
    },
    popBackTo: (state, action: PayloadAction<Page>) => {
      const pageIndex = state.findIndex((page) => {
        if (
          isIntegrationSetupPage(action.payload) &&
          isIntegrationSetupPage(page) &&
          action.payload.projectPath === page.projectPath &&
          action.payload.integrationName === page.integrationName
        ) {
          return true;
        } else if (isIntegrationSetupPage(action.payload)) {
          return false;
        }
        return page.name === action.payload.name;
      });
      if (pageIndex === -1) {
        state.push(action.payload);
        return;
      }
      state.length = pageIndex + 1;
    },

    change: (state, action: PayloadAction<Page>) => {
      state.pop();
      state.push(action.payload);
    },
    openScheduler: (
      state,
      action: PayloadAction<{ taskId?: string } | undefined>,
    ) => {
      const taskId = action.payload?.taskId;
      state.push(
        taskId ? { name: "scheduler", taskId } : { name: "scheduler" },
      );
    },
  },
  selectors: {
    isPageInHistory: (state, name: string) => {
      return state.some((page) => page.name === name);
    },
    selectPages: (state) => state,

    selectCurrentPage: (state) => {
      if (state.length === 0) return undefined;
      return state[state.length - 1];
    },
  },
});

export const { pop, push, popBackTo, change, openScheduler } =
  pagesSlice.actions;
export const { selectPages, isPageInHistory, selectCurrentPage } =
  pagesSlice.selectors;
