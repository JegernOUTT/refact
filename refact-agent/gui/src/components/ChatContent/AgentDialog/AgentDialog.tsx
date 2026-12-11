import React, { useId } from "react";
import { Bot, type LucideIcon } from "lucide-react";
import { Container } from "@radix-ui/themes";
import { Avatar, Badge, Icon, ListRow } from "../../ui";
import { MessageWrapper } from "../MessageFooter";
import {
  AgentDialogBubble,
  type AgentDialogBubbleProps,
} from "./AgentDialogBubble";
import styles from "./AgentDialog.module.css";

export type AgentDialogNoteProps = {
  variant: "note";
  icon: LucideIcon;
  text: string;
  via?: string | null;
};

export type AgentDialogCardRow = {
  id: string;
  name: string | null;
  secondary?: string | null;
  status?: string | null;
  avatar?: boolean;
};

export type AgentDialogCardProps = {
  variant: "card";
  heading: string;
  via?: string | null;
  rows: readonly AgentDialogCardRow[];
};

export type AgentDialogProps =
  | ({ variant: "bubble" } & AgentDialogBubbleProps)
  | AgentDialogNoteProps
  | AgentDialogCardProps;

function nonBlank(value: string | null | undefined): string | null {
  return value !== undefined && value !== null && value.trim() !== ""
    ? value
    : null;
}

const Via: React.FC<{ via: string | null | undefined }> = ({ via }) => {
  const label = nonBlank(via);
  return label === null ? null : <code className={styles.via}>{label}</code>;
};

const Note: React.FC<AgentDialogNoteProps> = ({ icon, text, via }) => (
  <div role="note" className={styles.note}>
    <Icon icon={icon} size="sm" tone="muted" />
    <span className={styles.text}>{text}</span>
    <Via via={via} />
  </div>
);

const CardRow: React.FC<{ row: AgentDialogCardRow }> = ({ row }) => {
  const name = nonBlank(row.name) ?? row.id;
  const secondary = nonBlank(row.secondary);
  const status = nonBlank(row.status);
  return (
    <li className={styles.item}>
      <ListRow
        leading={
          row.avatar === true ? (
            <Avatar name={name} kind="agent" size="xs" decorative />
          ) : undefined
        }
        title={name}
        subtitle={secondary ?? undefined}
        trailing={
          status === null ? undefined : (
            <Badge tone="muted" size="xs">
              {status}
            </Badge>
          )
        }
      />
    </li>
  );
};

const Card: React.FC<AgentDialogCardProps> = ({ heading, via, rows }) => {
  const headingId = useId();
  return (
    <div className={styles.card}>
      <div className={styles.header}>
        <Icon icon={Bot} size="sm" tone="muted" />
        <span id={headingId} className={styles.heading}>
          {heading}
        </span>
        <Via via={via} />
      </div>
      <ul aria-labelledby={headingId} className={styles.rows}>
        {rows.map((row) => (
          <CardRow key={row.id} row={row} />
        ))}
      </ul>
    </div>
  );
};

export const AgentDialog: React.FC<AgentDialogProps> = (props) => {
  if (props.variant === "bubble") {
    const { variant: _variant, ...bubble } = props;
    return <AgentDialogBubble {...bubble} />;
  }
  return (
    <MessageWrapper>
      <Container pt="1">
        {props.variant === "note" ? <Note {...props} /> : <Card {...props} />}
      </Container>
    </MessageWrapper>
  );
};
