import { useState } from "react";
import { Button } from "../../ui";
import { Markdown } from "../../Markdown";
import { normalizeToolName } from "../../../utils/toolNameAliases";
import { parseAgenticArgs } from "./agenticToolModel";
import { AgentDialog } from "../../ChatContent/AgentDialog";
import { deliveryDialog } from "../../ChatContent/AgentDialog/normalizeAgentDialog";
import { TranscriptClamp } from "../../ChatContent/TranscriptItem";
import {
  isDeliveryTool,
  recordedDelivery,
  text,
  type BoardReceipt,
} from "./messageReceipt";
import styles from "./AgenticTool.module.css";

const CARD_PAGE = 5;

export function MessageBody({ body, inert }: { body: string; inert: boolean }) {
  return (
    <div data-testid="agentic-tool-message">
      <Markdown
        canHaveInteractiveElements={false}
        inert={inert}
        linkPolicy={inert ? "display" : undefined}
      >
        {body}
      </Markdown>
    </div>
  );
}

export function DeliveryPreview({
  receipt,
  body,
}: {
  receipt: BoardReceipt;
  body: string;
}) {
  const [page, setPage] = useState(0);
  const broadcast = receipt.kind === "task_broadcast";
  const pages = broadcast
    ? Math.max(1, Math.ceil(receipt.total / CARD_PAGE))
    : 1;
  const index = Math.min(page, pages - 1);
  return (
    <section
      aria-label={
        broadcast ? "Board delivery receipts" : "Agent message receipt"
      }
      className={styles.section}
    >
      <AgentDialog {...deliveryDialog(receipt, index * CARD_PAGE, CARD_PAGE)} />
      {pages > 1 && (
        <nav
          aria-label="Board delivery receipt pages"
          className={styles.actions}
        >
          <Button
            size="sm"
            disabled={index === 0}
            onClick={() => setPage(index - 1)}
          >
            Previous cards
          </Button>
          <span role="status">
            Cards {index + 1} of {pages}
          </span>
          <Button
            size="sm"
            disabled={index + 1 === pages}
            onClick={() => setPage(index + 1)}
          >
            Next cards
          </Button>
        </nav>
      )}
      <TranscriptClamp>
        <MessageBody body={body} inert />
      </TranscriptClamp>
    </section>
  );
}

const BODY_KEYS: Partial<Record<string, string>> = {
  progress_report: "status_line",
  agent_update: "status_line",
  agent_ask_planner: "question",
  planner_reply: "answer",
};

export function MessageToolView({
  toolName,
  argumentsRaw,
  content,
  extra,
}: {
  toolName: string;
  argumentsRaw: string | undefined;
  content: string | null;
  extra?: Record<string, unknown>;
}) {
  const name = normalizeToolName(toolName) ?? toolName;
  const { args } = parseAgenticArgs(argumentsRaw);
  const delivery = recordedDelivery(name, args, extra);
  if (delivery) return <DeliveryPreview {...delivery} />;
  const body = isDeliveryTool(name)
    ? text(args, name === "agent_message" ? "text" : "message")
    : text(args, BODY_KEYS[name] ?? "text") ?? text(args, "message");
  return (
    <section aria-label="Agent message receipt" className={styles.section}>
      {body !== null ? (
        <MessageBody body={body} inert={isDeliveryTool(name)} />
      ) : (
        content !== null && <p>{content}</p>
      )}
    </section>
  );
}
