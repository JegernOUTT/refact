import { useState } from "react";
import { fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, test, vi } from "vitest";
import {
  SkillAuthorComparisonPanel,
  type SkillAuthorComparisonPanelProps,
} from "./SkillAuthorComparisonPanel";
import type {
  SkillAuthorComparisonState,
  SkillAuthorFixtureCase,
} from "./skillAuthorFixtureTypes";

const literalPrompt =
  "Use <b>bold</b> and [example](https://example.com).\n  Keep the indentation.";
const positive = {
  id: "positive-1",
  prompt: literalPrompt,
  should_trigger: true,
};
const negative = {
  id: "negative-1",
  prompt: "Convert 10 km to miles.",
  should_trigger: false,
};
const defaults = {
  cases: [positive, negative],
  state: { status: "idle" },
} satisfies Pick<SkillAuthorComparisonPanelProps, "cases" | "state">;

const completed = {
  status: "success",
  mode: "offline",
  input: { cases: [positive, negative], include_baseline: true },
  report: {
    variants: [
      {
        variant: "draft",
        passed: 1,
        failed: 1,
        cases: [
          {
            id: positive.id,
            should_trigger: true,
            triggered: true,
            passed: true,
            metrics: { latency_ms: 0, input_tokens: 5 },
          },
          {
            id: negative.id,
            should_trigger: false,
            triggered: true,
            passed: false,
          },
        ],
        metrics: {
          latency_ms: { total: 0, samples: 1 },
          input_tokens: { total: 5, samples: 1 },
        },
      },
      {
        variant: "installed",
        passed: 1,
        failed: 1,
        cases: [
          {
            id: positive.id,
            should_trigger: true,
            triggered: false,
            passed: false,
          },
          {
            id: negative.id,
            should_trigger: false,
            triggered: false,
            passed: true,
          },
        ],
      },
      {
        variant: "baseline",
        passed: 1,
        failed: 1,
        cases: [
          {
            id: positive.id,
            should_trigger: true,
            triggered: false,
            passed: false,
          },
          {
            id: negative.id,
            should_trigger: false,
            triggered: false,
            passed: true,
          },
        ],
      },
    ],
    comparisons: [
      {
        reference: "installed",
        improved: [positive.id],
        regressed: [negative.id],
      },
      {
        reference: "baseline",
        improved: [positive.id],
        regressed: [negative.id],
      },
    ],
  },
} satisfies SkillAuthorComparisonState;

function callbacks() {
  return { onCasesChange: vi.fn(), onRunOffline: vi.fn() };
}

describe("SkillAuthorComparisonPanel", () => {
  test("edits, adds, and removes both kinds of prompts without running or submitting a surrounding form", async () => {
    const user = userEvent.setup();
    const onRunOffline = vi.fn();
    const onSubmit = vi.fn((event: React.FormEvent) => {
      event.preventDefault();
    });
    function Harness() {
      const [cases, setCases] = useState<readonly SkillAuthorFixtureCase[]>([
        positive,
      ]);
      const [included, setIncluded] = useState(false);
      return (
        <form onSubmit={onSubmit}>
          <SkillAuthorComparisonPanel
            cases={cases}
            onCasesChange={setCases}
            baseline={{ included, onIncludedChange: setIncluded }}
            state={defaults.state}
            onRunOffline={onRunOffline}
          />
        </form>
      );
    }
    render(<Harness />);

    const positives = within(
      screen.getByRole("group", { name: "Positive prompts (should trigger)" }),
    );
    const negatives = within(
      screen.getByRole("group", {
        name: "Negative prompts (should not trigger)",
      }),
    );
    expect(
      positives.getByRole("textbox", { name: "Positive prompt 1" }),
    ).toHaveValue(literalPrompt);

    await user.click(
      positives.getByRole("button", { name: "Add positive prompt" }),
    );
    expect(
      positives.getByRole("textbox", { name: "Positive prompt 2" }),
    ).toHaveValue("");
    await user.click(
      positives.getByRole("button", { name: "Remove positive prompt 2" }),
    );
    await user.click(
      negatives.getByRole("button", { name: "Add negative prompt" }),
    );
    const run = screen.getByRole("button", { name: "Run Offline" });
    expect(run).toBeDisabled();
    const noMatch = negatives.getByRole("textbox", {
      name: "Negative prompt 1",
    });
    fireEvent.change(noMatch, { target: { value: `  ${negative.prompt}  ` } });
    const includeBaseline = screen.getByRole("switch", {
      name: "Include no-skill baseline",
    });
    await user.click(includeBaseline);
    expect(includeBaseline).toBeChecked();
    expect(
      screen.queryByRole("button", { name: "Run Live" }),
    ).not.toBeInTheDocument();
    expect(onRunOffline).not.toHaveBeenCalled();

    await user.click(run);
    expect(onRunOffline).toHaveBeenCalledExactlyOnceWith({
      cases: [positive, { ...negative, prompt: `  ${negative.prompt}  ` }],
      include_baseline: true,
    });
    expect(onSubmit).not.toHaveBeenCalled();
    expect(positive.prompt).toBe(literalPrompt);
  });

  test("makes Live a separate explicit action and distinguishes loading and error modes", async () => {
    const user = userEvent.setup();
    const onRunLive = vi.fn();
    const props = { ...defaults, ...callbacks(), onRunLive };
    const { rerender } = render(<SkillAuthorComparisonPanel {...props} />);
    const offline = screen.getByRole("button", { name: "Run Offline" });
    const live = screen.getByRole("button", { name: "Run Live" });
    expect(live).toHaveAccessibleDescription(
      /may send these prompts.*model provider.*use tokens/i,
    );
    expect(onRunLive).not.toHaveBeenCalled();
    await user.click(offline);
    expect(props.onRunOffline).toHaveBeenCalledExactlyOnceWith({
      cases: [positive, negative],
      include_baseline: false,
    });
    expect(onRunLive).not.toHaveBeenCalled();

    await user.click(live);
    expect(onRunLive).toHaveBeenCalledExactlyOnceWith({
      cases: [positive, negative],
      include_baseline: false,
    });
    expect(props.onRunOffline).toHaveBeenCalledTimes(1);

    rerender(
      <SkillAuthorComparisonPanel
        {...props}
        state={{ status: "loading", mode: "live" }}
      />,
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "Running Live comparison",
    );
    expect(offline).toBeDisabled();
    expect(live).toBeDisabled();
    expect(
      screen.getByRole("textbox", { name: "Positive prompt 1" }),
    ).toBeDisabled();
    expect(screen.queryByText("Per-case outcomes")).not.toBeInTheDocument();

    const message = "<em>Provider unavailable</em>";
    rerender(
      <SkillAuthorComparisonPanel
        {...props}
        state={{ status: "error", mode: "offline", message }}
      />,
    );
    const alert = screen.getByRole("alert");
    expect(alert).toHaveTextContent("Offline comparison failed.");
    expect(alert).toHaveTextContent(message);
    expect(alert.querySelector("em")).toBeNull();
    expect(offline).toBeEnabled();
  });

  test("renders ordered literal cases, references, and only measured metrics", () => {
    render(
      <SkillAuthorComparisonPanel
        {...defaults}
        {...callbacks()}
        baseline={{ included: true, onIncludedChange: vi.fn() }}
        state={completed}
      />,
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "Offline comparison complete",
    );
    expect(
      screen.getByText("Draft vs Installed").parentElement,
    ).toHaveTextContent("Improved (1): positive-1");
    expect(
      screen.getByText("Draft vs No-skill baseline").parentElement,
    ).toHaveTextContent("Regressed (1): negative-1");
    expect(
      screen.getByText("Latency: 0 ms total (1 sample)"),
    ).toBeInTheDocument();
    expect(
      screen.getByText("Input: 5 tokens total (1 sample)"),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Output:/)).not.toBeInTheDocument();

    const caseHeadings = screen.getAllByRole("heading", { level: 5 });
    expect(caseHeadings.map((heading) => heading.textContent)).toEqual([
      "Case positive-1",
      "Case negative-1",
    ]);
    const firstCase = caseHeadings[0].closest("li");
    expect(firstCase).not.toBeNull();
    if (!firstCase) throw new Error("Missing first result");
    expect(firstCase).toHaveTextContent("Expected: Trigger");
    expect(firstCase).toHaveTextContent(
      "Draft: Pass — Triggered · Latency: 0 ms · Input: 5 tokens",
    );
    expect(firstCase).toHaveTextContent("Installed: Fail — Did not trigger");
    const prompt = within(firstCase).getByText(literalPrompt, {
      normalizer: (value) => value,
    });
    expect(prompt.textContent).toBe(literalPrompt);
    expect(prompt.querySelector("a, b")).toBeNull();
    expect(caseHeadings[1].closest("li")).toHaveTextContent(
      "Expected: Do not trigger",
    );
    expect(caseHeadings[1].closest("li")).toHaveTextContent(
      "Installed: Pass — Did not trigger",
    );
  });

  test("marks a draft-only report stale without relabeling outcomes after prompt edits", () => {
    const props = { ...defaults, ...callbacks() };
    const state: SkillAuthorComparisonState = {
      ...completed,
      mode: "live",
      input: { ...completed.input, include_baseline: false },
      report: { variants: [completed.report.variants[0]], comparisons: [] },
    };
    const { rerender } = render(
      <SkillAuthorComparisonPanel {...props} state={state} />,
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      "Live comparison complete",
    );
    expect(
      screen.getByText("No installed version was compared."),
    ).toBeInTheDocument();
    expect(screen.queryByText("No-skill baseline:")).not.toBeInTheDocument();
    expect(screen.queryByText("Draft comparisons")).not.toBeInTheDocument();

    const edited = { ...positive, prompt: "Summarize this report." };
    rerender(
      <SkillAuthorComparisonPanel
        {...props}
        cases={[edited, negative]}
        state={state}
      />,
    );
    expect(screen.getByRole("status")).toHaveTextContent(
      /Live results are from an earlier set/,
    );
    expect(
      screen.getByRole("textbox", { name: "Positive prompt 1" }),
    ).toHaveValue(edited.prompt);
    expect(
      screen.getByText(literalPrompt, { normalizer: (value) => value }),
    ).toBeInTheDocument();
  });

  test("blocks overlong UTF-8 prompts before enabling a run", () => {
    render(
      <SkillAuthorComparisonPanel
        {...defaults}
        {...callbacks()}
        cases={[{ ...positive, prompt: "é".repeat(4097) }]}
      />,
    );
    expect(screen.getByRole("button", { name: "Run Offline" })).toBeDisabled();
    expect(
      screen.getByText("Each prompt can use at most 8 KiB."),
    ).toBeInTheDocument();
  });
});
