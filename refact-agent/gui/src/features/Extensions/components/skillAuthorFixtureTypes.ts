// Serialized fixture cases and reports from refact-skills/src/fixture_eval.rs.
// The evaluator omits unavailable variants and unmeasured metrics.
export type SkillAuthorFixtureCase = Readonly<{
  id: string;
  prompt: string;
  should_trigger: boolean;
  output_contains?: string;
  workflow_mode?: string;
}>;

export type SkillAuthorFixtureVariant = "draft" | "installed" | "baseline";

type Metrics<T> = Readonly<{
  latency_ms?: T;
  input_tokens?: T;
  output_tokens?: T;
}>;

type MetricTotal = Readonly<{ samples: number; total: number }>;

export type SkillAuthorFixtureCaseResult = Readonly<{
  id: string;
  should_trigger: boolean;
  triggered: boolean;
  passed: boolean;
  output_passed?: boolean;
  metrics?: Metrics<number>;
}>;

export type SkillAuthorFixtureVariantReport = Readonly<{
  variant: SkillAuthorFixtureVariant;
  passed: number;
  failed: number;
  cases: readonly SkillAuthorFixtureCaseResult[];
  metrics?: Metrics<MetricTotal>;
}>;

export type SkillAuthorFixtureReport = Readonly<{
  variants: readonly SkillAuthorFixtureVariantReport[];
  comparisons: readonly Readonly<{
    reference: Exclude<SkillAuthorFixtureVariant, "draft">;
    improved: readonly string[];
    regressed: readonly string[];
  }>[];
}>;

/** UI inputs only. The caller supplies the draft and any reference snapshots. */
export type SkillAuthorComparisonInput = Readonly<{
  cases: readonly SkillAuthorFixtureCase[];
  include_baseline: boolean;
}>;

export type SkillAuthorComparisonMode = "offline" | "live";

export type SkillAuthorComparisonState =
  | { status: "idle" }
  | { status: "loading"; mode: SkillAuthorComparisonMode }
  | { status: "error"; mode: SkillAuthorComparisonMode; message: string }
  | {
      status: "success";
      mode: SkillAuthorComparisonMode;
      /** The input captured for this run, not the current form values. */
      input: SkillAuthorComparisonInput;
      report: SkillAuthorFixtureReport;
    };
