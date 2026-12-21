import {
  useContext,
  useLayoutEffect,
  useMemo,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import { useStore } from "react-redux";
import { useLocalStorage } from "usehooks-ts";
import { MicOff, PhoneOff } from "lucide-react";
import type { AppStore } from "../../app/store";
import { KitButton, KitTooltip } from "../../components/ComposerKit";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useSessionPermissions } from "../Auth/AuthGate/authPermissions";
import { accountKey } from "../../services/refact/eventBus/account";
import { selectRuntimeById } from "../Chat/Thread/selectors";
import { switchToThread } from "../Chat/Thread/actions";
import { useVoiceOwnsAutomation } from "../Feeds/useComputerUse";
import {
  usePaneSurfaceActive,
  usePaneSurfaceFocused,
} from "../Workspace/PaneHeaderContext";
import { selectFocusedWorkspaceSurfaceKey } from "../Workspace/workspaceSlice";
import { AutomationStrip } from "./VoiceAutomation";
import { VoiceBar, VoiceStart, type VoiceView } from "./VoiceControls";
import {
  AUTOMATION_STATUS,
  automationSummary,
  useVoiceAutomation,
} from "./voiceAutomationModel";
import { VoiceContext } from "./voiceContext";
import {
  VoiceSession,
  canStart,
  invokesCommand,
  ordinaryChat,
} from "./voiceSession";
import styles from "./VoiceDock.module.css";

const useAppStore = useStore.withTypes<AppStore>();

export function VoiceWorkspace({ children }: { children: ReactNode }) {
  const store = useAppStore();
  const { manageHostRuntime } = useSessionPermissions();
  const host = useAppSelector((state) => state.config.host);
  const devices =
    typeof navigator === "undefined" ? undefined : navigator.mediaDevices;
  const supported =
    manageHostRuntime &&
    host !== "jetbrains" &&
    typeof RTCPeerConnection === "function" &&
    typeof AudioContext === "function" &&
    typeof devices?.getUserMedia === "function";
  const session = useMemo(
    () => (supported ? new VoiceSession(store) : null),
    [store, supported],
  );
  useLayoutEffect(() => session?.end, [session]);
  return (
    <VoiceContext.Provider value={session}>{children}</VoiceContext.Provider>
  );
}

export function VoiceReturn() {
  const session = useContext(VoiceContext);
  return session && <ReturnToChat session={session} />;
}

function ReturnToChat({ session }: { session: VoiceSession }) {
  const store = useAppStore();
  const owner = useSyncExternalStore(session.subscribe, session.owner);
  const surface = useAppSelector(selectFocusedWorkspaceSurfaceKey);
  const title = useAppSelector(
    (state) => owner && selectRuntimeById(state, owner)?.thread.title,
  );
  if (!owner || surface === `chat:${owner}`) return null;
  return (
    <div className={styles.away}>
      <MicOff aria-hidden />
      <span>
        {session.snapshot().phase === "disconnected"
          ? "Voice disconnected"
          : "Voice paused"}
        {title && ` · ${title}`}
      </span>
      <KitButton onClick={() => store.dispatch(switchToThread({ id: owner }))}>
        Return
      </KitButton>
      <KitButton
        icon={PhoneOff}
        aria-label="End voice"
        variant="danger"
        onClick={session.end}
      />
    </div>
  );
}

type DockProps = { chatId: string; editing: boolean };

export function VoiceDock({ chatId, editing }: DockProps) {
  const session = useContext(VoiceContext);
  const focused = usePaneSurfaceFocused();
  const active = usePaneSurfaceActive();
  const key = useAppSelector(
    (state) => selectRuntimeById(state, chatId)?.client_draft_id ?? chatId,
  );
  useLayoutEffect(() => {
    if (session && focused && active && !editing) return session.focus(key);
    return undefined;
  }, [session, focused, active, editing, key]);
  return session && <Dock session={session} chatId={chatId} />;
}

export function VoiceButton({
  chatId,
  onOpenChange,
}: {
  chatId: string;
  onOpenChange: (open: boolean) => void;
}) {
  const session = useContext(VoiceContext);
  const ordinary = useAppSelector((state) =>
    ordinaryChat(selectRuntimeById(state, chatId)),
  );
  return session && ordinary ? (
    <Start session={session} chatId={chatId} onOpenChange={onOpenChange} />
  ) : null;
}

type Controls = { session: VoiceSession; chatId: string };
function useView({ session, chatId }: Controls, active: boolean): VoiceView {
  const [captions, setCaptions] = useLocalStorage(
    accountKey("refact_voice_captions"),
    true,
  );
  const ready = useAppSelector((state) => canStart(state, chatId));
  const state = useSyncExternalStore(
    session.subscribe,
    active ? session.snapshot : session.idleView,
  );
  return {
    ...state,
    captions,
    disabled: !ready,
    start: () => session.start(chatId),
    end: session.end,
    mute: session.mute,
    toggleSpeaker: session.toggleSpeaker,
    interrupt: session.interrupt,
    toggleCaptions: () => setCaptions((value) => !value),
  };
}

function Start({
  session,
  chatId,
  onOpenChange,
}: Controls & { onOpenChange: (open: boolean) => void }) {
  const owner = useSyncExternalStore(session.subscribe, session.owner);
  const view = useView({ session, chatId }, false);
  return owner ? null : <VoiceStart view={view} onOpenChange={onOpenChange} />;
}

function Dock({ session, chatId }: Controls) {
  const owner = useSyncExternalStore(session.subscribe, session.owner);
  return owner === chatId ? (
    <LiveDock session={session} chatId={chatId} />
  ) : null;
}

function LiveDock({ session, chatId }: Controls) {
  const view = useView({ session, chatId }, true);
  const automation = useVoiceAutomation(chatId);
  // The automation dock steps aside exactly while voice owns this chat; a
  // disconnected call that keeps its chat hands the controls back to it.
  const owns = useVoiceOwnsAutomation(chatId);
  const { task } = session.snapshot();
  const ready = useAppSelector((state) => canStart(state, chatId));
  const model = useAppSelector(
    (state) => selectRuntimeById(state, chatId)?.thread.model,
  );
  const summary = automation.active ? automationSummary(automation) : undefined;
  const target = model ? model : "this chat";
  const held = task !== undefined && !task.sent && invokesCommand(task.text);
  const status = task?.answering
    ? task.accepted
      ? `Answer sent to ${target}. The reply will be read aloud if it can be shared.`
      : `Sending your answer to ${target}…`
    : task?.accepted
      ? `Sent to ${target}. The reply will be read aloud if it can be shared.`
      : task?.sent
        ? `Sending to ${target}…`
        : held
          ? "Requests with / or @ commands need your confirmation."
          : `Waiting to send to ${target}…`;
  return (
    <div className={styles.dock} data-composer-no-expand="true">
      <VoiceBar view={view} />
      {owns && (automation.active || automation.error !== undefined) && (
        <AutomationStrip automation={automation} />
      )}
      {task && (
        <div
          className={styles.review}
          role="group"
          aria-label="Voice request"
          data-testid="voice-request"
        >
          <div className={styles.preview} dir="auto">
            {task.text}
          </div>
          {summary && (
            <div className={styles.context} data-testid="voice-request-context">
              <span>Active now: {summary}.</span>
            </div>
          )}
          <div className={styles.actions}>
            <span role="status">{status}</span>
            {automation.active && (
              <KitTooltip
                label="Speak status"
                hint="Codex Voice hears only counts from this chat: workflow done of total, running and paused watches, computer use on or off."
              >
                <KitButton
                  disabled={view.paused}
                  onClick={() => task.resolve(AUTOMATION_STATUS)}
                  data-testid="voice-request-status"
                >
                  Speak status
                </KitButton>
              </KitTooltip>
            )}
            {task.sent ? (
              <KitTooltip
                label="Keep private"
                hint="The reply stays in chat and is not sent to OpenAI to be read aloud."
              >
                <KitButton onClick={() => task.resolve("private")}>
                  Keep private
                </KitButton>
              </KitTooltip>
            ) : (
              <KitButton onClick={() => task.resolve("declined")}>
                Cancel
              </KitButton>
            )}
            {held && (
              <KitButton
                variant="primary"
                disabled={!ready || view.paused}
                onClick={() => session.confirm(task)}
                data-testid="voice-request-send"
              >
                Send to chat
              </KitButton>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
