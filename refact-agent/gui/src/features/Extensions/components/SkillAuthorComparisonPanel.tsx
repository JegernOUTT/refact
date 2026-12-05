import { useId } from "react";
import { Button } from "../../../components/ui/Button";
import { FieldStack, FieldTextarea } from "../../../components/ui/Field";
import { Switch } from "../../../components/ui/Switch";
import { Text } from "../../../components/ui/Text";
import styles from "./SkillAuthorComparisonPanel.module.css";
import type {
  SkillAuthorComparisonInput,
  SkillAuthorComparisonState,
  SkillAuthorFixtureCase,
  SkillAuthorFixtureReport,
  SkillAuthorFixtureVariant,
} from "./skillAuthorFixtureTypes";

export type SkillAuthorComparisonPanelProps = {
  cases: readonly SkillAuthorFixtureCase[];
  onCasesChange: (cases: readonly SkillAuthorFixtureCase[]) => void;
  /** Omit the toggle if the caller cannot supply a no-skill baseline. */
  baseline?: {
    included: boolean;
    onIncludedChange: (included: boolean) => void;
  };
  /** The caller owns execution and invalidates results when skill snapshots change. */
  state: SkillAuthorComparisonState;
  onRunOffline: (input: SkillAuthorComparisonInput) => void;
  /** No Live action is available unless the caller explicitly provides one. */
  onRunLive?: (input: SkillAuthorComparisonInput) => void;
  onCancel?: () => void;
  liveReady?: boolean;
  workflowFixtures?: boolean;
  previous?: Extract<SkillAuthorComparisonState, { status: "success" }>;
};

const MAX_CASES = 128;
const MAX_PROMPT_BYTES = 8 * 1024;
const MAX_TOTAL_PROMPT_BYTES = 256 * 1024;

const variantLabels: Record<SkillAuthorFixtureVariant, string> = {
  draft: "Draft",
  installed: "Installed",
  baseline: "No-skill baseline",
};
const modeLabels = { offline: "Offline", live: "Live" };
const metricLabels = [
  ["latency_ms", "Latency", "ms"],
  ["input_tokens", "Input", "tokens"],
  ["output_tokens", "Output", "tokens"],
] as const;

function fixtureProblem(cases: readonly SkillAuthorFixtureCase[]) {
  if (cases.length === 0) return "Add a prompt to run a comparison.";
  if (cases.length > MAX_CASES) return `Use at most ${MAX_CASES} prompts.`;

  const encoder = new TextEncoder();
  const ids = new Set<string>();
  let totalBytes = 0;
  for (const { id, prompt, output_contains } of cases) {
    if (
      output_contains !== undefined &&
      (!output_contains.trim() || encoder.encode(output_contains).length > 512)
    ) {
      return "Output assertions must contain 1–512 bytes of text.";
    }
    if (!id || id.length > 64 || /[^A-Za-z0-9._-]/.test(id) || ids.has(id)) {
      return "Fixture IDs must be unique and contain 1–64 ASCII letters, digits, dots, underscores, or hyphens.";
    }
    ids.add(id);
    if (/^\p{White_Space}*$/u.test(prompt)) {
      return "Fill in or remove blank prompts before running a comparison.";
    }
    const bytes =
      prompt.length > MAX_PROMPT_BYTES
        ? prompt.length
        : encoder.encode(prompt).length;
    if (bytes > MAX_PROMPT_BYTES) return "Each prompt can use at most 8 KiB.";
    totalBytes += bytes;
    if (totalBytes > MAX_TOTAL_PROMPT_BYTES) {
      return "All prompts together can use at most 256 KiB.";
    }
  }
  return undefined;
}

function nextCaseId(
  cases: readonly SkillAuthorFixtureCase[],
  polarity: "positive" | "negative",
) {
  const ids = new Set(cases.map(({ id }) => id));
  let suffix = 1;
  while (ids.has(`${polarity}-${suffix}`)) suffix++;
  return `${polarity}-${suffix}`;
}

function sameInput(
  a: SkillAuthorComparisonInput,
  b: SkillAuthorComparisonInput,
) {
  return (
    a.include_baseline === b.include_baseline &&
    a.cases.length === b.cases.length &&
    a.cases.every(
      (
        { id, prompt, should_trigger, output_contains, workflow_mode },
        index,
      ) => {
        const other = b.cases[index];
        return (
          id === other.id &&
          prompt === other.prompt &&
          should_trigger === other.should_trigger &&
          output_contains === other.output_contains &&
          workflow_mode === other.workflow_mode
        );
      },
    )
  );
}

function ComparisonReport({
  report,
  input,
}: {
  report: SkillAuthorFixtureReport;
  input: SkillAuthorComparisonInput;
}) {
  const variants = report.variants.map((variant) => ({
    ...variant,
    resultsById: new Map(variant.cases.map((result) => [result.id, result])),
  }));

  return (
    <div className={styles.results}>
      <Text as="h4" weight="bold">
        Variant totals
      </Text>
      <ul>
        {variants.map(({ variant, passed, failed, metrics }) => (
          <li key={variant}>
            <strong>{variantLabels[variant]}:</strong> {passed} passed, {failed}{" "}
            failed
            {metricLabels.map(([key, label, unit]) => {
              const metric = metrics?.[key];
              return (
                metric && (
                  <div key={key}>
                    {label}: {metric.total} {unit} total ({metric.samples}{" "}
                    {metric.samples === 1 ? "sample" : "samples"})
                  </div>
                )
              );
            })}
          </li>
        ))}
      </ul>
      {!variants.some(({ variant }) => variant === "installed") && (
        <Text as="p">No installed version was compared.</Text>
      )}
      {input.include_baseline &&
        !variants.some(({ variant }) => variant === "baseline") && (
          <Text as="p">The report doesn’t include a no-skill baseline.</Text>
        )}

      {report.comparisons.length > 0 && (
        <>
          <Text as="h4" weight="bold">
            Draft comparisons
          </Text>
          <ul>
            {report.comparisons.map(({ reference, improved, regressed }) => (
              <li key={reference}>
                <strong>Draft vs {variantLabels[reference]}</strong>
                <div>
                  Improved ({improved.length}): <FixtureIds ids={improved} />
                </div>
                <div>
                  Regressed ({regressed.length}): <FixtureIds ids={regressed} />
                </div>
              </li>
            ))}
          </ul>
        </>
      )}

      <Text as="h4" weight="bold">
        Per-case outcomes
      </Text>
      <ol className={styles.outcomes}>
        {input.cases.map(
          ({ id, prompt, should_trigger, output_contains, workflow_mode }) => (
            <li key={id}>
              <h5 className={styles.caseHeading}>
                Case <bdi>{id}</bdi>
              </h5>
              <p dir="auto" className={styles.literal}>
                {prompt}
              </p>
              <Text as="p">
                Expected: {should_trigger ? "Trigger" : "Do not trigger"}
                {workflow_mode && ` · Startup: ${workflow_mode}`}
              </Text>
              {output_contains && (
                <Text as="p">
                  Expected output substring: <bdi>{output_contains}</bdi>
                </Text>
              )}
              <ul>
                {variants.map(({ variant, resultsById }) => {
                  const result = resultsById.get(id);
                  return (
                    <li key={variant}>
                      <strong>{variantLabels[variant]}:</strong>{" "}
                      {result ? (
                        <>
                          {result.passed ? "Pass" : "Fail"} —{" "}
                          {result.triggered ? "Triggered" : "Did not trigger"}
                          {output_contains && (
                            <span>
                              {" "}
                              · Output assertion:{" "}
                              {result.output_passed === undefined
                                ? "Not run"
                                : result.output_passed
                                  ? "Pass"
                                  : "Fail"}
                            </span>
                          )}
                          {metricLabels.map(([key, label, unit]) => {
                            const metric = result.metrics?.[key];
                            return (
                              metric !== undefined && (
                                <span key={key}>
                                  {" "}
                                  · {label}: {metric} {unit}
                                </span>
                              )
                            );
                          })}
                        </>
                      ) : (
                        "No outcome"
                      )}
                    </li>
                  );
                })}
              </ul>
            </li>
          ),
        )}
      </ol>
    </div>
  );
}

function FixtureIds({ ids }: { ids: readonly string[] }) {
  if (ids.length === 0) return "None";
  return ids.map((id, index) => (
    <bdi key={id}>
      {id}
      {index < ids.length - 1 ? ", " : ""}
    </bdi>
  ));
}

export function SkillAuthorComparisonPanel({
  cases,
  onCasesChange,
  baseline,
  state,
  onRunOffline,
  onRunLive,
  onCancel,
  liveReady = true,
  workflowFixtures,
  previous,
}: SkillAuthorComparisonPanelProps) {
  const panelId = useId();
  const headingId = `${panelId}-heading`;
  const liveNoticeId = `${panelId}-live-notice`;
  const loading = state.status === "loading";
  const problem = fixtureProblem(cases);
  const input = { cases, include_baseline: baseline?.included ?? false };
  const stale = state.status === "success" && !sameInput(state.input, input);
  const canRun = !loading && !problem;

  return (
    <section className={styles.panel} aria-labelledby={headingId}>
      <Text as="h3" size="3" weight="bold" id={headingId}>
        Skill Author comparison
      </Text>
      <Text as="p">
        Check whether the draft triggers for the right prompts. Comparisons do
        not save the skill.
      </Text>
      {([true, false] as const).map((shouldTrigger) => {
        const polarity = shouldTrigger ? "positive" : "negative";
        const title = shouldTrigger ? "Positive" : "Negative";
        const group = cases.filter(
          (fixture) => fixture.should_trigger === shouldTrigger,
        );
        return (
          <fieldset key={polarity} className={styles.group} disabled={loading}>
            <legend>
              {title} prompts (
              {shouldTrigger ? "should trigger" : "should not trigger"})
            </legend>
            {group.map(
              ({ id, prompt, output_contains, workflow_mode }, index) => {
                const promptId = `${panelId}-${polarity}-${index}`;
                const label = `${title} prompt ${index + 1}`;
                const patch = (changes: Partial<SkillAuthorFixtureCase>) =>
                  onCasesChange(
                    cases.map((fixture) =>
                      fixture.id === id ? { ...fixture, ...changes } : fixture,
                    ),
                  );
                return (
                  <div className={styles.fixture} key={id}>
                    <FieldStack
                      label={label}
                      htmlFor={promptId}
                      control={
                        <FieldTextarea
                          id={promptId}
                          dir="auto"
                          spellCheck={false}
                          value={prompt}
                          rows={2}
                          placeholder={
                            shouldTrigger
                              ? "Organize these notes into an outline."
                              : "Convert 10 kilometers to miles."
                          }
                          onChange={(prompt) => patch({ prompt })}
                        />
                      }
                    />
                    <details>
                      <summary>Fixture options</summary>
                      <label>
                        Output contains (Live only)
                        <input
                          value={output_contains ?? ""}
                          maxLength={512}
                          onChange={(event) =>
                            patch({
                              output_contains: event.target.value || undefined,
                            })
                          }
                        />
                      </label>
                      {workflowFixtures && (
                        <label>
                          Workflow startup mode (optional)
                          <input
                            value={workflow_mode ?? ""}
                            maxLength={64}
                            placeholder="review or task_planner"
                            onChange={(event) =>
                              patch({
                                workflow_mode: event.target.value || undefined,
                              })
                            }
                          />
                        </label>
                      )}
                    </details>
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      aria-label={`Remove ${label.toLowerCase()}`}
                      onClick={() =>
                        onCasesChange(
                          cases.filter((fixture) => fixture.id !== id),
                        )
                      }
                    >
                      Remove
                    </Button>
                  </div>
                );
              },
            )}
            <Button
              type="button"
              variant="soft"
              size="sm"
              disabled={cases.length >= MAX_CASES}
              onClick={() =>
                onCasesChange([
                  ...cases,
                  {
                    id: nextCaseId(cases, polarity),
                    prompt: "",
                    should_trigger: shouldTrigger,
                  },
                ])
              }
            >
              Add {polarity} prompt
            </Button>
          </fieldset>
        );
      })}
      {baseline && (
        <Switch
          label="Include no-skill baseline"
          checked={baseline.included}
          onCheckedChange={baseline.onIncludedChange}
          disabled={loading}
        />
      )}
      <Text as="p">
        Offline runs check automatic prompt matching in isolation without a
        model. They do not use workspace paths, companion files, or other
        skills.
      </Text>
      {onRunLive && (
        <Text as="p" id={liveNoticeId}>
          Live runs may send these prompts to the configured model provider and
          use tokens.
        </Text>
      )}
      <div className={styles.actions}>
        <Button
          type="button"
          disabled={!canRun}
          onClick={() => onRunOffline(input)}
        >
          Run Offline
        </Button>
        {onRunLive && (
          <Button
            type="button"
            variant="soft"
            aria-describedby={liveNoticeId}
            disabled={!canRun || !liveReady}
            onClick={() => onRunLive(input)}
          >
            Run Live
          </Button>
        )}
        {loading && onCancel && (
          <Button type="button" variant="ghost" onClick={onCancel}>
            Cancel run
          </Button>
        )}
      </div>
      {problem && <Text as="p">{problem}</Text>}
      <div role="status">
        {state.status === "loading" &&
          `Running ${modeLabels[state.mode]} comparison…`}
        {state.status === "success" &&
          (stale
            ? `${
                modeLabels[state.mode]
              } results are from an earlier set of prompts or baseline setting. Run again to update them.`
            : `${modeLabels[state.mode]} comparison complete.`)}
      </div>
      {state.status === "error" && (
        <div role="alert">
          <strong>{modeLabels[state.mode]} comparison failed.</strong>{" "}
          <bdi className={styles.literal}>{state.message}</bdi>
        </div>
      )}
      {state.status === "success" && (
        <section aria-label={`${modeLabels[state.mode]} results`}>
          <Text as="h4" weight="bold">
            {modeLabels[state.mode]} results
          </Text>
          <ComparisonReport report={state.report} input={state.input} />
        </section>
      )}
      {previous && (
        <details>
          <summary>
            {modeLabels[previous.mode]} results
            {!sameInput(previous.input, input) && " (earlier fixtures)"}
          </summary>
          <ComparisonReport report={previous.report} input={previous.input} />
        </details>
      )}
    </section>
  );
}
