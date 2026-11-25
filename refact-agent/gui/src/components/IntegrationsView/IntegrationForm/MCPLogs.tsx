import React from "react";
import { useIntegrationScope } from "../../../hooks/useGetIntegrationDataByPathQuery";
import { useGetMCPLogs } from "./useGetMCPLogs";
import { ScrollArea } from "../../ScrollArea";
import { Button, Flex, Text } from "../../ui";
import { ShikiCodeBlock } from "../../Markdown/ShikiCodeBlock";
import styles from "./IntegrationForm.module.css";

type MCPLogsProps = {
  integrationPath: string;
  integrationName: string;
  selectionScope?: number;
  logsRevision?: number;
};

export const MCPLogs: React.FC<MCPLogsProps> = ({
  integrationPath,
  integrationName,
  selectionScope,
  logsRevision,
}) => {
  const scope = useIntegrationScope();
  const matchingScope =
    selectionScope === undefined || selectionScope === scope ? scope : null;
  return (
    <MCPLogsSnapshot
      key={JSON.stringify([matchingScope, integrationPath])}
      integrationPath={integrationPath}
      integrationName={integrationName}
      scope={matchingScope}
      logsRevision={logsRevision}
    />
  );
};

const MCPLogsSnapshot: React.FC<
  Omit<MCPLogsProps, "selectionScope"> & { scope: number | null }
> = ({ integrationPath, integrationName, scope, logsRevision }) => {
  const { logs, isLoading, isError, available, stale, refresh } = useGetMCPLogs(
    integrationPath,
    scope,
    logsRevision,
  );

  return (
    <Flex className={styles.logs} direction="column" gap="4">
      <Flex align="center" justify="between" gap="2" wrap="wrap">
        <h4 className={styles.logsTitle}>
          Runtime logs of {integrationName} server
        </h4>
        <Button
          type="button"
          size="sm"
          variant="soft"
          onClick={refresh}
          disabled={isLoading || !available}
        >
          {logs ? "Refresh logs" : "Load logs"}
        </Button>
      </Flex>
      <Text as="p" color="gray" size="2">
        Diagnostic snapshot for troubleshooting connection, initialization, or
        tool execution. Refresh to load the latest logs.
      </Text>
      {isLoading && <Text role="status">Loading MCP logs...</Text>}
      {!isLoading && isError && (
        <Text role="alert" color="red">
          Could not load MCP logs. Try refreshing.
        </Text>
      )}
      {!available && <Text>MCP logs are unavailable.</Text>}
      {stale && (
        <Text role="status" color="gray">
          New log entries may be available. Refresh to reload.
        </Text>
      )}
      {!isError &&
        logs &&
        (logs.length === 0 ? (
          <Text>No MCP logs yet.</Text>
        ) : (
          <ScrollArea
            scrollbars="horizontal"
            className={styles.logsScroll}
            asChild
          >
            <div className={styles.logsBox}>
              <ShikiCodeBlock
                className="language-bash"
                showLineNumbers={false}
                preOptions={{ noMargin: true }}
              >
                {logs.join("\n")}
              </ShikiCodeBlock>
            </div>
          </ScrollArea>
        ))}
    </Flex>
  );
};
