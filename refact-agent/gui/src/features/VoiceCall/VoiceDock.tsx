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
import { KitButton } from "../../components/ComposerKit";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useSessionPermissions } from "../Auth/AuthGate/authPermissions";
import { accountKey } from "../../services/refact/eventBus/account";
import { selectRuntimeById } from "../Chat/Thread/selectors";
import { switchToThread } from "../Chat/Thread/actions";
import {
  usePaneSurfaceActive,
  usePaneSurfaceFocused,
} from "../Workspace/PaneHeaderContext";
import { selectFocusedWorkspaceSurfaceKey } from "../Workspace/workspaceSlice";
import { VoiceBar, VoiceStart, type VoiceView } from "./VoiceControls";
import { VoiceContext } from "./voiceContext";
import {
  VoiceSession,
  canStart,
  ordinaryChat,
  reviewedReply,
} from "./voiceSession";
import { microphoneBusy, watchMicrophone } from "./microphone";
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
  const occupied = useSyncExternalStore(watchMicrophone, microphoneBusy);
  const state = useSyncExternalStore(
    session.subscribe,
    active ? session.snapshot : session.idleView,
  );
  return {
    ...state,
    captions,
    disabled: !ready || occupied,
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
  const { task } = session.snapshot();
  const answer = useAppSelector((state) =>
    task?.sent
      ? reviewedReply(selectRuntimeById(state, chatId), task)
      : undefined,
  );
  const ready = useAppSelector((state) => canStart(state, chatId));
  const model = useAppSelector(
    (state) => selectRuntimeById(state, chatId)?.thread.model,
  );
  return (
    <div className={styles.dock} data-composer-no-expand="true">
      <VoiceBar view={view} />
      {task && !view.paused && (
        <div className={styles.review} role="group" aria-label="Voice request">
          {task.sent ? (
            answer ? (
              <>
                <strong>Share this text with OpenAI for a spoken reply?</strong>
                <div className={styles.preview} dir="auto">
                  {answer}
                </div>
                <div className={styles.actions}>
                  <KitButton onClick={() => task.resolve("private")}>
                    Keep private
                  </KitButton>
                  <KitButton
                    variant="primary"
                    onClick={() => session.speak(task, answer)}
                  >
                    Speak reply
                  </KitButton>
                </div>
              </>
            ) : (
              <div className={styles.actions}>
                <span role="status">
                  Waiting for a confirmed reply in chat…
                </span>
                <KitButton onClick={() => task.resolve("private")}>
                  Keep private
                </KitButton>
              </div>
            )
          ) : (
            <>
              <strong>
                Send this voice request to {model ? model : "this chat"}?
              </strong>
              <div className={styles.preview} dir="auto">
                {task.text}
              </div>
              <div className={styles.actions}>
                <KitButton onClick={() => task.resolve("declined")}>
                  Decline
                </KitButton>
                <KitButton
                  variant="primary"
                  disabled={!ready}
                  onClick={() => session.confirm(task)}
                >
                  Send to chat
                </KitButton>
              </div>
            </>
          )}
        </div>
      )}
    </div>
  );
}
