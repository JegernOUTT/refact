import classNames from "classnames";
import type { ArtifactRevision } from "./operatorTypes";
import { BuddyArtifactBody } from "./BuddyArtifactBody";
import { stripLeadingTitleHeading } from "./BuddyArtifactBodyText";
import {
  parseReportDocument,
  type ReportProvenance,
} from "./buddyReportDocument";
import { sameText } from "./buddyUtils";
import { BuddyDisclosure, BuddyEmptyState } from "./ui";
import markdownStyles from "../../components/Markdown/Markdown.module.css";
import styles from "./BuddyDeskDetail.module.css";

const STANDARD_DISCLAIMERS = [
  "Buddy's assessment; its findings and any effects have not been independently verified.",
  "Buddy has not changed anything and cannot carry out these steps from here.",
  "Findings are not independently verified.",
];

function isStandardDisclaimer(text: string): boolean {
  return STANDARD_DISCLAIMERS.some((value) => sameText(value, text));
}

function writeUpBody(
  main: string,
  artifact: ArtifactRevision,
  title: string,
): string | null {
  let body: string | null = main.trim();
  if (body === "") return null;
  body = stripLeadingTitleHeading(body, title);
  if (sameText(body, title) || sameText(body, artifact.conclusion)) return null;
  const paragraphBreak = /\r?\n[ \t]*\r?\n/.exec(body);
  const firstParagraph = paragraphBreak
    ? body.slice(0, paragraphBreak.index)
    : body;
  if (sameText(firstParagraph, title)) {
    body = paragraphBreak
      ? body.slice(paragraphBreak.index + paragraphBreak[0].length).trim() ||
        null
      : null;
  }
  if (body && (sameText(body, title) || sameText(body, artifact.conclusion)))
    return null;
  return body;
}

export function ReportProvenanceDetails({
  provenance,
  persistKey,
  testId,
}: {
  provenance: ReportProvenance;
  persistKey?: string;
  testId?: string;
}) {
  return (
    <BuddyDisclosure
      label="How Buddy produced this"
      persistKey={persistKey}
      lazy
      testId={testId}
      contentClassName={styles.provenance}
    >
      {provenance.coverage && (
        <section aria-label="Coverage" className={styles.provenanceSection}>
          <h4 className={styles.label}>Coverage</h4>
          <BuddyArtifactBody body={provenance.coverage} />
        </section>
      )}
      {provenance.deliverable && (
        <section
          aria-label="Requested deliverable"
          className={styles.provenanceSection}
        >
          <h4 className={styles.label}>Requested deliverable</h4>
          <p className={styles.text}>{provenance.deliverable}</p>
        </section>
      )}
      {provenance.signal && (
        <section
          aria-label="Source signal"
          className={styles.provenanceSection}
        >
          <h4 className={styles.label}>Source signal</h4>
          <pre
            className={classNames(
              markdownStyles.shiki_pre,
              markdownStyles.code_wrap,
            )}
          >
            <code className={markdownStyles.code_block}>
              {provenance.signal}
            </code>
          </pre>
        </section>
      )}
    </BuddyDisclosure>
  );
}

export function BuddyDeskWriteUp({
  artifact,
  title,
  remainder,
}: {
  artifact: ArtifactRevision;
  title: string;
  remainder: string | null;
}) {
  const report = parseReportDocument(artifact.body);
  const body = writeUpBody(report.main, artifact, title);
  const uncertainty = artifact.uncertainty?.trim() ?? "";
  const standard = uncertainty !== "" && isStandardDisclaimer(uncertainty);
  return (
    <>
      <section
        aria-label="Report"
        className={styles.report}
        data-testid="buddy-desk-report"
      >
        {remainder && <p className={styles.lead}>{remainder}</p>}
        {body && <BuddyArtifactBody body={body} />}
        {!remainder && !body && (uncertainty === "" || standard) && (
          <BuddyEmptyState
            compact
            title="No further write-up was saved for this revision."
          />
        )}
        {standard && <p className={styles.footnote}>{uncertainty}</p>}
      </section>
      {uncertainty !== "" && !standard && (
        <section aria-label="Limitations" className={styles.limits}>
          <h4 className={styles.limitsLabel}>What this didn&apos;t cover</h4>
          <p className={styles.text}>{uncertainty}</p>
        </section>
      )}
      {report.provenance && (
        <ReportProvenanceDetails
          provenance={report.provenance}
          persistKey="buddy.reports.detail.provenance"
          testId="buddy-desk-provenance"
        />
      )}
    </>
  );
}
