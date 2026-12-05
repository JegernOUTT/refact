import { useId } from "react";
import { Badge } from "../../components/ui/Badge/Badge";
import { Text } from "../../components/ui/Text/Text";
import styles from "./StagedSkillReviewPanel.module.css";

export type StagedSkillPrerequisite = {
  /** Display name including any version or other constraint. */
  name: string;
  status: "met" | "missing" | "unknown";
  detail?: string;
};

export type StagedSkillReviewFile = {
  path: string;
  executable?: boolean;
  preview?: {
    text: string;
    /** True if the caller already supplied an excerpt. */
    truncated?: boolean;
  };
};

/** View model only. Supply all fields from the same staged snapshot, not live catalog data. */
export type StagedSkillReviewSnapshot = {
  name: string;
  provenance: { source: string; revision?: string };
  /** The full staged digest, including the algorithm prefix if available. */
  digest: string;
  prerequisites: readonly StagedSkillPrerequisite[];
  inventory: {
    scripts: readonly StagedSkillReviewFile[];
    hooks: readonly StagedSkillReviewFile[];
    manifests: readonly StagedSkillReviewFile[];
    tools?: readonly {
      id: string;
      entrypoint: string;
      entrypoint_present: boolean;
    }[];
  };
  change:
    | { kind: "install" }
    | {
        kind: "update";
        /** Can be destructive without removals, e.g. overwriting local changes. */
        destructive: boolean;
        removedFiles: readonly string[];
        addedFiles?: readonly string[];
        changedFiles?: readonly string[];
      };
  inlineHooks?: readonly string[];
  /** An attributed claim about this snapshot, never an approval or grant. */
  audit?: { label: string; issuer: string };
};

export type StagedSkillReviewPanelProps = {
  snapshot: StagedSkillReviewSnapshot;
  headingLevel?: 2 | 3;
};

const PREVIEW_CODE_UNIT_LIMIT = 4096;
const PREVIEW_LINE_LIMIT = 80;

const prerequisiteLabels = {
  met: "Met",
  missing: "Missing",
  unknown: "Unknown (not verified)",
} as const;

const inventoryGroups = [
  ["scripts", "Scripts"],
  ["hooks", "Hooks"],
  ["manifests", "Manifests"],
] as const;

function boundedPreview(source: string) {
  let text = source.slice(0, PREVIEW_CODE_UNIT_LIMIT);
  // Don't split an astral character or a CRLF at the display boundary.
  if (text.length < source.length && /[\uD800-\uDBFF\r]$/u.test(text)) {
    text = text.slice(0, -1);
  }
  const lineBreak = /\r\n?|\n/g;
  let line = 1;
  for (let match = lineBreak.exec(text); match; match = lineBreak.exec(text)) {
    if (line === PREVIEW_LINE_LIMIT) {
      // A terminal line break does not add a line of preview content.
      if (lineBreak.lastIndex < source.length)
        text = text.slice(0, match.index);
      break;
    }
    line += 1;
  }
  return { text, truncated: text.length < source.length };
}

function FilePreview({ path, preview, executable }: StagedSkillReviewFile) {
  const label = (
    <>
      <code>{path}</code>
      {executable && " (executable)"}
    </>
  );
  if (!preview) {
    return (
      <>
        {label}
        {" — "}
        <Text color="gray">Preview unavailable</Text>
      </>
    );
  }

  const { text, truncated } = boundedPreview(preview.text);
  return (
    <details>
      <summary className={styles.summary}>
        {label}
        {" — "}
        <Text>Plain-text preview</Text>
      </summary>
      {text ? (
        <pre className={styles.preview}>
          <code>{text}</code>
        </pre>
      ) : (
        <Text as="p" color="gray">
          {preview.truncated ? "No preview text supplied." : "Empty file."}
        </Text>
      )}
      {(truncated || preview.truncated) && (
        <Text as="p" color="gray">
          Preview truncated. The full file is not shown.
        </Text>
      )}
    </details>
  );
}

/** Read-only review. The caller owns staging, execution and digest-bound approval. */
export function StagedSkillReviewPanel({
  snapshot,
  headingLevel = 2,
}: StagedSkillReviewPanelProps) {
  const titleId = useId();
  const heading = headingLevel === 2 ? "h2" : "h3";
  const subheading = headingLevel === 2 ? "h3" : "h4";
  const { audit, change, digest, inventory, name, prerequisites, provenance } =
    snapshot;

  return (
    <section
      aria-labelledby={titleId}
      className={styles.panel}
      // Reset expanded previews when switching staged content.
      key={digest}
    >
      <header>
        <Text as={heading} id={titleId} size="4" weight="bold">
          Staged skill review: {name}
        </Text>
        <Text as="p" color="gray">
          {change.kind === "install" ? "Proposed install" : "Proposed update"}
        </Text>
      </header>

      <div>
        <Text as={subheading} weight="bold">
          Provenance
        </Text>
        <dl className={styles.provenance}>
          <dt>Source</dt>
          <dd>{provenance.source}</dd>
          {provenance.revision !== undefined && (
            <>
              <dt>Revision</dt>
              <dd>
                <code>{provenance.revision}</code>
              </dd>
            </>
          )}
          <dt>Staged digest</dt>
          <dd>
            <code>{digest}</code>
          </dd>
        </dl>
        {audit && (
          <Text as="p">
            <Badge tone="muted">{audit.label}</Badge> Reported by {audit.issuer}
            . This audit claim does not grant permission or replace approval.
          </Text>
        )}
      </div>

      {change.kind === "update" && (
        <div className={styles.update}>
          <Text as={subheading} weight="bold">
            Update impact
          </Text>
          {(change.destructive || change.removedFiles.length > 0) && (
            <Text as="p">
              <strong className={styles.warning}>Destructive update.</strong>{" "}
              Applying this update can overwrite or remove installed files.
            </Text>
          )}
          {(
            [
              ["Files that will be added", change.addedFiles],
              ["Files that will change", change.changedFiles],
            ] as const
          ).map(([label, paths]) =>
            paths?.length ? (
              <div key={label}>
                <Text as="p" weight="bold">
                  {label}
                </Text>
                <ul className={styles.list} aria-label={label}>
                  {paths.map((path) => (
                    <li key={path}>
                      <code>{path}</code>
                    </li>
                  ))}
                </ul>
              </div>
            ) : null,
          )}
          {change.removedFiles.length > 0 ? (
            <>
              <Text as="p" weight="bold" id={`${titleId}-removals`}>
                Files that will be removed
              </Text>
              <ul
                className={styles.list}
                aria-labelledby={`${titleId}-removals`}
              >
                {change.removedFiles.map((path) => (
                  <li key={path}>
                    <code>{path}</code>
                  </li>
                ))}
              </ul>
            </>
          ) : (
            <Text as="p" color="gray">
              No files are listed for removal.
            </Text>
          )}
        </div>
      )}

      <div>
        <Text as={subheading} weight="bold" id={`${titleId}-prerequisites`}>
          Prerequisites
        </Text>
        <Text as="p" color="gray">
          Host observations do not verify sandbox availability or grant
          permissions. Environment checks report presence only.
        </Text>
        {prerequisites.length > 0 ? (
          <ul
            className={styles.list}
            aria-labelledby={`${titleId}-prerequisites`}
          >
            {prerequisites.map(({ name, status, detail }) => (
              <li key={name}>
                {name}
                {" — "}
                <strong>{prerequisiteLabels[status]}</strong>
                {detail && <>: {detail}</>}
              </li>
            ))}
          </ul>
        ) : (
          <Text as="p" color="gray">
            No prerequisites listed.
          </Text>
        )}
      </div>

      <div className={styles.inventory}>
        <Text as={subheading} weight="bold">
          File inventory
        </Text>
        {!!snapshot.inlineHooks?.length && (
          <div>
            <Text as="p" weight="bold">
              Inline hooks declared in SKILL.md
            </Text>
            <ul className={styles.list} aria-label="Inline hooks">
              {snapshot.inlineHooks.map((hook) => (
                <li key={hook}>
                  <code>{hook}</code>
                </li>
              ))}
            </ul>
          </div>
        )}
        {!!inventory.tools?.length && (
          <div>
            <Text as="p" weight="bold">
              Declared tool entrypoints
            </Text>
            <ul className={styles.list} aria-label="Declared tool entrypoints">
              {inventory.tools.map((tool) => (
                <li key={tool.id}>
                  <code>{tool.id}</code>
                  {" → "}
                  <code>{tool.entrypoint}</code>
                  {!tool.entrypoint_present && " — Missing from snapshot"}
                </li>
              ))}
            </ul>
          </div>
        )}
        {inventoryGroups.map(([group, label]) => (
          <div key={group}>
            <Text as="p" weight="bold" id={`${titleId}-${group}`}>
              {label}
            </Text>
            {inventory[group].length > 0 ? (
              <ul
                className={styles.list}
                aria-labelledby={`${titleId}-${group}`}
              >
                {inventory[group].map((file) => (
                  <li key={file.path}>
                    <FilePreview {...file} />
                  </li>
                ))}
              </ul>
            ) : (
              <Text as="p" color="gray">
                None listed.
              </Text>
            )}
          </div>
        ))}
      </div>
    </section>
  );
}
