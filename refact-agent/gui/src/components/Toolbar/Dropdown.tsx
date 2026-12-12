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
  Users,
} from "lucide-react";

import { useAccountNavigation } from "../../features/Users/AccountNavigation";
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
  | "users"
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
  const access = useAccountNavigation(host);
  const { caller } = access;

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
        {access.manageProjectSettings && (
          <Menu.Item onSelect={() => handleNavigation("general settings")}>
            <Icon icon={Settings} size="sm" /> Settings
          </Menu.Item>
        )}
        {access.users && (
          <Menu.Item onSelect={() => handleNavigation("users")}>
            <Icon icon={Users} size="sm" /> Users
          </Menu.Item>
        )}
        {access.readKnowledge && (
          <Menu.Item onSelect={() => handleNavigation("knowledge graph")}>
            <Icon icon={Gauge} size="sm" />{" "}
            {access.editKnowledge ? "Manage Knowledge" : "Knowledge"}
          </Menu.Item>
        )}
        {access.readCodeIntelligence && (
          <Menu.Item onSelect={() => handleNavigation("code intel")}>
            <Icon icon={BrainCircuit} size="sm" /> Code Intelligence
          </Menu.Item>
        )}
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
        {access.manageProjectSettings && (
          <>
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
          </>
        )}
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
