import React, { useEffect, useMemo, useRef, useState } from "react";

import {
  Button,
  FieldSelect,
  FieldSwitch,
  FieldText,
  SettingItem,
} from "../../components/ui";
import { TextArea } from "../../components/TextArea";
import { useAppSelector } from "../../hooks/useAppSelector";
import { resolveEngineBaseUrl } from "../../services/refact/apiUrl";
import {
  BrowserSettingsError,
  browserSettingsRequests,
  useBrowserSettings,
} from "../../services/refact/browserSettings";
import type {
  BrowserCaptureSettings,
  BrowserGpuMode,
  BrowserLifecycleSettings,
  BrowserSettingsPatch,
  BrowserSettingsSnapshot,
  BrowserTimingSettings,
  BrowserViewportGroup,
  BrowserViewportSettings,
  ProtectedBrowserLaunch,
  PublicBrowserLaunch,
} from "../../services/refact/browserSettings";
import { SettingsGroup, SettingsSection } from "./SettingsSection";
import styles from "./BrowserSettingsSection.module.css";

const GPU_OPTIONS: { value: BrowserGpuMode; label: string }[] = [
  { value: "disabled", label: "Disabled (no WebGL)" },
  { value: "software", label: "Software (SwiftShader WebGL)" },
  { value: "hardware", label: "Hardware" },
];

function errorMessage(error: unknown): string {
  return error instanceof BrowserSettingsError
    ? error.message
    : "The request failed.";
}

function parseNumber(value: string, integer = true): number {
  const parsed = integer
    ? Number.parseInt(value, 10)
    : Number.parseFloat(value);
  return Number.isFinite(parsed) ? parsed : 0;
}

function parseExtraArgs(value: string): string[] {
  return value.split("\n").filter((argument) => argument.trim().length > 0);
}

function changedFields<T extends object>(baseline: T, edits: Partial<T> = {}) {
  const changed: Partial<T> = {};
  for (const key of Object.keys(edits) as (keyof T)[]) {
    if (JSON.stringify(edits[key]) !== JSON.stringify(baseline[key])) {
      changed[key] = edits[key];
    }
  }
  return Object.keys(changed).length ? changed : undefined;
}

interface NumberSettingProps {
  label: string;
  ariaLabel?: string;
  value: number;
  onChange: (value: number) => void;
  integer?: boolean;
}

function NumberSetting({
  ariaLabel,
  integer = true,
  label,
  onChange,
  value,
}: NumberSettingProps) {
  return (
    <SettingItem
      className="rf-enter"
      title={label}
      control={
        <FieldText
          className={styles.control}
          aria-label={ariaLabel ?? label}
          type="number"
          step={integer ? 1 : "any"}
          value={value.toString()}
          onChange={(nextValue) => onChange(parseNumber(nextValue, integer))}
        />
      }
    />
  );
}

interface ViewportSettingsProps {
  label: string;
  value: BrowserViewportSettings;
  onChange: (value: BrowserViewportSettings) => void;
}

function ViewportSettings({ label, onChange, value }: ViewportSettingsProps) {
  return (
    <SettingsGroup title={`Viewport — ${label}`}>
      <NumberSetting
        label="Width"
        ariaLabel={`${label} width`}
        value={value.width}
        onChange={(width) => onChange({ ...value, width })}
      />
      <NumberSetting
        label="Height"
        ariaLabel={`${label} height`}
        value={value.height}
        onChange={(height) => onChange({ ...value, height })}
      />
      <NumberSetting
        integer={false}
        label="Scale factor"
        ariaLabel={`${label} scale factor`}
        value={value.scale_factor}
        onChange={(scale_factor) => onChange({ ...value, scale_factor })}
      />
    </SettingsGroup>
  );
}

export const BrowserSettingsSection: React.FC = () => {
  const { data, error, isFetching } = useBrowserSettings();
  const endpoint = useAppSelector((state) =>
    resolveEngineBaseUrl(state.config),
  );
  const identity = useAppSelector((state) => state.eventBus.identity);
  const apiKey = useAppSelector((state) => state.config.apiKey);
  const requests = useMemo(
    () => browserSettingsRequests(endpoint, apiKey),
    [endpoint, apiKey],
  );

  if (isFetching && !data) {
    return <p className={styles.status}>Loading browser settings…</p>;
  }
  if (!data) {
    return (
      <p className={styles.error} role="alert">
        Could not load browser settings:{" "}
        {error?.message ?? "No settings received."}
      </p>
    );
  }
  return (
    <BrowserSettingsForm
      key={JSON.stringify([
        endpoint,
        identity?.instance_id,
        identity?.project_id,
      ])}
      data={data}
      requests={requests}
    />
  );
};

type PublicSettingsPatch = Omit<
  BrowserSettingsPatch,
  "launch" | "protected_launch_revision"
> & { launch?: Partial<PublicBrowserLaunch> };

function BrowserSettingsForm({
  data,
  requests,
}: {
  data: BrowserSettingsSnapshot;
  requests: ReturnType<typeof browserSettingsRequests>;
}) {
  const [edits, setEdits] = useState<PublicSettingsPatch>({});
  const [acknowledged, setAcknowledged] = useState<{
    source: BrowserSettingsSnapshot;
    edits: PublicSettingsPatch;
  }>();
  const [privateLaunch, setPrivateLaunch] = useState<{
    revision: string;
    launch: ProtectedBrowserLaunch;
    extraArgsText?: string;
    edits: Partial<ProtectedBrowserLaunch>;
  }>();
  const [revealError, setRevealError] = useState<string | null>(null);
  const [revealing, setRevealing] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saveError, setSaveError] = useState<string | null>(null);
  const revealRequest = useRef<AbortController | null>(null);
  const saveRequest = useRef<AbortController | null>(null);
  const revision = data.protected_launch_revision;

  useEffect(() => {
    setPrivateLaunch(undefined);
    setRevealError(null);
    setRevealing(false);
    return () => revealRequest.current?.abort();
  }, [revision, requests]);

  useEffect(() => {
    setSaving(false);
    return () => saveRequest.current?.abort();
  }, [requests]);

  const settled =
    acknowledged?.source === data ? acknowledged.edits : undefined;
  const baseline = {
    history_enabled: settled?.history_enabled ?? data.history_enabled ?? true,
    launch: { ...data.launch, ...settled?.launch },
    lifecycle: { ...data.lifecycle, ...settled?.lifecycle },
    viewport: {
      desktop: { ...data.viewport.desktop, ...settled?.viewport?.desktop },
      mobile: { ...data.viewport.mobile, ...settled?.viewport?.mobile },
      tablet: { ...data.viewport.tablet, ...settled?.viewport?.tablet },
    },
    timing: { ...data.timing, ...settled?.timing },
    capture: { ...data.capture, ...settled?.capture },
  };
  const draft = {
    history_enabled: edits.history_enabled ?? baseline.history_enabled,
    launch: { ...baseline.launch, ...edits.launch },
    lifecycle: { ...baseline.lifecycle, ...edits.lifecycle },
    viewport: {
      desktop: { ...baseline.viewport.desktop, ...edits.viewport?.desktop },
      mobile: { ...baseline.viewport.mobile, ...edits.viewport?.mobile },
      tablet: { ...baseline.viewport.tablet, ...edits.viewport?.tablet },
    },
    timing: { ...baseline.timing, ...edits.timing },
    capture: { ...baseline.capture, ...edits.capture },
  };
  const privateDraft =
    privateLaunch?.revision === revision ? privateLaunch : undefined;
  const privateChanges = privateDraft
    ? changedFields(privateDraft.launch, privateDraft.edits)
    : undefined;
  const desktop = changedFields(
    baseline.viewport.desktop,
    edits.viewport?.desktop,
  );
  const mobile = changedFields(
    baseline.viewport.mobile,
    edits.viewport?.mobile,
  );
  const tablet = changedFields(
    baseline.viewport.tablet,
    edits.viewport?.tablet,
  );
  const publicChanges: PublicSettingsPatch = {
    history_enabled:
      edits.history_enabled !== undefined &&
      edits.history_enabled !== baseline.history_enabled
        ? edits.history_enabled
        : undefined,
    launch: changedFields<PublicBrowserLaunch>(baseline.launch, edits.launch),
    lifecycle: changedFields(baseline.lifecycle, edits.lifecycle),
    viewport:
      desktop ?? mobile ?? tablet ? { desktop, mobile, tablet } : undefined,
    timing: changedFields(baseline.timing, edits.timing),
    capture: changedFields(baseline.capture, edits.capture),
  };
  const unchanged =
    !privateChanges &&
    publicChanges.history_enabled === undefined &&
    !Object.values(publicChanges).some(Boolean);

  const updateLaunch = <Key extends keyof PublicBrowserLaunch>(
    key: Key,
    value: PublicBrowserLaunch[Key],
  ) => {
    setEdits((current) => ({
      ...current,
      launch: { ...current.launch, [key]: value },
    }));
    setSaveError(null);
  };

  const updateLifecycle = <Key extends keyof BrowserLifecycleSettings>(
    key: Key,
    value: BrowserLifecycleSettings[Key],
  ) => {
    setEdits((current) => ({
      ...current,
      lifecycle: { ...current.lifecycle, [key]: value },
    }));
    setSaveError(null);
  };

  const updateViewport = (
    key: keyof BrowserViewportGroup,
    value: BrowserViewportSettings,
  ) => {
    setEdits((current) => ({
      ...current,
      viewport: {
        ...current.viewport,
        [key]: changedFields(baseline.viewport[key], value),
      },
    }));
    setSaveError(null);
  };

  const updateTiming = <Key extends keyof BrowserTimingSettings>(
    key: Key,
    value: BrowserTimingSettings[Key],
  ) => {
    setEdits((current) => ({
      ...current,
      timing: { ...current.timing, [key]: value },
    }));
    setSaveError(null);
  };

  const updateCapture = <Key extends keyof BrowserCaptureSettings>(
    key: Key,
    value: BrowserCaptureSettings[Key],
  ) => {
    setEdits((current) => ({
      ...current,
      capture: { ...current.capture, [key]: value },
    }));
    setSaveError(null);
  };

  const updatePrivate = <Key extends keyof ProtectedBrowserLaunch>(
    key: Key,
    value: ProtectedBrowserLaunch[Key],
    extraArgsText?: string,
  ) => {
    setPrivateLaunch(
      (current) =>
        current && {
          ...current,
          extraArgsText: extraArgsText ?? current.extraArgsText,
          edits: { ...current.edits, [key]: value },
        },
    );
    setSaveError(null);
  };

  const handleReveal = async () => {
    const request = new AbortController();
    revealRequest.current = request;
    setRevealError(null);
    setRevealing(true);
    try {
      const result = await requests.revealLaunch(request.signal);
      if (!request.signal.aborted) {
        if (result.revision === revision) {
          setPrivateLaunch({ ...result, edits: {} });
        } else {
          setRevealError("Settings changed. Reveal them again to edit.");
        }
      }
    } catch (requestError) {
      if (!request.signal.aborted) setRevealError(errorMessage(requestError));
    } finally {
      if (!request.signal.aborted) setRevealing(false);
    }
  };

  const handleSave = async () => {
    if (unchanged) return;
    const request = new AbortController();
    saveRequest.current = request;
    setSaveError(null);
    setSaving(true);
    try {
      await requests.save(
        privateDraft && privateChanges
          ? {
              ...publicChanges,
              launch: { ...publicChanges.launch, ...privateChanges },
              protected_launch_revision: privateDraft.revision,
            }
          : publicChanges,
        request.signal,
      );
      if (!request.signal.aborted) {
        setAcknowledged({
          source: data,
          edits: {
            history_enabled:
              publicChanges.history_enabled ?? settled?.history_enabled,
            launch: { ...settled?.launch, ...publicChanges.launch },
            lifecycle: { ...settled?.lifecycle, ...publicChanges.lifecycle },
            viewport: {
              desktop: { ...settled?.viewport?.desktop, ...desktop },
              mobile: { ...settled?.viewport?.mobile, ...mobile },
              tablet: { ...settled?.viewport?.tablet, ...tablet },
            },
            timing: { ...settled?.timing, ...publicChanges.timing },
            capture: { ...settled?.capture, ...publicChanges.capture },
          },
        });
        setEdits((current) => (current === edits ? {} : current));
        setPrivateLaunch(undefined);
      }
    } catch (requestError) {
      if (!request.signal.aborted) {
        setSaveError(errorMessage(requestError));
        if (
          requestError instanceof BrowserSettingsError &&
          requestError.status === 409
        ) {
          setPrivateLaunch(undefined);
        }
      }
    } finally {
      if (!request.signal.aborted) setSaving(false);
    }
  };

  return (
    <SettingsSection
      title="Browser"
      description="Configure browser launch, lifecycle, viewport, timing, and capture defaults."
      width="wide"
      actions={
        <Button
          variant="primary"
          loading={saving}
          disabled={saving || revealing || unchanged}
          onClick={() => void handleSave()}
        >
          Save
        </Button>
      }
    >
      <SettingsGroup title="Privacy">
        <SettingItem
          title="Save browsing history"
          description="Save visits for this project on the engine host."
        >
          <FieldSwitch
            aria-label="Save browsing history"
            checked={draft.history_enabled}
            onChange={(history_enabled) => {
              setEdits((current) => ({ ...current, history_enabled }));
              setSaveError(null);
            }}
          />
        </SettingItem>
      </SettingsGroup>
      <SettingsGroup title="Launch">
        <SettingItem title="Chrome path">
          <FieldText
            className={styles.control}
            aria-label="Chrome path"
            value={draft.launch.chrome_path}
            onChange={(value) => updateLaunch("chrome_path", value)}
          />
        </SettingItem>
        <SettingItem title="Headless">
          <FieldSwitch
            aria-label="Headless"
            checked={draft.launch.headless}
            onChange={(value) => updateLaunch("headless", value)}
          />
        </SettingItem>
        <SettingItem title="Chromium sandbox">
          <FieldSwitch
            aria-label="Chromium sandbox"
            checked={draft.launch.chromium_sandbox}
            onChange={(value) => updateLaunch("chromium_sandbox", value)}
          />
        </SettingItem>
        <SettingItem title="Ignore HTTPS errors">
          <FieldSwitch
            aria-label="Ignore HTTPS errors"
            checked={draft.launch.ignore_https_errors}
            onChange={(value) => updateLaunch("ignore_https_errors", value)}
          />
        </SettingItem>
        <SettingItem title="Mask passwords">
          <FieldSwitch
            aria-label="Mask passwords"
            checked={draft.launch.mask_passwords}
            onChange={(value) => updateLaunch("mask_passwords", value)}
          />
        </SettingItem>
        <SettingItem
          title="GPU"
          description="Disabled keeps Chrome's --disable-gpu (no WebGL). Software renders WebGL through SwiftShader; hardware uses the machine's GPU."
        >
          <FieldSelect
            aria-label="GPU"
            options={GPU_OPTIONS}
            value={draft.launch.gpu}
            onChange={(value) => updateLaunch("gpu", value as BrowserGpuMode)}
          />
        </SettingItem>
        <SettingItem title="Downloads directory">
          <FieldText
            className={styles.control}
            aria-label="Downloads directory"
            value={draft.launch.downloads_dir}
            onChange={(value) => updateLaunch("downloads_dir", value)}
          />
        </SettingItem>
        <SettingItem
          title="Private launch settings"
          description="Extra arguments and proxy settings may contain credentials and are hidden by default."
        >
          {privateDraft ? (
            <Button
              disabled={saving}
              onClick={() => setPrivateLaunch(undefined)}
            >
              Hide private settings
            </Button>
          ) : (
            <Button
              disabled={saving || revealing}
              loading={revealing}
              onClick={() => void handleReveal()}
            >
              Reveal private settings
            </Button>
          )}
        </SettingItem>
        {revealError && (
          <p className={styles.error} role="alert">
            Could not reveal private launch settings: {revealError}
          </p>
        )}
        {privateDraft && (
          <>
            <SettingItem
              title="Extra arguments"
              description="Enter one argument per line."
            >
              <TextArea
                className={styles.control}
                aria-label="Extra arguments"
                rows={3}
                disabled={saving}
                value={
                  privateDraft.extraArgsText ??
                  privateDraft.launch.extra_args.join("\n")
                }
                onChange={(event) => {
                  const value = event.target.value;
                  updatePrivate("extra_args", parseExtraArgs(value), value);
                }}
              />
            </SettingItem>
            <SettingItem title="Proxy server">
              <FieldText
                className={styles.control}
                aria-label="Proxy server"
                disabled={saving}
                value={
                  privateDraft.edits.proxy_server ??
                  privateDraft.launch.proxy_server
                }
                onChange={(value) => updatePrivate("proxy_server", value)}
              />
            </SettingItem>
            <SettingItem title="Proxy bypass">
              <FieldText
                className={styles.control}
                aria-label="Proxy bypass"
                disabled={saving}
                value={
                  privateDraft.edits.proxy_bypass ??
                  privateDraft.launch.proxy_bypass
                }
                onChange={(value) => updatePrivate("proxy_bypass", value)}
              />
            </SettingItem>
          </>
        )}
      </SettingsGroup>

      <SettingsGroup title="Lifecycle">
        <NumberSetting
          label="Idle timeout seconds"
          value={draft.lifecycle.idle_timeout_secs}
          onChange={(value) => updateLifecycle("idle_timeout_secs", value)}
        />
        <SettingItem title="Evict idle attached browsers">
          <FieldSwitch
            aria-label="Evict idle attached browsers"
            checked={draft.lifecycle.evict_idle_attached}
            onChange={(value) => updateLifecycle("evict_idle_attached", value)}
          />
        </SettingItem>
        <NumberSetting
          label="Monitor interval seconds"
          value={draft.lifecycle.monitor_interval_secs}
          onChange={(value) => updateLifecycle("monitor_interval_secs", value)}
        />
        <NumberSetting
          label="Relaunch settle milliseconds"
          value={draft.lifecycle.relaunch_settle_ms}
          onChange={(value) => updateLifecycle("relaunch_settle_ms", value)}
        />
      </SettingsGroup>

      <ViewportSettings
        label="Desktop"
        value={draft.viewport.desktop}
        onChange={(value) => updateViewport("desktop", value)}
      />
      <ViewportSettings
        label="Mobile"
        value={draft.viewport.mobile}
        onChange={(value) => updateViewport("mobile", value)}
      />
      <ViewportSettings
        label="Tablet"
        value={draft.viewport.tablet}
        onChange={(value) => updateViewport("tablet", value)}
      />

      <SettingsGroup title="Timing">
        <NumberSetting
          label="Default wait timeout milliseconds"
          value={draft.timing.default_wait_timeout_ms}
          onChange={(value) => updateTiming("default_wait_timeout_ms", value)}
        />
        <NumberSetting
          label="Maximum wait timeout milliseconds"
          value={draft.timing.max_wait_timeout_ms}
          onChange={(value) => updateTiming("max_wait_timeout_ms", value)}
        />
        <NumberSetting
          label="Default poll interval milliseconds"
          value={draft.timing.default_poll_interval_ms}
          onChange={(value) => updateTiming("default_poll_interval_ms", value)}
        />
      </SettingsGroup>

      <SettingsGroup title="Capture">
        <NumberSetting
          label="Default ARIA snapshot characters"
          value={draft.capture.default_aria_snapshot_chars}
          onChange={(value) =>
            updateCapture("default_aria_snapshot_chars", value)
          }
        />
        <NumberSetting
          label="Maximum ARIA snapshot characters"
          value={draft.capture.max_aria_snapshot_chars}
          onChange={(value) => updateCapture("max_aria_snapshot_chars", value)}
        />
        <NumberSetting
          label="Maximum DOM snapshot characters"
          value={draft.capture.max_dom_snapshot_chars}
          onChange={(value) => updateCapture("max_dom_snapshot_chars", value)}
        />
        <NumberSetting
          label="Maximum inline snapshot bytes"
          value={draft.capture.max_inline_snapshot_bytes}
          onChange={(value) =>
            updateCapture("max_inline_snapshot_bytes", value)
          }
        />
        <NumberSetting
          label="Maximum extracted links"
          value={draft.capture.max_extract_links}
          onChange={(value) => updateCapture("max_extract_links", value)}
        />
        <NumberSetting
          label="Maximum extracted table rows"
          value={draft.capture.max_extract_table_rows}
          onChange={(value) => updateCapture("max_extract_table_rows", value)}
        />
        <NumberSetting
          label="Default all texts"
          value={draft.capture.default_all_texts}
          onChange={(value) => updateCapture("default_all_texts", value)}
        />
        <NumberSetting
          label="Maximum inlined eval result characters"
          value={draft.capture.max_eval_result_chars}
          onChange={(value) => updateCapture("max_eval_result_chars", value)}
        />
        {saveError ? (
          <p className={styles.error} role="alert">
            Could not save browser settings: {saveError}
          </p>
        ) : null}
      </SettingsGroup>
    </SettingsSection>
  );
}
