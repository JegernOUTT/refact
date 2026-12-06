import React, { useCallback, useState } from "react";
import classNames from "classnames";
import { BookOpen } from "lucide-react";

import { Popover } from "../ui";
import {
  ComposerTrigger,
  KitChevron,
  KitDivider,
  KitHeader,
  KitPanel,
  KitRow,
  KitStaticRow,
  kit,
} from "../ComposerKit";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useSkillsStatus } from "../../hooks/useSkillsStatus";
import { push } from "../../features/Pages/pagesSlice";
import { extensionsApi } from "../../services/refact/extensions";
import styles from "./ComposerSkillsControl.module.css";

const extRegistry = extensionsApi.endpoints.getExtRegistry;

export type ComposerSkillsControlProps = {
  chatId: string;
  disabled?: boolean;
  onOpenChange?: (open: boolean) => void;
};

export const ComposerSkillsControl: React.FC<ComposerSkillsControlProps> = ({
  chatId,
  disabled = false,
  onOpenChange,
}) => {
  const dispatch = useAppDispatch();
  const { skillsAvailable, activeSkill, automaticContextOff } =
    useSkillsStatus(chatId);
  // Drafts and newly initialized chats have no eligibility result. Automatic Off
  // also reports zero, but it does not remove skills from the workspace registry.
  const hasChatAvailability =
    !automaticContextOff &&
    (automaticContextOff === false || skillsAvailable > 0);
  const [open, setOpen] = useState(false);
  const skipRegistry = disabled || hasChatAvailability;
  // The toolbar stays mounted even when collapsed. Reuse cached data, but only
  // request the registry when someone opens the popover.
  extRegistry.useQuerySubscription(undefined, { skip: skipRegistry || !open });
  const registry = extRegistry.useQueryState(undefined, { skip: skipRegistry });

  const handleOpenChange = useCallback(
    (next: boolean) => {
      setOpen(next);
      onOpenChange?.(next);
    },
    [onOpenChange],
  );

  const registryCount = registry.data?.skills.length;
  const count = hasChatAvailability ? skillsAvailable : registryCount;
  const noun = count === 1 ? "skill" : "skills";
  let availability: string | null = null;
  if (hasChatAvailability) {
    availability =
      skillsAvailable > 0
        ? `${skillsAvailable} ${noun} available`
        : "No eligible skills in this chat";
  } else if (registry.isError) {
    availability = "Skill registry unavailable";
  } else if (registryCount !== undefined) {
    availability =
      registryCount > 0
        ? `${registryCount} ${noun} in registry`
        : "No skills in registry";
  } else if (open) {
    availability = "Loading skill registry…";
  }
  const summary =
    [
      activeSkill !== null ? `${activeSkill} is active` : null,
      automaticContextOff ? "Automatic context off" : null,
      availability,
    ]
      .filter(Boolean)
      .join(" · ") || "No active skill";

  return (
    <Popover responsive={false} open={open} onOpenChange={handleOpenChange}>
      <Popover.Trigger asChild>
        <ComposerTrigger
          icon={BookOpen}
          className={classNames(activeSkill !== null && styles.active)}
          aria-label={`Skills: ${summary}`}
          disabled={disabled}
          data-testid="composer-skills-control"
        >
          <span className={kit.label} data-shrink-at="1">
            {activeSkill ?? "Skills"}
          </span>
        </ComposerTrigger>
      </Popover.Trigger>
      <Popover.Content
        className={kit.popover}
        align="end"
        maxWidth="260px"
        side="top"
      >
        <KitPanel>
          <KitHeader title="Skills" meta={availability} />
          {automaticContextOff && (
            <KitStaticRow tone="muted" label="Automatic context off" />
          )}
          {activeSkill !== null ? (
            <KitStaticRow
              icon={<BookOpen aria-hidden="true" />}
              label={activeSkill}
              meta="active"
              strong
            />
          ) : (
            <KitStaticRow tone="muted" label="No active skill" />
          )}
          <KitDivider />
          <KitRow
            label="Manage skills"
            trailing={<KitChevron />}
            onClick={() => {
              handleOpenChange(false);
              dispatch(push({ name: "extensions", tab: "skills" }));
            }}
          />
        </KitPanel>
      </Popover.Content>
    </Popover>
  );
};
