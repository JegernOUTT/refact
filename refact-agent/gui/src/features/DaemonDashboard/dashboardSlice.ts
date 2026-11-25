import { createSlice, type PayloadAction } from "@reduxjs/toolkit";

import type { RootState } from "../../app/store";

export type DashboardPage =
  | "engines"
  | "chats"
  | "home"
  | "projects"
  | "activity"
  | "scheduler"
  | "usage"
  | "doctor"
  | "settings";

export type DashboardNavigation = {
  page: DashboardPage;
  params: Record<string, string>;
};

export type DashboardState = { navigation: DashboardNavigation };

const initialState: DashboardState = {
  navigation: { page: "projects", params: {} },
};

export const dashboardSlice = createSlice({
  name: "daemonDashboard",
  initialState,
  reducers: {
    navigateDashboard: (state, action: PayloadAction<DashboardNavigation>) => {
      state.navigation = action.payload;
    },
  },
});

export const { navigateDashboard } = dashboardSlice.actions;

export const selectDashboardNavigation = (state: RootState) =>
  state.daemonDashboard.navigation;
export const selectDashboardPage = (state: RootState) =>
  state.daemonDashboard.navigation.page;
export const selectDashboardParams = (state: RootState) =>
  state.daemonDashboard.navigation.params;
