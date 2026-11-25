import { useState } from "react";
import type { FetchBaseQueryError } from "@reduxjs/toolkit/query";
import { Download, RefreshCw } from "lucide-react";

import {
  Badge,
  Button,
  FieldError,
  SettingItem,
  Surface,
} from "../../../components/ui";
import {
  useGetDaemonUpdateStatusQuery,
  useInstallDaemonUpdateMutation,
  useDaemonUpdateOffer,
} from "../../../services/refact/daemon";
import { useAppSelector } from "../../../hooks";
import { SettingsGroup } from "../../Settings/SettingsSection";
import styles from "./SettingsPage.module.css";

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

export function UpdatesSection() {
  const {
    instance: connectedInstance,
    offer,
    error: checkError,
    isChecking,
    check,
  } = useDaemonUpdateOffer();
  const [installUpdate, installState] = useInstallDaemonUpdateMutation();
  const [installInstance, setInstallInstance] = useState<string | null>(null);
  const currentInstall =
    connectedInstance !== undefined &&
    installState.originalArgs?.instance === connectedInstance;
  const { data: updateStatus, isError } = useGetDaemonUpdateStatusQuery();
  const busStatus = useAppSelector((state) => state.eventBus.status);
  const instance = useAppSelector(
    (state) => state.eventBus.identity?.instance_id,
  );
  const activePhase =
    updateStatus?.phase === "checking" || updateStatus?.phase === "downloading";
  const restarting = updateStatus?.phase === "restarting";
  const reconnected =
    installInstance !== null &&
    !!instance &&
    installInstance !== instance &&
    busStatus === "connected";

  function checkUpdates() {
    installState.reset();
    setInstallInstance(null);
    check();
  }

  async function install() {
    if (
      !connectedInstance ||
      !offer?.update_available ||
      activePhase ||
      restarting
    )
      return;
    setInstallInstance(connectedInstance);
    const result = await installUpdate({
      instance: connectedInstance,
      version: offer.latest_version ?? undefined,
    });
    if (result.error) {
      setInstallInstance((pending) =>
        pending === connectedInstance ? null : pending,
      );
    }
  }

  const phaseTone =
    updateStatus?.phase === "failed"
      ? "danger"
      : activePhase || restarting
        ? "accent"
        : "muted";

  return (
    <SettingsGroup title="Updates">
      <Surface className={styles.sectionSurface} variant="glass">
        <SettingItem
          title="Release channel"
          description="Check the configured daemon release source for a newer version."
          control={
            <Button
              leftIcon={RefreshCw}
              loading={isChecking}
              disabled={!connectedInstance}
              onClick={checkUpdates}
              size="sm"
              variant="soft"
            >
              Check for updates
            </Button>
          }
        />
        {offer && !reconnected ? (
          <SettingItem
            title={
              offer.update_available
                ? `Version ${offer.latest_version ?? "available"}`
                : "Daemon is up to date"
            }
            description={`Current version: ${offer.current_version}`}
            control={
              offer.update_available ? (
                <Button
                  leftIcon={Download}
                  loading={currentInstall && installState.isLoading}
                  disabled={activePhase || restarting}
                  onClick={() => void install()}
                  size="sm"
                  variant="primary"
                >
                  Install update
                </Button>
              ) : (
                <Badge tone="success" variant="soft">
                  Current
                </Badge>
              )
            }
          />
        ) : null}
        {updateStatus && updateStatus.phase !== "idle" ? (
          <div aria-live="polite" className={styles.updateProgress}>
            <Badge tone={phaseTone} variant="soft">
              {updateStatus.phase}
            </Badge>
            <span>
              {updateStatus.detail ??
                (activePhase
                  ? "Update in progress…"
                  : restarting
                    ? "The daemon is restarting after the update."
                    : "Update status changed.")}
            </span>
          </div>
        ) : null}
        {installInstance !== null &&
        !reconnected &&
        busStatus === "reconnecting" ? (
          <p aria-live="polite" className={styles.notice}>
            Reconnecting to the daemon…
          </p>
        ) : null}
        {reconnected ? (
          <p aria-live="polite" className={styles.successNotice}>
            Daemon reconnected.
          </p>
        ) : null}
        {isError ? (
          <FieldError>Live update status is unavailable.</FieldError>
        ) : null}
        {checkError ? (
          <FieldError>
            {errorMessage(checkError, "Could not check for updates.")}
          </FieldError>
        ) : null}
        {currentInstall && installState.error ? (
          <FieldError>
            {errorMessage(installState.error, "Could not install the update.")}
          </FieldError>
        ) : null}
      </Surface>
    </SettingsGroup>
  );
}
