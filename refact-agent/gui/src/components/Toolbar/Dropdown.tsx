import React, { useMemo } from "react";
import {
  BarChart3,
  BrainCircuit,
  Bug,
  FileText,
  Gauge,
  LogOut,
  Menu as MenuIcon,
  Moon,
  Settings,
  SlidersHorizontal,
  Sun,
} from "lucide-react";

import { useVerifiedSession } from "../../features/Auth/AuthGate/authPermissions";
import { selectHost } from "../../features/Config/configSlice";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useAppearance } from "../../hooks/useAppearance";
import { useEventsBusForIDE } from "../../hooks/useEventBusForIDE";
import { Avatar, Icon, IconButton, Menu, Tooltip } from "../ui";
import styles from "./Toolbar.module.css";

export type DropdownNavigationOptions =
  | "stats"
  | "performance"
  | "settings"
  | "knowledge graph"
  | "code intel"
  | "general settings"
  | "bug report"
  | "";

type DropdownProps = {
  handleNavigation: (to: DropdownNavigationOptions) => void;
  triggerClassName?: string;
};

export const Dropdown: React.FC<DropdownProps> = ({
  handleNavigation,
  triggerClassName,
}: DropdownProps) => {
  const host = useAppSelector(selectHost);
  const { openPrivacyFile } = useEventsBusForIDE();
  const { isDarkMode, toggle: toggleDarkMode } = useAppearance();
  const isWebHost = host === "web";
  const session = useVerifiedSession();
  const caller =
    isWebHost &&
    session?.mode === "on" &&
    session.caller.kind !== "unauthenticated"
      ? session.caller
      : null;

  const refactProductType = useMemo(() => {
    if (host === "jetbrains") return "Plugin";
    return "Extension";
  }, [host]);
  return (
    <Menu>
      <Tooltip>
        <Tooltip.Trigger asChild>
          <Menu.Trigger asChild>
            <IconButton
              aria-label="Menu"
              className={triggerClassName ?? styles.iconButton}
              icon={MenuIcon}
              size="sm"
              variant="plain"
            />
          </Menu.Trigger>
        </Tooltip.Trigger>
        <Tooltip.Content side="bottom">Menu</Tooltip.Content>
      </Tooltip>

      <Menu.Content>
        {caller && (
          <>
            <Menu.Label className={styles.accountHeader}>
              <Avatar
                decorative
                kind="person"
                name={caller.account.username}
                size="md"
              />
              <span className={styles.accountDetails}>
                <bdi className="rf-truncate" title={caller.account.username}>
                  {caller.account.username}
                </bdi>
                <span>
                  {caller.account.role === "admin" ? "Admin" : "User"}
                  {caller.kind === "owner" && " · Host owner"}
                </span>
              </span>
            </Menu.Label>
            <Menu.Separator />
          </>
        )}
        <Menu.Item onSelect={() => handleNavigation("general settings")}>
          <Icon icon={Settings} size="sm" /> Settings
        </Menu.Item>
        <Menu.Item onSelect={() => handleNavigation("knowledge graph")}>
          <Icon icon={Gauge} size="sm" /> Manage Knowledge
        </Menu.Item>
        <Menu.Item onSelect={() => handleNavigation("code intel")}>
          <Icon icon={BrainCircuit} size="sm" /> Code Intelligence
        </Menu.Item>
        {!isWebHost && (
          <Menu.Item onSelect={() => handleNavigation("settings")}>
            <Icon icon={SlidersHorizontal} size="sm" /> {refactProductType}{" "}
            Settings
          </Menu.Item>
        )}
        {!isWebHost && (
          <Menu.Item onSelect={() => void openPrivacyFile()}>
            <Icon icon={FileText} size="sm" /> Edit privacy.yaml
          </Menu.Item>
        )}
        {isWebHost && (
          <Menu.Item onSelect={toggleDarkMode}>
            <Icon icon={isDarkMode ? Moon : Sun} size="sm" /> Toggle Dark Mode
          </Menu.Item>
        )}
        <Menu.Separator />
        <Menu.Item onSelect={() => handleNavigation("bug report")}>
          <Icon icon={Bug} size="sm" /> Report a bug
        </Menu.Item>
        <Menu.Item onSelect={() => handleNavigation("stats")}>
          <Icon icon={BarChart3} size="sm" /> Usage Dashboard
        </Menu.Item>
        <Menu.Item onSelect={() => handleNavigation("performance")}>
          <Icon icon={Gauge} size="sm" /> Performance
        </Menu.Item>
        {caller?.kind === "account" && (
          <>
            <Menu.Separator />
            <form action="v1/auth/logout" method="post">
              <Menu.Item asChild onSelect={(event) => event.preventDefault()}>
                <button className={styles.signOut} type="submit">
                  <Icon icon={LogOut} size="sm" /> Sign out
                </button>
              </Menu.Item>
            </form>
          </>
        )}
      </Menu.Content>
    </Menu>
  );
};
