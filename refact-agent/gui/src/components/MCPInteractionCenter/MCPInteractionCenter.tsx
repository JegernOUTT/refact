import { useState } from "react";
import { Bot, ClipboardList } from "lucide-react";

import {
  useGetMcpInteractionDetailMutation,
  useMcpInteractions,
  useRespondMcpInteractionMutation,
  type MCPInteractionSummary,
  type MCPInteractionAction,
} from "../../services/refact/mcpInteractions";
import { useIntegrationScope } from "../../hooks/useGetIntegrationDataByPathQuery";
import { useOpenUrl } from "../../hooks/useOpenUrl";
import { useAppSelector } from "../../hooks/useAppSelector";
import { Badge, Button, Dialog, Flex, Icon, Surface, Text } from "../ui";
import { ElicitationForm } from "./ElicitationForm";
import styles from "./MCPInteractionCenter.module.css";

function getInteractionLabel(interaction: MCPInteractionSummary) {
  return interaction.kind === "elicitation"
    ? "Server needs your input"
    : "Server requests AI sampling";
}

export function MCPInteractionCenter() {
  const scope = useIntegrationScope();
  const identity = useAppSelector((state) => state.eventBus.identity);
  const status = useAppSelector((state) => state.eventBus.status);
  const { data, isError } = useMcpInteractions(scope !== null);
  const requests = data?.interactions.filter(
    (entry) => entry.timeout_at_ms > Date.now(),
  );
  const pending = requests?.[0];
  if (
    scope === null ||
    isError ||
    status === "reconnecting" ||
    !requests ||
    !pending
  )
    return null;
  return (
    <PendingMcpInteraction
      key={JSON.stringify([
        scope,
        identity?.project_id,
        identity?.instance_id,
        pending.id,
        pending.created_at_ms,
      ])}
      scope={scope}
      pending={pending}
      count={requests.length}
    />
  );
}

function PendingMcpInteraction({
  scope,
  pending,
  count,
}: {
  scope: number;
  pending: MCPInteractionSummary;
  count: number;
}) {
  const [loadDetail, { data, isLoading: isLoadingDetail, isError, reset }] =
    useGetMcpInteractionDetailMutation();
  const [respond, { isLoading }] = useRespondMcpInteractionMutation();
  const openUrl = useOpenUrl();
  const [reviewing, setReviewing] = useState(false);
  const [openedUrlId, setOpenedUrlId] = useState<string | null>(null);
  const [responded, setResponded] = useState(false);
  const [responseError, setResponseError] = useState(false);
  const [expired, setExpired] = useState(false);
  const interaction =
    data?.id === pending.id && data.kind === pending.kind ? data : undefined;

  const canAct = () => {
    if (Date.now() < pending.timeout_at_ms) return true;
    reset();
    setExpired(true);
    return false;
  };

  const respondToInteraction = async (
    action: MCPInteractionAction,
    content?: Record<string, unknown>,
  ) => {
    if (isLoading || responded || !canAct()) return;
    setResponseError(false);
    try {
      await respond({ id: pending.id, action, content, scope }).unwrap();
      setResponded(true);
    } catch {
      setResponseError(true);
    }
  };

  const handleOpenUrl = () => {
    if (!interaction?.url || !canAct()) return;
    openUrl(interaction.url);
    setOpenedUrlId(interaction.id);
  };

  if (responded) return null;

  const label = getInteractionLabel(pending);
  const title = interaction ? `${interaction.server_name}: ${label}` : label;
  const requestDetail = () => {
    if (canAct()) void loadDetail({ id: pending.id, scope });
  };

  if (expired)
    return (
      <Text role="status" size="2">
        This MCP request expired.
      </Text>
    );

  if (!reviewing) {
    return (
      <Surface variant="glass" radius="card">
        <Flex align="center" justify="between" gap="2" wrap="wrap">
          <Text role="status" size="2">
            {count > 1 ? `${label} (${count} pending)` : label}
          </Text>
          <Button
            type="button"
            size="sm"
            variant="soft"
            onClick={() => {
              setReviewing(true);
              requestDetail();
            }}
          >
            Review request
          </Button>
        </Flex>
      </Surface>
    );
  }

  return (
    <Dialog
      open={true}
      onOpenChange={(open) => {
        if (open || isLoading) return;
        reset();
        setOpenedUrlId(null);
        setResponseError(false);
        setReviewing(false);
      }}
    >
      <Dialog.Content maxWidth="min(92vw, 560px)">
        <Flex className={styles.header} align="start" gap="3" justify="between">
          <Flex align="start" gap="3">
            <Surface className={styles.iconWrap} variant="glass" radius="pill">
              <Icon
                icon={pending.kind === "elicitation" ? ClipboardList : Bot}
                tone="accent"
                size="lg"
              />
            </Surface>
            <Flex direction="column" gap="1">
              <Dialog.Title className={styles.title}>{title}</Dialog.Title>
              {interaction && (
                <Text as="p" color="gray" size="2">
                  {label}
                </Text>
              )}
            </Flex>
          </Flex>
          <Flex align="center" gap="2">
            {count > 1 ? (
              <Badge tone="accent" variant="glass">
                1 of {count}
              </Badge>
            ) : null}
            <Badge tone="muted" variant="outline">
              Expires {new Date(pending.timeout_at_ms).toLocaleTimeString()}
            </Badge>
          </Flex>
        </Flex>

        <Dialog.Description className={styles.srOnly}>
          Model Context Protocol server interaction
        </Dialog.Description>

        {responseError && (
          <Text role="alert" color="red">
            Could not respond to this MCP request. It may have expired.
          </Text>
        )}

        {!interaction && (
          <Flex direction="column" gap="3">
            {(isError || data) && (
              <Text role="alert" color="red">
                Could not load the MCP request. It may have expired.
              </Text>
            )}
            <Flex className={styles.actions} gap="2" justify="end" wrap="wrap">
              <Button
                type="button"
                variant="ghost"
                disabled={isLoading}
                onClick={() => void respondToInteraction("decline")}
              >
                Decline
              </Button>
              <Button
                type="button"
                variant="primary"
                disabled={isLoadingDetail || isLoading}
                onClick={requestDetail}
              >
                {isLoadingDetail
                  ? "Loading request..."
                  : "Retry loading request"}
              </Button>
            </Flex>
          </Flex>
        )}

        {interaction?.kind === "elicitation" && interaction.requested_schema ? (
          <Flex direction="column" gap="3">
            {interaction.message ? (
              <Text as="p" className={styles.message}>
                {interaction.message}
              </Text>
            ) : null}
            <ElicitationForm
              key={interaction.id}
              schema={interaction.requested_schema}
              disabled={isLoading}
              onCancel={() => void respondToInteraction("cancel")}
              onDecline={() => void respondToInteraction("decline")}
              onSubmit={(content) =>
                void respondToInteraction("accept", content)
              }
            />
          </Flex>
        ) : null}

        {interaction?.kind === "elicitation" &&
        interaction.url &&
        !interaction.requested_schema ? (
          <Flex direction="column" gap="3">
            {interaction.message ? (
              <Text as="p" className={styles.message}>
                {interaction.message}
              </Text>
            ) : null}
            <Surface className={styles.urlCard} variant="glass" radius="card">
              <Text as="p" className={styles.urlText}>
                {interaction.url}
              </Text>
            </Surface>
            <Flex
              className={styles.actions}
              gap="2"
              justify="between"
              wrap="wrap"
            >
              <Button
                type="button"
                variant="plain"
                disabled={isLoading}
                onClick={() => void respondToInteraction("cancel")}
              >
                Cancel operation
              </Button>
              <Flex gap="2" justify="end" wrap="wrap">
                <Button
                  type="button"
                  variant="ghost"
                  disabled={isLoading}
                  onClick={() => void respondToInteraction("decline")}
                >
                  Decline
                </Button>
                {openedUrlId === interaction.id ? (
                  <Button
                    type="button"
                    variant="primary"
                    disabled={isLoading}
                    onClick={() => void respondToInteraction("accept")}
                  >
                    I&apos;ve completed it
                  </Button>
                ) : (
                  <Button
                    type="button"
                    variant="primary"
                    disabled={isLoading}
                    onClick={handleOpenUrl}
                  >
                    Open in browser
                  </Button>
                )}
              </Flex>
            </Flex>
          </Flex>
        ) : null}

        {interaction?.kind === "sampling_approval" ? (
          <Flex direction="column" gap="3">
            <Text as="p" className={styles.message}>
              The server wants to run an AI completion through your configured
              model.
            </Text>
            {interaction.preview ? (
              <Surface className={styles.preview} variant="glass" radius="card">
                <Text as="div" className={styles.previewText}>
                  {interaction.preview}
                </Text>
              </Surface>
            ) : null}
            <Flex gap="2" wrap="wrap">
              {interaction.message_count !== undefined ? (
                <Text color="gray" size="1">
                  Messages: {interaction.message_count}
                </Text>
              ) : null}
              {interaction.max_tokens !== undefined ? (
                <Text color="gray" size="1">
                  Max tokens: {interaction.max_tokens}
                </Text>
              ) : null}
            </Flex>
            <Flex className={styles.actions} gap="2" justify="end" wrap="wrap">
              <Button
                type="button"
                variant="ghost"
                disabled={isLoading}
                onClick={() => void respondToInteraction("decline")}
              >
                Deny
              </Button>
              <Button
                type="button"
                variant="primary"
                disabled={isLoading}
                onClick={() => void respondToInteraction("accept")}
              >
                Allow for this session
              </Button>
            </Flex>
          </Flex>
        ) : null}
      </Dialog.Content>
    </Dialog>
  );
}
