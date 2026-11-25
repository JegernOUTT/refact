import { useState } from "react";
import type { FetchBaseQueryError } from "@reduxjs/toolkit/query";
import { ExternalLink, Power, RotateCw } from "lucide-react";

import {
  Button,
  FieldError,
  FieldText,
  SettingItem,
  Surface,
} from "../../../components/ui";
import { useAppSelector } from "../../../hooks";
import {
  selectConnectedDaemonInstance,
  useRestartDaemonMutation,
  useShutdownDaemonMutation,
} from "../../../services/refact/daemon";
import { SettingsGroup } from "../../Settings/SettingsSection";
import styles from "./SettingsPage.module.css";

const SHUTDOWN_CONFIRMATION = "shutdown";

function errorMessage(error: unknown, fallback: string): string {
  const queryError = error as FetchBaseQueryError | undefined;
  if (queryError && "data" in queryError) {
    const data = queryError.data;
    if (typeof data === "object" && data !== null && "error" in data) {
      const message = (data as { error?: unknown }).error;
      if (typeof message === "string" && message) return message;
    }
  }
  return fallback;
}

export function DangerSection() {
  const instance = useAppSelector(selectConnectedDaemonInstance);
  const [restartConfirmation, setRestartConfirmation] = useState<string>();
  const [restart, restartState] = useRestartDaemonMutation();
  const currentRestart =
    instance !== undefined && restartState.originalArgs?.instance === instance;
  const [confirmation, setConfirmation] = useState("");
  const [notice, setNotice] = useState<string | null>(null);
  const [shutdownError, setShutdownError] = useState<string | null>(null);
  const [shutdown, shutdownState] = useShutdownDaemonMutation();

  async function runShutdown() {
    setShutdownError(null);
    setNotice(null);
    try {
      await shutdown({ reason: "dashboard_settings_shutdown" }).unwrap();
      setNotice("Shutdown requested. This dashboard will become unavailable.");
    } catch (error) {
      setShutdownError(errorMessage(error, "Could not shut down the daemon."));
    }
  }

  function runRestart(expectedInstance: string) {
    setNotice(null);
    setRestartConfirmation(undefined);
    void restart({ instance: expectedInstance });
  }

  return (
    <SettingsGroup title="Danger zone">
      <Surface className={styles.dangerSurface} variant="glass">
        <SettingItem
          title="Legacy project picker"
          description="Open the server-rendered picker for recovery and compatibility."
          control={
            <Button asChild leftIcon={ExternalLink} size="sm" variant="soft">
              <a href="/picker">Open legacy picker</a>
            </Button>
          }
        />
        <SettingItem
          title="Restart daemon"
          description="Restart the daemon process without changing settings."
          control={
            <Button
              disabled={!instance}
              leftIcon={RotateCw}
              loading={currentRestart && restartState.isLoading}
              onClick={() => {
                restartState.reset();
                setRestartConfirmation(instance);
              }}
              size="sm"
              variant="soft"
            >
              Restart daemon
            </Button>
          }
        />
        {restartConfirmation && restartConfirmation === instance ? (
          <div className={styles.shutdownControl}>
            <span>Restart the daemon now?</span>
            <Button
              size="sm"
              variant="soft"
              onClick={() => setRestartConfirmation(undefined)}
            >
              Cancel
            </Button>
            <Button
              size="sm"
              variant="primary"
              onClick={() => runRestart(restartConfirmation)}
            >
              Confirm restart
            </Button>
          </div>
        ) : null}
        <SettingItem
          layout="stack"
          title="Shutdown daemon"
          description='Type "shutdown" to enable the stop action.'
          control={
            <div className={styles.shutdownControl}>
              <FieldText
                aria-label="Shutdown confirmation"
                autoComplete="off"
                value={confirmation}
                onChange={setConfirmation}
              />
              <Button
                disabled={confirmation !== SHUTDOWN_CONFIRMATION}
                leftIcon={Power}
                loading={shutdownState.isLoading}
                onClick={() => void runShutdown()}
                size="sm"
                variant="danger"
              >
                Shutdown daemon
              </Button>
            </div>
          }
        />
        {shutdownError ? <FieldError>{shutdownError}</FieldError> : null}
        {currentRestart && restartState.error ? (
          <FieldError>
            {errorMessage(restartState.error, "Could not restart the daemon.")}
          </FieldError>
        ) : null}
        {currentRestart && restartState.data?.restarting ? (
          <p aria-live="polite" className={styles.notice}>
            Daemon is restarting…
          </p>
        ) : null}
        {notice ? <p className={styles.notice}>{notice}</p> : null}
      </Surface>
    </SettingsGroup>
  );
}
