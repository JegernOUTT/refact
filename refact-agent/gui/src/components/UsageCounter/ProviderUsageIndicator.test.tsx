import React from "react";
import type { act as domAct } from "react-dom/test-utils";
import { describe, expect, it, vi } from "vitest";
import {
  act as testingAct,
  fireEvent,
  render,
  screen,
} from "@testing-library/react";

import type {
  ProviderListItem,
  ProviderQuotaSnapshot,
} from "../../services/refact/providers";
import {
  ProviderUsageIndicatorContent,
  SnapshotRows,
} from "./ProviderUsageIndicator";
import { resolveSelectedProvider } from "./resolveSelectedProvider";

const act = testingAct as typeof domAct;

vi.mock("../LongTailPrimitives", () => {
  const Flex = React.forwardRef<
    HTMLDivElement,
    React.HTMLAttributes<HTMLDivElement>
  >(({ children, ...props }, ref) => (
    <div ref={ref} {...props}>
      {children}
    </div>
  ));
  Flex.displayName = "Flex";
  const Text: React.FC<React.HTMLAttributes<HTMLSpanElement>> = ({
    children,
    ...props
  }) => <span {...props}>{children}</span>;
  const Root: React.FC<React.PropsWithChildren> = ({ children }) => children;
  const Trigger: React.FC<React.PropsWithChildren> = ({ children }) => children;
  const Content: React.FC<React.PropsWithChildren> = ({ children }) => children;
  const ScrollArea: React.FC<React.PropsWithChildren> = ({ children }) =>
    children;
  return { Flex, Text, ScrollArea, HoverCard: { Root, Trigger, Content } };
});

const providers: ProviderListItem[] = [
  {
    name: "account-a",
    base_provider: "custom-provider",
    display_name: "Account A",
    enabled: true,
    readonly: false,
    has_credentials: true,
    status: "active",
    model_count: 1,
  },
  {
    name: "account-b",
    base_provider: "another-provider",
    display_name: "Account B",
    enabled: true,
    readonly: false,
    has_credentials: true,
    status: "active",
    model_count: 1,
  },
];

function snapshot(
  overrides: Partial<ProviderQuotaSnapshot> = {},
): ProviderQuotaSnapshot {
  return {
    provider_name: "account-b",
    base_provider: "another-provider",
    source: "provider-api",
    available: true,
    fetched_at: new Date().toISOString(),
    stale: false,
    windows: [],
    facts: [],
    ...overrides,
  };
}

function renderIndicator(
  quota: Partial<{
    data: { quota: ProviderQuotaSnapshot };
    isError: boolean;
    isFetching: boolean;
    onRefresh: () => void;
  }> = {},
) {
  return render(
    <ProviderUsageIndicatorContent
      displayName="Account B"
      providerName="account-b"
      quotaQuery={{
        isError: false,
        isFetching: false,
        ...quota,
      }}
    />,
  );
}

describe("ProviderUsageIndicator", () => {
  it("bounds the provider label while exposing its complete keyboard details", async () => {
    const name = "Enterprise provider ".repeat(20);
    render(
      <ProviderUsageIndicatorContent
        displayName={name}
        providerName="enterprise"
        quotaQuery={{ isError: false, isFetching: false }}
      />,
    );
    const trigger = screen.getByRole("button", {
      name: `${name}: Quota unavailable`,
    });
    expect(trigger).toHaveTextContent(name.trim());
    trigger.focus();
    fireEvent.click(trigger);
    expect(await screen.findByText("Provider instance")).toBeInTheDocument();
    expect(screen.getAllByText(name.trim())).toHaveLength(2);
  });

  it("resolves the selected model to its exact configured provider", () => {
    expect(resolveSelectedProvider("account-b/model-x", providers)).toEqual(
      providers[1],
    );
    expect(resolveSelectedProvider("unknown/model-x", providers)).toBeNull();
  });

  it("omits unreported facts and meters but keeps zero and false", () => {
    render(
      <SnapshotRows
        snapshot={snapshot({
          windows: [
            { id: "empty", label: "Empty meter", used_percent: null },
            { id: "zero", label: "Unused meter", used_percent: 0 },
          ],
          facts: [
            { id: "unknown", label: "Missing spend", value: null },
            { id: "spend", label: "Reported spend", value: 0, unit: "USD" },
            { id: "enabled", label: "Extra usage enabled", value: false },
          ],
        })}
      />,
    );
    expect(screen.queryByText("Missing spend")).not.toBeInTheDocument();
    expect(screen.queryByText("Empty meter")).not.toBeInTheDocument();
    expect(screen.getByText("0 USD")).toBeInTheDocument();
    expect(screen.getByText("No")).toBeInTheDocument();
    expect(
      screen.getByRole("progressbar", { name: "Unused meter" }),
    ).toHaveAttribute("aria-valuenow", "0");
  });

  it("renders normalized windows, facts, source, and plan data", () => {
    render(
      <SnapshotRows
        snapshot={snapshot({
          windows: [
            {
              id: "weekly",
              label: "Weekly messages",
              used_percent: 75,
              used: 750,
              limit: 1000,
              reset_after_seconds: 3600,
              window_seconds: 604800,
            },
          ],
          facts: [
            { id: "plan", label: "Plan", value: "Pro" },
            { id: "credits", label: "Credits", value: 12, unit: "USD" },
          ],
        })}
      />,
    );

    expect(
      screen.getByRole("progressbar", { name: "Weekly messages" }),
    ).toHaveAttribute("aria-valuenow", "75");
    expect(screen.getByText("750 of 1,000 used")).toBeInTheDocument();
    expect(screen.getByText("Pro")).toBeInTheDocument();
    expect(screen.getByText("12 USD")).toBeInTheDocument();
    expect(screen.getByText("provider-api")).toBeInTheDocument();
  });

  it("keeps the indicator visible for an unavailable snapshot", () => {
    render(
      <SnapshotRows
        snapshot={snapshot({ available: false, source: "not-supported" })}
      />,
    );

    expect(screen.getByText("Unavailable")).toBeInTheDocument();
    expect(screen.getByText("not-supported")).toBeInTheDocument();
  });

  it("labels available quota without a percentage as unknown", () => {
    renderIndicator({ data: { quota: snapshot({ available: true }) } });

    expect(screen.getByLabelText("Account B: Usage unknown")).toBeVisible();
  });

  it.each([
    {
      used: 75,
      limit: 300,
      remaining: 225,
      percent: 25,
      amount: "$75.00 / $300.00",
    },
    {
      used: 0,
      limit: 300,
      remaining: 300,
      percent: 0,
      amount: "$0.00 / $300.00",
    },
    {
      used: 12.5,
      limit: 10,
      remaining: -2.5,
      percent: 100,
      amount: "$12.50 / $10.00",
    },
  ])(
    "shows the chat User budget at $percent% used with USD amounts",
    async ({ used, limit, remaining, percent, amount }) => {
      renderIndicator({
        data: {
          quota: snapshot({
            base_provider: "litellm",
            source: "litellm",
            windows: [
              {
                id: "user_budget",
                label: "User budget",
                used_percent: percent,
                used,
                limit,
                remaining,
                status: remaining < 0 ? "over_budget" : undefined,
              },
            ],
            facts: [
              {
                id: "scope",
                label: "Quota scope",
                value: "Configured LiteLLM user",
              },
            ],
          }),
        },
      });

      const trigger = screen.getByRole("button", {
        name: `Account B: ${percent}% used`,
      });
      expect(trigger).toBeVisible();
      expect(
        screen.queryByLabelText("Account B: Usage unknown"),
      ).not.toBeInTheDocument();
      fireEvent.click(trigger);
      expect(await screen.findByText("User budget")).toBeVisible();
      expect(screen.getByText(amount)).toBeVisible();
      expect(
        screen.getByRole("progressbar", { name: "User budget" }),
      ).toHaveAttribute("aria-valuenow", String(percent));
      expect(screen.getByText("Configured LiteLLM user")).toBeVisible();
      expect(screen.queryByText("Key budget")).not.toBeInTheDocument();
      if (remaining < 0) expect(screen.getByText("over_budget")).toBeVisible();
    },
  );

  it("shows unlimited user spend without inventing a chat usage percentage", async () => {
    renderIndicator({
      data: {
        quota: snapshot({
          source: "litellm",
          facts: [
            { id: "spend", label: "spend", value: 0.00001234, unit: "USD" },
            { id: "max_budget", label: "Budget", value: "Unlimited" },
            {
              id: "scope",
              label: "Quota scope",
              value: "Configured LiteLLM user",
            },
          ],
        }),
      },
    });

    fireEvent.click(
      screen.getByRole("button", { name: "Account B: Usage unknown" }),
    );
    expect(await screen.findByText("Unlimited")).toBeVisible();
    expect(screen.getByText(/0\.00001234/)).toBeVisible();
    expect(screen.getByText("Configured LiteLLM user")).toBeVisible();
    expect(screen.queryByRole("progressbar")).not.toBeInTheDocument();
  });

  it("shows a stale snapshot without hiding its data", () => {
    render(
      <SnapshotRows
        snapshot={snapshot({
          stale: true,
          facts: [{ id: "plan", label: "Plan", value: "Team" }],
        })}
      />,
    );

    expect(screen.getByText("Stale")).toBeInTheDocument();
    expect(screen.getByText("Team")).toBeInTheDocument();
  });

  it("marks an aging snapshot stale without fetching and exposes an explicit refresh", () => {
    vi.useFakeTimers();
    try {
      const fetchedAt = new Date().toISOString();
      const onRefresh = vi.fn();
      renderIndicator({
        data: {
          quota: snapshot({
            stale_after: new Date(Date.now() + 60_000).toISOString(),
            fetched_at: fetchedAt,
          }),
        },
        onRefresh,
      });
      const trigger = screen.getByRole("button", {
        name: "Account B: Usage unknown",
      });
      fireEvent.click(trigger);
      expect(screen.getByText("Snapshot recorded")).toBeVisible();
      expect(
        screen.getByText(new Date(fetchedAt).toLocaleString()),
      ).toHaveAttribute("datetime", fetchedAt);

      act(() => {
        vi.advanceTimersByTime(60_000);
      });
      expect(trigger).toHaveAccessibleName("Account B: Stale quota");
      expect(screen.getByText("Stale")).toBeVisible();
      expect(onRefresh).not.toHaveBeenCalled();
      fireEvent.click(screen.getByRole("button", { name: "Refresh quota" }));
      expect(onRefresh).toHaveBeenCalledOnce();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps a cached value and shows the refresh failure alongside it", () => {
    renderIndicator({
      data: {
        quota: snapshot({
          facts: [{ id: "plan", label: "Plan", value: "Team" }],
        }),
      },
      isError: true,
    });
    fireEvent.click(
      screen.getByRole("button", { name: "Account B: Stale quota" }),
    );
    expect(screen.getByText("Could not load provider quota")).toBeVisible();
    expect(screen.getByText("Team")).toBeVisible();
  });

  it("keeps small LiteLLM USD amounts precise and shows an over-limit budget", () => {
    render(
      <SnapshotRows
        snapshot={snapshot({
          source: "litellm",
          windows: [
            {
              id: "key_budget",
              label: "Key budget",
              used_percent: 100,
              limit: 10,
              used: 12.5,
              remaining: -2.5,
            },
          ],
          facts: [
            { id: "spend", label: "spend", value: 0.00001234, unit: "USD" },
            { id: "max_budget", label: "Budget", value: "Unlimited" },
          ],
        })}
      />,
    );

    expect(screen.getByText(/\$12\.50 \/ \$10\.00/)).toBeInTheDocument();
    expect(screen.getByText(/0\.00001234/)).toBeInTheDocument();
    expect(screen.getByText("Unlimited")).toBeInTheDocument();
  });

  it("shows an error carried by the snapshot", () => {
    render(<SnapshotRows snapshot={snapshot({ error: "Refresh failed" })} />);

    expect(screen.getByText("Refresh failed")).toBeInTheDocument();
  });

  it("shows loading, query error, and missing snapshot states", () => {
    const { rerender } = renderIndicator({ isFetching: true });
    expect(screen.getByLabelText("Account B: Loading quota")).toBeVisible();

    rerender(
      <ProviderUsageIndicatorContent
        displayName="Account B"
        providerName="account-b"
        quotaQuery={{ isError: true, isFetching: false }}
      />,
    );
    expect(screen.getByLabelText("Account B: Quota error")).toBeVisible();

    rerender(
      <ProviderUsageIndicatorContent
        displayName="Account B"
        providerName="account-b"
        quotaQuery={{ isError: false, isFetching: false }}
      />,
    );
    expect(screen.getByLabelText("Account B: Quota unavailable")).toBeVisible();
  });
});
