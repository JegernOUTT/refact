import { useAccountNavigation } from "../Users/AccountNavigation";
import type { DashboardPage } from "./dashboardSlice";

export function useDashboardAccess() {
  const { caller, manageHostRuntime } = useAccountNavigation("web");
  return {
    account: caller?.kind === "account" ? caller.account : null,
    manageHostRuntime,
    canOpen: (page: DashboardPage) =>
      manageHostRuntime || (page !== "settings" && page !== "engines"),
  };
}
