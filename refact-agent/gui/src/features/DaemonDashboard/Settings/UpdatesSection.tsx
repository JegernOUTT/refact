import { useState } from "react";
import type { FetchBaseQueryError } from "@reduxjs/toolkit/query";
import { Download, RefreshCw } from "lucide-react";

import {
  Badge,
  Button,
  FieldError,
  FieldText,
  SettingItem,
  Surface,
} from "../../../components/ui";
import {
  useGetDaemonUpdateStatusQuery,
  usePrepareEngineUpdateMutation,
  useConfirmEngineUpdateMutation,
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

function EngineUpdate({ instance }: { instance: string }) {
  const [source, setSource] = useState("");
  const [prepare, preview] = usePrepareEngineUpdateMutation();
  const [confirm, install] = useConfirmEngineUpdateMutation();
  const busy = preview.isLoading || install.isLoading;
  const report =
    preview.originalArgs?.source === source.trim() ? preview.data : undefined;
  const candidate = report?.candidate;
  const installResult = install.data;
  const approval = report?.approval;

  return (
    <>
      <SettingItem
        title="Install a specific engine"
        description="Keep the daemon version unchanged. Preview an exact GitHub release or an absolute path on this machine."
        control={
          <>
            <FieldText
              aria-label="Engine version or local build path"
              value={source}
              onChange={(value) => {
                setSource(value);
                preview.reset();
                install.reset();
              }}
              disabled={busy}
              autoComplete="off"
              spellCheck={false}
            />
            <Button
              size="sm"
              variant="soft"
              loading={preview.isLoading}
              disabled={busy || !source.trim()}
              onClick={() => {
                install.reset();
                void prepare({ instance, source: source.trim() });
              }}
            >
              Preview engine
            </Button>
          </>
        }
      />
      {candidate && !installResult ? (
        <SettingItem
          title={
            candidate.source === "release"
              ? `Engine ${candidate.version}${
                  candidate.prerelease ? " (prerelease)" : ""
                }`
              : `Local engine ${candidate.build.version}`
          }
          description={
            candidate.source === "release"
              ? `Daemon ${report.daemon_version} unchanged. Host: ${
                  candidate.host_target
                }. ${candidate.platforms
                  .map(
                    ({ target, available }) =>
                      `${target}: ${available ? "available" : "unavailable"}`,
                  )
                  .join("; ")}. Stop managed workers before installing.`
              : `Daemon ${report.daemon_version} unchanged. Target: ${candidate.build.target}. Commit: ${candidate.build.source_sha}. SHA-256: ${candidate.sha256}. Stop managed workers before installing.`
          }
          control={
            approval ? (
              <Button
                size="sm"
                leftIcon={Download}
                loading={install.isLoading}
                disabled={busy || install.originalArgs?.approval === approval}
                onClick={() => {
                  void confirm({ instance, approval });
                }}
              >
                Approve and install engine
              </Button>
            ) : undefined
          }
        />
      ) : null}
      {installResult ? (
        <SettingItem
          title={`Engine ${installResult.engine.version} selected`}
          description="The daemon will use this engine for the next worker launch."
        />
      ) : null}
      {report?.blocked ? <FieldError>{report.blocked}</FieldError> : null}
      {preview.error ? (
        <FieldError>
          {errorMessage(preview.error, "Could not preview engine update.")}
        </FieldError>
      ) : null}
      {install.error ? (
        <FieldError>
          {errorMessage(
            install.error,
            "Engine install failed or its result is unknown. Preview again before retrying.",
          )}
        </FieldError>
      ) : null}
    </>
  );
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
        {connectedInstance ? (
          <EngineUpdate key={connectedInstance} instance={connectedInstance} />
        ) : null}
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
