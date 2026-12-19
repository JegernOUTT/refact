import { useId, useState } from "react";
import {
  Bell,
  Bot,
  ChartNoAxesCombined,
  GitBranch,
  MoreHorizontal,
  Webhook,
  Workflow,
  type LucideIcon,
} from "lucide-react";
import {
  Button,
  Icon,
  IconButton,
  Menu,
  Tooltip,
} from "../../../components/ui";
import { useGetAttentionQueueQuery } from "../../../services/refact/attention";
import { canSubscribe } from "../../../services/refact/eventBus/account";
import { AgentsSection } from "../../AgentsPanel";
import { AttentionPanel } from "../AttentionPanel/AttentionPanel";
import {
  CausalTracePanel,
  type CausalTarget,
} from "../CausalTrace/CausalTracePanel";
import { HooksPanel } from "../HooksPanel/HooksPanel";
import { MetricsPanel } from "../MetricsPanel/MetricsPanel";
import { usePanelScope } from "../usePanelScope";
import { WorkPanel } from "./WorkPanel";
import {
  useSupervisionRequest,
  type SupervisionRequest,
} from "./supervisionNavigation";
import styles from "./WorkPanel.module.css";

type View = "agents" | "work" | "attention" | "causal" | "hooks" | "metrics";

/**
 * Primary views stay visible at every width; the rest fold into "More views"
 * once the section is narrow. Attention is primary so what waits on the human
 * is never hidden behind a menu.
 */
const views: {
  value: View;
  label: string;
  icon: LucideIcon;
  primary: boolean;
}[] = [
  { value: "agents", label: "This chat", icon: Bot, primary: true },
  { value: "work", label: "Project work", icon: Workflow, primary: true },
  { value: "attention", label: "Attention", icon: Bell, primary: true },
  { value: "causal", label: "Causality", icon: GitBranch, primary: false },
  { value: "hooks", label: "Hooks", icon: Webhook, primary: false },
  {
    value: "metrics",
    label: "Metrics",
    icon: ChartNoAxesCombined,
    primary: false,
  },
];

const secondary = views.filter((item) => !item.primary);

type Selection = {
  view: View;
  /** The supervision request that chose this view, while it is current. */
  request?: SupervisionRequest;
};

function AttentionCount({ id }: { id: string }) {
  const endpoint = usePanelScope();
  const { currentData: queue, error } = useGetAttentionQueueQuery({ endpoint });
  if (error !== undefined)
    return (
      <span id={id} className={styles.attentionUnknown}>
        <span className={styles.srOnly}>Waiting count unavailable</span>
        <span aria-hidden="true">?</span>
      </span>
    );
  if (!queue)
    return (
      <span id={id} className={styles.srOnly}>
        Waiting count loading
      </span>
    );
  const waiting = queue.waiting.length;
  return (
    <span
      id={id}
      className={styles.attentionCount}
      data-waiting={waiting > 0 ? "true" : undefined}
    >
      {waiting}
      <span className={styles.srOnly}> waiting</span>
    </span>
  );
}

function AttentionViewButton({
  selected,
  onSelect,
}: {
  selected: boolean;
  onSelect: () => void;
}) {
  const countId = useId();
  const counted = canSubscribe("attention");
  return (
    <Button
      className={styles.attentionButton}
      size="sm"
      variant="ghost"
      leftIcon={Bell}
      aria-label="Attention"
      aria-describedby={counted ? countId : undefined}
      aria-pressed={selected}
      onClick={onSelect}
    >
      <span className={styles.attentionLabel}>Attention</span>
      {counted && <AttentionCount id={countId} />}
    </Button>
  );
}

export function AgentWorkSection({
  chatId,
  onNavigate,
  onAgentNavigate,
}: {
  chatId: string | null;
  onNavigate?: (id: string) => void;
  onAgentNavigate?: (id: string) => void;
}) {
  const [selection, setSelection] = useState<Selection>({ view: "agents" });
  const waiting = useSupervisionRequest((request) =>
    setSelection({ view: request.view, request }),
  );
  if (!canSubscribe("work.overview"))
    return <AgentsSection chatId={chatId} onNavigate={onAgentNavigate} />;
  const view = waiting?.view ?? selection.view;
  const request = waiting ?? selection.request;
  const eventId = request?.view === view ? request.eventId : undefined;
  const causalTarget: CausalTarget | undefined =
    view === "causal" && request && eventId
      ? { eventId, id: request.id }
      : undefined;
  const select = (value: View) =>
    setSelection((current) => ({
      view: value,
      request: current.request?.view === value ? current.request : undefined,
    }));
  const selected = views.find((item) => item.value === view) ?? views[0];
  return (
    <div className={styles.section}>
      <div
        className={styles.navigation}
        role="group"
        aria-label="Agent work scope"
      >
        {views.map(({ value, label, icon, primary }) => (
          <span
            key={value}
            className={primary ? undefined : styles.secondaryView}
          >
            {value === "attention" ? (
              <AttentionViewButton
                selected={view === value}
                onSelect={() => select(value)}
              />
            ) : (
              <Tooltip content={label}>
                <IconButton
                  className={styles.viewButton}
                  size="sm"
                  variant="ghost"
                  icon={icon}
                  aria-label={label}
                  aria-pressed={view === value}
                  onClick={() => select(value)}
                />
              </Tooltip>
            )}
          </span>
        ))}
        <span className={styles.viewOverflow}>
          <Menu modal={false}>
            <Tooltip content="More views">
              <Menu.Trigger asChild>
                <IconButton
                  aria-label="More views"
                  className={styles.viewButton}
                  data-selected={secondary.some((item) => item.value === view)}
                  icon={MoreHorizontal}
                  size="sm"
                  variant="ghost"
                />
              </Menu.Trigger>
            </Tooltip>
            <Menu.Content align="start">
              {secondary.map(({ value, label, icon }) => (
                <Menu.Item
                  key={value}
                  role="menuitemradio"
                  aria-checked={view === value}
                  className={styles.viewMenuItem}
                  onSelect={() => select(value)}
                >
                  <Icon icon={icon} size="sm" />
                  {label}
                </Menu.Item>
              ))}
            </Menu.Content>
          </Menu>
        </span>
        <span className={styles.currentView} title={selected.label}>
          {selected.label}
        </span>
      </div>
      {view === "agents" && (
        <AgentsSection chatId={chatId} onNavigate={onAgentNavigate} />
      )}
      {view === "work" && <WorkPanel onNavigate={onNavigate} />}
      {view === "causal" && (
        <CausalTracePanel
          chatId={chatId ?? undefined}
          onNavigate={onNavigate}
          target={causalTarget}
        />
      )}
      {view === "attention" && (
        <AttentionPanel onOpenChat={onNavigate} focusQuestionId={eventId} />
      )}
      {view === "hooks" && <HooksPanel />}
      {view === "metrics" && <MetricsPanel />}
    </div>
  );
}
