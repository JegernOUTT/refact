import {
  createSelector,
  createSlice,
  type PayloadAction,
} from "@reduxjs/toolkit";
import type { RootState } from "../../app/store";
import {
  getEngineEndpointIdentity,
  hasUsableEngineEndpoint,
} from "../../services/refact/apiUrl";
import type { BackgroundAgentSummary } from "../../services/refact/types";
import type { FetchBaseQueryError } from "@reduxjs/toolkit/query";
import type { TimelineFilter } from "./agentTimeline";

export type AgentsPanelTab = "active" | "all" | "timeline";

export type AgentRosterSource = {
  identity: string;
  generation: number;
  disclosure: number;
};

type AgentRosterState = Pick<
  RootState,
  "config" | "current_project" | "agentsPanel"
>;

export type AgentsPanelState = {
  tab: AgentsPanelTab;
  timelineFilter: TimelineFilter;
  generation: number;
  disclosure: number;
  rosters: Record<string, BackgroundAgentSummary[] | undefined>;
  acceptedDisclosure: number;
  rosterSnapshotHold: "reconnect" | "roots" | null;
  denied: boolean;
  failure: FetchBaseQueryError | null;
  liveAgents: Record<string, BackgroundAgentSummary>;
  transportStale: boolean;
};

const initialState: AgentsPanelState = {
  tab: "active",
  timelineFilter: "all",
  generation: 0,
  disclosure: 0,
  rosters: {},
  acceptedDisclosure: 0,
  rosterSnapshotHold: null,
  denied: false,
  failure: null,
  liveAgents: {},
  transportStale: false,
};

function clearAgentSource(state: AgentsPanelState) {
  state.generation += 1;
  state.disclosure = 0;
  state.acceptedDisclosure = 0;
  state.rosterSnapshotHold = null;
  state.rosters = {};
  state.denied = false;
  state.failure = null;
  state.liveAgents = {};
  state.transportStale = false;
}

function matchesGeneration(state: AgentsPanelState, source: AgentRosterSource) {
  return (
    state.generation === source.generation &&
    state.disclosure === source.disclosure
  );
}

function mergeAgent(
  agents: Partial<Record<string, BackgroundAgentSummary>>,
  incoming: BackgroundAgentSummary,
) {
  const existing = agents[incoming.agent_id];
  const terminal = (agent: BackgroundAgentSummary) =>
    ["completed", "failed", "cancelled", "interrupted"].includes(agent.status);
  if (
    !existing ||
    incoming.change_seq > existing.change_seq ||
    (incoming.change_seq === existing.change_seq &&
      terminal(incoming) &&
      !terminal(existing))
  ) {
    agents[incoming.agent_id] = incoming;
  }
}

export const agentsPanelSlice = createSlice({
  name: "agentsPanel",
  reducerPath: "agentsPanel",
  initialState,
  reducers: {
    agentSourceChanged: clearAgentSource,
    agentRosterAuthorityLost(
      state,
      action: PayloadAction<"reconnect" | "roots">,
    ) {
      if (state.denied) return;
      if (state.rosterSnapshotHold !== null) {
        if (action.payload === "roots") state.rosterSnapshotHold = "roots";
        return;
      }
      state.generation += 1;
      state.rosterSnapshotHold = action.payload;
      state.rosters = {};
      state.liveAgents = {};
      state.transportStale = false;
    },
    agentRosterConsumerReleased(state) {
      if (state.rosterSnapshotHold !== "reconnect") return;
      state.generation += 1;
      state.rosterSnapshotHold = null;
    },
    agentDisclosureDenied: (
      state,
      action: PayloadAction<{
        source: AgentRosterSource;
        error: FetchBaseQueryError;
      }>,
    ) => {
      if (!matchesGeneration(state, action.payload.source)) return;
      state.disclosure += 1;
      state.rosters = {};
      state.denied = true;
      state.failure = action.payload.error;
      state.liveAgents = {};
    },
    agentRecoveryRequested: (state) => {
      state.denied = false;
    },
    agentRosterSnapshotReceived: (
      state,
      action: PayloadAction<{
        source: AgentRosterSource;
        chatId: string;
        agents: BackgroundAgentSummary[];
      }>,
    ) => {
      const { source, chatId, agents } = action.payload;
      if (!matchesGeneration(state, source) || state.denied) return;
      state.rosters[JSON.stringify(chatId)] = agents;
      state.acceptedDisclosure = state.disclosure;
      state.rosterSnapshotHold = null;
      state.failure = null;
      state.transportStale = false;
    },
    agentRosterClosed: (
      state,
      action: PayloadAction<{ source: AgentRosterSource; chatId: string }>,
    ) => {
      if (!matchesGeneration(state, action.payload.source)) return;
      Reflect.deleteProperty(
        state.rosters,
        JSON.stringify(action.payload.chatId),
      );
    },
    agentRosterReceived: (
      state,
      action: PayloadAction<{
        source: AgentRosterSource;
        agents: BackgroundAgentSummary[];
      }>,
    ) => {
      if (!matchesGeneration(state, action.payload.source) || state.denied)
        return;
      for (const agent of action.payload.agents)
        mergeAgent(state.liveAgents, agent);
      state.transportStale = false;
    },
    agentRosterTransportFailed: (
      state,
      action: PayloadAction<AgentRosterSource>,
    ) => {
      if (!matchesGeneration(state, action.payload) || state.denied) return;
      state.transportStale = true;
    },
    tabChanged: (state, action: PayloadAction<AgentsPanelTab>) => {
      state.tab = action.payload;
    },
    timelineFilterChanged: (state, action: PayloadAction<TimelineFilter>) => {
      state.timelineFilter = action.payload;
    },
  },
  extraReducers: (builder) => {
    builder.addCase("eventBus/projectionsCleared", (state) => {
      if (
        state.rosterSnapshotHold !== null ||
        state.disclosure !== 0 ||
        Object.keys(state.rosters).length > 0 ||
        Object.keys(state.liveAgents).length > 0
      )
        clearAgentSource(state);
    });
  },
});

export const {
  agentSourceChanged,
  agentRosterAuthorityLost,
  agentRosterConsumerReleased,
  agentDisclosureDenied,
  agentRecoveryRequested,
  agentRosterSnapshotReceived,
  agentRosterClosed,
  agentRosterReceived,
  agentRosterTransportFailed,
  tabChanged,
  timelineFilterChanged,
} = agentsPanelSlice.actions;

type AgentsPanelRootState = {
  agentsPanel: AgentsPanelState;
};

export const selectAgentsPanelTab = (state: AgentsPanelRootState) =>
  state.agentsPanel.tab;

export const selectAgentsTimelineFilter = (state: AgentsPanelRootState) =>
  state.agentsPanel.timelineFilter;

export const agentRosterIdentity = (state: AgentRosterState): string =>
  JSON.stringify([
    getEngineEndpointIdentity(state.config),
    state.current_project.projectRoot,
    state.current_project.workspaceRoots,
    state.current_project.name,
    state.config.currentWorkspaceName,
    hasUsableEngineEndpoint(state.config),
    state.config.backendReady,
    state.config.connectionStatus,
  ]);

export const selectAgentRosterSource = createSelector(
  [
    agentRosterIdentity,
    (state: AgentRosterState) => state.agentsPanel.generation,
    (state: AgentRosterState) => state.agentsPanel.disclosure,
  ],
  (identity, generation, disclosure): AgentRosterSource => ({
    identity,
    generation,
    disclosure,
  }),
);

export function isCurrentAgentRosterSource(
  state: RootState,
  source: AgentRosterSource,
): boolean {
  return (
    agentRosterIdentity(state) === source.identity &&
    matchesGeneration(state.agentsPanel, source) &&
    hasUsableEngineEndpoint(state.config)
  );
}

export function selectAgentRoster(state: AgentRosterState, chatId: string) {
  const panel = state.agentsPanel;
  return hasUsableEngineEndpoint(state.config) &&
    !panel.denied &&
    !panel.failure
    ? panel.rosters[JSON.stringify(chatId)]
    : undefined;
}

export const selectDisclosedAgentPool = (state: RootState) =>
  state.agentsPanel.liveAgents;

export default agentsPanelSlice.reducer;
