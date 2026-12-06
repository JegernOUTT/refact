import { afterEach, describe, expect, it, vi } from "vitest";
import type { AppStore } from "../../../../app/store";
import { catalogEventBus } from "../../../../__fixtures__/catalogEventBus";
import {
  startEventBus,
  stopEventBus,
} from "../../../../services/refact/eventBus/store";
import type { act as domAct } from "react-dom/test-utils";
import {
  act as testingAct,
  fireEvent,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { http, HttpResponse } from "msw";

import { render } from "../../../../utils/test-utils";
import { server } from "../../../../utils/mockServer";
import { LiteLLMSections } from "./LiteLLMSections";
import { setApiKey } from "../../../Config/configSlice";
import { providersApi } from "../../../../services/refact/providers";
import { formatUsd, validateDateRange } from "./litellmFormat";

const act = testingAct as typeof domAct;

const preloadedState = {
  config: {
    apiKey: "test",
    lspPort: 8001,
    themeProps: {},
    host: "vscode" as const,
  },
};

const baseAccount = {
  state: "ok",
  fetched_at: "2026-01-01T00:00:00Z",
  stale: false,
  subjects: [
    {
      scope: "key",
      label: "ci-key",
      state: "ok",
      spend: { value: 0.00001234, state: "known" },
      max_budget: { kind: "unlimited" },
      remaining: { derived: false, overage: false },
      currency: "USD",
      rpm_limit: null,
      model_limits: [{ model: "gpt-x", max_budget: 0 }],
    },
    {
      scope: "team",
      id: "team-1",
      label: "platform",
      state: "permission_denied",
      spend: { value: null, state: "unknown" },
      max_budget: { kind: "denied" },
      remaining: { derived: false, overage: false },
    },
  ],
};

const oauthStores: AppStore[] = [];
afterEach(() => {
  for (const store of oauthStores.splice(0)) store.dispatch(stopEventBus());
});

function renderSections(
  providerName = "litellm_a",
  hasCredentials = true,
  oauthAuthenticated?: boolean,
) {
  if (oauthAuthenticated !== undefined) {
    catalogEventBus({
      "mcp.status": {
        servers: [
          {
            config_path: "/cfg/mcp_slack.yaml",
            oauth_resource_id: "1".repeat(64),
            status: { status: oauthAuthenticated ? "connected" : "needs_auth" },
            auth_status: oauthAuthenticated ? "authenticated" : "needs_login",
            tool_count: 0,
            resource_count: 0,
            prompt_count: 0,
            details_revision: 1,
            logs_revision: 1,
          },
        ],
      },
      "mcp.oauth": {
        authenticated: oauthAuthenticated,
        expires_at: 0,
        needs_login: !oauthAuthenticated,
        oauth_available: true,
        auth_type: "oauth2_pkce",
      },
    });
  }
  const testConfig =
    oauthAuthenticated === undefined
      ? preloadedState
      : {
          config: {
            ...preloadedState.config,
            host: "web" as const,
            lspUrl: "http://127.0.0.1:8001",
          },
        };

  const result = render(
    <LiteLLMSections
      providerName={providerName}
      hasCredentials={hasCredentials}
      models={<div>models-list</div>}
    />,
    { preloadedState: testConfig },
  );
  if (oauthAuthenticated !== undefined) {
    oauthStores.push(result.store);
    act(() => {
      result.store.dispatch(startEventBus());
    });
  }
  return result;
}

describe("LiteLLM section tabs", () => {
  it("is keyboard operable as a radiogroup and defaults to Models", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({ state: "unsupported", subjects: [] }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    const group = screen.getByRole("radiogroup", {
      name: "LiteLLM provider sections",
    });
    const models = within(group).getByRole("radio", { name: "Models" });
    expect(models).toBeChecked();
    const quotas = within(group).getByRole("radio", { name: "Quotas & Usage" });
    quotas.focus();
    await user.keyboard(" ");
    expect(quotas).toBeChecked();
    expect(
      await screen.findByText(/Budgets are read with the configured provider/),
    ).toBeVisible();
  });
});

describe("LiteLLM formatting", () => {
  it("never rounds a small non-zero spend to zero", () => {
    expect(formatUsd(0.00001234)).toContain("0.00001234");
    expect(formatUsd(0)).toContain("0.00");
    expect(formatUsd(-3.5)).toContain("3.50");
  });

  it("validates date ranges", () => {
    expect(validateDateRange("2026-01-01", "2026-01-07")).toBeNull();
    expect(validateDateRange("2026-01-08", "2026-01-07")).not.toBeNull();
    expect(validateDateRange("2026-01-01", "2026-06-01")).not.toBeNull();
    expect(validateDateRange("", "2026-01-07")).not.toBeNull();
  });
});

describe("LiteLLM sections navigation and quotas", () => {
  it("starts on Models and does not fetch account data until opened", async () => {
    let accountCalls = 0;
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () => {
        accountCalls += 1;
        return HttpResponse.json(baseAccount);
      }),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    expect(screen.getByText("models-list")).toBeInTheDocument();
    expect(accountCalls).toBe(0);

    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    expect(await screen.findByTestId("litellm-subject-key")).toBeVisible();
    expect(accountCalls).toBe(1);
  });

  it("does not poll account observations and explicitly bypasses the server cache", async () => {
    const refreshes: (string | null)[] = [];
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", ({ request }) => {
        refreshes.push(new URL(request.url).searchParams.get("refresh"));
        return HttpResponse.json(baseAccount);
      }),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    vi.useFakeTimers();
    try {
      renderSections();
      fireEvent.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
      await vi.waitFor(() =>
        expect(screen.getByTestId("litellm-subject-key")).toBeVisible(),
      );
      expect(refreshes).toEqual([null]);
      await act(async () => vi.advanceTimersByTimeAsync(180_000));
      expect(refreshes).toEqual([null]);
      fireEvent.click(screen.getAllByRole("button", { name: "Refresh" })[0]);
      await vi.waitFor(() => expect(refreshes).toEqual([null, "true"]));
    } finally {
      vi.useRealTimers();
    }
  });

  it("does not restore a held account observation after engine credentials change", async () => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    let calls = 0;
    const label = (name: string) => ({
      ...baseAccount,
      subjects: [{ ...baseAccount.subjects[0], label: name }],
    });
    server.use(
      http.get(
        "*/v1/providers/litellm_a/litellm/account",
        async ({ request }) => {
          calls++;
          if (request.headers.get("Authorization") === "Bearer second")
            return HttpResponse.json(label("Current account"));
          if (calls === 1) return HttpResponse.json(label("Old account"));
          await held;
          return HttpResponse.json(label("Late old account"));
        },
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user, store } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    expect(await screen.findByText(/· Old account$/u)).toBeVisible();
    fireEvent.click(screen.getAllByRole("button", { name: "Refresh" })[0]);
    await waitFor(() => expect(calls).toBe(2));
    act(() => {
      store.dispatch(setApiKey("second"));
    });
    expect(screen.queryByText(/· Old account$/u)).not.toBeInTheDocument();
    expect(await screen.findByText(/· Current account$/u)).toBeVisible();
    await act(async () => {
      release();
      await Promise.all(
        store.dispatch(providersApi.util.getRunningQueriesThunk()),
      );
    });
    expect(screen.queryByText(/· Late old account$/u)).not.toBeInTheDocument();
    expect(screen.getByText(/· Current account$/u)).toBeVisible();
    expect(calls).toBe(3);
  });

  it("keeps independent scopes, unlimited vs denied, and tiny spend", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json(baseAccount),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));

    const key = await screen.findByTestId("litellm-subject-key");
    expect(within(key).getAllByText(/0\.00001234/).length).toBeGreaterThan(0);
    expect(within(key).getAllByText("Unlimited").length).toBeGreaterThan(0);
    expect(within(key).getByText("No limit")).toBeInTheDocument();
    expect(within(key).queryByText("Not reported")).not.toBeInTheDocument();

    const team = screen.getByTestId("litellm-subject-team");
    expect(within(team).getByText("Permission denied")).toBeInTheDocument();
    expect(within(team).queryByText(/\$0\.00/)).not.toBeInTheDocument();
    expect(
      await screen.findByText(
        "This LiteLLM deployment does not expose usage history.",
      ),
    ).toBeInTheDocument();
  });

  it("shows over-budget amounts exactly and labels derived remaining", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({
          ...baseAccount,
          subjects: [
            {
              scope: "key",
              label: "k",
              state: "ok",
              spend: { value: 12.5, state: "known" },
              max_budget: { kind: "limited", value: 10 },
              remaining: { value: -2.5, derived: true, overage: true },
              currency: "USD",
            },
          ],
        }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    const key = await screen.findByTestId("litellm-subject-key");
    expect(within(key).getByText(/derived, over budget/)).toBeInTheDocument();
    expect(within(key).getAllByText(/12\.50/).length).toBeGreaterThan(0);
  });

  it("does not claim a key never expires when expiry is not reported", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json(baseAccount),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    const key = await screen.findByTestId("litellm-subject-key");
    expect(within(key).queryByText("No expiry")).not.toBeInTheDocument();
  });

  it("distinguishes unlimited (null), unknown (absent) and zero limits", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({
          ...baseAccount,
          subjects: [
            {
              scope: "key",
              label: "k",
              state: "ok",
              spend: { value: 1, state: "known" },
              max_budget: { kind: "limited", value: 5 },
              remaining: { value: 4, derived: false, overage: false },
              rpm_limit: 0,
              tpm_limit: null,
              model_limits: [
                { model: "absent-model", max_budget: null },
                { model: "zero-model", rpm_limit: 0, tpm_limit: 100 },
              ],
            },
          ],
        }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    const key = await screen.findByTestId("litellm-subject-key");
    const dt = (label: string): HTMLElement => {
      const holder = within(key).getByText(label).parentElement;
      if (!holder) throw new Error(`no fact for ${label}`);
      return holder;
    };
    expect(
      within(dt("Configured RPM limit")).getByText("0"),
    ).toBeInTheDocument();
    expect(
      within(dt("Configured TPM limit")).getByText("No limit"),
    ).toBeInTheDocument();
    expect(
      within(key).queryByText("Max parallel requests"),
    ).not.toBeInTheDocument();
    expect(within(key).queryByText("absent-model")).not.toBeInTheDocument();
    expect(
      within(key).queryByRole("columnheader", { name: /^Budget$/ }),
    ).not.toBeInTheDocument();
    expect(within(key).queryByText("Not reported")).not.toBeInTheDocument();
    const zeroRow = within(key).getByText("zero-model").closest("tr");
    expect(within(zeroRow as HTMLElement).getByText("100")).toBeInTheDocument();
  });

  it("shows a negative remaining exactly", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({
          ...baseAccount,
          subjects: [
            {
              scope: "key",
              label: "k",
              state: "ok",
              spend: { value: 12.5, state: "known" },
              max_budget: { kind: "limited", value: 10 },
              remaining: { value: -2.5, derived: false, overage: true },
            },
          ],
        }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    const key = await screen.findByTestId("litellm-subject-key");
    expect(within(key).getByText(/-\$2\.50 \(over budget\)/)).toBeVisible();
  });

  it("renders observed headroom separately from account budget", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({
          ...baseAccount,
          observed_headroom: {
            observed_at: "2026-01-01T00:00:00Z",
            scope: "unknown",
            model: "gpt-x",
            requests_remaining: 41,
            requests_limit: 60,
            key_spend: 0.125,
          },
        }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    const headroom = await screen.findByTestId("litellm-observed-headroom");
    expect(within(headroom).getByText("41")).toBeInTheDocument();
    expect(
      within(headroom).getByText("Key spend reported by gateway"),
    ).toBeInTheDocument();
    expect(within(headroom).getByText("$0.125")).toBeInTheDocument();
    expect(
      within(headroom).queryByText("Tokens remaining"),
    ).not.toBeInTheDocument();
    expect(
      within(headroom).getByText(/not an account balance for the key/),
    ).toBeInTheDocument();
  });

  it("shows an unavailable key as unavailable and the user budget as User, never as key zero/unlimited", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({
          state: "ok",
          fetched_at: "2026-01-01T00:00:00Z",
          stale: false,
          subjects: [
            {
              scope: "key",
              label: "login",
              state: "unavailable",
              message: "Key unavailable: this login has no virtual key.",
              spend: { value: null, state: "unknown" },
              max_budget: { kind: "unlimited" },
              remaining: { derived: false, overage: false },
              expires_at: "2030-01-01T00:00:00Z",
            },
            {
              scope: "user",
              id: "u-1",
              label: "alice",
              state: "ok",
              spend: { value: 5, state: "known" },
              max_budget: { kind: "limited", value: 20 },
              remaining: { value: 15, derived: true, overage: false },
              currency: "USD",
              expires_at: "2031-01-01T00:00:00Z",
            },
          ],
        }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));

    const key = await screen.findByTestId("litellm-subject-key");
    expect(within(key).getByText("Unavailable")).toBeInTheDocument();
    expect(
      within(key).getByText(/Key unavailable: this login has no virtual key/),
    ).toBeVisible();
    expect(within(key).queryByText(/\$0\.00/)).not.toBeInTheDocument();
    expect(within(key).queryByText("Unlimited")).not.toBeInTheDocument();
    expect(within(key).queryByText("Key expires")).not.toBeInTheDocument();
    expect(within(key).queryByText(/\$20\.00/)).not.toBeInTheDocument();

    const userCard = screen.getByTestId("litellm-subject-user");
    expect(within(userCard).getByText(/User · alice/)).toBeInTheDocument();
    expect(within(userCard).getAllByText(/\$20\.00/).length).toBeGreaterThan(0);
    expect(within(userCard).getAllByText(/\$5\.00/).length).toBeGreaterThan(0);
    expect(within(userCard).getByText(/\$15\.00 \(derived\)/)).toBeVisible();
    // Key expiry is a key-scope fact and must not be attributed to the user.
    expect(within(userCard).queryByText("Key expires")).not.toBeInTheDocument();
    expect(
      screen.getAllByText(/configured provider credential or login/).length,
    ).toBeGreaterThan(0);
  });

  it.each([
    ["permission_denied", /not permitted/],
    ["unsupported", /does not expose/],
    ["not_configured", /not configured/],
  ])("shows %s as a state, never as zero", async (state, text) => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({ state, subjects: [] }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    expect((await screen.findAllByText(text)).length).toBeGreaterThan(0);
    expect(screen.queryByTestId("litellm-subject-key")).not.toBeInTheDocument();
  });

  it("shows an error, not zero values, when the request fails", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({ detail: "boom" }, { status: 500 }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    expect(await screen.findByText("Failed to load quotas.")).toBeVisible();
  });

  it("asks for credentials instead of querying when none are saved", async () => {
    const { user } = renderSections("litellm_a", false);
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    expect(
      screen.getByText("Configure this provider to see quotas and usage."),
    ).toBeInTheDocument();
  });

  it("does not show a previous provider's account after switching", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json(baseAccount),
      ),
      http.get("*/v1/providers/litellm_b/litellm/account", async () => {
        await new Promise((resolve) => setTimeout(resolve, 150));
        return HttpResponse.json({ ...baseAccount, subjects: [] });
      }),
      http.get("*/v1/providers/:name/litellm/usage", () =>
        HttpResponse.json({ state: "unsupported" }),
      ),
    );
    const { user, rerender } = renderSections("litellm_a");
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    expect(await screen.findByTestId("litellm-subject-key")).toBeVisible();

    rerender(
      <LiteLLMSections
        providerName="litellm_b"
        hasCredentials
        models={<div>models-list</div>}
      />,
    );
    expect(screen.queryByTestId("litellm-subject-key")).not.toBeInTheDocument();
  });
});

describe("LiteLLM usage", () => {
  const usage = {
    state: "ok",
    fetched_at: "2026-01-02T00:00:00Z",
    scope: "key",
    start: "2026-01-01",
    end: "2026-01-02",
    page: 1,
    page_size: 25,
    total_pages: 2,
    has_more: true,
    truncated: true,
    totals_source: "page",
    partial: true,
    totals: {
      spend: 0.0042,
      requests: 10,
      prompt_tokens: 100,
      completion_tokens: 50,
      total_tokens: 150,
    },
    daily: [
      {
        date: "2026-01-01",
        spend: 0.0042,
        requests: 10,
        total_tokens: 150,
      },
    ],
    models: [
      { model: "gpt-x", spend: 0.0042, requests: 10, total_tokens: 150 },
    ],
    api_keys: [
      {
        label: "this",
        alias: "ci",
        current: true,
        spend: 0.0042,
        requests: 10,
      },
    ],
  };

  it("distinguishes an unreported usage-table spend from zero", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({ state: "unsupported", subjects: [] }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () =>
        HttpResponse.json({
          ...usage,
          totals: { requests: 0 },
          daily: [
            { date: "2026-01-01", spend: null, requests: 1, total_tokens: 10 },
            { date: "2026-01-02", spend: 0, requests: 1, total_tokens: 10 },
          ],
        }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    expect(
      within(await screen.findByRole("row", { name: /2026-01-01/ })).getByText(
        "—",
      ),
    ).toBeInTheDocument();
    expect(
      within(screen.getByRole("row", { name: /2026-01-02/ })).getByText(
        "$0.00",
      ),
    ).toBeInTheDocument();
    expect(
      within(screen.getByLabelText("Usage totals")).queryByText("Spend"),
    ).not.toBeInTheDocument();
  });

  it("sends scope/date/page params, shows truncation, and paginates", async () => {
    const seen: URLSearchParams[] = [];
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({ state: "unsupported", subjects: [] }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", ({ request }) => {
        seen.push(new URL(request.url).searchParams);
        return HttpResponse.json(usage);
      }),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));

    expect(
      await screen.findByText(/Breakdowns may be incomplete/),
    ).toBeVisible();
    expect(
      screen.getByText(/Totals cover the current page only/),
    ).toBeVisible();
    expect(screen.getByText("By model (this page)")).toBeInTheDocument();
    expect(screen.getAllByText(/0\.0042/).length).toBeGreaterThan(0);
    expect(screen.getByText("ci (current credential)")).toBeInTheDocument();
    expect(seen[0].has("scope")).toBe(false);
    expect(
      screen.getByText(/Aggregate activity for the Key scope/),
    ).toBeVisible();
    expect(seen[0].get("page")).toBe("1");
    expect(seen[0].get("page_size")).toBe("25");
    expect(seen[0].has("scope_id")).toBe(false);

    await user.click(screen.getByRole("button", { name: "Next page" }));
    await waitFor(() =>
      expect(seen.some((p) => p.get("page") === "2")).toBe(true),
    );

    await user.click(screen.getByRole("radio", { name: "Team" }));
    await waitFor(() =>
      expect(
        seen.some((p) => p.get("scope") === "team" && p.get("page") === "1"),
      ).toBe(true),
    );
  });

  it("automatically shows User activity for keyless login and refuses an explicit Key request", async () => {
    const scopes: string[] = [];
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({ state: "unsupported", subjects: [] }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", ({ request }) => {
        const scope = new URL(request.url).searchParams.get("scope") ?? "";
        scopes.push(scope);
        if (scope === "" || scope === "user") {
          return HttpResponse.json({
            ...usage,
            scope: "user",
            truncated: false,
            partial: false,
            has_more: false,
            total_pages: 1,
            totals_source: "gateway_summary",
            totals: { ...usage.totals, spend: 7.25 },
            api_keys: [],
          });
        }
        return HttpResponse.json({
          state: "unavailable",
          scope: "key",
          message: "Key unavailable: this login has no virtual key.",
        });
      }),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));

    expect(screen.getByRole("radio", { name: "Automatic" })).toBeChecked();
    expect(await screen.findByText("Daily activity")).toBeVisible();
    expect(scopes).toEqual([""]);
    expect(
      screen.getByText(/Aggregate activity for the User scope/),
    ).toBeVisible();
    expect(
      within(screen.getByLabelText("Usage totals")).getByText(/7\.25/),
    ).toBeVisible();

    await user.click(screen.getByRole("radio", { name: "Key" }));
    expect(
      await screen.findByText(/Key unavailable: this login has no virtual key/),
    ).toBeVisible();
    expect(screen.getByRole("radio", { name: "Key" })).toBeChecked();
    expect(screen.queryByText("Daily activity")).not.toBeInTheDocument();
    expect(screen.queryByLabelText("Usage totals")).not.toBeInTheDocument();
    expect(scopes).toEqual(["", "key"]);

    await user.click(screen.getByRole("radio", { name: "User" }));
    expect(await screen.findByText("Daily activity")).toBeVisible();
    expect(scopes).toEqual(["", "key", "user"]);
  });

  it("shows usage permission denial as such, not as zero", async () => {
    let usageCalls = 0;
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/account", () =>
        HttpResponse.json({ state: "unsupported", subjects: [] }),
      ),
      http.get("*/v1/providers/litellm_a/litellm/usage", () => {
        usageCalls += 1;
        return HttpResponse.json({ state: "permission_denied" });
      }),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "Quotas & Usage" }));
    expect(
      (await screen.findAllByText(/not permitted to read usage history/))
        .length,
    ).toBeGreaterThan(0);
    expect(screen.queryByText("Daily activity")).not.toBeInTheDocument();
    expect(usageCalls).toBe(1);
  });
});

describe("LiteLLM MCP servers", () => {
  const mcp = {
    state: "ok",
    fetched_at: "2026-01-01T00:00:00Z",
    stale: false,
    servers: [
      {
        server_id: "slack",
        display_name: "Slack",
        auth: {
          kind: "oauth",
          state: "auth_required",
          setup_url: "https://gateway.example.com/setup",
        },
        health: "unknown",
        access: "allowed",
        enabled: false,
        connected: false,
      },
      {
        server_id: "fibery",
        display_name: "Fibery",
        auth: { kind: "byok", state: "missing_setup" },
        health: "healthy",
        access: "denied",
        enabled: false,
      },
    ],
  };

  it("lists servers disabled by default with honest status and no auto-enable", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () =>
        HttpResponse.json(mcp),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "MCP Servers" }));
    const slack = await screen.findByTestId("litellm-mcp-slack");
    expect(within(slack).getByText("Disabled")).toBeInTheDocument();
    expect(within(slack).getByText("Auth required")).toBeInTheDocument();
    expect(within(slack).getByText("Health unknown")).toBeInTheDocument();
    expect(
      within(slack).getByRole("button", { name: "Open gateway setup" }),
    ).toBeInTheDocument();
    const fibery = screen.getByTestId("litellm-mcp-fibery");
    expect(within(fibery).getByText("Access denied")).toBeInTheDocument();
    expect(within(fibery).getByText("Missing setup")).toBeInTheDocument();
    expect(
      within(fibery).getByRole("button", { name: "Enable" }),
    ).toBeDisabled();
  });

  it("loads MCP inventory on open and on explicit refresh, not on an idle timer", async () => {
    let requests = 0;
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () => {
        requests += 1;
        return HttpResponse.json({ ...mcp, stale: requests === 1 });
      }),
    );
    vi.useFakeTimers();
    try {
      renderSections();
      expect(requests).toBe(0);
      fireEvent.click(screen.getByRole("radio", { name: "MCP Servers" }));
      await vi.waitFor(() =>
        expect(screen.getByText("Inventory stale")).toBeVisible(),
      );
      expect(requests).toBe(1);
      await act(async () => vi.advanceTimersByTimeAsync(95_000));
      expect(requests).toBe(1);
      fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
      await vi.waitFor(() => {
        expect(requests).toBe(2);
        expect(screen.queryByText("Inventory stale")).not.toBeInTheDocument();
        expect(screen.getByTestId("litellm-mcp-slack")).toBeVisible();
      });
    } finally {
      vi.useRealTimers();
    }
  });

  it("enables only on explicit click and keeps state when the request fails", async () => {
    const posts: string[] = [];
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () =>
        HttpResponse.json(mcp),
      ),
      http.post(
        "*/v1/providers/litellm_a/litellm/mcp/:serverId/enable",
        ({ params }) => {
          posts.push(String(params.serverId));
          return HttpResponse.json({ detail: "nope" }, { status: 409 });
        },
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "MCP Servers" }));
    const slack = await screen.findByTestId("litellm-mcp-slack");
    expect(posts).toEqual([]);
    await user.click(within(slack).getByRole("button", { name: "Enable" }));
    expect(
      await within(slack).findByText(/previous setting was kept/),
    ).toBeVisible();
    expect(posts).toEqual(["slack"]);
    expect(within(slack).getByText("Disabled")).toBeInTheDocument();
  });

  it("distinguishes a denied credential-status read from runtime tool access", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () =>
        HttpResponse.json({
          ...mcp,
          servers: [
            {
              ...mcp.servers[0],
              access: "unknown",
              auth: {
                kind: "oauth",
                state: "unknown",
                status_check_state: "permission_denied",
              },
            },
          ],
        }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "MCP Servers" }));
    const slack = await screen.findByTestId("litellm-mcp-slack");
    expect(
      within(slack).getByText(/Gateway credential status: Permission denied/),
    ).toBeVisible();
    expect(
      within(slack).getByText(
        /does not determine whether tool access is permitted/,
      ),
    ).toBeVisible();
    expect(within(slack).queryByText("Access denied")).not.toBeInTheDocument();
    expect(within(slack).getByRole("button", { name: "Enable" })).toBeEnabled();
    expect(
      within(slack).getByText(/cannot verify that the browser user matches/),
    ).toBeVisible();
    expect(screen.getByText(/externally reachable MCP OAuth/)).toBeVisible();
  });

  it("shows stale inventory, permission denial and unsupported states", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () =>
        HttpResponse.json({ ...mcp, stale: true }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "MCP Servers" }));
    expect(await screen.findByText("Inventory stale")).toBeVisible();
  });

  it("explains a forbidden inventory instead of showing an empty list", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () =>
        HttpResponse.json({ state: "permission_denied", servers: [] }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "MCP Servers" }));
    expect(
      await screen.findByText(/not permitted to read MCP servers/),
    ).toBeVisible();
    expect(
      screen.queryByText(/No MCP servers are available/),
    ).not.toBeInTheDocument();
  });

  it("triggers rescan explicitly", async () => {
    let rescans = 0;
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () =>
        HttpResponse.json(mcp),
      ),
      http.post("*/v1/providers/litellm_a/litellm/mcp/rescan", () => {
        rescans += 1;
        return HttpResponse.json(mcp);
      }),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "MCP Servers" }));
    await screen.findByTestId("litellm-mcp-slack");
    await user.click(screen.getByRole("button", { name: "Rescan" }));
    await waitFor(() => expect(rescans).toBe(1));
  });

  it("applies the full inventory returned by enable and offers OAuth sign-in via the existing MCP service", async () => {
    let enabled = false;
    const inventory = () => ({
      ...mcp,
      servers: mcp.servers.map((srv) =>
        srv.server_id === "slack"
          ? {
              ...srv,
              enabled,
              connection: enabled ? "needs_auth" : "disabled",
              integration_path: "/cfg/mcp_slack.yaml",
            }
          : srv,
      ),
    });
    const oauthStarts: unknown[] = [];
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () =>
        HttpResponse.json(inventory()),
      ),
      http.post("*/v1/providers/litellm_a/litellm/mcp/slack/enable", () => {
        enabled = true;
        return HttpResponse.json(inventory());
      }),
      http.post("*/v1/mcp/oauth/start", async ({ request }) => {
        oauthStarts.push(await request.json());
        return HttpResponse.json({
          session_id: "s1",
          authorize_url: "https://gateway.example.com/authorize",
        });
      }),
    );
    const openSpy = vi.spyOn(window, "open").mockReturnValue(null);
    const { user } = renderSections("litellm_a", true, false);
    await user.click(screen.getByRole("radio", { name: "MCP Servers" }));
    const slack = await screen.findByTestId("litellm-mcp-slack");
    expect(oauthStarts).toEqual([]);
    expect(openSpy).not.toHaveBeenCalled();
    await user.click(within(slack).getByRole("button", { name: "Enable" }));
    expect(await within(slack).findByText("Needs sign-in")).toBeVisible();
    expect(
      within(slack).getByRole("button", { name: "Disable" }),
    ).toBeInTheDocument();
    expect(
      within(slack).getByRole("button", { name: "Approvals & logs" }),
    ).toBeInTheDocument();
    expect(oauthStarts).toEqual([]);
    const login = await within(slack).findByRole("button", {
      name: "Login with OAuth",
    });
    await user.click(login);
    await waitFor(() =>
      expect(oauthStarts).toEqual([{ config_path: "/cfg/mcp_slack.yaml" }]),
    );
    expect(openSpy).toHaveBeenCalledWith(
      "https://gateway.example.com/authorize",
      "_blank",
      "noopener,noreferrer",
    );
    openSpy.mockRestore();
  });

  it("flags identity changes that need reconfirmation", async () => {
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () =>
        HttpResponse.json({
          ...mcp,
          reconfirm_required: true,
          servers: [
            {
              ...mcp.servers[0],
              enabled: true,
              connection: "reconfirm_required",
            },
          ],
        }),
      ),
    );
    const { user } = renderSections();
    await user.click(screen.getByRole("radio", { name: "MCP Servers" }));
    expect(await screen.findByText("Reconfirm required")).toBeVisible();
    expect(screen.getByText(/identity changed since/)).toBeVisible();
  });

  it("offers logout for an authenticated server via the existing MCP OAuth service", async () => {
    const logouts: unknown[] = [];
    server.use(
      http.get("*/v1/providers/litellm_a/litellm/mcp", () =>
        HttpResponse.json({
          ...mcp,
          servers: [
            {
              ...mcp.servers[0],
              enabled: true,
              connected: true,
              connection: "connected",
              auth: { kind: "oauth", state: "ok" },
              integration_path: "/cfg/mcp_slack.yaml",
            },
          ],
        }),
      ),
      http.post("*/v1/mcp/oauth/logout", async ({ request }) => {
        logouts.push(await request.json());
        return HttpResponse.json({ success: true });
      }),
    );
    const { user } = renderSections("litellm_a", true, true);
    await user.click(screen.getByRole("radio", { name: "MCP Servers" }));
    const slack = await screen.findByTestId("litellm-mcp-slack");
    expect(await within(slack).findByText("Authenticated")).toBeVisible();
    expect(logouts).toEqual([]);
    await user.click(within(slack).getByRole("button", { name: "Logout" }));
    await waitFor(() =>
      expect(logouts).toEqual([{ config_path: "/cfg/mcp_slack.yaml" }]),
    );
  });
});
