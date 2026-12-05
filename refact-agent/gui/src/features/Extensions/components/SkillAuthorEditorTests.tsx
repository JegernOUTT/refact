import { useEffect, useId, useRef, useState } from "react";
import { FieldSelect, FieldStack, FieldText } from "../../../components/ui";
import { useAppSelector } from "../../../hooks/useAppSelector";
import { selectCapsModelSnapshot } from "../../../services/refact/caps";
import {
  useEvaluateSkillMutation,
  type SkillAuthorDraft,
} from "../../../services/refact/extensions";
import { SkillAuthorComparisonPanel } from "./SkillAuthorComparisonPanel";
import type {
  SkillAuthorComparisonInput,
  SkillAuthorComparisonMode,
  SkillAuthorComparisonState,
  SkillAuthorFixtureCase,
} from "./skillAuthorFixtureTypes";

type Success = Extract<SkillAuthorComparisonState, { status: "success" }>;
type Props = {
  name: string;
  draftId?: string;
  draft: SkillAuthorDraft;
  installedContent?: string;
  shipped: boolean;
};

function compareError(error: unknown) {
  if (
    error &&
    typeof error === "object" &&
    "data" in error &&
    typeof error.data === "string"
  ) {
    return error.data;
  }
  return "Could not run Skill Author evaluation.";
}

export function SkillAuthorEditorTests({
  name,
  draftId,
  draft,
  installedContent,
  shipped,
}: Props) {
  const liveId = useId();
  const [cases, setCases] = useState<readonly SkillAuthorFixtureCase[]>([]);
  const [baseline, setBaseline] = useState(false);
  const [liveEnabled, setLiveEnabled] = useState(false);
  const [model, setModel] = useState("");
  const [outputBudget, setOutputBudget] = useState("256");
  const [run, setRun] = useState<{
    key: string;
    state: SkillAuthorComparisonState;
  }>();
  const [reports, setReports] = useState<
    Partial<Record<SkillAuthorComparisonMode, { key: string; state: Success }>>
  >({});
  const [evaluate] = useEvaluateSkillMutation();
  const pending = useRef<{ abort: () => void; reset: () => void }>();
  const snapshotKey = JSON.stringify([name, draftId, draft, installedContent]);

  useEffect(
    () => () => {
      pending.current?.abort();
      pending.current?.reset();
      pending.current = undefined;
    },
    [snapshotKey],
  );

  const caps = useAppSelector(selectCapsModelSnapshot);
  const models = Object.entries(caps?.chat_models ?? {})
    .filter(([, entry]) => entry.enabled)
    .map(([value]) => ({ value, label: value }));
  const budget = Number(outputBudget);
  const count =
    cases.length *
    (1 + Number(installedContent !== undefined) + Number(baseline));
  const liveReady =
    models.some(({ value }) => value === model) &&
    /^\d+$/.test(outputBudget) &&
    budget >= 32 &&
    budget <= 1024 &&
    count <= 12;
  const state: SkillAuthorComparisonState =
    run?.key === snapshotKey &&
    (run.state.status !== "loading" || pending.current)
      ? run.state
      : { status: "idle" };
  const other =
    state.status === "idle" || state.mode === "live"
      ? reports.offline
      : reports.live;

  async function start(
    input: SkillAuthorComparisonInput,
    mode: SkillAuthorComparisonMode,
  ) {
    if (pending.current) return;
    if (mode === "live" && (!liveEnabled || !liveReady)) return;
    setRun({ key: snapshotKey, state: { status: "loading", mode } });
    const request = evaluate({
      name,
      body: {
        ...input,
        draft,
        draft_id: draftId,
        live:
          mode === "live" ? { model, max_output_tokens: budget } : undefined,
      },
    });
    pending.current = request;
    try {
      const result = await request.unwrap();
      if (pending.current !== request) return;
      if ("detail" in result) {
        setRun({
          key: snapshotKey,
          state: { status: "error", mode, message: result.detail },
        });
      } else {
        const success = {
          key: snapshotKey,
          state: { status: "success", mode, input, report: result.report },
        } as const;
        setRun(success);
        setReports((prior) => ({ ...prior, [mode]: success }));
      }
    } catch (error) {
      if (pending.current === request) {
        setRun({
          key: snapshotKey,
          state: { status: "error", mode, message: compareError(error) },
        });
      }
    } finally {
      if (pending.current === request) {
        pending.current = undefined;
        request.reset();
      }
    }
  }

  function cancel() {
    pending.current?.abort();
    pending.current?.reset();
    pending.current = undefined;
    const prior = state.status === "loading" ? reports[state.mode] : undefined;
    setRun(prior?.key === snapshotKey ? prior : undefined);
  }

  return (
    <>
      <details onToggle={(event) => setLiveEnabled(event.currentTarget.open)}>
        <summary>Optional live model evaluation</summary>
        <p>
          Live runs send fixture prompts and selected skill instructions to your
          configured model provider. No tools, browsing, or execution are
          enabled.
        </p>
        <fieldset disabled={state.status === "loading"}>
          <legend>Live limits</legend>
          <FieldStack
            label="Evaluation model"
            htmlFor={`${liveId}-model`}
            control={
              <FieldSelect
                id={`${liveId}-model`}
                value={model}
                onChange={setModel}
                options={models}
                placeholder="Choose an enabled model"
              />
            }
          />
          <FieldStack
            label="Max output tokens per reply"
            htmlFor={`${liveId}-tokens`}
            control={
              <FieldText
                id={`${liveId}-tokens`}
                value={outputBudget}
                inputMode="numeric"
                onChange={setOutputBudget}
              />
            }
          />
          <p>
            {count} replies · up to 12 replies (32–1024 output tokens each) · 30
            seconds per reply, 90 seconds per run.
          </p>
        </fieldset>
      </details>
      <SkillAuthorComparisonPanel
        cases={cases}
        onCasesChange={setCases}
        baseline={{ included: baseline, onIncludedChange: setBaseline }}
        state={state}
        previous={other?.key === snapshotKey ? other.state : undefined}
        onRunOffline={(input) => void start(input, "offline")}
        onRunLive={
          liveEnabled ? (input) => void start(input, "live") : undefined
        }
        onCancel={cancel}
        liveReady={liveReady}
        workflowFixtures={shipped}
      />
    </>
  );
}
