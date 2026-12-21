import { useEffect, useState } from "react";
import {
  AudioLines,
  Captions,
  Mic,
  MicOff,
  PhoneOff,
  RotateCw,
  Square,
  Volume2,
  VolumeX,
  X,
} from "lucide-react";
import {
  ComposerTrigger,
  KitButton,
  KitDivider,
  KitPanel,
  KitToggleRow,
  KitTooltip,
  kit,
} from "../../components/ComposerKit";
import { Icon, Popover, Sheet, useMediaQuery } from "../../components/ui";
import { useReducedMotion } from "../../hooks/useReducedMotion";
import styles from "./VoiceControls.module.css";

export type VoiceView = {
  phase: "idle" | "connecting" | "listening" | "speaking" | "disconnected";
  muted: boolean;
  speakerMuted: boolean;
  paused: boolean;
  level: number;
  elapsed: number;
  caption?: { role: "user" | "assistant"; text: string };
  captions: boolean;
  error?: string;
  disabled: boolean;
  start: () => void;
  end: () => void;
  mute: () => void;
  toggleSpeaker: () => void;
  interrupt: () => void;
  toggleCaptions: () => void;
};

function duration(elapsed: number) {
  const seconds = Math.floor(elapsed);
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${pad(Math.floor(seconds / 60))}:${pad(seconds % 60)}`;
}

// Popover.Content forwards its ref but not aria-* props. Sheet labels itself.
function nameVoiceOptions(content: HTMLDivElement | null) {
  if (content && !content.hasAttribute("aria-labelledby")) {
    content.setAttribute("aria-label", "Codex Voice");
  }
}

function VoiceOptions({ view }: { view: VoiceView }) {
  // The responsive Popover switches to a modal Sheet in a narrow IDE.
  const sheet = useMediaQuery("(max-width: 479px)");
  const Title = sheet ? Sheet.Title : "h2";
  const Description = sheet ? Sheet.Description : "p";
  const setup = view.phase === "idle";
  return (
    <KitPanel>
      <div className={styles.heading}>
        <Title className={styles.title}>
          <Icon icon={AudioLines} tone="accent" /> Codex Voice
        </Title>
        {!setup && (
          <span className={styles.time}>{duration(view.elapsed)}</span>
        )}
        <Popover.Close asChild>
          <ComposerTrigger iconOnly icon={X} aria-label="Close voice options" />
        </Popover.Close>
      </div>
      <Description className={styles.description}>
        {setup && (
          <span>
            Uses your local Codex CLI signed in with ChatGPT. Your speech goes
            to OpenAI and may count toward your ChatGPT plan limits.
          </span>
        )}
        {view.paused && (
          <span>
            The microphone pauses while this chat is inactive or waiting for
            approval.
          </span>
        )}
        Final transcripts are saved in this chat. Spoken requests are sent here
        automatically, and finished replies go to OpenAI to be read aloud.
        Requests with / or @ commands wait for your confirmation.
      </Description>
      <KitDivider />
      <KitToggleRow
        label="Live captions"
        icon={<Icon icon={Captions} tone="muted" />}
        checked={view.captions}
        onCheckedChange={view.toggleCaptions}
      />
      {setup && (
        <Popover.Close asChild>
          <KitButton
            className={styles.start}
            variant="primary"
            icon={AudioLines}
            disabled={view.disabled}
            onClick={view.start}
          >
            Start voice
          </KitButton>
        </Popover.Close>
      )}
    </KitPanel>
  );
}

export function VoiceStart({
  view,
  onOpenChange,
}: {
  view: VoiceView;
  onOpenChange?: (open: boolean) => void;
}) {
  const [open, setOpen] = useState(false);
  useEffect(() => {
    if (view.disabled) setOpen(false);
  }, [view.disabled]);
  useEffect(() => {
    if (!open) return;
    onOpenChange?.(true);
    return () => onOpenChange?.(false);
  }, [open, onOpenChange]);

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <KitTooltip label="Voice call">
        <Popover.Trigger asChild>
          <ComposerTrigger
            icon={AudioLines}
            aria-label="Voice"
            disabled={view.disabled}
          >
            <span className={kit.label} data-shrink-at="1">
              Voice
            </span>
          </ComposerTrigger>
        </Popover.Trigger>
      </KitTooltip>
      <Popover.Content
        ref={nameVoiceOptions}
        align="end"
        side="top"
        maxWidth="320px"
      >
        <VoiceOptions view={view} />
      </Popover.Content>
    </Popover>
  );
}

function Waveform({ level }: { level: number }) {
  const reduced = useReducedMotion();
  const gain = reduced ? 0.65 : 0.35 + Math.min(1, Math.max(0, level)) * 0.65;
  return (
    <svg className={styles.wave} viewBox="0 -10 28 20" aria-hidden="true">
      {[3, 6, 9, 5, 8, 5, 2].map((height, i) => (
        <line
          key={i}
          x1={2 + i * 4}
          x2={2 + i * 4}
          y1={-height * gain}
          y2={height * gain}
        />
      ))}
    </svg>
  );
}

function callStatus(view: VoiceView) {
  if (view.phase === "disconnected") return "Disconnected";
  if (view.paused) return "Paused";
  if (view.phase === "connecting") return "Connecting";
  if (view.phase === "speaking") return "Speaking";
  return view.muted ? "Muted" : "Listening";
}

function CallActions({ view }: { view: VoiceView }) {
  if (view.phase === "disconnected") {
    return (
      <>
        <KitButton
          icon={RotateCw}
          disabled={view.disabled}
          onClick={view.start}
        >
          Retry
        </KitButton>
        <KitTooltip label="Dismiss">
          <ComposerTrigger
            iconOnly
            icon={X}
            aria-label="Dismiss"
            onClick={view.end}
          />
        </KitTooltip>
      </>
    );
  }
  const connecting = view.phase === "connecting";
  const micOff = view.muted || view.paused;
  const micLabel = view.paused ? "Microphone paused" : "Mute microphone";
  return (
    <>
      {view.phase === "speaking" && !view.paused && (
        <KitTooltip label="Interrupt spoken reply">
          <KitButton
            className={styles.interrupt}
            icon={Square}
            aria-label="Interrupt spoken reply"
            onClick={view.interrupt}
          >
            <span>Interrupt</span>
          </KitButton>
        </KitTooltip>
      )}
      <KitTooltip
        label={view.muted && !view.paused ? "Unmute microphone" : micLabel}
      >
        <ComposerTrigger
          iconOnly
          icon={micOff ? MicOff : Mic}
          aria-label={micLabel}
          aria-pressed={micOff}
          disabled={connecting || view.paused}
          onClick={view.mute}
        />
      </KitTooltip>
      <KitTooltip label={view.speakerMuted ? "Unmute speaker" : "Mute speaker"}>
        <ComposerTrigger
          iconOnly
          icon={view.speakerMuted ? VolumeX : Volume2}
          aria-label="Mute speaker"
          aria-pressed={view.speakerMuted}
          disabled={connecting}
          onClick={view.toggleSpeaker}
        />
      </KitTooltip>
      <KitTooltip label="End voice only — leave the task running">
        <KitButton
          className={styles.end}
          variant="danger"
          icon={PhoneOff}
          aria-label="End voice"
          onClick={view.end}
        >
          <span>
            End<span> voice</span>
          </span>
        </KitButton>
      </KitTooltip>
    </>
  );
}

export function VoiceBar({ view }: { view: VoiceView }) {
  const status = callStatus(view);
  const active = view.phase === "listening" || view.phase === "speaking";
  const caption = active && view.captions && !view.paused && view.caption;
  return (
    <div
      className={styles.bar}
      data-status={status}
      role="group"
      aria-label="Voice call"
    >
      <div className={styles.row}>
        {view.phase === "disconnected" ? (
          <span className={styles.disconnected} role="status">
            Disconnected
          </span>
        ) : (
          <Popover>
            <Popover.Trigger asChild>
              <ComposerTrigger
                chevron
                strong
                className={styles.status}
                aria-label={`${status}, voice options`}
              >
                <Waveform
                  level={
                    status === "Listening" || status === "Speaking"
                      ? view.level
                      : 0
                  }
                />
                <span className={kit.label} role="status">
                  {status}
                </span>
              </ComposerTrigger>
            </Popover.Trigger>
            <Popover.Content
              ref={nameVoiceOptions}
              align="start"
              side="top"
              maxWidth="300px"
            >
              <VoiceOptions view={view} />
            </Popover.Content>
          </Popover>
        )}
        <span className={styles.time} role="timer" aria-label="Call duration">
          {duration(view.elapsed)}
        </span>
        <span className={styles.provider}>Codex Voice</span>
        <div className={styles.actions}>
          <CallActions view={view} />
        </div>
      </div>
      {view.error && (
        <div role="alert" className={styles.error}>
          {view.error}
        </div>
      )}
      {caption && caption.text && (
        <div className={styles.caption}>
          <span>{caption.role === "user" ? "You" : "Codex"}</span>
          <span className={styles.words}>
            <span>{caption.text}</span>
          </span>
        </div>
      )}
    </div>
  );
}
