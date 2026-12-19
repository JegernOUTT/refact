import {
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { ArrowLeft, CopyPlus, LayoutTemplate } from "lucide-react";
import {
  Badge,
  Button,
  FieldText,
  SegmentedControl,
} from "../../components/ui";
import type { CatalogApp } from "../../services/refact/apps";
import { AppStudioCreate } from "./AppStudio";
import {
  formatBytes,
  parseTemplates,
  shortRevision,
  studioFailure,
  useAppStudioCommand,
  type AppStudioRecord,
  type AppTemplate,
} from "./appStudioCommands";
import {
  CAPABILITY_KINDS,
  CAPABILITY_TEXT,
  cloneName,
  describeCapabilityCounts,
  isReviewedApp,
  marketplaceEntries,
  reviewExportedPackage,
  searchMarketplace,
  type AppCapabilitySummary,
  type MarketplaceFilter,
  type ReviewedPackage,
} from "./appMarketplace";
import styles from "./AppsCatalog.module.css";

const FILTERS: { value: MarketplaceFilter; label: string }[] = [
  { value: "all", label: "All" },
  { value: "apps", label: "Published apps" },
  { value: "templates", label: "Built-in templates" },
];

/** Declared capabilities, grouped; every section is shown, empty ones say so. */
export function AppCapabilityList({
  summary,
}: {
  summary: AppCapabilitySummary;
}) {
  return (
    <div className={styles.capabilities} data-testid="apps-capabilities">
      {CAPABILITY_KINDS.map((kind) => {
        const section = summary[kind];
        const text = CAPABILITY_TEXT[kind];
        return (
          <section key={kind} aria-label={text.title}>
            <h4>{text.title}</h4>
            {section.total ? (
              <ul>
                {section.entries.map((entry) => (
                  <li key={entry.key}>
                    <strong>{entry.label}</strong>
                    {entry.detail && (
                      <span className={styles.muted}> — {entry.detail}</span>
                    )}
                  </li>
                ))}
                {section.total > section.entries.length && (
                  <li className={styles.muted}>
                    and {section.total - section.entries.length} more
                  </li>
                )}
              </ul>
            ) : (
              <p className={styles.muted}>{text.empty}</p>
            )}
          </section>
        );
      })}
    </div>
  );
}

type ReviewState =
  | { status: "loading" }
  | { status: "failed"; error: string }
  | { status: "ready"; review: ReviewedPackage };

function PackageReview({
  app,
  apps,
  chatId,
  onCloned,
}: {
  app: CatalogApp;
  apps: CatalogApp[];
  chatId?: string;
  onCloned: (record: AppStudioRecord) => void;
}) {
  const send = useAppStudioCommand(chatId);
  const [state, setState] = useState<ReviewState>({ status: "loading" });
  const [attempt, setAttempt] = useState(0);
  useEffect(() => {
    let current = true;
    setState({ status: "loading" });
    void send({
      action: "export_package",
      app_id: app.manifest.app_id,
      expected_revision: app.revision,
    }).then(
      (value) => {
        if (!current) return;
        const result = reviewExportedPackage(app, value);
        setState(
          result.ok
            ? { status: "ready", review: result.review }
            : { status: "failed", error: result.error },
        );
      },
      (error: unknown) => {
        if (current)
          setState({
            status: "failed",
            error: `The package could not be exported: ${
              studioFailure(error, "the engine rejected the request.").message
            }`,
          });
      },
    );
    return () => {
      current = false;
    };
  }, [send, app, attempt]);
  const latest = apps.find(
    (item) => item.manifest.app_id === app.manifest.app_id,
  );
  const moved =
    latest !== undefined &&
    (latest.revision !== app.revision ||
      latest.active_revision !== app.active_revision);
  return (
    <div className={styles.details} data-testid="apps-marketplace-review-panel">
      <dl className={styles.facts}>
        <dt>Source app</dt>
        <dd>{app.manifest.name}</dd>
        <dt>Source app ID (not reused)</dt>
        <dd>{app.manifest.app_id}</dd>
        <dt>Reviewed revision</dt>
        <dd>
          Published {app.active_revision}; the engine exports drafts only, and
          this draft is the same revision.
        </dd>
      </dl>
      {moved && (
        <p role="status" className={styles.muted}>
          The catalog now reports draft {shortRevision(latest.revision)}
          {latest.active_revision
            ? ` and published ${shortRevision(latest.active_revision)}`
            : " with nothing published"}
          . This review stays pinned to {shortRevision(app.revision)}.
        </p>
      )}
      {state.status === "loading" ? (
        <p role="status">Exporting package for review…</p>
      ) : state.status === "failed" ? (
        <div role="alert">
          <p>{state.error}</p>
          <Button size="sm" onClick={() => setAttempt((value) => value + 1)}>
            Retry export
          </Button>
        </div>
      ) : (
        <>
          <p className={styles.muted}>
            Package: {state.review.summary.files}{" "}
            {state.review.summary.files === 1 ? "file" : "files"} ·{" "}
            {formatBytes(state.review.summary.bytes)} · app state and grants
            excluded. The engine refuses credential-like files, but a scan
            cannot prove that source text holds no secrets.
          </p>
          <AppCapabilityList summary={state.review.capabilities} />
          <p className={styles.muted}>
            Declared capabilities are read from this package&apos;s app.json.
            The clone starts with no grants; access is granted separately after
            you publish it.
          </p>
          <AppStudioCreate
            chatId={chatId}
            existing={apps}
            initialName={cloneName(app.manifest.name)}
            pinned={state.review}
            onCreated={onCloned}
          />
        </>
      )}
    </div>
  );
}

/**
 * Local marketplace: search published project apps and built-in templates,
 * review a published package's declared capabilities, and clone it as a new
 * draft. No registry is contacted and no permissions are granted.
 */
export function AppMarketplace({
  apps,
  chatId,
  onCloned,
  onUseTemplate,
}: {
  apps: CatalogApp[];
  chatId?: string;
  onCloned: (record: AppStudioRecord) => void;
  onUseTemplate: (template: AppTemplate) => void;
}) {
  const send = useAppStudioCommand(chatId);
  const searchId = useId();
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<MarketplaceFilter>("all");
  const [templates, setTemplates] = useState<AppTemplate[]>();
  const [templatesFailed, setTemplatesFailed] = useState(false);
  const [templatesAttempt, setTemplatesAttempt] = useState(0);
  const [reviewing, setReviewing] = useState<CatalogApp>();
  const backRef = useRef<HTMLButtonElement>(null);
  const reviewRefs = useRef(new Map<string, HTMLButtonElement>());
  const returnTo = useRef<string>();
  useEffect(() => {
    let current = true;
    setTemplatesFailed(false);
    void send({ action: "templates" }).then(
      (value) => {
        if (!current) return;
        const parsed = parseTemplates(value);
        if (parsed) setTemplates(parsed);
        else setTemplatesFailed(true);
      },
      () => {
        if (current) setTemplatesFailed(true);
      },
    );
    return () => {
      current = false;
    };
  }, [send, templatesAttempt]);
  useLayoutEffect(() => {
    if (reviewing) {
      backRef.current?.focus();
      return;
    }
    if (returnTo.current === undefined) return;
    reviewRefs.current.get(returnTo.current)?.focus();
    returnTo.current = undefined;
  }, [reviewing]);
  const entries = useMemo(
    () => marketplaceEntries(apps, templates),
    [apps, templates],
  );
  const visible = useMemo(
    () => searchMarketplace(entries, query, filter),
    [entries, query, filter],
  );
  if (reviewing)
    return (
      <div className={styles.market}>
        <div className={styles.actions}>
          <Button
            ref={backRef}
            size="sm"
            leftIcon={ArrowLeft}
            onClick={() => {
              returnTo.current = reviewing.manifest.app_id;
              setReviewing(undefined);
            }}
          >
            Back to packages
          </Button>
        </div>
        <h4 className={styles.marketHeading}>
          Review — {reviewing.manifest.name}
        </h4>
        <PackageReview
          key={`${reviewing.manifest.app_id}:${reviewing.revision}`}
          app={reviewing}
          apps={apps}
          chatId={chatId}
          onCloned={onCloned}
        />
      </div>
    );
  return (
    <div className={styles.market} data-testid="apps-marketplace">
      <p className={styles.muted}>
        Browse published apps in this project and built-in templates without
        contacting an external registry. Cloning creates an unpublished draft.
        Studio runs the draft UI in a sandbox without granting host access.
      </p>
      <div className={styles.marketControls}>
        <label className={styles.marketLabel} htmlFor={searchId}>
          Search packages
        </label>
        <FieldText
          id={searchId}
          type="search"
          value={query}
          placeholder="Name, description, tool, source or permission"
          spellCheck={false}
          onChange={setQuery}
        />
        <SegmentedControl
          aria-label="Package source"
          size="sm"
          value={filter}
          options={FILTERS}
          onValueChange={(next) =>
            setFilter(
              FILTERS.find((item) => item.value === next)?.value ?? "all",
            )
          }
        />
      </div>
      {templatesFailed ? (
        <div role="alert">
          Built-in templates could not be loaded.{" "}
          <Button
            size="sm"
            onClick={() => setTemplatesAttempt((value) => value + 1)}
          >
            Retry templates
          </Button>
        </div>
      ) : (
        !templates && <p role="status">Loading built-in templates…</p>
      )}
      {visible.length === 0 ? (
        <p role="status">
          {entries.length === 0
            ? "No published apps or built-in templates are available."
            : "No packages match this search."}
        </p>
      ) : (
        <ul className={styles.marketList} aria-label="Packages">
          {visible.map((entry) => (
            <li
              key={entry.key}
              className={styles.marketItem}
              aria-label={entry.name}
            >
              <div className={styles.marketTitle}>
                <h4>{entry.name}</h4>
                <Badge size="xs" tone="muted">
                  {entry.kind === "app" ? "Published app" : "Built-in template"}
                </Badge>
              </div>
              {entry.description.trim() && (
                <p className={styles.muted}>{entry.description}</p>
              )}
              {entry.kind === "app" ? (
                isReviewedApp(entry.app) ? (
                  <>
                    <p className={styles.muted}>
                      {describeCapabilityCounts(entry.capabilities)}
                    </p>
                    <div className={styles.actions}>
                      <Button
                        ref={(node) => {
                          const key = entry.app.manifest.app_id;
                          if (node) reviewRefs.current.set(key, node);
                          else reviewRefs.current.delete(key);
                        }}
                        size="sm"
                        leftIcon={CopyPlus}
                        aria-label={`Review and clone ${entry.name}`}
                        data-testid="apps-marketplace-review"
                        onClick={() => setReviewing(structuredClone(entry.app))}
                      >
                        Review and clone
                      </Button>
                    </div>
                  </>
                ) : (
                  <p className={styles.muted}>
                    Draft {shortRevision(entry.app.revision)} has changes beyond
                    published {shortRevision(entry.app.active_revision ?? "")}.
                    The engine exports drafts only, so this app can be cloned
                    once its draft matches a published revision.
                  </p>
                )
              ) : (
                <>
                  <p className={styles.muted}>
                    Capabilities are declared when the template is applied to a
                    new draft; review them there before publishing.
                  </p>
                  <div className={styles.actions}>
                    <Button
                      size="sm"
                      leftIcon={LayoutTemplate}
                      aria-label={`Use template ${entry.name}`}
                      onClick={() => onUseTemplate(entry.template)}
                    >
                      Use template
                    </Button>
                  </div>
                </>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
