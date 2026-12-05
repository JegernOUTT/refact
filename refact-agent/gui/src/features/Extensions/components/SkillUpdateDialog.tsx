import { useState } from "react";
import { Button, Dialog, FieldError } from "../../../components/ui";
import {
  type SkillUpdateRequest,
  type SkillUpdateResult,
  useDecideSkillUpdateMutation,
  useStageSkillUpdateMutation,
} from "../../../services/refact/extensionsMarketplace";
import { toStagedSkillReviewSnapshot } from "../../ExtensionsMarketplace/MarketplaceInstallDialog";
import { StagedSkillReviewPanel } from "../../SkillsMarketplace/StagedSkillReviewPanel";

function resultMessage(result: SkillUpdateResult) {
  switch (result.status) {
    case "no_tracked_source":
      return "This skill has no tracked upstream source.";
    case "current":
      return "The installed skill already matches upstream.";
    case "pinned":
      return "The installed skill matches its pinned revision.";
    case "upstream_unavailable":
      return `Upstream is unavailable: ${result.message}`;
    case "cancelled":
      return "Update cancelled. No files were changed.";
    case "updated":
      return "Skill updated. New activations use the updated pack.";
    case "update_available":
      return null;
  }
}

function errorMessage(error: unknown) {
  if (typeof error === "object" && error !== null && "data" in error) {
    const data = error.data;
    if (
      typeof data === "object" &&
      data !== null &&
      "detail" in data &&
      typeof data.detail === "string"
    )
      return data.detail;
  }
  return "The update could not be completed. Check again before retrying.";
}

export function SkillUpdateDialog({
  target,
  onClose,
}: {
  target: SkillUpdateRequest;
  onClose: () => void;
}) {
  const [result, setResult] = useState<SkillUpdateResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [check, { isLoading: checking }] = useStageSkillUpdateMutation();
  const [decide, { isLoading: deciding }] = useDecideSkillUpdateMutation();
  const staged = result?.status === "update_available" ? result : null;
  const busy = checking || deciding;
  const prior = staged?.review.installed_revision;
  const revision =
    prior?.commit ??
    prior?.version ??
    prior?.source_digest ??
    prior?.bundle_digest;

  async function checkForUpdate() {
    setError(null);
    setResult(null);
    try {
      setResult(await check(target).unwrap());
    } catch (e) {
      setError(errorMessage(e));
    }
  }

  async function finish(confirmed: boolean) {
    if (!staged) return;
    setError(null);
    try {
      setResult(
        await decide({
          stage_id: staged.stage_id,
          digest: staged.review.digest,
          confirmed,
        }).unwrap(),
      );
    } catch (e) {
      setResult(null);
      setError(errorMessage(e));
    }
  }

  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open && !busy) {
          if (staged) void finish(false);
          else onClose();
        }
      }}
    >
      <Dialog.Content>
        <Dialog.Title>Update {target.skill_id}</Dialog.Title>
        <Dialog.Description>
          Check the tracked source for this {target.scope} skill. This may
          contact the upstream host.
        </Dialog.Description>
        {error && <FieldError>{error}</FieldError>}
        {result && !staged && <p role="status">{resultMessage(result)}</p>}
        {staged && (
          <div>
            <p>
              Destination: <code>{staged.review.destination?.path}</code>
            </p>
            {revision && (
              <p>
                Installed revision: <code>{revision}</code>
              </p>
            )}
            <p>
              The entire pack will be replaced. Local edits and paths absent
              upstream will be removed. No tools or permissions are granted.
            </p>
            <StagedSkillReviewPanel
              snapshot={toStagedSkillReviewSnapshot(staged.review)}
              headingLevel={3}
            />
          </div>
        )}
        {staged ? (
          <>
            <Button
              disabled={busy}
              variant="soft"
              onClick={() => void finish(false)}
            >
              Cancel update
            </Button>
            <Button disabled={busy} onClick={() => void finish(true)}>
              Replace installed skill
            </Button>
          </>
        ) : (
          <>
            <Button disabled={busy} variant="soft" onClick={onClose}>
              Close
            </Button>
            {result?.status !== "updated" && (
              <Button disabled={busy} onClick={() => void checkForUpdate()}>
                {checking ? "Checking…" : "Check upstream"}
              </Button>
            )}
          </>
        )}
      </Dialog.Content>
    </Dialog>
  );
}
