export type ShellTabProps = {
  runtimeId: string | null;
  tabId: string;
};

/**
 * Runs one navigation for the surface: invalidates the shown frame, marks the
 * surface busy, reports failures and refreshes status and stream afterwards.
 * Resolves true when `perform` succeeded.
 */
export type ShellNavigationRunner = (
  perform: () => Promise<unknown>,
) => Promise<boolean>;
