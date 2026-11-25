import { useState } from "react";
import { Download, FileSearch, ListChecks } from "lucide-react";

import {
  Badge,
  Button,
  FieldError,
  FieldSelect,
  FieldText,
  LoadingState,
  SettingItem,
  Surface,
} from "../../../components/ui";
import {
  parseRuntimeSource,
  RUNTIME_REPOSITORY,
  useGetRuntimeStatusQuery,
} from "../../../services/refact/runtimeCoordinator";
import type {
  ComponentVersions,
  ManagedIdentity,
  Observation,
  RuntimeChannel,
  RuntimeSelection,
  RuntimeObservedStatus,
} from "../../../services/refact/runtimeCoordinator";
import { SettingsGroup } from "../../Settings/SettingsSection";
import styles from "./RuntimeCoordinatorSection.module.css";

const DEFAULT_SOURCE = `https://github.com/${RUNTIME_REPOSITORY.owner}/${RUNTIME_REPOSITORY.name}`;
const PREPARE_ACTIONS = ["resolve", "stage"] as const;

const CHANNEL_OPTIONS: { value: RuntimeChannel; label: string }[] = [
  { value: "stable", label: "Stable" },
  { value: "preview", label: "Preview" },
  { value: "nightly", label: "Nightly" },
];

function isChannel(value: string): value is RuntimeChannel {
  return CHANNEL_OPTIONS.some((option) => option.value === value);
}

function describeSelection(selection: RuntimeSelection): string {
  switch (selection.kind) {
    case "channel":
      return `${selection.repository.owner}/${selection.repository.name} · ${selection.channel} channel`;
    case "pinned":
      return selection.source.kind === "release"
        ? `${selection.repository.owner}/${selection.repository.name} · release ${selection.source.tag}`
        : `${selection.repository.owner}/${selection.repository.name} · Actions run ${selection.source.id} attempt ${selection.source.attempt}`;
    case "local":
      return `Local runtime ${selection.absolute_path} (unmanaged, never overwritten)`;
  }
}

function describeVersions(versions: ComponentVersions): string {
  return `runtime ${versions.runtime} · GUI ${versions.gui} · VS Code ${versions.vscode} · JetBrains ${versions.jetbrains}`;
}

function describeIdentity(identity: ManagedIdentity): string {
  return `${describeVersions(identity.component_versions)} · ${
    identity.target
  } · manifest ${identity.manifest_digest}`;
}

function ObservationRow<T>({
  title,
  observation,
  describe,
}: {
  title: string;
  observation: Observation<T> | undefined;
  describe: (value: T) => string;
}) {
  const known = observation?.state === "known";
  return (
    <div className={styles.observation}>
      <dt className={styles.term}>{title}</dt>
      <dd className={styles.detail}>
        {known ? (
          <span className={styles.value}>{describe(observation.value)}</span>
        ) : (
          <Badge size="sm" tone="muted" variant="soft">
            Unknown
          </Badge>
        )}
      </dd>
    </div>
  );
}

function RuntimeGuidance({
  response,
  source,
  channel,
  selectedManaged,
}: {
  response: RuntimeObservedStatus;
  source: string;
  channel: RuntimeChannel;
  selectedManaged: boolean;
}) {
  const { status } = response;
  const trimmedSource = source.trim();
  const commandSource = /^[\w:/%.=-]+$/.test(trimmedSource)
    ? trimmedSource
    : `'${trimmedSource.replace(/'/g, "'\\''")}'`;
  const selectLine = parseRuntimeSource(trimmedSource, channel) ? (
    <code key="select" className={styles.value}>
      {`refact runtime select --revision ${status.selection_revision} --source ${commandSource} --channel ${channel}`}
    </code>
  ) : (
    <p key="select" className={styles.muted}>
      Enter a valid runtime source URL to see the select command.
    </p>
  );
  const prepareLines = (revision: string) =>
    PREPARE_ACTIONS.map((action) => (
      <code key={action} className={styles.value}>
        {`refact runtime ${action} --revision ${revision}`}
      </code>
    ));
  return (
    <div
      role="note"
      aria-label="Runtime action guidance"
      className={styles.guidance}
    >
      <p className={styles.muted}>
        This dashboard cannot verify daemon-user authorization for runtime
        changes. Use the authenticated Refact CLI on the machine running the
        daemon.
      </p>
      {selectedManaged ? (
        <>
          <p
            className={styles.muted}
          >{`For the current selection (revision ${status.selection_revision}):`}</p>
          {prepareLines(String(status.selection_revision))}
          <p className={styles.muted}>
            To choose a different source instead, run select; it prints the new
            revision to use with resolve and stage.
          </p>
          {selectLine}
        </>
      ) : (
        <>
          <p className={styles.muted}>
            To choose a source, run select; it prints the new revision to use
            with resolve and stage:
          </p>
          {selectLine}
          {prepareLines("<revision printed by select>")}
        </>
      )}
    </div>
  );
}

export function RuntimeCoordinatorSection() {
  const [channel, setChannel] = useState<RuntimeChannel>("stable");
  const [source, setSource] = useState(DEFAULT_SOURCE);
  const statusQuery = useGetRuntimeStatusQuery();
  const response = statusQuery.data;
  const status = response?.status;
  const selectedManaged =
    status?.selected.state === "known" &&
    status.selected.value.kind !== "local";

  return (
    <SettingsGroup title="Runtime">
      <Surface className={styles.surface} variant="glass">
        <p className={styles.copy}>
          One host runtime provides the CLI, daemon, workers and embedded GUI.
          VS Code and JetBrains plugins are updated by their IDEs.
        </p>
        {statusQuery.isLoading ? (
          <LoadingState kind="skeleton" label="Loading runtime status" />
        ) : !response || statusQuery.isError ? (
          <FieldError>Runtime status is unavailable.</FieldError>
        ) : null}
        <p className={styles.muted}>
          Activation is unavailable in the runtime coordinator. Staging only
          caches artifacts; it never installs, restarts or replaces the running
          runtime.
        </p>
        <dl aria-label="Runtime status" className={styles.facts}>
          <ObservationRow
            title="Selected"
            observation={status?.selected}
            describe={describeSelection}
          />
          {status?.installed.state !== "known" &&
          response?.running_build.managed === false ? (
            <div className={styles.observation}>
              <dt className={styles.term}>Installed</dt>
              <dd className={styles.detail}>
                <Badge size="sm" tone="muted" variant="soft">
                  Unmanaged
                </Badge>
                {response.running_build.dev_build ? (
                  <Badge size="sm" tone="muted" variant="soft">
                    Dev build
                  </Badge>
                ) : null}
                <p className={`${styles.muted} rf-wrap-anywhere`}>
                  {response.running_build.executable
                    ? `${response.running_build.executable} is not installed by the runtime coordinator.`
                    : "The running runtime is not installed by the runtime coordinator."}
                </p>
              </dd>
            </div>
          ) : (
            <ObservationRow
              title="Installed"
              observation={status?.installed}
              describe={(installed) =>
                `${describeIdentity(installed.identity)} · ${
                  installed.absolute_path
                }`
              }
            />
          )}
          <ObservationRow
            title="Staged"
            observation={status?.staged}
            describe={(identity) =>
              `${describeIdentity(identity)} (cached stage)`
            }
          />
          <ObservationRow
            title="Running"
            observation={status?.running}
            describe={(running) =>
              running.reported_versions.state === "known"
                ? `PID ${running.pid} · ${describeVersions(
                    running.reported_versions.value,
                  )}`
                : `PID ${running.pid} · runtime ${response?.running_build.version}`
            }
          />
        </dl>
        {response?.diagnostics.length ? (
          <ul aria-label="Runtime diagnostics" className={styles.diagnostics}>
            {response.diagnostics.map((line) => (
              <li key={line}>{line}</li>
            ))}
          </ul>
        ) : null}
        <SettingItem
          layout="stack"
          title="Source"
          description="Public releases of JegernOUTT/refact. Actions run URLs require GitHub authentication and are rejected by the daemon."
          control={
            <div className={styles.sourceControl}>
              <FieldSelect
                aria-label="Runtime channel"
                value={channel}
                onChange={(value) => {
                  if (isChannel(value)) setChannel(value);
                }}
                options={CHANNEL_OPTIONS}
              />
              <FieldText
                aria-label="Runtime source URL"
                autoComplete="off"
                spellCheck={false}
                value={source}
                onChange={setSource}
              />
              <Button disabled leftIcon={ListChecks} size="sm" variant="soft">
                Select source
              </Button>
            </div>
          }
        />
        <div className={styles.actions}>
          <Button disabled leftIcon={FileSearch} size="sm" variant="soft">
            Resolve update plan
          </Button>
          <Button disabled leftIcon={Download} size="sm" variant="primary">
            Stage runtime
          </Button>
        </div>
        {response ? (
          <RuntimeGuidance
            response={response}
            source={source}
            channel={channel}
            selectedManaged={selectedManaged}
          />
        ) : null}
      </Surface>
    </SettingsGroup>
  );
}
