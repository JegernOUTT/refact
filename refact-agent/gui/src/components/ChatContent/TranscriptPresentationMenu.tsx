import React, { useEffect } from "react";
import { Check, Focus, LayoutList, Rows3, type LucideIcon } from "lucide-react";
import { Button, Icon, Menu } from "../ui";
import {
  useChatScrollAnchor,
  type PreserveScrollAnchor,
} from "./useChatScrollAnchor";
import {
  TRANSCRIPT_PRESENTATIONS,
  type TranscriptPresentation,
} from "./transcriptPresentation";
import styles from "./TranscriptPresentationMenu.module.css";

const OPTIONS: Record<
  TranscriptPresentation,
  { label: string; description: string; icon: LucideIcon }
> = {
  focus: {
    label: "Focus",
    description: "Conversation and what needs you; quiet finished work hidden",
    icon: Focus,
  },
  standard: {
    label: "Standard",
    description: "Work folded into one-line summaries",
    icon: Rows3,
  },
  detailed: {
    label: "Detailed",
    description: "Every work group expanded",
    icon: LayoutList,
  },
};

export function TranscriptPresentationMenu({
  value,
  onChange,
}: {
  value: TranscriptPresentation;
  onChange: (mode: TranscriptPresentation) => void;
}) {
  const current = OPTIONS[value];
  return (
    <Menu modal={false}>
      <Menu.Trigger asChild>
        <Button
          size="sm"
          variant="plain"
          leftIcon={current.icon}
          className={styles.trigger}
          data-presentation={value}
          data-testid="chat-presentation-toggle"
          aria-label={`Display: ${current.label}`}
          title={`Display: ${current.label}`}
        >
          {value === "standard" ? null : (
            <span className={styles.triggerLabel}>{current.label}</span>
          )}
        </Button>
      </Menu.Trigger>
      <Menu.Content align="end" aria-label="Display">
        <Menu.Label>Display</Menu.Label>
        {TRANSCRIPT_PRESENTATIONS.map((mode) => {
          const option = OPTIONS[mode];
          const checked = mode === value;
          return (
            <Menu.Item
              key={mode}
              role="menuitemradio"
              aria-checked={checked}
              className={styles.item}
              data-testid={`chat-presentation-${mode}`}
              onSelect={() => {
                if (!checked) onChange(mode);
              }}
            >
              <Icon icon={option.icon} size="sm" />
              <span className={styles.text}>
                <span>{option.label}</span>
                <small>{option.description}</small>
              </span>
              {checked ? <Icon icon={Check} size="sm" /> : null}
            </Menu.Item>
          );
        })}
      </Menu.Content>
    </Menu>
  );
}

/**
 * Hands the transcript's scroll-anchor preserver to a caller outside the
 * virtualized list, so a display switch keeps the passage being read in
 * place instead of jumping as work groups fold or open.
 */
export function PresentationScrollAnchor({
  target,
}: {
  target: React.MutableRefObject<PreserveScrollAnchor | null>;
}) {
  const preserve = useChatScrollAnchor();
  useEffect(() => {
    target.current = preserve;
    return () => {
      if (target.current === preserve) target.current = null;
    };
  }, [preserve, target]);
  return null;
}
