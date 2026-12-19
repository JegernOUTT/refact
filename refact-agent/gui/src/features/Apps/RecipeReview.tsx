import { useRef, useState } from "react";
import { Button, Dialog, FieldError } from "../../components/ui";
import {
  schedulerErrorMessage,
  useRunWithReceiptMutation,
  useGetAutomationsQuery,
} from "../../services/refact/schedulerApi";
import { supportsDefinition } from "../Scheduler/automationTypes";
import styles from "./AppRecipe.module.css";

function summarizeReceipt(outcome: Record<string, unknown>) {
  if (outcome.kind === "command" && Number.isSafeInteger(outcome.exit_code))
    return {
      ok: outcome.exit_code === 0,
      text: `Command exit code: ${String(
        outcome.exit_code,
      )}. This is not a test count.`,
    };
  if (outcome.kind === "agent_turn" && typeof outcome.accepted === "boolean")
    return {
      ok: outcome.accepted,
      text: outcome.accepted
        ? "Agent turn accepted, not completed."
        : "Agent turn was not accepted.",
    };
  if (outcome.kind === "collect" && typeof outcome.state === "string")
    return {
      ok: outcome.state === "data",
      text: `Collector status: ${outcome.state}.`,
    };
  return {
    ok: false,
    text: "Unknown execution outcome. Check Automations before requesting another run.",
  };
}

export function RecipeReview({
  id,
  appId,
  revision,
  hasArguments,
  isCurrent,
  onClose,
}: {
  id: string;
  appId: string;
  revision: string;
  hasArguments: boolean;
  isCurrent: () => boolean;
  onClose: () => void;
}) {
  const [open, setOpen] = useState(false);
  const [result, setResult] = useState<{ ok: boolean; text: string }>();
  const [control, { isLoading }] = useRunWithReceiptMutation();
  const query = useGetAutomationsQuery({ id });
  const entry = query.data?.definitions.find(
    (item) => item.definition.id === id,
  );
  const definition = entry?.definition;
  const catalog = query.data?.catalog_revision;
  const [reviewed, setReviewed] = useState<number>();
  const submitted = useRef(false);
  const allowed =
    !hasArguments &&
    !query.error &&
    definition?.enabled &&
    supportsDefinition(definition) &&
    definition.action.kind !== "transform" &&
    entry?.status.authorization === "approved" &&
    entry.capabilities?.desired_control.includes("run_now");
  const changed = reviewed !== catalog;
  const run = async () => {
    if (!allowed || changed || submitted.current || catalog === undefined)
      return;
    if (!isCurrent()) {
      setResult({ ok: false, text: "App view changed. Request a new review." });
      return;
    }
    submitted.current = true;
    try {
      const receipt = await control({
        id,
        expected_catalog_revision: catalog,
        expected_revision: definition.revision,
      }).unwrap();
      const outcome = summarizeReceipt(receipt.outcome);
      setResult({
        ok: outcome.ok,
        text: `Run ${receipt.runId} · ${outcome.text}`,
      });
    } catch (error) {
      setResult({ ok: false, text: schedulerErrorMessage(error) });
    }
  };
  return (
    <div className={styles.notice}>
      <strong>
        App request: <bdi>{id}</bdi>
      </strong>
      <Button
        size="sm"
        onClick={() => {
          setReviewed(catalog);
          setOpen(true);
        }}
        disabled={query.isLoading}
      >
        Review recipe
      </Button>
      <Button size="sm" variant="ghost" onClick={onClose}>
        Dismiss
      </Button>
      <Dialog
        open={open}
        onOpenChange={(next) => {
          if (!next && !isLoading) onClose();
        }}
      >
        <Dialog.Content>
          <Dialog.Title>Run project automation?</Dialog.Title>
          <Dialog.Description>
            Requested by App {appId} at revision {revision}. This will run the
            registered definition exactly as shown, without App-supplied
            arguments.
          </Dialog.Description>
          {definition && (
            <>
              <h3>
                <bdi>{definition.id}</bdi> · revision {definition.revision}
              </h3>
              <pre className={styles.definition}>
                {JSON.stringify(
                  {
                    action: definition.action,
                    deliveries: definition.deliveries,
                    policy: definition.policy,
                  },
                  null,
                  2,
                )}
              </pre>
            </>
          )}
          {result ? (
            result.ok ? (
              <p role="status">{result.text}</p>
            ) : (
              <FieldError>{result.text}</FieldError>
            )
          ) : hasArguments ? (
            <FieldError>
              This project runner only accepts fixed recipes. The App supplied
              arguments, so this request cannot run.
            </FieldError>
          ) : changed ? (
            <FieldError>
              Project definitions changed. Dismiss and request a new review.
            </FieldError>
          ) : !allowed ? (
            <FieldError>
              Only enabled, approved project commands, agent turns or collectors
              can run. Check Automations for access and status.
            </FieldError>
          ) : null}
          <Dialog.Footer>
            <Button disabled={isLoading} variant="soft" onClick={onClose}>
              {result ? "Close" : "Cancel"}
            </Button>
            {!result && (
              <Button
                disabled={!allowed || changed || isLoading}
                loading={isLoading}
                onClick={() => {
                  void run();
                }}
              >
                Run once
              </Button>
            )}
          </Dialog.Footer>
        </Dialog.Content>
      </Dialog>
    </div>
  );
}
