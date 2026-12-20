import { useId, useState } from "react";
import { Monitor, Pause, Play, Radar, Square, X } from "lucide-react";
import {
  ComposerTrigger,
  KitBadge,
  KitButton,
  KitPanel,
  KitProgress,
  KitTooltip,
  kit,
} from "../../components/ComposerKit";
import {
  FieldRow,
  FieldSwitch,
  FieldText,
  Popover,
  Sheet,
  useMediaQuery,
} from "../../components/ui";
import { humanizeIdentifier } from "../../utils/displayNames";
import type { AutomationFeed, AutomationProgress } from "../Feeds";
import { FeedButton, FeedDelivery } from "../Feeds/FeedControls";
import {
  agentModes,
  isEnding,
  isPaused,
  pausedWatches,
  progressCount,
  progressPercent,
  progressText,
  steering,
  taskLabel,
  watchesLabel,
  type ControlEdit,
  type VoiceAutomation,
} from "./voiceAutomationModel";
import styles from "./VoiceAutomation.module.css";

type Props = { automation: VoiceAutomation };

const MAX_PREVIEW = 80;

// Popover.Content forwards its ref but not aria-* props. Sheet labels itself.
function named(label: string) {
  return (content: HTMLDivElement | null) => {
    if (content && !content.hasAttribute("aria-labelledby"))
      content.setAttribute("aria-label", label);
  };
}
const nameTask = named("Task progress");
const nameWatches = named("Watches");

function Heading({
  title,
  meta,
  close,
  children,
}: {
  title: string;
  meta?: string;
  close: string;
  children: string;
}) {
  // The responsive Popover switches to a modal Sheet in a narrow IDE.
  const sheet = useMediaQuery("(max-width: 479px)");
  const Title = sheet ? Sheet.Title : "h2";
  const Description = sheet ? Sheet.Description : "p";
  return (
    <>
      <div className={styles.heading}>
        <Title className={styles.title}>{title}</Title>
        {meta && <span className={styles.meta}>{meta}</span>}
        <Popover.Close asChild>
          <ComposerTrigger iconOnly icon={X} aria-label={close} />
        </Popover.Close>
      </div>
      <Description className={styles.note}>{children}</Description>
    </>
  );
}

// Values come from JSON, so they always serialize.
function preview(value: unknown) {
  const text = JSON.stringify(value);
  const chars = Array.from(text);
  return chars.length > MAX_PREVIEW
    ? `${chars.slice(0, MAX_PREVIEW - 1).join("")}…`
    : text;
}

function Control({
  name,
  value,
  edit,
  onEdit,
  onSubmit,
}: {
  name: string;
  value: unknown;
  edit?: ControlEdit;
  onEdit: (value: ControlEdit) => void;
  onSubmit: () => void;
}) {
  const id = useId();
  const label = humanizeIdentifier(name) || name;
  const test = {
    "data-testid": "voice-automation-control",
    "data-control": name,
  };
  if (typeof value === "boolean")
    return (
      <FieldRow
        label={label}
        htmlFor={id}
        control={
          <FieldSwitch
            {...test}
            id={id}
            checked={typeof edit === "boolean" ? edit : value}
            onChange={onEdit}
          />
        }
      />
    );
  if (typeof value === "number" || typeof value === "string")
    return (
      <FieldRow
        label={label}
        htmlFor={id}
        control={
          <FieldText
            {...test}
            id={id}
            type={typeof value === "number" ? "number" : "text"}
            inputMode={typeof value === "number" ? "decimal" : undefined}
            value={typeof edit === "string" ? edit : String(value)}
            onChange={onEdit}
            onKeyDown={(event) => {
              if (event.key !== "Enter" || event.nativeEvent.isComposing)
                return;
              event.preventDefault();
              onSubmit();
            }}
          />
        }
      />
    );
  return (
    <FieldRow
      label={label}
      control={<code className={styles.readonly}>{preview(value)}</code>}
    />
  );
}

function TaskPanel({
  progress,
  automation,
}: {
  progress: AutomationProgress;
  automation: VoiceAutomation;
}) {
  const [edits, setEdits] = useState<Record<string, ControlEdit>>({});
  const [applied, setApplied] = useState(false);
  const controls = Object.entries(progress.controls);
  const { changes, invalid } = steering(progress.controls, edits);
  const ready = !invalid && !automation.busy && Object.keys(changes).length > 0;
  const percent = progressPercent(progress);
  const apply = () => {
    if (!ready) return;
    setApplied(false);
    void automation
      .run("steer", {
        ...(progress.run_id ? { run_id: progress.run_id } : {}),
        controls: changes,
      })
      .then((ok) => {
        if (!ok) return;
        setEdits({});
        setApplied(true);
      });
  };
  return (
    <KitPanel data-testid="voice-automation-steer">
      <Heading
        title={taskLabel(progress)}
        meta={progressText(progress)}
        close="Close task options"
      >
        {controls.length
          ? "Changes apply at the task’s next checkpoint. Finished items are not redone."
          : "This task has no options to change."}
      </Heading>
      {percent !== undefined && (
        <div className={styles.section}>
          <KitProgress value={percent} label="Task progress" />
        </div>
      )}
      {controls.length > 0 && (
        <>
          <div className={styles.section}>
            {controls.map(([name, value]) => (
              <Control
                key={name}
                name={name}
                value={value}
                edit={edits[name]}
                onSubmit={apply}
                onEdit={(next) => {
                  setApplied(false);
                  setEdits((current) => ({ ...current, [name]: next }));
                }}
              />
            ))}
          </div>
          <div className={styles.footer}>
            <span className={styles.note} role="status">
              {applied ? "Sent to the task." : ""}
            </span>
            <KitButton
              variant="primary"
              disabled={!ready}
              onClick={apply}
              data-testid="voice-automation-apply"
            >
              Apply
            </KitButton>
          </div>
        </>
      )}
    </KitPanel>
  );
}

function TaskChip({
  progress,
  automation,
}: {
  progress: AutomationProgress;
  automation: VoiceAutomation;
}) {
  const label = taskLabel(progress);
  return (
    <Popover>
      <Popover.Trigger asChild>
        <ComposerTrigger
          chevron
          className={styles.chip}
          aria-label={`${label}, ${progressText(progress)}, task options`}
          data-testid="voice-automation-progress"
        >
          <span className={styles.label}>{label}</span>
          <span className={styles.count}>{progressCount(progress)}</span>
        </ComposerTrigger>
      </Popover.Trigger>
      <Popover.Content ref={nameTask} align="start" side="top" maxWidth="320px">
        <TaskPanel
          key={progress.run_id ?? ""}
          progress={progress}
          automation={automation}
        />
      </Popover.Content>
    </Popover>
  );
}

function Feed({
  feed,
  automation,
}: {
  feed: AutomationFeed;
  automation: VoiceAutomation;
}) {
  const name = feed.name.trim() || "Watch";
  const paused = isPaused(feed);
  const modes = agentModes(feed);
  const { busy, run } = automation;
  const act = (op: "pause" | "resume" | "stop") =>
    void run(op, { id: feed.id });
  return (
    <div
      className={styles.feed}
      role="group"
      aria-label={name}
      data-testid="voice-automation-feed"
      data-feed-id={feed.id}
    >
      <div className={styles.feedHead}>
        <span className={styles.feedName}>{name}</span>
        <KitBadge
          tone={paused ? "warning" : isEnding(feed) ? "muted" : "success"}
        >
          {humanizeIdentifier(feed.state) || "Running"}
        </KitBadge>
      </div>
      <span className={styles.meta}>
        {feed.emitted === 1 ? "1 event" : `${feed.emitted} events`}
        {feed.dropped > 0 && ` · ${feed.dropped} dropped`}
        {feed.chat === "off" && " · not shown in chat"}
      </span>
      {!isEnding(feed) && (
        <div className={styles.feedActions}>
          {modes.some((mode) => mode.value === feed.model) && (
            <FeedDelivery
              aria-label={`${name} agent delivery`}
              value={feed.model}
              options={modes}
              disabled={busy}
              onValueChange={(model) => {
                if (model !== feed.model)
                  void run("update", { id: feed.id, model });
              }}
              data-testid="voice-automation-feed-model"
            />
          )}
          {(paused || feed.state === "running") && (
            <FeedButton
              icon={paused ? Play : Pause}
              aria-label={paused ? "Resume" : "Pause"}
              disabled={busy}
              onClick={() => act(paused ? "resume" : "pause")}
              data-testid={
                paused
                  ? "voice-automation-feed-resume"
                  : "voice-automation-feed-pause"
              }
            />
          )}
          <FeedButton
            icon={Square}
            aria-label="Stop"
            disabled={busy}
            onClick={() => act("stop")}
            data-testid="voice-automation-feed-stop"
          />
        </div>
      )}
    </div>
  );
}

function WatchesChip({ automation }: Props) {
  // Counts the rows listed below, chat-off and ending ones too. The spoken
  // status and "Active now" keep to the watches the engine counts.
  const { feeds } = automation;
  const paused = pausedWatches(feeds);
  const count = watchesLabel(feeds);
  const label = feeds.length === 1 ? feeds[0].name.trim() || count : count;
  return (
    <Popover>
      <Popover.Trigger asChild>
        <ComposerTrigger
          chevron
          icon={Radar}
          className={styles.chip}
          aria-label={`${count}${
            paused ? `, ${paused} paused` : ""
          }, watch options`}
          data-testid="voice-automation-feeds"
        >
          <span className={styles.label}>{label}</span>
          {paused > 0 && <span className={styles.count}>{paused} paused</span>}
        </ComposerTrigger>
      </Popover.Trigger>
      <Popover.Content
        ref={nameWatches}
        align="start"
        side="top"
        maxWidth="340px"
      >
        <KitPanel data-testid="voice-automation-feed-list">
          <Heading title="Watches" meta={count} close="Close watches">
            Agent delivery: Wake answers when it fires, Next adds it to the next
            request, Off keeps it in chat.
          </Heading>
          {feeds.map((feed) => (
            <Feed key={feed.id} feed={feed} automation={automation} />
          ))}
        </KitPanel>
      </Popover.Content>
    </Popover>
  );
}

export function AutomationStrip({ automation }: Props) {
  const { progress, feeds, desktop, running, busy, error } = automation;
  return (
    <div
      className={styles.strip}
      role="group"
      aria-label="Running automation"
      data-testid="voice-automation"
    >
      {/* A refused control can show without anything running. */}
      {(Boolean(progress) || feeds.length > 0 || desktop || running) && (
        <div className={styles.row}>
          {progress && <TaskChip progress={progress} automation={automation} />}
          {feeds.length > 0 && <WatchesChip automation={automation} />}
          {desktop && (
            <span
              className={styles.desktop}
              data-testid="voice-automation-desktop"
            >
              <Monitor aria-hidden />
              <span className={kit.label}>Computer use</span>
              <KitTooltip
                label="End computer use"
                hint="Voice and the chat stay on."
              >
                <KitButton
                  disabled={busy}
                  aria-label="End computer use"
                  onClick={() => void automation.run("desktop_stop")}
                  data-testid="voice-automation-desktop-stop"
                >
                  End
                </KitButton>
              </KitTooltip>
            </span>
          )}
          {running && (
            <KitTooltip
              label="Stop task"
              hint="Stops the running work. Voice stays on."
            >
              <KitButton
                className={styles.stop}
                icon={Square}
                disabled={automation.stopping}
                onClick={automation.stopTask}
                data-testid="voice-automation-stop-task"
              >
                Stop task
              </KitButton>
            </KitTooltip>
          )}
        </div>
      )}
      {error ? (
        <div
          role="alert"
          className={styles.error}
          data-testid="voice-automation-error"
        >
          <span>{error}</span>
          <ComposerTrigger
            iconOnly
            icon={X}
            aria-label="Dismiss automation error"
            onClick={automation.dismiss}
          />
        </div>
      ) : (
        automation.stale && (
          <span className={styles.meta} role="status">
            Status may be out of date.
          </span>
        )
      )}
    </div>
  );
}
