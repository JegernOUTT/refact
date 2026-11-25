import React, { useState } from "react";
import { Progress } from "@radix-ui/themes";
import {
  Bolt,
  ChevronDown,
  ChevronRight,
  FileText,
  ListTree,
  ScrollText,
  Settings,
} from "lucide-react";
import {
  useGetMCPServerDetailMutation,
  useMcpServerStatus,
  useReconnectMCPServerMutation,
} from "../../../services/refact/mcpServerInfo";
import type {
  MCPProgressInfo,
  MCPServerSummary,
} from "../../../services/refact/mcpServerInfo";
import type { Integration } from "../../../services/refact/integrations";
import { useIntegrationScope } from "../../../hooks/useGetIntegrationDataByPathQuery";
import { useAppSelector } from "../../../hooks/useAppSelector";
import { MCPConnectionStatus } from "./MCPConnectionStatus";
import { MCPToolsList } from "./MCPToolsList";
import { MCPResourcesList } from "./MCPResourcesList";
import { MCPPromptsList } from "./MCPPromptsList";
import { MCPLogs } from "../IntegrationForm/MCPLogs";
import { MCPOAuth } from "./MCPOAuth";
import { toPascalCase } from "../../../utils/toPascalCase";
import { Button, Flex, Icon, Spinner, Surface, Text } from "../../ui";
import styles from "./MCPServerView.module.css";

type CollapsibleSectionProps = {
  icon?: React.ReactNode;
  title: string;
  count?: number;
  defaultExpanded?: boolean;
  mountWhenExpanded?: boolean;
  children: React.ReactNode;
};

const CollapsibleSection: React.FC<CollapsibleSectionProps> = ({
  icon,
  title,
  count,
  defaultExpanded = false,
  mountWhenExpanded = false,
  children,
}) => {
  const [expanded, setExpanded] = useState(defaultExpanded);

  return (
    <Surface
      animated="rise"
      className={styles.section}
      radius="card"
      variant="glass"
    >
      <button
        className={styles.sectionHeader}
        onClick={() => setExpanded(!expanded)}
        type="button"
        aria-expanded={expanded}
      >
        <Flex align="center" gap="2">
          {icon}
          <Text size="2" weight="medium">
            {title}
          </Text>
          {count !== undefined && (
            <Text size="1" color="gray">
              ({count})
            </Text>
          )}
        </Flex>
        <Icon icon={expanded ? ChevronDown : ChevronRight} size="sm" />
      </button>
      <div
        className="rf-expand-grid"
        data-open={expanded ? true : undefined}
        data-state={expanded ? "open" : "closed"}
      >
        <div>
          <div className={styles.sectionContent}>
            {(!mountWhenExpanded || expanded) && children}
          </div>
        </div>
      </div>
    </Surface>
  );
};

function progressPercent(progress: MCPProgressInfo): number | undefined {
  if (!progress.total || progress.total <= 0) {
    return undefined;
  }

  return Math.max(0, Math.min(100, (progress.progress / progress.total) * 100));
}

function ActiveProgress({ entries }: { entries: MCPProgressInfo[] }) {
  if (entries.length === 0) {
    return null;
  }

  return (
    <CollapsibleSection
      title="In progress"
      count={entries.length}
      defaultExpanded
    >
      <Flex direction="column" gap="2">
        {entries.map((entry) => {
          const percent = progressPercent(entry);
          return (
            <Flex key={entry.token} direction="column" gap="1">
              <Text size="1" color="gray">
                {entry.message ?? entry.token}
              </Text>
              <Progress value={percent} />
            </Flex>
          );
        })}
      </Flex>
    </CollapsibleSection>
  );
}

type MCPServerViewProps = {
  configPath: string;
  integrName: string;
  selectionScope?: number;
  integrationValues?: Integration["integr_values"];
};

export const MCPServerView: React.FC<MCPServerViewProps> = ({
  configPath,
  integrName,
  selectionScope,
  integrationValues,
}) => {
  const scope = useIntegrationScope();
  const identity = useAppSelector((state) => state.eventBus.identity);
  const canUseServer =
    scope !== null &&
    (selectionScope === undefined || selectionScope === scope);
  const { summary, isLoading } = useMcpServerStatus(
    canUseServer ? configPath : "",
  );
  if (!canUseServer) return null;

  const key = JSON.stringify([
    scope,
    identity?.project_id,
    identity?.instance_id,
    configPath,
  ]);
  return (
    <Flex
      key={key}
      className={`${styles.root} rf-enter`}
      direction="column"
      gap="3"
    >
      <MCPServerStatus
        configPath={configPath}
        integrName={integrName}
        scope={scope}
        summary={summary}
        isLoading={isLoading}
        integrationValues={integrationValues}
      />
      {summary && (
        <CollapsibleSection
          icon={<Icon icon={ScrollText} size="sm" />}
          title="Logs"
          mountWhenExpanded
        >
          <MCPLogs
            integrationPath={configPath}
            integrationName={toPascalCase(integrName)}
            selectionScope={selectionScope}
            logsRevision={summary.logs_revision}
          />
        </CollapsibleSection>
      )}
    </Flex>
  );
};

const MCPServerStatus: React.FC<
  Pick<
    MCPServerViewProps,
    "configPath" | "integrName" | "integrationValues"
  > & {
    scope: number;
    summary?: MCPServerSummary;
    isLoading: boolean;
  }
> = ({
  configPath,
  integrName,
  integrationValues,
  scope,
  summary,
  isLoading,
}) => {
  const [reconnect, { isLoading: isReconnecting }] =
    useReconnectMCPServerMutation();

  const handleReconnect = () => {
    void reconnect({ configPath, scope });
  };

  if (isLoading) {
    return (
      <Surface
        animated="rise"
        className={styles.loadingSurface}
        radius="card"
        variant="glass"
      >
        <Flex align="center" justify="center" gap="2">
          <Spinner size="sm" />
          <Text size="2" color="gray">
            Loading MCP server info...
          </Text>
        </Flex>
      </Surface>
    );
  }

  if (!summary) {
    return (
      <Surface
        animated="rise"
        className={styles.unavailableSurface}
        radius="card"
        variant="glass"
      >
        <Flex direction="column" gap="3">
          <Text as="p" size="2" color="gray">
            MCP server info not available. The server may not be connected yet.
          </Text>
          <Flex align="center" gap="2" wrap="wrap">
            <Button
              size="md"
              variant="soft"
              onClick={handleReconnect}
              disabled={isReconnecting}
            >
              {isReconnecting ? "Reconnecting..." : "Reconnect"}
            </Button>
            {isReconnecting && <Spinner size="sm" />}
          </Flex>
        </Flex>
      </Surface>
    );
  }

  return (
    <MCPServerDetails
      configPath={configPath}
      integrName={integrName}
      integrationValues={integrationValues}
      scope={scope}
      summary={summary}
      onReconnect={handleReconnect}
      isReconnecting={isReconnecting}
    />
  );
};

const MCPServerDetails: React.FC<
  Pick<
    MCPServerViewProps,
    "configPath" | "integrName" | "integrationValues"
  > & {
    scope: number;
    summary: MCPServerSummary;
    onReconnect: () => void;
    isReconnecting: boolean;
  }
> = ({
  configPath,
  integrName,
  integrationValues,
  scope,
  summary,
  onReconnect,
  isReconnecting,
}) => {
  const [loadDetails, { data, isLoading, isError }] =
    useGetMCPServerDetailMutation();
  const [loadedRevision, setLoadedRevision] = useState<number>();
  const detail = data?.config_path === configPath ? data : undefined;
  const stale =
    detail !== undefined && loadedRevision !== summary.details_revision;
  const handleLoadDetails = () => {
    setLoadedRevision(summary.details_revision);
    void loadDetails({ configPath, scope });
  };
  const connectionStatus =
    !stale && detail ? { ...detail.status, ...summary.status } : summary.status;

  return (
    <Flex direction="column" gap="3">
      <Flex align="center" justify="between" wrap="wrap" gap="2">
        <h3 className={styles.title}>
          {detail?.server_name ?? toPascalCase(integrName)}
          {detail?.server_version && (
            <Text size="2" color="gray" className={styles.version}>
              v{detail.server_version}
            </Text>
          )}
        </h3>
      </Flex>

      {detail?.protocol_version && (
        <Text size="1" color="gray">
          Protocol: {detail.protocol_version}
        </Text>
      )}

      <div className={styles.divider} role="separator" />

      <div className="rf-stagger">
        <CollapsibleSection
          icon={<Icon icon={Bolt} size="sm" />}
          title="Connection"
          defaultExpanded
        >
          <MCPOAuth configPath={configPath} authStatus={summary.auth_status} />
          <MCPConnectionStatus
            status={connectionStatus}
            onReconnect={onReconnect}
            isReconnecting={isReconnecting}
          />
        </CollapsibleSection>

        <ActiveProgress entries={summary.active_progress ?? []} />

        <Flex align="center" gap="2" wrap="wrap">
          <Button
            type="button"
            size="sm"
            variant="soft"
            disabled={isLoading}
            onClick={handleLoadDetails}
          >
            {detail ? "Reload server details" : "Load server details"}
          </Button>
          {isLoading && (
            <Text role="status">Loading MCP server details...</Text>
          )}
          {isError && (
            <Text role="alert" color="red">
              Could not load MCP server details. Try again.
            </Text>
          )}
          {stale && (
            <Text role="status" color="gray">
              Server details changed. Reload to see the latest details.
            </Text>
          )}
        </Flex>

        <CollapsibleSection
          icon={<Icon icon={Settings} size="sm" />}
          title="Tools"
          count={summary.tool_count}
          defaultExpanded
        >
          {detail ? (
            <MCPToolsList
              tools={detail.tools}
              configPath={configPath}
              integrationValues={integrationValues}
              controlsDisabled={stale}
            />
          ) : (
            <Text size="2" color="gray">
              Load server details to view tools and permissions.
            </Text>
          )}
        </CollapsibleSection>

        {(summary.resource_count > 0 || Boolean(detail?.resources.length)) && (
          <CollapsibleSection
            icon={<Icon icon={ListTree} size="sm" />}
            title="Resources"
            count={summary.resource_count}
          >
            {detail ? (
              <MCPResourcesList resources={detail.resources} />
            ) : (
              <Text size="2" color="gray">
                Load server details to view resources.
              </Text>
            )}
          </CollapsibleSection>
        )}

        {(summary.prompt_count > 0 || Boolean(detail?.prompts.length)) && (
          <CollapsibleSection
            icon={<Icon icon={FileText} size="sm" />}
            title="Prompts"
            count={summary.prompt_count}
          >
            {detail ? (
              <MCPPromptsList prompts={detail.prompts} />
            ) : (
              <Text size="2" color="gray">
                Load server details to view prompts.
              </Text>
            )}
          </CollapsibleSection>
        )}
      </div>
    </Flex>
  );
};
