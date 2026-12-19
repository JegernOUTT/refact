import React, { useEffect, useRef, useState } from "react";
import { BookOpen } from "lucide-react";
import styles from "./ComposerSkillsControl.module.css";

import { FieldError, Flex, Popover, Text } from "../ui";
import {
  ComposerTrigger,
  KitButton,
  KitChevron,
  KitDialog,
  KitDivider,
  KitHeader,
  KitPanel,
  KitRow,
  KitStaticRow,
  kit,
} from "../ComposerKit";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useSkillsStatus } from "../../hooks/useSkillsStatus";
import { selectRuntimeById, useThreadId } from "../../features/Chat/Thread";
import { selectHost } from "../../features/Config/configSlice";
import { useAccountNavigation } from "../../features/Users/AccountNavigation";
import { StagedSkillReviewPanel } from "../../features/SkillsMarketplace/StagedSkillReviewPanel";
import { toStagedSkillReviewSnapshot } from "../../features/SkillsMarketplace/toStagedSkillReviewSnapshot";
import { push } from "../../features/Pages/pagesSlice";
import { extensionsApi } from "../../services/refact/extensions";
import {
  useApproveTemporarySkillMutation,
  useGetTemporarySkillsQuery,
  useReviewTemporarySkillMutation,
} from "../../services/refact/extensionsMarketplace";

type ComposerSkillsControlProps = {
  disabled?: boolean;
  onOpenChange?: (open: boolean) => void;
};

function ChatSkillsStatus({ chatId }: { chatId: string }) {
  const {
    status,
    skillsAvailable,
    skillsFreeSlots,
    skillsSlotLimit,
    activeSkills,
    automaticContextOff,
  } = useSkillsStatus(chatId);
  if (!chatId)
    return (
      <KitStaticRow tone="muted" label="Start a chat to see skill status" />
    );
  if (status !== "ready") {
    return (
      <KitStaticRow
        tone="muted"
        label={
          status === "pending"
            ? "Loading chat skills…"
            : "Chat skill status unavailable"
        }
      />
    );
  }

  const active = activeSkills.map(({ id }) => id).join(", ");
  return (
    <>
      <KitHeader
        title="This chat"
        meta={automaticContextOff ? "Automatic context off" : undefined}
      />
      {skillsFreeSlots === undefined ||
      skillsSlotLimit === undefined ||
      skillsAvailable === undefined ? (
        <KitStaticRow tone="muted" label="Offer and slot counts unavailable" />
      ) : (
        <KitStaticRow
          label={`${skillsAvailable} offered`}
          meta={`${skillsFreeSlots} of ${skillsSlotLimit} slots free`}
        />
      )}
      <KitStaticRow
        label={active ? "Active skills" : "No active skills"}
        hint={active && <span className={styles.identifier}>{active}</span>}
      />
    </>
  );
}

function TemporarySkillsDialog({
  chatId,
  canManage,
  onClose,
}: {
  chatId: string;
  canManage: boolean;
  onClose: () => void;
}) {
  const list = useGetTemporarySkillsQuery(chatId, {
    refetchOnMountOrArgChange: true,
  });
  const [stage, review] = useReviewTemporarySkillMutation();
  const [approve, approval] = useApproveTemporarySkillMutation();
  const staged = canManage ? review.data : undefined;
  const busy = review.isLoading || approval.isLoading;
  const error = review.error ?? approval.error ?? list.error;
  const data = error && "data" in error ? error.data : undefined;
  const detail =
    typeof data === "object" && data !== null && "detail" in data
      ? data.detail
      : data;
  const failure = review.isError
    ? "Could not prepare the project review."
    : approval.isError
      ? approval.originalArgs?.action === "tools"
        ? "Could not allow tool discovery."
        : "Could not save to project. Review again before retrying."
      : "Could not load temporary skills.";

  return (
    <KitDialog
      open
      title="Temporary skills"
      description="These snapshots are enabled for this chat. Allowing tool discovery does not approve tool calls."
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
      footer={
        staged && (
          <>
            <KitButton disabled={busy} onClick={() => review.reset()}>
              Cancel
            </KitButton>
            <KitButton
              variant="primary"
              disabled={busy}
              onClick={() => {
                void approve({
                  chatId,
                  action: "save",
                  request: {
                    stage_id: staged.stage_id,
                    digest: staged.review.digest,
                  },
                });
                review.reset();
              }}
            >
              Save to project
            </KitButton>
          </>
        )
      }
    >
      {error && (
        <FieldError>
          {failure} {typeof detail === "string" && detail}
        </FieldError>
      )}
      {busy && (
        <Text role="status">
          {review.isLoading ? "Preparing review…" : "Applying changes…"}
        </Text>
      )}
      {staged ? (
        <StagedSkillReviewPanel
          snapshot={toStagedSkillReviewSnapshot(staged.review)}
          headingLevel={3}
        />
      ) : list.isFetching ? (
        <Text role="status">Loading temporary skills…</Text>
      ) : (
        !list.isError && (
          <>
            {list.currentData?.length === 0 && (
              <Text>No temporary skills in this chat.</Text>
            )}
            {list.currentData?.map((skill) => {
              const request = {
                stage_id: skill.snapshot_id,
                digest: skill.digest,
              };
              return (
                <Flex
                  key={skill.snapshot_id}
                  direction="column"
                  gap="2"
                  py="2"
                  role="group"
                  aria-label={skill.name}
                >
                  <Text weight="bold" className={styles.identifier}>
                    {skill.name}
                  </Text>
                  <Text size="1" color="gray" className={styles.identifier}>
                    {skill.source && `${skill.source} · `}
                    {skill.revision} · {skill.digest}
                  </Text>
                  <Flex gap="2" wrap="wrap" align="center">
                    {skill.has_tools &&
                      (skill.tools_authorized ? (
                        <Text>Tool discovery allowed</Text>
                      ) : (
                        <KitButton
                          disabled={busy}
                          onClick={() => {
                            review.reset();
                            void approve({ chatId, action: "tools", request });
                          }}
                        >
                          Allow tool discovery
                        </KitButton>
                      ))}
                    {skill.saved ? (
                      <Text>Saved to project</Text>
                    ) : !canManage ? (
                      <Text size="1" color="gray">
                        Only an administrator can save to the project.
                      </Text>
                    ) : (
                      <KitButton
                        disabled={busy}
                        onClick={() => {
                          approval.reset();
                          void stage({ chatId, request });
                        }}
                      >
                        Review for project
                      </KitButton>
                    )}
                  </Flex>
                </Flex>
              );
            })}
          </>
        )
      )}
    </KitDialog>
  );
}

export const ComposerSkillsControl: React.FC<ComposerSkillsControlProps> = (
  props,
) => {
  const threadId = useThreadId();
  const isDraft = useAppSelector(
    (state) => selectRuntimeById(state, threadId)?.locally_created,
  );
  const chatId = isDraft ? "" : threadId;
  // Never carry a staged review or an in-flight approval into another chat.
  return <SkillsMenu key={chatId} chatId={chatId} {...props} />;
};

function SkillsMenu({
  chatId,
  disabled = false,
  onOpenChange,
}: ComposerSkillsControlProps & { chatId: string }) {
  const dispatch = useAppDispatch();
  const host = useAppSelector(selectHost);
  const { manageProjectSettings } = useAccountNavigation(host);
  const trigger = useRef<HTMLButtonElement>(null);
  const [view, setView] = useState<"closed" | "menu" | "temporary">("closed");
  const open = !disabled && view !== "closed";
  useEffect(() => {
    if (disabled) setView("closed");
  }, [disabled]);
  useEffect(() => {
    if (!open) return;
    onOpenChange?.(true);
    return () => onOpenChange?.(false);
  }, [open, onOpenChange]);
  const registry = extensionsApi.useGetExtRegistryQuery(undefined, {
    skip: !manageProjectSettings || disabled || view !== "menu",
  });

  const count = registry.data?.skills.length;
  const availability = registry.isError
    ? "Skill registry unavailable"
    : count === undefined
      ? "Loading skill registry…"
      : count === 0
        ? "No skills in registry"
        : `${count} ${count === 1 ? "skill" : "skills"} in registry`;

  return (
    <>
      {open && view === "temporary" && (
        <TemporarySkillsDialog
          chatId={chatId}
          canManage={manageProjectSettings}
          onClose={() => {
            setView("closed");
            trigger.current?.focus({ preventScroll: true });
          }}
        />
      )}
      <Popover
        responsive={false}
        open={open && view === "menu"}
        onOpenChange={(next) => setView(next ? "menu" : "closed")}
      >
        <Popover.Trigger asChild>
          <ComposerTrigger
            ref={trigger}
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
          align="end"
          maxWidth="300px"
          side="top"
          onCloseAutoFocus={(event) => {
            if (view === "temporary") event.preventDefault();
          }}
        >
          <KitPanel>
            <ChatSkillsStatus chatId={chatId} />
            <KitStaticRow
              tone="muted"
              label="Type / to find invocable skills"
            />
            {chatId && (
              <KitRow
                label="Temporary skills"
                trailing={<KitChevron />}
                onClick={() => setView("temporary")}
              />
            )}
            {manageProjectSettings && (
              <>
                <KitDivider />
                <KitHeader title="Project" meta={availability} />
                <KitRow
                  label="Manage Skills"
                  trailing={<KitChevron />}
                  onClick={() => {
                    setView("closed");
                    dispatch(push({ name: "extensions", tab: "skills" }));
                  }}
                />
              </>
            )}
          </KitPanel>
        </Popover.Content>
      </Popover>
    </>
  );
}
