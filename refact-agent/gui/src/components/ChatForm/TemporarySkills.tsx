import { useState } from "react";
import { Button, FieldText } from "../ui";
import { StagedSkillReviewPanel } from "../../features/SkillsMarketplace/StagedSkillReviewPanel";
import { toStagedSkillReviewSnapshot } from "../../features/ExtensionsMarketplace/MarketplaceInstallDialog";
import {
  useApproveTemporarySkillMutation,
  useGetSkillsMarketplaceQuery,
  useGetTemporarySkillsQuery,
  useReviewTemporarySkillMutation,
  type StageMarketplaceSkillResponse,
  type TemporarySkill,
} from "../../services/refact/extensionsMarketplace";

export function TemporarySkills({ chatId }: { chatId: string }) {
  const [open, setOpen] = useState(false);
  const [source, setSource] = useState("");
  const [query, setQuery] = useState("");
  const [review, setReview] = useState<{
    action: "enable" | "save";
    stage: StageMarketplaceSkillResponse;
  } | null>(null);
  const [authorize, setAuthorize] = useState<TemporarySkill | null>(null);
  const [error, setError] = useState("");
  const { currentData: active } = useGetTemporarySkillsQuery(chatId, {
    skip: !open,
    pollingInterval: 10000,
    refetchOnMountOrArgChange: true,
  });
  const { currentData: marketplace } = useGetSkillsMarketplaceQuery(undefined, {
    skip: !open || !query.trim(),
  });
  const [stage, { isLoading: staging }] = useReviewTemporarySkillMutation();
  const [approve, { isLoading: approving }] =
    useApproveTemporarySkillMutation();
  const busy = staging || approving;

  async function reviewSource(selector: string) {
    setError("");
    setReview(null);
    setAuthorize(null);
    try {
      const stageResult = await stage({
        chatId,
        request: {
          source: selector,
          allow_network: /^(https:\/\/|sk1_)/i.test(selector),
        },
      }).unwrap();
      setReview({ action: "enable", stage: stageResult });
    } catch (failure) {
      setError(errorText(failure));
    }
  }

  async function reviewSave(skill: TemporarySkill) {
    setError("");
    setReview(null);
    setAuthorize(null);
    try {
      const stageResult = await stage({
        chatId,
        request: { stage_id: skill.snapshot_id, digest: skill.digest },
      }).unwrap();
      setReview({ action: "save", stage: stageResult });
    } catch (failure) {
      setError(errorText(failure));
    }
  }

  async function confirm() {
    const request = review
      ? { stage_id: review.stage.stage_id, digest: review.stage.review.digest }
      : authorize && {
          stage_id: authorize.snapshot_id,
          digest: authorize.digest,
        };
    if (!request) return;
    setError("");
    try {
      await approve({
        chatId,
        action: review?.action ?? "tools",
        request,
      }).unwrap();
      setReview(null);
      setAuthorize(null);
    } catch (failure) {
      setError(errorText(failure));
    }
  }

  return (
    <details onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>Skills for this chat</summary>
      {open && (
        <>
          <p>Enable a reviewed snapshot for this chat without installing it.</p>
          <FieldText
            aria-label="Search cached skill marketplace"
            value={query}
            onChange={setQuery}
            placeholder="Search cached skill marketplace"
          />
          {query.trim() && (
            <ul>
              {marketplace?.items
                .filter((item) =>
                  `${item.name} ${item.description}`
                    .toLowerCase()
                    .includes(query.trim().toLowerCase()),
                )
                .slice(0, 12)
                .map((item) => (
                  <li key={`${item.source_id}/${item.id}`}>
                    {item.name} ({item.source_label}){" "}
                    <Button
                      size="sm"
                      type="button"
                      disabled={busy}
                      onClick={() =>
                        void reviewSource(
                          `marketplace:${item.source_id}/${item.id}`,
                        )
                      }
                    >
                      Review for this chat
                    </Button>
                  </li>
                ))}
            </ul>
          )}
          <FieldText
            aria-label="Skill source"
            value={source}
            onChange={setSource}
            placeholder="HTTPS pack URL, catalog ID, or project-relative folder"
          />
          <Button
            size="sm"
            type="button"
            disabled={busy || !source.trim()}
            onClick={() => void reviewSource(source.trim())}
          >
            Read source and review
          </Button>
          <ul aria-label="Skills enabled for this chat">
            {active?.map((skill) => (
              <li key={skill.snapshot_id}>
                {skill.name} — {skill.saved ? "Saved to project" : "Temporary"}{" "}
                {!skill.saved && (
                  <Button
                    size="sm"
                    type="button"
                    disabled={busy}
                    onClick={() => void reviewSave(skill)}
                  >
                    Save to project…
                  </Button>
                )}{" "}
                {skill.has_tools &&
                  (skill.tools_authorized ? (
                    "Tools available in Code Mode; calls still require approval"
                  ) : (
                    <Button
                      size="sm"
                      type="button"
                      disabled={busy}
                      onClick={() => {
                        setReview(null);
                        setAuthorize(skill);
                        setError("");
                      }}
                    >
                      Review tool authorization
                    </Button>
                  ))}
              </li>
            ))}
          </ul>
          {review && (
            <>
              {review.stage.review.destination && (
                <p>
                  Destination:{" "}
                  <code>{review.stage.review.destination.path}</code>
                </p>
              )}
              <StagedSkillReviewPanel
                snapshot={toStagedSkillReviewSnapshot(review.stage.review)}
                headingLevel={3}
              />
              {review.stage.review.invocation && (
                <div>
                  <strong>Invocation settings</strong>
                  <pre>
                    {JSON.stringify(review.stage.review.invocation, null, 2)}
                  </pre>
                </div>
              )}
            </>
          )}
          {authorize && (
            <p>
              Allow Code Mode to discover tools from{" "}
              <strong>{authorize.name}</strong>, revision{" "}
              <code>{authorize.revision}</code>, digest{" "}
              <code>{authorize.digest}</code>? Each tool call still requires
              separate approval.
            </p>
          )}
          {(review || authorize) && (
            <>
              <Button
                type="button"
                size="sm"
                disabled={busy}
                onClick={() => void confirm()}
              >
                {review?.action === "enable"
                  ? "Enable for this chat"
                  : review?.action === "save"
                    ? "Save to project"
                    : "Authorize tools for this snapshot"}
              </Button>
              <Button
                type="button"
                size="sm"
                disabled={busy}
                onClick={() => {
                  setReview(null);
                  setAuthorize(null);
                }}
              >
                Cancel review
              </Button>
            </>
          )}
          {error && <p role="alert">{error}</p>}
        </>
      )}
    </details>
  );
}

function errorText(failure: unknown): string {
  const data = (failure as { data?: { detail?: unknown } } | null)?.data;
  return typeof data?.detail === "string"
    ? data.detail
    : "Could not complete the skill action. Check the chat and source, then try again.";
}
