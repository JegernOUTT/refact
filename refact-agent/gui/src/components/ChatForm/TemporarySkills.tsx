import { useState } from "react";
import { Badge, Button, FieldText } from "../ui";
import { useSkillsStatus } from "../../hooks/useSkillsStatus";
import { commandsApi } from "../../services/refact/commands";
import { PublicSkillCatalogs } from "../../features/SkillsMarketplace/PublicSkillCatalogs";
import { StagedSkillReviewPanel } from "../../features/SkillsMarketplace/StagedSkillReviewPanel";
import { toStagedSkillReviewSnapshot } from "../../features/ExtensionsMarketplace/MarketplaceInstallDialog";
import {
  useApproveTemporarySkillMutation,
  useGetSkillsMarketplaceQuery,
  useGetTemporarySkillsQuery,
  useInspectSkillSourceMutation,
  useReviewTemporarySkillMutation,
  type StageMarketplaceSkillResponse,
  type TemporarySkill,
  type TemporaryStageRequest,
} from "../../services/refact/extensionsMarketplace";
import styles from "./TemporarySkills.module.css";

type Review = {
  action: "enable" | "save";
  stage: StageMarketplaceSkillResponse;
};

export function TemporarySkills({
  chatId,
  onPick,
}: {
  chatId: string;
  onPick?: (command: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const [source, setSource] = useState("");
  const [query, setQuery] = useState("");
  const [prefix, setPrefix] = useState("");
  const [picking, setPicking] = useState(false);
  const [inspectionSource, setInspectionSource] =
    useState<TemporaryStageRequest | null>(null);
  const [review, setReview] = useState<Review | null>(null);
  const [authorize, setAuthorize] = useState<TemporarySkill | null>(null);
  const [feedback, setFeedback] = useState("");
  const [error, setError] = useState("");
  const { activeSkills, automaticContextOff } = useSkillsStatus(chatId);
  const {
    currentData: active,
    isError: snapshotsUnavailable,
    refetch,
  } = useGetTemporarySkillsQuery(chatId, {
    skip:
      !chatId ||
      (!open && !activeSkills.some(({ id }) => id.startsWith("temporary:"))),
    pollingInterval: 10000,
    refetchOnMountOrArgChange: true,
  });
  const {
    currentData: marketplace,
    isError: marketplaceUnavailable,
    isFetching: marketplaceLoading,
  } = useGetSkillsMarketplaceQuery(
    { q: query.trim() },
    { skip: !open || !query.trim() },
  );
  const [stage, { isLoading: staging }] = useReviewTemporarySkillMutation();
  const [approve, { isLoading: approving }] =
    useApproveTemporarySkillMutation();
  const [
    inspect,
    { data: inspection, isLoading: inspecting, reset: resetInspection },
  ] = useInspectSkillSourceMutation();
  const pickerQuery = `/${prefix.trim()}`;
  const picker = commandsApi.useGetCommandCompletionQuery(
    {
      chat_id: chatId,
      query: pickerQuery,
      cursor: pickerQuery.length,
      top_n: 128,
    },
    { skip: !open || !picking },
  );
  const picks =
    picker.currentData?.completions.filter(
      (command) =>
        picker.currentData?.completion_details?.[command]?.kind === "skill",
    ) ?? [];
  const busy = inspecting || staging || approving;

  function clearDecision() {
    setReview(null);
    setAuthorize(null);
  }

  async function inspectSource(
    request: TemporaryStageRequest,
    offset?: number,
  ) {
    setError("");
    setFeedback("");
    clearDecision();
    resetInspection();
    setInspectionSource(request);
    try {
      await inspect({ ...request, chat_id: chatId, offset }).unwrap();
    } catch (failure) {
      setError(errorText(failure));
    }
  }

  async function reviewSource(request: TemporaryStageRequest) {
    setError("");
    setFeedback("");
    clearDecision();
    try {
      const result = await stage({ chatId, request }).unwrap();
      setReview({ action: "enable", stage: result });
    } catch (failure) {
      setError(errorText(failure));
    }
  }

  async function reviewSave(skill: TemporarySkill) {
    setError("");
    setFeedback("");
    clearDecision();
    try {
      const result = await stage({
        chatId,
        request: { stage_id: skill.snapshot_id, digest: skill.digest },
      }).unwrap();
      setReview({ action: "save", stage: result });
    } catch (failure) {
      setError(errorText(failure, "save"));
      void refetch();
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
    const action = review?.action ?? "tools";
    setError("");
    // An attempt may consume the review even on failure. Retry from the source or card.
    clearDecision();
    try {
      const result = await approve({ chatId, action, request }).unwrap();
      setFeedback(
        action === "save"
          ? `${result.name} saved to project.`
          : action === "tools"
            ? `Tool discovery authorized for ${result.name}.`
            : `${result.name} enabled for this chat.`,
      );
    } catch (failure) {
      setError(errorText(failure, action));
    }
  }

  return (
    <section className={styles.panel} aria-label="Chat skills">
      <details
        onToggle={(event) => {
          if (event.target === event.currentTarget)
            setOpen(event.currentTarget.open);
        }}
      >
        <summary>Add skills to this chat</summary>
        <p>
          Pick an installed skill or enable a reviewed pack for this chat
          without installing it.
        </p>
        {onPick && (
          <details onToggle={(event) => setPicking(event.currentTarget.open)}>
            <summary>Pick a skill to invoke</summary>
            <FieldText
              aria-label="Filter invocable skills by name"
              value={prefix}
              onChange={setPrefix}
            />
            {picker.isFetching ? (
              <p role="status">Finding invocable skills…</p>
            ) : picker.isError ? (
              <p role="alert">
                Skill picker unavailable. Try typing / in the composer.
              </p>
            ) : picks.length === 0 ? (
              <p>
                No matching invocable skills. Search for a pack below or check
                Skills diagnostics.
              </p>
            ) : (
              <ul>
                {picks.map((command) => {
                  const detail =
                    picker.currentData?.completion_details?.[command];
                  return (
                    <li key={command}>
                      <Button
                        size="sm"
                        type="button"
                        onClick={() => onPick(command)}
                      >
                        {command}
                      </Button>{" "}
                      {detail?.argument_hint && (
                        <code>{detail.argument_hint}</code>
                      )}{" "}
                      {detail?.description}
                      {detail?.source && ` · ${detail.source}`}
                    </li>
                  );
                })}
              </ul>
            )}
          </details>
        )}
        <FieldText
          aria-label="Search cached skill marketplace"
          value={query}
          onChange={setQuery}
          placeholder="Search cached skill marketplace"
        />
        {query.trim() &&
          (marketplaceLoading ? (
            <p role="status">Searching cached marketplace…</p>
          ) : marketplaceUnavailable ? (
            <p role="alert">
              Cached marketplace unavailable. Try a direct source.
            </p>
          ) : marketplace?.items.length ? (
            <ul>
              {marketplace.items.slice(0, 12).map((item) => (
                <li key={`${item.source_id}/${item.id}`}>
                  {item.name} ({item.source_label})
                  {item.installed_scopes.length > 0 && (
                    <Badge tone="success">Installed</Badge>
                  )}{" "}
                  <Button
                    size="sm"
                    type="button"
                    disabled={busy}
                    onClick={() => {
                      resetInspection();
                      void reviewSource({
                        source: `marketplace:${item.source_id}/${item.id}`,
                      });
                    }}
                  >
                    Review {item.name} for this chat
                  </Button>
                </li>
              ))}
            </ul>
          ) : (
            <p>No cached marketplace matches.</p>
          ))}
        {open && (
          <PublicSkillCatalogs
            disabled={busy}
            onReview={(id) =>
              void inspectSource({ source: id, allow_network: true })
            }
          />
        )}
        <FieldText
          aria-label="Skill source"
          value={source}
          onChange={setSource}
          placeholder="HTTPS pack URL, catalog ID, or project-relative folder"
        />
        <p>
          Inspecting an HTTPS source or public catalog candidate may contact the
          source before approval. It cannot install or enable the pack.
        </p>
        <Button
          size="sm"
          type="button"
          disabled={busy || !source.trim()}
          onClick={() => {
            const selector = source.trim();
            void inspectSource({
              source: selector,
              allow_network: /^(https:\/\/|sk1_)/i.test(selector),
            });
          }}
        >
          Inspect source
        </Button>
        {inspection && inspectionSource && (
          <div>
            <p>
              Source: {inspection.source_label ?? inspectionSource.source}
              {inspection.version && ` · ${inspection.version}`}
            </p>
            <ul aria-label="Inspected skill packs">
              {inspection.results.map((pack) => (
                <li key={pack.candidate_id}>
                  <strong>{pack.name}</strong> · <code>{pack.revision}</code> ·{" "}
                  {pack.path || "Pack root"}
                  {pack.installed &&
                    ` · Installed (${pack.installed_scopes.join(", ")})`}
                  <p>{pack.description}</p>
                  <Button
                    size="sm"
                    type="button"
                    disabled={busy}
                    onClick={() =>
                      void reviewSource({
                        ...inspectionSource,
                        candidate_id: pack.candidate_id,
                      })
                    }
                  >
                    Review {pack.name} for this chat
                  </Button>
                </li>
              ))}
            </ul>
            {inspection.next_offset != null && (
              <Button
                size="sm"
                type="button"
                disabled={busy}
                onClick={() =>
                  void inspectSource(
                    inspectionSource,
                    inspection.next_offset ?? undefined,
                  )
                }
              >
                Next packs
              </Button>
            )}
          </div>
        )}
      </details>
      {automaticContextOff && (
        <p>
          Automatic skill context: Off. You can still invoke skills explicitly.
        </p>
      )}
      {(activeSkills.length > 0 || !!active?.length) && (
        <ul className={styles.cards} aria-label="Active skills">
          {activeSkills
            .filter(({ id }) => !id.startsWith("temporary:"))
            .map(({ id, revision, origin }) => (
              <li className={styles.card} key={id}>
                <strong>{id}</strong> <Badge tone="success">Active</Badge>{" "}
                {origin === "builtin_startup" && (
                  <Badge tone="muted">Refact workflow</Badge>
                )}{" "}
                {id.startsWith("mcp:") && (
                  <Badge tone="muted">MCP resource</Badge>
                )}{" "}
                {revision && <code>{revision}</code>}
              </li>
            ))}
          {!snapshotsUnavailable &&
            active?.map((skill) => (
              <li className={styles.card} key={skill.snapshot_id}>
                <strong>{skill.name}</strong>{" "}
                <Badge tone="success">Active</Badge>{" "}
                <Badge tone="muted">
                  {skill.saved ? "Saved to project" : "Temporary"}
                </Badge>{" "}
                {!skill.saved && (
                  <Button
                    size="sm"
                    type="button"
                    disabled={busy}
                    aria-label={`Save ${skill.name} to project`}
                    onClick={() => void reviewSave(skill)}
                  >
                    Save to project…
                  </Button>
                )}
                <div>
                  {skill.source && `${skill.source} · `}
                  <code>{skill.revision}</code> · Chat scope
                </div>
                {skill.has_tools &&
                  (skill.tools_authorized ? (
                    <p>
                      Tools discoverable in Code Mode; each call still requires
                      approval.
                    </p>
                  ) : (
                    <Button
                      size="sm"
                      type="button"
                      disabled={busy}
                      onClick={() => {
                        setReview(null);
                        setAuthorize(skill);
                        setFeedback("");
                        setError("");
                      }}
                    >
                      Review tool authorization
                    </Button>
                  ))}
              </li>
            ))}
        </ul>
      )}
      {snapshotsUnavailable && (
        <p role="alert">
          Live temporary skills unavailable.{" "}
          <Button size="sm" type="button" onClick={() => void refetch()}>
            Retry list
          </Button>
        </p>
      )}
      {busy && <p role="status">Waiting for the skill service…</p>}
      {review && (
        <>
          {review.stage.review.destination && (
            <p>
              Target project destination:{" "}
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
      {(review ?? authorize) && (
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
              clearDecision();
            }}
          >
            Cancel review
          </Button>
        </>
      )}
      {feedback && <p role="status">{feedback}</p>}
      {error && <p role="alert">{error}</p>}
    </section>
  );
}

function errorText(
  failure: unknown,
  action?: "save" | "enable" | "tools",
): string {
  const data = (failure as { data?: { detail?: unknown } } | null)?.data;
  const detail = typeof data?.detail === "string" ? data.detail : "";
  if (
    /expir|no longer active|not active in this chat|scope changed|does not match a current review/i.test(
      detail,
    )
  ) {
    return `Snapshot or review expired or is unavailable: ${detail}. If the snapshot is still listed, reopen its review; otherwise enable the pack again.`;
  }
  if (
    action === "save" &&
    /already exists|destination.*changed|conflict|overwrite|changed after/i.test(
      detail,
    )
  ) {
    return `Save conflict: ${detail}. Existing files were not replaced. Resolve the conflict, then retry from the skill card.`;
  }
  return `${detail || "Could not complete the skill action."} ${
    action === "save"
      ? "Retry from the skill card."
      : "Check the chat and source, then try again."
  }`;
}
