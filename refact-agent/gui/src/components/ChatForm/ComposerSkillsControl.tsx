import React, { useCallback, useState } from "react";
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
import { push } from "../../features/Pages/pagesSlice";
import { extensionsApi } from "../../services/refact/extensions";

type ComposerSkillsControlProps = {
  disabled?: boolean;
  onOpenChange?: (open: boolean) => void;
};

export const ComposerSkillsControl: React.FC<ComposerSkillsControlProps> = ({
  disabled = false,
  onOpenChange,
}) => {
  const dispatch = useAppDispatch();
  const [open, setOpen] = useState(false);
  // This is project registry information, not chat eligibility or activation.
  // Slash completion remains the source for skills invocable in this chat.
  const registry = extensionsApi.useGetExtRegistryQuery(undefined, {
    skip: disabled || !open,
  });

  const handleOpenChange = useCallback(
    (next: boolean) => {
      setOpen(next);
      onOpenChange?.(next);
    },
    [onOpenChange],
  );

  const count = registry.data?.skills.length;
  const availability = registry.isError
    ? "Skill registry unavailable"
    : count === undefined
      ? "Loading skill registry…"
      : count === 0
        ? "No skills in registry"
        : `${count} ${count === 1 ? "skill" : "skills"} in registry`;

  return (
    <Popover responsive={false} open={open} onOpenChange={handleOpenChange}>
      <Popover.Trigger asChild>
        <ComposerTrigger
          icon={BookOpen}
          aria-label="Skills"
          disabled={disabled}
          data-testid="composer-skills-control"
        >
          <span className={kit.label} data-shrink-at="1">
            Skills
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
          <KitStaticRow tone="muted" label="Type / to find invocable skills" />
          <KitDivider />
          <KitRow
            label="Manage Skills"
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
