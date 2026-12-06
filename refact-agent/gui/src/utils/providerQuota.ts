import type {
  ClaudeCodeExtraUsage,
  ClaudeCodeScopedUsageWindow,
  ClaudeCodeUsageData,
  ClaudeCodeUsageWindow,
  OpenAICodexCredits,
  OpenAICodexSpendControl,
  ProviderQuotaSnapshot,
  ProviderQuotaFact,
  ProviderQuotaWindow,
} from "../services/refact/providers";

const CLAUDE_USAGE_WINDOWS = [
  { key: "five_hour", label: "Current session" },
  { key: "seven_day", label: "Current week — all models" },
  { key: "seven_day_sonnet", label: "Current week — Sonnet" },
  { key: "seven_day_opus", label: "Current week — Opus" },
  { key: "seven_day_oauth_apps", label: "Current week — OAuth apps" },
  { key: "seven_day_cowork", label: "Current week — cowork" },
  { key: "seven_day_omelette", label: "Current week — Omelette" },
] as const;

export type ClaudeUsageWindowRow = {
  key: string;
  label: string;
  window: ClaudeCodeUsageWindow;
};

function isClaudeUsageWindow(window: unknown): window is ClaudeCodeUsageWindow {
  if (typeof window !== "object" || window === null) return false;
  const candidate = window as Partial<ClaudeCodeUsageWindow>;
  return (
    typeof candidate.percent_used === "number" &&
    Number.isFinite(candidate.percent_used)
  );
}

function isClaudeScopedUsageWindow(
  value: unknown,
): value is ClaudeCodeScopedUsageWindow {
  if (typeof value !== "object" || value === null) return false;
  const candidate = value as Partial<ClaudeCodeScopedUsageWindow>;
  return (
    typeof candidate.label === "string" &&
    (candidate.model_id == null || typeof candidate.model_id === "string") &&
    isClaudeUsageWindow(candidate.window)
  );
}

export function getClaudeUsageWindowRows(
  data: ClaudeCodeUsageData,
): ClaudeUsageWindowRow[] {
  const rows: ClaudeUsageWindowRow[] = [];
  const scopedIdentities = new Set<string>();

  const appendScopedWindows = () => {
    const scopedWindows = Array.isArray(data.scoped_windows)
      ? data.scoped_windows
      : [];
    for (const scoped of scopedWindows) {
      if (!isClaudeScopedUsageWindow(scoped)) continue;
      const label = scoped.label.trim();
      if (!label) continue;
      const modelId = scoped.model_id?.trim();
      const identity = (modelId ? modelId : label).toLocaleLowerCase();
      if (scopedIdentities.has(identity)) continue;
      scopedIdentities.add(identity);
      rows.push({
        key: `scoped:${identity}`,
        label: `Current week — ${label}`,
        window: scoped.window,
      });
    }
  };

  for (const { key, label } of CLAUDE_USAGE_WINDOWS) {
    const window = data[key];
    if (isClaudeUsageWindow(window)) {
      rows.push({ key, label, window });
    }
    if (key === "seven_day") appendScopedWindows();
  }

  return rows;
}

export function clampPercent(value: number): number {
  return Math.max(0, Math.min(value, 100));
}

export function remainingFractionToUsedPercent(
  remainingFraction: number | null | undefined,
): number | null {
  if (
    typeof remainingFraction !== "number" ||
    !Number.isFinite(remainingFraction)
  ) {
    return null;
  }
  return clampPercent((1 - Math.max(0, Math.min(remainingFraction, 1))) * 100);
}

export function formatRemainingFractionMeta(
  remainingFraction: number | null | undefined,
  description?: string | null,
  reset?: string | null,
): string {
  const usedPercent = remainingFractionToUsedPercent(remainingFraction);
  return (
    formatQuotaMeta([
      usedPercent === null
        ? "Usage unavailable"
        : formatUsagePercent(usedPercent),
      description,
      reset,
    ]) || "Usage unavailable"
  );
}

export function remainingCountToUsedPercent(
  remaining: number | null | undefined,
  limit: number | null | undefined,
): number | null {
  if (
    typeof remaining !== "number" ||
    !Number.isFinite(remaining) ||
    typeof limit !== "number" ||
    !Number.isFinite(limit) ||
    limit <= 0
  ) {
    return null;
  }
  return clampPercent((1 - Math.max(0, remaining) / limit) * 100);
}

export function formatResetAt(
  resetAt: string | null | undefined,
): string | null {
  if (!resetAt) return null;
  const trimmed = resetAt.trim();
  if (!trimmed) return null;
  const date = new Date(resetAt);
  if (Number.isNaN(date.getTime())) {
    return /^resets?\b/i.test(trimmed) ? trimmed : `Resets ${trimmed}`;
  }
  return `Resets ${date.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  })}`;
}

export function formatQuotaMoment(
  moment: string | null | undefined,
): string | null {
  if (!moment) return null;
  const trimmed = moment.trim();
  if (!trimmed) return null;
  const date = new Date(trimmed);
  if (Number.isNaN(date.getTime())) return trimmed;
  return date.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export function formatClaudeLimitName(limit: string): string {
  const known = CLAUDE_USAGE_WINDOWS.find((window) => window.key === limit);
  if (known) return known.label;
  if (limit === "seven_day_overage_included") {
    return "Current week — including extra usage";
  }
  return limit.replace(/_/g, " ");
}

export function formatLimitWindowSeconds(
  seconds: number | null | undefined,
): string | null {
  if (
    typeof seconds !== "number" ||
    !Number.isFinite(seconds) ||
    seconds <= 0
  ) {
    return null;
  }

  if (seconds % 86_400 === 0) {
    const days = seconds / 86_400;
    return days === 1 ? "1 day" : `${days} days`;
  }

  if (seconds % 3_600 === 0) {
    const hours = seconds / 3_600;
    return hours === 1 ? "1 hour" : `${hours} hours`;
  }

  if (seconds % 60 === 0) {
    const minutes = seconds / 60;
    return minutes === 1 ? "1 minute" : `${minutes} minutes`;
  }

  return seconds === 1 ? "1 second" : `${seconds} seconds`;
}

const RESET_UNITS: readonly (readonly [number, string])[] = [
  [86_400, "d"],
  [3_600, "h"],
  [60, "m"],
];

function formatApproxDuration(seconds: number): string {
  const parts: string[] = [];
  let rest = Math.round(seconds);
  for (const [size, label] of RESET_UNITS) {
    if (rest >= size) {
      parts.push(`${Math.floor(rest / size)}${label}`);
      rest %= size;
    }
    if (parts.length === 2) break;
  }
  return parts.join(" ");
}

export function formatResetAfterSeconds(
  seconds: number | null | undefined,
): string | null {
  const exact = formatLimitWindowSeconds(seconds);
  if (!exact || typeof seconds !== "number") return null;
  const duration =
    seconds < 3_600 || seconds % 60 === 0
      ? exact
      : formatApproxDuration(seconds);
  return `Resets in ${duration}`;
}

export function formatUsagePercent(value: number): string {
  return `${Math.round(clampPercent(value))}% used`;
}

export function quotaUnavailableText(snapshot: ProviderQuotaSnapshot): string {
  if (snapshot.reason === "refresh_failed") {
    return snapshot.available
      ? "Refresh failed. Showing the last reported quota."
      : "Could not refresh quota.";
  }
  if (snapshot.reason === "unsupported") {
    return "Refact does not currently read quotas for this provider.";
  }
  if (snapshot.base_provider === "xai_oauth") {
    return "No recent rate-limit headers. Refact reads them from normal xAI requests when the provider includes them.";
  }
  if (snapshot.reason === "not_observed") {
    return "No quota data yet. Refresh to check the provider.";
  }
  return "The provider did not report quota data for this configuration.";
}

export function quotaWindowInactive(window: ProviderQuotaWindow): boolean {
  return window.status?.toLowerCase() === "inactive";
}

export function quotaWindowBlocked(window: ProviderQuotaWindow): boolean {
  return /^(blocked|limit reached|rate-limited|exhausted|over budget|over_budget)$/i.test(
    window.status ?? "",
  );
}

export function quotaObservedIsStale(
  snapshot: ProviderQuotaSnapshot,
  now = Date.now(),
): boolean {
  return snapshot.stale || Date.parse(snapshot.stale_after ?? "") <= now;
}

export function reportedQuotaFacts(facts: ProviderQuotaFact[]) {
  return facts.filter(
    (fact) =>
      fact.value != null &&
      (typeof fact.value !== "string" || fact.value.trim() !== ""),
  );
}

export function reportedQuotaWindows(windows: ProviderQuotaWindow[]) {
  return windows.filter(
    (window) =>
      window.used_percent != null ||
      window.used != null ||
      window.remaining != null ||
      window.limit != null ||
      Boolean(window.status) ||
      Boolean(window.reset_at) ||
      window.reset_after_seconds != null,
  );
}

export function formatQuotaWindowValue(
  window: ProviderQuotaWindow,
  formatAmountOverride?: (value: number) => string,
): string {
  const amount = (number: number): string => {
    if (formatAmountOverride) return formatAmountOverride(number);
    const formatted = number.toLocaleString(undefined, {
      maximumFractionDigits: 2,
    });
    return window.unit ? `${formatted} ${window.unit}` : formatted;
  };
  if (window.used != null && window.limit != null && formatAmountOverride) {
    return `${amount(window.used)} / ${amount(window.limit)}`;
  }
  if (window.remaining != null) {
    return window.limit == null
      ? `${amount(window.remaining)} remaining`
      : `${amount(window.remaining)} of ${amount(window.limit)} remaining`;
  }
  if (window.used != null) {
    return window.limit == null
      ? `${amount(window.used)} used`
      : `${amount(window.used)} of ${amount(window.limit)} used`;
  }
  if (window.used_percent != null)
    return formatUsagePercent(window.used_percent);
  if (window.limit != null) return `${amount(window.limit)} limit`;
  return window.status ?? "";
}

export function formatQuotaMeta(parts: (string | null | undefined)[]): string {
  return parts.filter((part): part is string => Boolean(part)).join(" · ");
}

function formatCreditAmount(value: number): string {
  return value.toLocaleString(undefined, {
    maximumFractionDigits: 2,
  });
}

export function formatCurrencyAmount(
  value: number,
  currency: string | null | undefined,
): string {
  if (!currency) return formatCreditAmount(value);
  try {
    return new Intl.NumberFormat(undefined, {
      style: "currency",
      currency,
      maximumFractionDigits: 2,
    }).format(value);
  } catch {
    return `${formatCreditAmount(value)} ${currency}`;
  }
}

export function formatWindowLabel(
  fallback: string,
  seconds: number | null | undefined,
): string {
  const duration = formatLimitWindowSeconds(seconds);
  return duration ? `${duration} window` : fallback;
}

export function formatNullableBool(
  value: boolean | null | undefined,
  trueLabel = "yes",
  falseLabel = "no",
  nullLabel = "not reported",
): string {
  if (value === true) return trueLabel;
  if (value === false) return falseLabel;
  return nullLabel;
}

export function formatNumberPair(
  values: number[] | null | undefined,
): string | null {
  if (!values || values.length === 0) return null;
  return values.map(formatCreditAmount).join(" / ");
}

export function formatCodexCreditsSummary(credits: OpenAICodexCredits): string {
  if (credits.unlimited) return "Unlimited";
  if (credits.balance == null) return "Balance not reported";
  if (credits.has_credits) {
    return `${formatCreditAmount(credits.balance)} remaining`;
  }
  return `${formatCreditAmount(credits.balance)} balance · no credits`;
}

export function formatCodexCreditsDetails(
  credits: OpenAICodexCredits,
): string | null {
  const details = [
    typeof credits.granted === "number"
      ? `${formatCreditAmount(credits.granted)} granted`
      : null,
    typeof credits.used === "number"
      ? `${formatCreditAmount(credits.used)} used`
      : null,
    typeof credits.overage_limit_reached === "boolean"
      ? `overage ${credits.overage_limit_reached ? "reached" : "not reached"}`
      : null,
    formatNumberPair(credits.approx_cloud_messages)
      ? `cloud approx ${formatNumberPair(credits.approx_cloud_messages)}`
      : null,
    formatNumberPair(credits.approx_local_messages)
      ? `local approx ${formatNumberPair(credits.approx_local_messages)}`
      : null,
    formatResetAt(credits.reset_at),
  ];
  return formatQuotaMeta(details) || null;
}

export function formatClaudeExtraUsage(
  extraUsage: ClaudeCodeExtraUsage,
): string {
  const spent =
    typeof extraUsage.used_credits === "number"
      ? `${formatCurrencyAmount(
          extraUsage.used_credits,
          extraUsage.currency,
        )} spent`
      : "spent not reported";
  const limit =
    typeof extraUsage.monthly_limit === "number"
      ? `${formatCurrencyAmount(
          extraUsage.monthly_limit,
          extraUsage.currency,
        )} limit`
      : extraUsage.is_enabled
        ? "unlimited"
        : "limit not reported";

  return formatQuotaMeta([
    extraUsage.is_enabled ? "enabled" : "disabled",
    extraUsage.disabled_reason ?? null,
    spent,
    limit,
    typeof extraUsage.utilization === "number"
      ? formatUsagePercent(extraUsage.utilization)
      : null,
  ]);
}

export function formatCodexSpendControl(
  spendControl: OpenAICodexSpendControl,
): string {
  return formatQuotaMeta([
    `reached ${formatNullableBool(spendControl.reached)}`,
    typeof spendControl.individual_limit === "number"
      ? `individual limit ${formatCreditAmount(spendControl.individual_limit)}`
      : "individual limit not reported",
  ]);
}
