import { type ReactNode, useEffect, useId, useState } from "react";
import {
  Check,
  Copy,
  Download,
  QrCode as QrIcon,
  RefreshCw,
} from "lucide-react";

import { visibleText } from "../../components/ChatContent/ToolCard/safeText";
import { projectBrowserUrl } from "../../components/ConnectionStatus/engineUrl";
import {
  Badge,
  Button,
  FieldError,
  FieldSwitch,
  LoadingState,
  SettingItem,
  Surface,
} from "../../components/ui";
import { useAppDispatch, useAppSelector, useConfig } from "../../hooks";
import { updateConfig } from "../Config/configSlice";
import { QrCode } from "../DaemonDashboard/Settings/QrCode";
import { useAccountNavigation } from "../Users/AccountNavigation";
import { SettingsGroup } from "./SettingsSection";
import {
  isLocalBrowser,
  type NetworkStatus,
  useNetworkAccess,
} from "./useNetworkAccess";
import styles from "./NetworkAccess.module.css";

type NetworkProps = {
  legacy?: ReactNode;
  disabled?: boolean;
  children?: (status: NetworkStatus, busy: boolean) => ReactNode;
};

type Network = ReturnType<typeof useNetworkAccess>;
type Pending = NetworkStatus["pending"][number];

function HostOnly() {
  return (
    <SettingsGroup title="Network access">
      <SettingItem
        title="Manage on the host"
        description="Open Refact on the host computer using localhost or its loopback address. Only the local owner can change network access or pair devices."
      />
    </SettingsGroup>
  );
}

export function NetworkAccess(props: NetworkProps) {
  const config = useConfig();
  const { manageHostRuntime } = useAccountNavigation(config.host);
  const instance = useAppSelector(
    (state) => state.eventBus.identity?.instance_id,
  );
  if (config.host !== "web" || !manageHostRuntime) return null;
  if (!isLocalBrowser()) return <HostOnly />;
  if (!config.engineServed || config.dev) return <>{props.legacy}</>;
  return <LocalNetwork key={instance} {...props} />;
}

function LocalNetwork({ legacy, disabled, children }: NetworkProps) {
  const network = useNetworkAccess();
  const { status, busy, error, refresh } = network;
  const dispatch = useAppDispatch();
  const { browserUrl } = useConfig();
  const address =
    typeof status === "object"
      ? status.enabled
        ? status.url
        : status.local_url
      : undefined;
  useEffect(() => {
    if (!address) return;
    const url = projectBrowserUrl(address);
    if (url !== browserUrl) dispatch(updateConfig({ browserUrl: url }));
  }, [address, browserUrl, dispatch]);

  if (status === "denied") return <HostOnly />;
  if (status === "legacy") return <>{legacy}</>;
  if (!status && !error) {
    return <LoadingState kind="skeleton" label="Loading network access" />;
  }
  const blocked = !!busy || !!disabled;
  return (
    <>
      <SettingsGroup title="Network access">
        <Surface className={styles.panel} variant="glass" aria-busy={!!busy}>
          <div className={styles.header}>
            {status && !error ? (
              <span className={styles.row} role="status">
                <Badge tone={status.remote ? "success" : "muted"}>
                  {status.remote ? "Remote access on" : "Local only"}
                </Badge>
                {status.kind === "daemon"
                  ? "All daemon projects"
                  : "This server"}
                {" · Changes apply immediately"}
              </span>
            ) : (
              <FieldError>{error}</FieldError>
            )}
            <Button
              size="sm"
              variant="ghost"
              aria-label="Refresh network access"
              leftIcon={RefreshCw}
              disabled={blocked}
              loading={busy === "refresh"}
              onClick={refresh}
            >
              Refresh
            </Button>
          </div>
          {status && window.location.protocol === "https:" && (
            <p className={styles.note}>
              {status.enabled
                ? "Turning off HTTPS disconnects this tab."
                : "HTTPS is off."}{" "}
              Open{" "}
              <a href={status.local_url} target="_blank" rel="noreferrer">
                {status.local_url}
              </a>{" "}
              on the host to keep managing access.
            </p>
          )}
          {status && !error && (
            <Controls network={network} status={status} disabled={blocked} />
          )}
        </Surface>
      </SettingsGroup>
      {status && !error && children?.(status, blocked)}
    </>
  );
}

function CopyValue({
  value,
  label,
  expires,
}: {
  value: string;
  label: string;
  expires?: number;
}) {
  const [phase, setPhase] = useState<"copying" | "copied" | "failed">();
  async function copy() {
    if (expires !== undefined && Date.now() >= expires) return;
    setPhase("copying");
    try {
      await navigator.clipboard.writeText(value);
      setPhase("copied");
    } catch {
      setPhase("failed");
    }
  }
  return (
    <>
      <Button
        size="sm"
        variant="soft"
        leftIcon={phase === "copied" ? Check : Copy}
        loading={phase === "copying"}
        disabled={phase === "copying"}
        onClick={() => void copy()}
      >
        {label}
      </Button>
      {phase === "copied" && (
        <span className={styles.note} role="status">
          Copied
        </span>
      )}
      {phase === "failed" && (
        <FieldError>
          Copy failed. Select the text and copy it manually.
        </FieldError>
      )}
    </>
  );
}

function PendingDevice({
  device,
  disabled,
  change,
}: {
  device: Pending;
  disabled: boolean;
  change: Network["change"];
}) {
  const [matches, setMatches] = useState(false);
  const warningId = useId();
  const { name, id, code, expires_at_ms } = device;
  function decide(approve: boolean) {
    if (Date.now() >= expires_at_ms) return;
    change(
      approve ? { action: "approve", id, code } : { action: "reject", id },
    );
  }
  return (
    <div
      role="group"
      aria-label={`Pair ${visibleText(name)}`}
      className={styles.request}
    >
      <div className={styles.row}>
        <strong>
          <bdi>{visibleText(name)}</bdi>
        </strong>
        <code className={styles.code}>{code}</code>
        <span className={styles.note}>
          Expires {new Date(expires_at_ms).toLocaleTimeString()}
        </span>
      </div>
      <p id={warningId} className={styles.note}>
        Approval grants full owner access, including files and tools that run
        commands on this host. Reject unexpected requests.
      </p>
      <label className={styles.confirm}>
        <input
          type="checkbox"
          aria-describedby={warningId}
          checked={matches}
          disabled={disabled}
          onChange={(event) => setMatches(event.currentTarget.checked)}
        />
        I verified that the code matches on my device.
      </label>
      <div className={styles.row}>
        <Button
          variant="primary"
          aria-describedby={warningId}
          disabled={disabled || !matches}
          onClick={() => decide(true)}
        >
          Approve
        </Button>
        <Button
          variant="soft"
          disabled={disabled}
          onClick={() => decide(false)}
        >
          Reject
        </Button>
      </div>
    </div>
  );
}

function PairedDevice({
  device,
  disabled,
  change,
}: {
  device: NetworkStatus["devices"][number];
  disabled: boolean;
  change: Network["change"];
}) {
  const [confirm, setConfirm] = useState(false);
  const name = visibleText(device.name);
  const lastSeen = device.last_seen_ms;
  return (
    <div className={styles.header} role="group" aria-label={name}>
      <div>
        <strong>
          <bdi>{name}</bdi>
        </strong>
        <p className={styles.note}>
          Paired {new Date(device.paired_at_ms).toLocaleString()} ·{" "}
          {lastSeen === null
            ? "Not yet used"
            : `Last seen ${new Date(lastSeen).toLocaleString()}`}
        </p>
      </div>
      {confirm ? (
        <div className={styles.row}>
          <Button
            size="sm"
            variant="danger"
            disabled={disabled}
            onClick={() => change({ action: "revoke", id: device.id })}
          >
            Confirm revoke
          </Button>
          <Button size="sm" variant="ghost" onClick={() => setConfirm(false)}>
            Cancel
          </Button>
        </div>
      ) : (
        <Button
          size="sm"
          variant="outline"
          aria-label={`Revoke ${name}`}
          disabled={disabled}
          onClick={() => setConfirm(true)}
        >
          Revoke
        </Button>
      )}
    </div>
  );
}

function Controls({
  network,
  status,
  disabled,
}: {
  network: Network;
  status: NetworkStatus;
  disabled: boolean;
}) {
  const { enabled, remote, mdns, url, ca_url, fingerprint, pending, devices } =
    status;
  const { invitation, change, hide, busy, expired } = network;
  const [qrUrl, setQrUrl] = useState<string>();
  function configure(https: boolean, lan: boolean, advertise: boolean) {
    change({
      action: "configure",
      enabled: https,
      remote: https && lan,
      mdns: https && lan && advertise,
    });
  }
  return (
    <>
      <SettingItem
        title="HTTPS"
        description="Encrypt browser connections. Turning this off also disables remote access and discovery."
        saveStatus={busy === "configure" ? "saving" : "idle"}
      >
        <FieldSwitch
          aria-label="HTTPS"
          checked={enabled}
          disabled={disabled}
          onChange={(value) => configure(value, remote, mdns)}
        />
      </SettingItem>
      <SettingItem
        title="Remote access"
        description="Allow other devices to connect over HTTPS. This turns on mDNS discovery too. Turn remote access off for local-only use."
      >
        <FieldSwitch
          aria-label="Remote access"
          checked={remote}
          disabled={disabled || !enabled}
          onChange={(value) => configure(enabled, value, value)}
        />
      </SettingItem>
      <SettingItem
        title="mDNS discovery"
        description="Advertise this host on the local network. Requires remote access."
        saveStatus={busy === "discovery" ? "saving" : "idle"}
      >
        <FieldSwitch
          aria-label="mDNS discovery"
          checked={mdns}
          disabled={disabled || !remote}
          onChange={(value) => change({ action: "discovery", mdns: value })}
        />
      </SettingItem>
      {network.discoveryFailed && (
        <FieldError>
          Remote HTTPS access is on, but mDNS discovery could not start. Try
          turning on mDNS discovery again.
        </FieldError>
      )}
      {enabled && url && (
        <div className={styles.row}>
          <a href={url} target="_blank" rel="noreferrer">
            {url}
          </a>
          <CopyValue key={url} label="Copy HTTPS link" value={url} />
          {remote && !invitation && (
            <Button
              size="sm"
              variant="soft"
              leftIcon={QrIcon}
              aria-expanded={qrUrl === url}
              onClick={() => setQrUrl(qrUrl === url ? undefined : url)}
            >
              {qrUrl === url ? "Hide link QR code" : "Show link QR code"}
            </Button>
          )}
          {remote && !invitation && qrUrl === url && (
            <QrCode url={url} label="HTTPS link QR code" />
          )}
          {status.expires_at_ms !== null && (
            <span className={styles.note}>
              Server certificate expires{" "}
              {new Date(status.expires_at_ms).toLocaleDateString()}
            </span>
          )}
        </div>
      )}
      {enabled && ca_url && fingerprint && (
        <SettingItem
          layout="stack"
          title={remote ? "1. Trust this host" : "Trust this host"}
          description="Download the public CA here and transfer it to a trusted device. Before installing it as a trusted root, compare its full SHA-256 fingerprint with this one over a trusted channel. Never bypass a certificate warning."
        >
          <code className={styles.fingerprint}>{fingerprint}</code>
          <div className={styles.row}>
            <Button asChild size="sm" variant="soft" leftIcon={Download}>
              <a href={ca_url} download rel="noreferrer" target="_blank">
                Download public CA
              </a>
            </Button>
            <CopyValue
              key={fingerprint}
              label="Copy fingerprint"
              value={fingerprint}
            />
          </div>
        </SettingItem>
      )}
      {enabled && remote && (
        <>
          {pending.length > 0 ? (
            <SettingItem
              layout="stack"
              title="Confirm pairing"
              aria-live="polite"
              description="Compare the codes on both screens. The device name alone is not proof."
            >
              {pending.map((device) => (
                <PendingDevice
                  key={`${device.id}:${device.code}:${device.expires_at_ms}`}
                  device={device}
                  disabled={disabled}
                  change={change}
                />
              ))}
            </SettingItem>
          ) : url && ca_url && fingerprint ? (
            <SettingItem
              layout="stack"
              title="2. Pair a device"
              description="Once the device trusts the CA, scan the QR code or open the private link there. Confirm the matching code here to grant full owner access, including tools."
            >
              {invitation ? (
                <div className={styles.invitation}>
                  <QrCode
                    url={invitation.url}
                    label="Private pairing QR code"
                  />
                  <div className={styles.link}>
                    <span role="status">
                      Single use · Expires{" "}
                      {new Date(invitation.expires_at_ms).toLocaleTimeString()}
                    </span>
                    <input
                      aria-label="Private pairing link"
                      readOnly
                      autoComplete="off"
                      spellCheck={false}
                      value={invitation.url}
                      onFocus={(event) => event.currentTarget.select()}
                    />
                    <div className={styles.row}>
                      <CopyValue
                        label="Copy pairing link"
                        value={invitation.url}
                        expires={invitation.expires_at_ms}
                      />
                      <Button variant="ghost" size="sm" onClick={hide}>
                        Hide invitation
                      </Button>
                    </div>
                    <span className={styles.note}>
                      Keep this link private. Hiding it does not cancel it.
                    </span>
                  </div>
                </div>
              ) : (
                <div className={styles.row}>
                  {expired && (
                    <span role="status" className={styles.note}>
                      Invitation expired.
                    </span>
                  )}
                  <Button
                    variant="primary"
                    leftIcon={QrIcon}
                    disabled={disabled}
                    loading={busy === "pair"}
                    onClick={() => change({ action: "pair" })}
                  >
                    Create pairing link
                  </Button>
                </div>
              )}
            </SettingItem>
          ) : (
            <FieldError>
              Pairing needs a valid HTTPS address, public CA and fingerprint.
              Refresh network access.
            </FieldError>
          )}
        </>
      )}
      {(remote || devices.length > 0) && (
        <SettingItem
          layout="stack"
          title="Paired devices"
          description={
            devices.length
              ? "Revoked devices must pair again."
              : "No devices paired."
          }
        >
          {devices.map((device) => (
            <PairedDevice
              key={device.id}
              device={device}
              disabled={disabled}
              change={change}
            />
          ))}
        </SettingItem>
      )}
    </>
  );
}
