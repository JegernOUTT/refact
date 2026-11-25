import { isObjectLike } from "../../utils/isObjectLike";
import { useBusProjection } from "./eventBus/store";

export type BrowserGpuMode = "disabled" | "software" | "hardware";

export interface BrowserLaunchSettings {
  chrome_path: string;
  headless: boolean;
  chromium_sandbox: boolean;
  ignore_https_errors: boolean;
  mask_passwords: boolean;
  extra_args: string[];
  downloads_dir: string;
  proxy_server: string;
  proxy_bypass: string;
  gpu: BrowserGpuMode;
}

export interface BrowserLifecycleSettings {
  idle_timeout_secs: number;
  evict_idle_attached: boolean;
  monitor_interval_secs: number;
  relaunch_settle_ms: number;
}

export interface BrowserViewportSettings {
  width: number;
  height: number;
  scale_factor: number;
}

export interface BrowserViewportGroup {
  desktop: BrowserViewportSettings;
  mobile: BrowserViewportSettings;
  tablet: BrowserViewportSettings;
}

export interface BrowserTimingSettings {
  default_wait_timeout_ms: number;
  max_wait_timeout_ms: number;
  default_poll_interval_ms: number;
}

export interface BrowserCaptureSettings {
  default_aria_snapshot_chars: number;
  max_aria_snapshot_chars: number;
  max_dom_snapshot_chars: number;
  max_inline_snapshot_bytes: number;
  max_extract_links: number;
  max_extract_table_rows: number;
  default_all_texts: number;
  max_eval_result_chars: number;
}

export interface BrowserSettings {
  history_enabled?: boolean;
  launch: BrowserLaunchSettings;
  lifecycle: BrowserLifecycleSettings;
  viewport: BrowserViewportGroup;
  timing: BrowserTimingSettings;
  capture: BrowserCaptureSettings;
}

export type ProtectedBrowserLaunch = Pick<
  BrowserLaunchSettings,
  "extra_args" | "proxy_server" | "proxy_bypass"
>;
export type PublicBrowserLaunch = Omit<
  BrowserLaunchSettings,
  keyof ProtectedBrowserLaunch
>;

export type BrowserSettingsPatch = {
  history_enabled?: boolean;
  launch?: Partial<BrowserLaunchSettings>;
  lifecycle?: Partial<BrowserLifecycleSettings>;
  viewport?: {
    [K in keyof BrowserViewportGroup]?: Partial<BrowserViewportSettings>;
  };
  timing?: Partial<BrowserTimingSettings>;
  capture?: Partial<BrowserCaptureSettings>;
  protected_launch_revision?: string;
};

type ProtectedLaunchRead = { revision: string; launch: ProtectedBrowserLaunch };
export type BrowserSettingsSnapshot = BrowserSettings & {
  protected_launch_revision: string;
};

export const browserSettingsInterest = { topic: "settings.browser" } as const;

export function useBrowserSettings() {
  return useBusProjection<BrowserSettingsSnapshot>(browserSettingsInterest);
}

export class BrowserSettingsError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

export function browserSettingsRequests(
  engineBaseUrl: string,
  apiKey?: string | null,
) {
  async function post(suffix: string, signal: AbortSignal, body?: object) {
    const daemonPrefix: unknown = Reflect.get(
      window,
      "__REFACT_DAEMON_PROJECT_API_PREFIX__",
    );
    const prefix =
      !engineBaseUrl &&
      typeof daemonPrefix === "string" &&
      /^\/p\/[A-Za-z0-9_-]+$/.test(daemonPrefix)
        ? daemonPrefix
        : engineBaseUrl;
    const url = new URL(
      `${prefix}/v1/browser-settings${suffix}`,
      window.location.origin,
    );
    const projectProxy =
      url.origin === window.location.origin &&
      /^\/p\/[A-Za-z0-9_-]+\/v1\//.test(url.pathname);
    const headers = new Headers({ "Content-Type": "application/json" });
    if (apiKey && !projectProxy) {
      headers.set("Authorization", `Bearer ${apiKey}`);
    }
    const response = await fetch(url, {
      method: "POST",
      signal,
      credentials: "same-origin",
      cache: "no-store",
      redirect: "error",
      headers,
      body: JSON.stringify(body ?? {}),
    });
    if (!response.ok) {
      let message = `Request failed (HTTP ${response.status}).`;
      if (response.status === 400) {
        const error: unknown = await response.json().catch(() => null);
        if (isObjectLike(error) && typeof error.detail === "string") {
          message = error.detail;
        }
      } else if (response.status === 409) {
        message = "Private launch settings changed. Reveal them again to edit.";
      } else if (response.status === 503) {
        message = "Browser settings are temporarily unavailable. Try again.";
      }
      throw new BrowserSettingsError(response.status, message);
    }
    return response;
  }

  return {
    async revealLaunch(signal: AbortSignal): Promise<ProtectedLaunchRead> {
      const response = await post("/reveal-launch", signal);
      const value: unknown = await response.json();
      if (!isObjectLike(value) || typeof value.revision !== "string") {
        throw new Error("Invalid private launch settings response.");
      }
      const { revision, launch } = value;
      if (
        !isObjectLike(launch) ||
        !Array.isArray(launch.extra_args) ||
        !launch.extra_args.every((arg: unknown) => typeof arg === "string") ||
        typeof launch.proxy_server !== "string" ||
        typeof launch.proxy_bypass !== "string"
      ) {
        throw new Error("Invalid private launch settings response.");
      }
      return {
        revision,
        launch: {
          extra_args: launch.extra_args,
          proxy_server: launch.proxy_server,
          proxy_bypass: launch.proxy_bypass,
        },
      };
    },
    async save(settings: BrowserSettingsPatch, signal: AbortSignal) {
      await post("", signal, settings);
    },
  };
}
