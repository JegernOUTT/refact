import type { StageMarketplaceSkillResponse } from "../../services/refact/extensionsMarketplace";
import type { StagedSkillReviewSnapshot } from "./StagedSkillReviewPanel";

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
