import { useId } from "react";
import { Text } from "../../../components/ui/Text";
import styles from "./SkillLoadDiagnosticsPanel.module.css";

export type SkillLoadDiagnostic = {
  status:
    | "found"
    | "invalid"
    | "shadowed"
    | "missing-requirements"
    | "blocked-by-policy"
    | "manual-only"
    | "omitted-by-budget"
    | "offered-not-selected"
    | "active"
    | "unknown";
  source?: string;
  detail?: string;
};

export type SkillLoadDiagnosticsPanelProps = {
  skillName: string;
  /** In display order. Rows can describe different sources or loading stages. */
  diagnostics: readonly SkillLoadDiagnostic[];
};

const statusCopy: Record<
  SkillLoadDiagnostic["status"],
  { label: string; explanation: string }
> = {
  found: {
    label: "Found",
    explanation:
      "A source for this skill was found. That alone does not mean the skill was loaded.",
  },
  invalid: {
    label: "Invalid",
    explanation: "A source was found, but it did not contain a valid skill.",
  },
  shadowed: {
    label: "Shadowed",
    explanation:
      "Another source for this skill takes precedence over this one.",
  },
  "missing-requirements": {
    label: "Missing requirements",
    explanation:
      "This skill did not load because its requirements were not met.",
  },
  "blocked-by-policy": {
    label: "Blocked by policy",
    explanation: "The current policy prevented this skill from loading.",
  },
  "manual-only": {
    label: "Manual only",
    explanation:
      "This skill must be selected manually; it won’t load automatically.",
  },
  "omitted-by-budget": {
    label: "Omitted by budget",
    explanation: "This skill was left out to stay within the available budget.",
  },
  "offered-not-selected": {
    label: "Offered, not selected",
    explanation: "This skill was offered for selection but was not selected.",
  },
  active: {
    label: "Active",
    explanation: "This skill is loaded and active.",
  },
  unknown: {
    label: "Unknown",
    explanation: "No load outcome is available for this skill.",
  },
};

const emptyDiagnostics: readonly SkillLoadDiagnostic[] = [
  { status: "unknown" },
];

export function SkillLoadDiagnosticsPanel({
  skillName,
  diagnostics,
}: SkillLoadDiagnosticsPanelProps) {
  const headingId = useId();
  const nameId = `${headingId}-skill`;
  const rows = diagnostics.length > 0 ? diagnostics : emptyDiagnostics;

  return (
    <section
      className={styles.panel}
      aria-labelledby={`${headingId} ${nameId}`}
    >
      <Text as="h3" size="3" weight="bold" id={headingId}>
        Why didn’t this skill load?
      </Text>
      <Text as="p" className={styles.copy} id={nameId}>
        <bdi>{skillName}</bdi>
      </Text>
      <ul className={styles.diagnostics}>
        {rows.map(({ status, source, detail }, index) => {
          const { label, explanation } = statusCopy[status];
          return (
            <li key={index}>
              <Text weight="bold">{label}</Text>
              <Text as="p" className={styles.copy}>
                {explanation}
              </Text>
              {source && (
                <Text as="p" className={styles.copy}>
                  Source: <bdi>{source}</bdi>
                </Text>
              )}
              {detail && (
                <Text as="p" className={styles.detail} dir="auto">
                  {detail}
                </Text>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}
