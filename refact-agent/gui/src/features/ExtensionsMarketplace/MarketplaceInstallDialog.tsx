import React, { useEffect, useRef, useState } from "react";
import classNames from "classnames";
import { AlertTriangle, File, Globe } from "lucide-react";
import type {
  ExtensionMarketplaceItem,
  SkillReviewApproval,
  StageMarketplaceSkillResponse,
} from "../../services/refact/extensionsMarketplace";
import {
  StagedSkillReviewPanel,
  type StagedSkillReviewSnapshot,
} from "../SkillsMarketplace/StagedSkillReviewPanel";
import {
  Badge,
  Button,
  Dialog,
  FieldText,
  Icon,
  SegmentedControl,
} from "../../components/ui";
import styles from "./ExtensionsMarketplace.module.css";

type MarketplaceInstallDialogProps = {
  open: boolean;
  item: ExtensionMarketplaceItem | null;
  hasProjectRoot: boolean;
  isInstalling: boolean;
  isConflict: boolean;
  error: string | null;
  onOpenChange: (open: boolean) => void;
  onStage?: (
    scope: "local" | "global",
    params: Record<string, string>,
    overwrite: boolean,
  ) => Promise<StageMarketplaceSkillResponse>;
  onInstall: (
    scope: "local" | "global",
    params: Record<string, string>,
    overwrite: boolean,
    approval?: SkillReviewApproval,
  ) => void;
};

export const MarketplaceInstallDialog: React.FC<
  MarketplaceInstallDialogProps
> = ({
  open,
  item,
  hasProjectRoot,
  isInstalling,
  isConflict,
  error,
  onOpenChange,
  onInstall,
  onStage,
}) => {
  const [scope, setScope] = useState<"local" | "global">(
    hasProjectRoot ? "local" : "global",
  );
  const [paramValues, setParamValues] = useState<
    Partial<Record<string, string>>
  >({});

  useEffect(() => {
    setScope(hasProjectRoot ? "local" : "global");
  }, [hasProjectRoot, item?.id]);

  useEffect(() => {
    if (item?.params && item.params.length > 0) {
      const defaults: Record<string, string> = {};
      for (const p of item.params) {
        defaults[p.name] = p.default ?? "";
      }
      setParamValues(defaults);
    } else {
      setParamValues({});
    }
  }, [item?.id, item?.params]);

  const [review, setReview] = useState<StageMarketplaceSkillResponse | null>(
    null,
  );
  const [stageError, setStageError] = useState<string | null>(null);
  const [canReviewReplacement, setCanReviewReplacement] = useState(false);
  const [isStaging, setIsStaging] = useState(false);
  const requestGeneration = useRef(0);
  useEffect(() => {
    requestGeneration.current += 1;
    setReview(null);
    setCanReviewReplacement(false);
    setStageError(null);
    setIsStaging(false);
  }, [open, item?.source_id, item?.id, scope, paramValues]);

  const handleInstallClick = async (overwrite: boolean) => {
    const params: Record<string, string> = {};
    for (const [k, v] of Object.entries(paramValues)) {
      if (v !== undefined) params[k] = v;
    }
    if (!onStage) {
      onInstall(scope, params, overwrite);
      return;
    }
    if (review) {
      setReview(null);
      onInstall(scope, params, review.review.change.kind === "update", {
        stage_id: review.stage_id,
        digest: review.review.digest,
      });
      return;
    }
    const generation = ++requestGeneration.current;
    setIsStaging(true);
    setStageError(null);
    try {
      const staged = await onStage(scope, params, overwrite);
      if (generation === requestGeneration.current) setReview(staged);
    } catch (err) {
      if (generation !== requestGeneration.current) return;
      if (
        err &&
        typeof err === "object" &&
        "status" in err &&
        err.status === 409
      ) {
        setCanReviewReplacement(true);
        setStageError(
          "Already installed in this scope. Review the replacement or select another scope.",
        );
      } else {
        const data =
          err && typeof err === "object" && "data" in err ? err.data : null;
        setStageError(
          typeof data === "string"
            ? data
            : "Unable to stage this skill for review.",
        );
      }
    } finally {
      if (generation === requestGeneration.current) setIsStaging(false);
    }
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <Dialog.Content className={styles.installDialogContent}>
        <Dialog.Title>Install {item?.kind}</Dialog.Title>
        <div className={styles.dialogStack}>
          <div className={styles.dialogStack}>
            <p className={styles.text}>{item?.name}</p>
            <p className={styles.mutedText}>
              {item?.description && item.description.length > 0
                ? item.description
                : "No description"}
            </p>
            {item?.kind === "subagent" && (
              <p className={styles.smallText}>
                Installs as editable Refact YAML under `.refact/subagents` or
                your global config.
              </p>
            )}
          </div>

          <div className={styles.filterRow}>
            <Badge tone="muted">{item?.source_label}</Badge>
            {item?.tags.map((tag) => (
              <Badge key={tag} tone="muted">
                {tag}
              </Badge>
            ))}
          </div>

          <div className={styles.installScope}>
            <p className={styles.smallText}>Install to:</p>
            {hasProjectRoot ? (
              <SegmentedControl
                size="sm"
                value={scope}
                onValueChange={(value) => setScope(value as "local" | "global")}
                options={[
                  {
                    value: "global",
                    label: (
                      <span className={styles.dialogHeader}>
                        <Icon icon={Globe} size="sm" tone="muted" /> Global
                      </span>
                    ),
                  },
                  {
                    value: "local",
                    label: (
                      <span className={styles.dialogHeader}>
                        <Icon icon={File} size="sm" tone="muted" /> Project
                      </span>
                    ),
                  },
                ]}
              />
            ) : (
              <Badge tone="muted">
                <span className={styles.dialogHeader}>
                  <Icon icon={Globe} size="sm" tone="muted" /> Global only (no
                  project open)
                </span>
              </Badge>
            )}
          </div>

          {item?.params && item.params.length > 0 && (
            <div className={styles.paramsStack}>
              <p className={styles.smallText}>Parameters</p>
              {item.params.map((param) => (
                <label key={param.name} className={styles.paramField}>
                  <span className={styles.smallText}>
                    {param.label || param.name}
                    {param.required && " *"}
                  </span>
                  <FieldText
                    placeholder={param.default ?? `Enter ${param.name}…`}
                    value={paramValues[param.name] ?? ""}
                    onChange={(nextValue) =>
                      setParamValues((prev) => ({
                        ...prev,
                        [param.name]: nextValue,
                      }))
                    }
                  />
                </label>
              ))}
            </div>
          )}

          {isConflict && !onStage && (
            <div className={classNames(styles.notice, styles.noticeWarning)}>
              <Icon icon={AlertTriangle} tone="warning" />
              <p className={styles.smallText}>
                Already installed in this scope. Click{" "}
                <strong>Overwrite</strong> to replace it, or switch the scope
                above.
              </p>
            </div>
          )}

          {error && (!isConflict || onStage) && (
            <p className={styles.errorText}>{error}</p>
          )}
          {stageError && (
            <p role="alert" className={styles.errorText}>
              {stageError}
            </p>
          )}
          {review && (
            <>
              {review.review.destination && (
                <p className={styles.smallText}>
                  Install destination ({review.review.destination.scope}):{" "}
                  <code>{review.review.destination.path}</code>
                </p>
              )}
              <StagedSkillReviewPanel
                snapshot={toStagedSkillReviewSnapshot(review.review)}
                headingLevel={3}
              />
            </>
          )}
        </div>

        <div className={styles.cardActionRow}>
          <Dialog.Close asChild>
            <Button variant="soft">Cancel</Button>
          </Dialog.Close>
          {onStage ? (
            <Button
              variant="primary"
              loading={isStaging || isInstalling}
              disabled={!item || isStaging || isInstalling}
              onClick={() => void handleInstallClick(canReviewReplacement)}
            >
              {review
                ? review.review.change.kind === "update"
                  ? "Apply reviewed update"
                  : "Install reviewed skill"
                : canReviewReplacement
                  ? "Review replacement"
                  : "Review skill"}
            </Button>
          ) : isConflict ? (
            <Button
              variant="primary"
              onClick={() => void handleInstallClick(true)}
              disabled={!item || isInstalling}
              loading={isInstalling}
            >
              {isInstalling ? "Overwriting…" : "Overwrite"}
            </Button>
          ) : (
            <Button
              variant="primary"
              onClick={() => void handleInstallClick(false)}
              disabled={!item || isInstalling}
              loading={isInstalling}
            >
              {isInstalling ? "Installing…" : "Install"}
            </Button>
          )}
        </div>
      </Dialog.Content>
    </Dialog>
  );
};

export function toStagedSkillReviewSnapshot(
  review: StageMarketplaceSkillResponse["review"],
): StagedSkillReviewSnapshot {
  const labels = {
    platform_any_of: "Platform (any of)",
    binary: "Executable",
    binary_any_of: "Executable (any of)",
    runtime: "Runtime",
    environment: "Environment variable",
  };
  const observations = {
    present: "present",
    absent: "absent",
    unknown: "not verified",
  };
  return {
    ...review,
    provenance: { ...review.provenance, source: review.origin },
    inlineHooks: review.inline_hooks,
    prerequisites: [
      ...review.prerequisites.checks.map(({ kind, status, names }) => ({
        name: `${labels[kind]}: ${names.map(({ name }) => name).join(" or ")}`,
        status,
        detail: names
          .map(
            ({ name, observation }) => `${name}: ${observations[observation]}`,
          )
          .join("; "),
      })),
      ...(review.compatibility_declared
        ? [
            {
              name: "Author compatibility declaration",
              status: "unknown" as const,
              detail: "Informational only; not evaluated",
            },
          ]
        : []),
    ],
  };
}
