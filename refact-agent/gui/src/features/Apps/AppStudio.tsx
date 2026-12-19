import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  CircleCheck,
  CircleDashed,
  CircleX,
  Copy,
  Download,
  Info,
  Play,
  RotateCcw,
  TriangleAlert,
  type LucideIcon,
} from "lucide-react";
import {
  Badge,
  Button,
  FieldError,
  FieldText,
  FieldTextarea,
  Icon,
  SegmentedControl,
  Tabs,
} from "../../components/ui";
import type { CatalogApp } from "../../services/refact/apps";
import {
  useAppearance,
  type ResolvedAppearance,
} from "../../hooks/useAppearance";
import { useCopyToClipboard } from "../../hooks/useCopyToClipboard";
import { humanizeIdentifier } from "../../utils/displayNames";
import {
  APP_IFRAME_ALLOW,
  APP_IFRAME_REFERRER_POLICY,
  APP_IFRAME_SANDBOX,
  buildAppDocument,
} from "./appDocument";
import { AppBridgeError, AppBridgeHost, createAppChannel } from "./appSdk";
import { readAppThemeTokens } from "./appTheme";
import {
  APP_PACKAGE_MAX_CHARS,
  appNameProblem,
  catalogAppFromRecord,
  appSlugProblem,
  describePermission,
  describeScope,
  formatBytes,
  parseAppPackage,
  parseDiff,
  parsePackageText,
  parsePreview,
  parsePublish,
  parseStudioRecord,
  parseTemplates,
  parseValidation,
  serializeAppPackage,
  shortRevision,
  slugFromName,
  studioFailure,
  useAppStudioCommand,
  type AppPackage,
  type AppPackageParse,
  type AppPackageSummary,
  type AppPreview,
  type AppStudioCommand,
  type AppStudioRecord,
  type AppTemplate,
  type DraftDiff,
  type DraftValidation,
} from "./appStudioCommands";
import {
  APP_STUDIO_MAX_ERRORS,
  APP_STUDIO_SCRIPT_LIMITS,
  APP_STUDIO_SMOKE_DEFAULTS,
  appStudioCheckDeadlineMs,
  buildAppStudioDiagnosticsScript,
  formatAppStudioStep,
  parseAppStudioScript,
  parseStudioDiagnostic,
  type AppStudioAuditRule,
  type AppStudioDiagnostic,
  type AppStudioScriptStep,
} from "./appStudioDiagnostics";
import {
  availableSlug,
  renamePackage,
  type ReviewedPackage,
} from "./appMarketplace";
import styles from "./AppStudio.module.css";

const MAX_ACTIVITY = 12;
const MAX_FILES_SHOWN = 30;

type Keyed<T> = { revision: string; value: T };
type StudioTab = "preview" | "checks" | "publish" | "package";
type StudioBusy =
  | "preview"
  | "validate"
  | "diff"
  | "publish"
  | "export_package"
  | "import_package";
type StudioDraft = {
  appId: string;
  slug: string;
  name: string;
  revision: string;
  activeRevision: string | null;
};
type ExportedPackage = { pkg: AppPackage; summary: AppPackageSummary };
type SmokeReport = Extract<AppStudioDiagnostic, { kind: "report" }>;
type StepResult = Extract<AppStudioDiagnostic, { kind: "step" }>;
type AuditReport = Extract<AppStudioDiagnostic, { kind: "audit" }>;
type PreviewViewport = "fit" | "narrow" | "wide";
type PreviewTheme = "app" | "light" | "dark";
type PreviewSettings = { viewport: PreviewViewport; theme: PreviewTheme };
type SmokeRun = {
  id: number;
  status: "running" | "done";
  ready: boolean;
  errors: string[];
  blocked: string[];
  report?: SmokeReport;
  timedOut: boolean;
  buildError?: string;
  steps: AppStudioScriptStep[];
  results: StepResult[];
  audit?: AuditReport & { layoutMeasured: boolean };
  settings: PreviewSettings;
  appearance: ResolvedAppearance;
  deadlineMs: number;
};
type FrameActivity =
  | { kind: "blocked"; method: string; name?: string }
  | { kind: "state"; revision: number };
type Tone = "pass" | "fail" | "warn" | "info" | "pending";

function draftFromCatalog(app: CatalogApp): StudioDraft {
  return {
    appId: app.manifest.app_id,
    slug: app.slug,
    name: app.manifest.name,
    revision: app.revision,
    activeRevision: app.active_revision,
  };
}

function draftFromRecord(record: AppStudioRecord): StudioDraft {
  return draftFromCatalog(catalogAppFromRecord(record));
}

const ERROR_SOURCE_LABEL: Record<string, string> = {
  error: "Error",
  rejection: "Unhandled rejection",
  csp: "Blocked by sandbox policy",
  console: "console.error",
  smoke: "Smoke check",
};
const METHOD_LABEL: Partial<Record<string, string>> = {
  "event.emit": "event",
  "context.stage": "context staging",
  "action.request": "action request",
};

function formatDiagnostic(
  diagnostic: Extract<AppStudioDiagnostic, { kind: "error" }>,
) {
  const line = diagnostic.line ? ` (line ${diagnostic.line})` : "";
  return `${ERROR_SOURCE_LABEL[diagnostic.source]}: ${
    diagnostic.message
  }${line}`;
}

function formatActivity(activity: FrameActivity) {
  if (activity.kind === "state")
    return `State saved in the preview only (revision ${activity.revision}).`;
  const label = METHOD_LABEL[activity.method] ?? activity.method;
  return `Blocked ${label}${
    activity.name ? ` “${activity.name.slice(0, 120)}”` : ""
  }: the preview has no host access.`;
}

const appendCapped = (list: string[], item: string, cap: number) =>
  list.length >= cap ? list : [...list, item];

const VIEWPORT_WIDTH: Record<PreviewViewport, number | undefined> = {
  fit: undefined,
  narrow: 360,
  wide: 1024,
};
const VIEWPORT_OPTIONS: { value: PreviewViewport; label: string }[] = [
  { value: "fit", label: "Fit" },
  { value: "narrow", label: "Narrow" },
  { value: "wide", label: "Wide" },
];
const THEME_OPTIONS: { value: PreviewTheme; label: string }[] = [
  { value: "app", label: "GUI" },
  { value: "light", label: "Light" },
  { value: "dark", label: "Dark" },
];

function describeSettings(
  settings: PreviewSettings,
  appearance: ResolvedAppearance,
) {
  const width = VIEWPORT_WIDTH[settings.viewport];
  return `${
    width ? `${settings.viewport} ${width} px` : "panel-width"
  } viewport, ${appearance} theme${settings.theme === "app" ? " (GUI)" : ""}`;
}

/**
 * Theme tokens for the preview. A forced light or dark preview reads the
 * host's tokens for that appearance from a hidden probe element, so the
 * sandbox gets the same values a GUI in that theme would hand it.
 */
function previewThemeTokens(
  override: ResolvedAppearance | undefined,
  frame: HTMLIFrameElement | null,
) {
  if (!override || typeof document === "undefined")
    return readAppThemeTokens(frame);
  const probe = document.createElement("div");
  probe.hidden = true;
  probe.setAttribute("data-appearance", override);
  (frame?.parentElement ?? document.body).appendChild(probe);
  try {
    return readAppThemeTokens(probe);
  } finally {
    probe.remove();
  }
}

const AUDIT_RULE_TEXT: Record<
  AppStudioAuditRule,
  { one: string; many: string; hint: string }
> = {
  img_alt: {
    one: "image without alt text",
    many: "images without alt text",
    hint: 'Add alt text, or alt="" for decorative images.',
  },
  control_name: {
    one: "control without an accessible name",
    many: "controls without an accessible name",
    hint: "Give buttons and links visible text, aria-label or title.",
  },
  field_label: {
    one: "form field without a label",
    many: "form fields without a label",
    hint: "Wrap the field in a label, point a label at its id, or add aria-label.",
  },
  duplicate_id: {
    one: "duplicated id",
    many: "duplicated ids",
    hint: "Make ids unique; labels and aria references only reach the first match.",
  },
  tabindex_positive: {
    one: "positive tabindex",
    many: "positive tabindex values",
    hint: 'Use tabindex="0" and document order instead.',
  },
};

const STEP_HINT: Record<AppStudioScriptStep["action"], string> = {
  click:
    "Check the selector against the preview, or add “within 3000ms” if the element appears later.",
  fill: "Target an enabled text input, textarea, select or editable element.",
  expect_text:
    "Text matching is case-sensitive and only sees text that is rendered visibly.",
  expect_visible:
    "Check the selector, and that the element is not hidden or display:none.",
  expect_count:
    "Counts include hidden matches; narrow the selector or wait longer with “within”.",
};

const seconds = (ms: number) => `${Math.round(ms / 100) / 10} s`;

const TONE_ICON: Record<Tone, LucideIcon> = {
  pass: CircleCheck,
  fail: CircleX,
  warn: TriangleAlert,
  info: Info,
  pending: CircleDashed,
};
const TONE_COLOR = {
  pass: "success",
  fail: "danger",
  warn: "warning",
  info: "muted",
  pending: "muted",
} as const;

function CheckRow({
  tone,
  label,
  detail,
  children,
}: {
  tone: Tone;
  label: string;
  detail?: ReactNode;
  children?: ReactNode;
}) {
  return (
    <li className={styles.check} data-tone={tone}>
      <Icon icon={TONE_ICON[tone]} size="sm" tone={TONE_COLOR[tone]} />
      <div className={styles.checkBody}>
        <span className={styles.checkLabel}>{label}</span>
        {detail !== undefined && <span className={styles.muted}>{detail}</span>}
        {children}
      </div>
    </li>
  );
}

type StudioFrameProps = {
  appId: string;
  html: string;
  title: string;
  smoke: boolean;
  testId: string;
  /** Forced light or dark preview; follows the GUI when omitted. */
  appearance?: ResolvedAppearance;
  /** Fixed viewport width in CSS pixels; fills the panel when omitted. */
  width?: number;
  /** Bounded user-authored steps for a check run. */
  script?: AppStudioScriptStep[];
  onReady?: () => void;
  onDiagnostic: (diagnostic: AppStudioDiagnostic) => void;
  onActivity: (activity: FrameActivity) => void;
  onBuildError?: (message: string) => void;
};

/**
 * Draft preview frame: same scripts-only sandbox and CSP as published apps,
 * an ephemeral local state store, and every host capability refused.
 */
function StudioFrame(props: StudioFrameProps) {
  const { appId, html, title, smoke, testId, width } = props;
  const override = props.appearance;
  const { appearance: hostAppearance } = useAppearance();
  const appearance = override ?? hostAppearance;
  const callbacks = useRef(props);
  callbacks.current = props;
  const frame = useRef<HTMLIFrameElement>(null);
  const theme = useRef(appearance);
  const [channel] = useState(createAppChannel);
  const [built] = useState<{ source: string } | { error: string }>(() => {
    try {
      return {
        source: buildAppDocument({
          html,
          channel,
          generation: 1,
          appearance,
          title,
          initialState: null,
          themeTokens: previewThemeTokens(override, null),
          diagnosticsScript: buildAppStudioDiagnosticsScript({
            channel,
            generation: 1,
            smoke,
            ...APP_STUDIO_SMOKE_DEFAULTS,
            audit: smoke,
            script: smoke ? props.script ?? [] : [],
          }),
        }),
      };
    } catch (error) {
      return {
        error: error instanceof Error ? error.message : "unknown error",
      };
    }
  });
  const [bridge] = useState(() => {
    let current: { state: unknown; revision: number } = {
      state: null,
      revision: 0,
    };
    const block = (method: string, name?: string): never => {
      callbacks.current.onActivity({ kind: "blocked", method, name });
      throw new AppBridgeError(
        "preview_blocked",
        `${method} is unavailable in the studio preview; nothing was sent.`,
      );
    };
    return new AppBridgeHost({
      getFrame: () => frame.current,
      channel,
      generation: 1,
      onReady: () => callbacks.current.onReady?.(),
      handlers: {
        ready: () => ({
          app_id: appId,
          ...current,
          appearance: theme.current,
          tokens: previewThemeTokens(override, frame.current),
        }),
        "state.get": () => current,
        "state.set": ({ state }) => {
          current = { state, revision: current.revision + 1 };
          callbacks.current.onActivity({
            kind: "state",
            revision: current.revision,
          });
          return current;
        },
        capability: ({ op }) => block("capability", op),
        subscribe: () => block("subscribe"),
        unsubscribe: () => block("unsubscribe"),
        "agent.request": () => block("agent.request"),
        "event.emit": ({ name }) => block("event.emit", name),
        "context.stage": ({ label }) => block("context.stage", label),
        "action.request": ({ name }) => block("action.request", name),
      },
    });
  });
  useLayoutEffect(() => {
    const detach = bridge.attach();
    const onMessage = (event: MessageEvent) => {
      const source = frame.current?.contentWindow;
      if (!source || event.source !== source || event.origin !== "null") return;
      const diagnostic = parseStudioDiagnostic(event.data, {
        channel,
        generation: 1,
      });
      if (diagnostic) callbacks.current.onDiagnostic(diagnostic);
    };
    window.addEventListener("message", onMessage);
    return () => {
      window.removeEventListener("message", onMessage);
      detach();
    };
  }, [bridge, channel]);
  useEffect(() => {
    theme.current = appearance;
    bridge.notify("theme", {
      appearance,
      tokens: previewThemeTokens(override, frame.current),
    });
  }, [appearance, override, bridge]);
  useEffect(() => {
    if ("error" in built) callbacks.current.onBuildError?.(built.error);
  }, [built]);
  if ("error" in built)
    return <p role="alert">The preview could not be built: {built.error}</p>;
  const iframe = (
    <iframe
      ref={frame}
      title={title}
      data-testid={testId}
      data-preview-width={width ?? "fit"}
      data-preview-appearance={appearance}
      className={smoke ? styles.smokeFrame : styles.frame}
      width={width}
      sandbox={APP_IFRAME_SANDBOX}
      allow={APP_IFRAME_ALLOW}
      referrerPolicy={APP_IFRAME_REFERRER_POLICY}
      srcDoc={built.source}
    />
  );
  // A stable wrapper keeps the frame (and its preview state) mounted when the
  // width changes; a fixed width scrolls inside the panel instead of
  // stretching it.
  return <div className={styles.viewport}>{iframe}</div>;
}

function PreviewSettingsControls({
  value,
  onChange,
  disabled,
}: {
  value: PreviewSettings;
  onChange: (next: PreviewSettings) => void;
  disabled?: boolean;
}) {
  return (
    <div className={styles.actions}>
      <SegmentedControl
        aria-label="Preview width"
        size="sm"
        layout="content"
        value={value.viewport}
        options={VIEWPORT_OPTIONS.map((option) => ({
          ...option,
          disabled,
          ariaLabel: VIEWPORT_WIDTH[option.value]
            ? `${option.label} ${VIEWPORT_WIDTH[option.value]} px`
            : "Fit the panel",
        }))}
        onValueChange={(next) => {
          const match = VIEWPORT_OPTIONS.find(
            (option) => option.value === next,
          );
          if (match) onChange({ ...value, viewport: match.value });
        }}
      />
      <SegmentedControl
        aria-label="Preview theme"
        size="sm"
        layout="content"
        value={value.theme}
        options={THEME_OPTIONS.map((option) => ({
          ...option,
          disabled,
          ariaLabel:
            option.value === "app"
              ? "Follow the GUI theme"
              : `${option.label} theme`,
        }))}
        onValueChange={(next) => {
          const match = THEME_OPTIONS.find((option) => option.value === next);
          if (match) onChange({ ...value, theme: match.value });
        }}
      />
    </div>
  );
}

function downloadPackage(pkg: AppPackage, slug: string) {
  const blob = new Blob([serializeAppPackage(pkg)], {
    type: "application/json",
  });
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  try {
    link.href = url;
    link.download = `${slug}.refact-app.json`;
    document.body.appendChild(link);
    link.click();
  } finally {
    link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1_000);
  }
}

function PackageSummary({ summary }: { summary: AppPackageSummary }) {
  return (
    <p className={styles.muted}>
      {summary.files} {summary.files === 1 ? "file" : "files"} ·{" "}
      {formatBytes(summary.bytes)}
      {summary.sourceRevision
        ? ` · from revision ${shortRevision(summary.sourceRevision)}`
        : ""}{" "}
      · app state excluded
    </p>
  );
}

function PackagePicker({
  value,
  onChange,
  disabled,
}: {
  value?: AppPackageParse;
  onChange: (value: AppPackageParse | undefined) => void;
  disabled?: boolean;
}) {
  const fileId = useId();
  const pasteId = useId();
  const [pasted, setPasted] = useState("");
  const [fileName, setFileName] = useState<string>();
  const reading = useRef(0);
  return (
    <div className={styles.stack}>
      <label className={styles.fieldLabel} htmlFor={fileId}>
        Package file (.json)
      </label>
      <input
        id={fileId}
        className={styles.file}
        type="file"
        accept="application/json,.json"
        disabled={disabled}
        data-testid="apps-studio-package-file"
        onChange={(event) => {
          const file = event.currentTarget.files?.[0];
          const ticket = ++reading.current;
          setPasted("");
          setFileName(file?.name);
          if (!file) {
            onChange(undefined);
            return;
          }
          if (file.size > APP_PACKAGE_MAX_CHARS) {
            onChange({ ok: false, error: "The package is larger than 16 MB." });
            return;
          }
          void file.text().then(
            (source) => {
              if (ticket === reading.current)
                onChange(parsePackageText(source));
            },
            () => {
              if (ticket === reading.current)
                onChange({ ok: false, error: "The file could not be read." });
            },
          );
        }}
      />
      <label className={styles.fieldLabel} htmlFor={pasteId}>
        Or paste package JSON
      </label>
      <FieldTextarea
        id={pasteId}
        className={styles.paste}
        value={pasted}
        disabled={disabled}
        spellCheck={false}
        rows={3}
        onChange={(next) => {
          reading.current++;
          setFileName(undefined);
          setPasted(next);
          onChange(next.trim() ? parsePackageText(next) : undefined);
        }}
      />
      {value && !value.ok && <FieldError>{value.error}</FieldError>}
      {value?.ok && (
        <div role="status">
          <span>{fileName ? `${fileName}: ` : ""}Package is valid.</span>
          <PackageSummary summary={value.summary} />
        </div>
      )}
    </div>
  );
}

/**
 * Creates a new draft from a template or a package. With `pinned`, the source is
 * a reviewed package from the local marketplace: it cannot be swapped, needs an
 * explicit acknowledgement, and is imported only into a freshly created draft
 * whose app ID differs from every known app.
 */
export function AppStudioCreate({
  chatId,
  onCreated,
  initialTemplate,
  initialName = "",
  existing,
  pinned,
}: {
  chatId?: string;
  onCreated: (record: AppStudioRecord) => void;
  initialTemplate?: string;
  initialName?: string;
  existing?: CatalogApp[];
  pinned?: ReviewedPackage;
}) {
  const send = useAppStudioCommand(chatId);
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);
  const nameId = useId();
  const slugId = useId();
  const takenSlugs = useMemo(
    () => new Set((existing ?? []).map((app) => app.slug)),
    [existing],
  );
  const [source, setSource] = useState<"template" | "package">(
    pinned ? "package" : "template",
  );
  const [templates, setTemplates] = useState<AppTemplate[]>();
  const [templatesFailed, setTemplatesFailed] = useState(false);
  const [templatesAttempt, setTemplatesAttempt] = useState(0);
  const [template, setTemplate] = useState<string | undefined>(initialTemplate);
  const [name, setName] = useState(initialName);
  const [slug, setSlug] = useState(() =>
    availableSlug(slugFromName(initialName), takenSlugs),
  );
  const [slugEdited, setSlugEdited] = useState(false);
  const [pkg, setPkg] = useState<AppPackageParse>();
  const [acknowledged, setAcknowledged] = useState(false);
  const [touched, setTouched] = useState(false);
  const [phase, setPhase] = useState<"idle" | "creating" | "applying">("idle");
  const [created, setCreated] = useState<AppStudioRecord>();
  const [error, setError] = useState<string>();
  useEffect(() => {
    if (pinned) return;
    let current = true;
    setTemplatesFailed(false);
    void send({ action: "templates" }).then(
      (value) => {
        if (!current) return;
        const parsed = parseTemplates(value);
        if (!parsed) {
          setTemplatesFailed(true);
          return;
        }
        setTemplates(parsed);
        // A requested template that the engine no longer offers is never
        // silently replaced by another one.
        setTemplate((selected) =>
          selected && parsed.some((item) => item.id === selected)
            ? selected
            : initialTemplate
              ? undefined
              : parsed[0]?.id,
        );
      },
      () => {
        if (current) setTemplatesFailed(true);
      },
    );
    return () => {
      current = false;
    };
  }, [send, templatesAttempt, pinned, initialTemplate]);
  const nameProblem = appNameProblem(name);
  const slugProblem =
    appSlugProblem(slug) ??
    (takenSlugs.has(slug)
      ? "Another app already uses this folder slug."
      : undefined);
  const sourceProblem = pinned
    ? acknowledged
      ? undefined
      : "Confirm that you reviewed the declared capabilities."
    : source === "template"
      ? template
        ? undefined
        : initialTemplate && templates
          ? `Template “${initialTemplate}” is no longer offered. Choose a template.`
          : "Choose a template."
      : pkg?.ok
        ? undefined
        : "Choose a valid package.";
  const busy = phase !== "idle";
  const submit = async () => {
    setTouched(true);
    const invalid =
      sourceProblem !== undefined ||
      (!created && (nameProblem !== undefined || slugProblem !== undefined));
    if (invalid) return;
    setError(undefined);
    let record = created;
    try {
      if (!record) {
        setPhase("creating");
        const parsed = parseStudioRecord(
          await send({ action: "create", slug, name: name.trim() }),
        );
        if (!alive.current) return;
        if (!parsed) {
          setError(
            "Creating the draft could not be confirmed. Refresh the catalog before trying again.",
          );
          return;
        }
        const newId = parsed.manifest.app_id;
        if (
          newId === pinned?.sourceAppId ||
          existing?.some((app) => app.manifest.app_id === newId)
        ) {
          setError(
            "The engine answered with the identity of an existing app, so nothing was imported. Refresh the catalog before trying again.",
          );
          return;
        }
        record = parsed;
        setCreated(parsed);
      }
      setPhase("applying");
      const target = {
        app_id: record.manifest.app_id,
        expected_revision: record.revision,
      };
      let command: AppStudioCommand;
      if (pinned) {
        const renamed = renamePackage(pinned.package, record.manifest.name);
        if (!renamed) {
          setError("The reviewed package has no readable app.json.");
          return;
        }
        command = { action: "import_package", ...target, package: renamed };
      } else if (source === "template" && template)
        command = { action: "scaffold", ...target, template };
      else if (source === "package" && pkg?.ok)
        command = { action: "import_package", ...target, package: pkg.package };
      else return;
      const next = parseStudioRecord(
        await send(command),
        record.manifest.app_id,
      );
      if (!alive.current) return;
      if (!next) {
        setError(
          `Draft “${record.manifest.name}” was created, but applying the ${
            source === "template" ? "template" : "package"
          } could not be confirmed.`,
        );
        return;
      }
      onCreated(next);
    } catch (cause) {
      if (!alive.current) return;
      const failure = studioFailure(cause, "The engine rejected the request.");
      setError(
        record
          ? `Draft “${record.manifest.name}” was created, but the ${
              source === "template" ? "template" : "package"
            } could not be applied: ${failure.message}`
          : `The draft could not be created: ${failure.message}`,
      );
    } finally {
      if (alive.current) setPhase("idle");
    }
  };
  return (
    <form
      className={styles.studio}
      aria-label={pinned ? "Clone package" : "New app"}
      data-testid="apps-studio-create-form"
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        void submit();
      }}
    >
      <p className={styles.muted}>
        {pinned
          ? "The clone is a new draft with its own app ID."
          : "New apps start as drafts."}{" "}
        Studio runs the draft UI in a sandbox. The preview cannot perform host
        actions. Publishing and granting access are separate decisions.
      </p>
      <div className={styles.field}>
        <label className={styles.fieldLabel} htmlFor={nameId}>
          Name
        </label>
        <FieldText
          id={nameId}
          value={name}
          disabled={busy || created !== undefined}
          aria-invalid={touched && nameProblem ? true : undefined}
          onChange={(next) => {
            setName(next);
            if (!slugEdited)
              setSlug(availableSlug(slugFromName(next), takenSlugs));
          }}
        />
        {touched && nameProblem && !created && (
          <FieldError>{nameProblem}</FieldError>
        )}
      </div>
      <div className={styles.field}>
        <label className={styles.fieldLabel} htmlFor={slugId}>
          Folder slug
        </label>
        <FieldText
          id={slugId}
          value={slug}
          disabled={busy || created !== undefined}
          spellCheck={false}
          aria-invalid={touched && slugProblem ? true : undefined}
          onChange={(next) => {
            setSlugEdited(true);
            setSlug(next);
          }}
        />
        {touched && slugProblem && !created ? (
          <FieldError>{slugProblem}</FieldError>
        ) : (
          <span className={styles.muted}>
            Stored under .refact/apps/{slug || "…"}
          </span>
        )}
      </div>
      {pinned ? (
        <div className={styles.stack} data-testid="apps-studio-pinned-package">
          <p className={styles.muted}>
            Source: published revision {shortRevision(pinned.sourceRevision)} of
            “{pinned.sourceName}”, exported from its identical draft.
          </p>
          <PackageSummary summary={pinned.summary} />
          <p className={styles.muted}>
            app.json takes the new name and the engine assigns the new app ID;
            every other file is copied unchanged.
          </p>
          <label className={styles.confirm}>
            <input
              type="checkbox"
              checked={acknowledged}
              disabled={busy || created !== undefined}
              data-testid="apps-studio-clone-confirm"
              onChange={(event) => setAcknowledged(event.currentTarget.checked)}
            />
            <span>
              I reviewed the declared capabilities of revision{" "}
              {shortRevision(pinned.sourceRevision)}. Declarations are requests,
              not grants.
            </span>
          </label>
          {touched && sourceProblem && <FieldError>{sourceProblem}</FieldError>}
        </div>
      ) : (
        <SegmentedControl
          aria-label="Start from"
          size="sm"
          value={source}
          options={[
            { value: "template", label: "Template", disabled: busy },
            { value: "package", label: "Package", disabled: busy },
          ]}
          onValueChange={(next) =>
            setSource(next === "package" ? "package" : "template")
          }
        />
      )}
      {pinned ? null : source === "template" ? (
        templatesFailed ? (
          <div role="alert">
            Templates could not be loaded.{" "}
            <Button
              type="button"
              size="sm"
              onClick={() => setTemplatesAttempt((value) => value + 1)}
            >
              Retry templates
            </Button>
          </div>
        ) : !templates ? (
          <p role="status">Loading templates…</p>
        ) : templates.length === 0 ? (
          <p role="alert">The engine offers no templates.</p>
        ) : (
          <fieldset className={styles.templates} disabled={busy}>
            <legend className={styles.fieldLabel}>Template</legend>
            {templates.map((item) => (
              <label
                key={item.id}
                className={styles.template}
                data-selected={item.id === template ? true : undefined}
              >
                <input
                  type="radio"
                  name={`${nameId}-template`}
                  value={item.id}
                  checked={item.id === template}
                  data-testid={`apps-studio-template-${item.id}`}
                  onChange={() => setTemplate(item.id)}
                />
                <span className={styles.templateText}>
                  <span className={styles.checkLabel}>{item.name}</span>
                  {item.description && (
                    <span className={styles.muted}>{item.description}</span>
                  )}
                </span>
              </label>
            ))}
          </fieldset>
        )
      ) : (
        <PackagePicker value={pkg} onChange={setPkg} disabled={busy} />
      )}
      {(touched || initialTemplate !== undefined) &&
        sourceProblem &&
        !pinned &&
        source === "template" &&
        templates && <FieldError>{sourceProblem}</FieldError>}
      {error && (
        <div role="alert" className={styles.alert}>
          <p>{error}</p>
          {created && (
            <p className={styles.muted}>
              The draft is kept. Retry, open it in the studio, or remove it from
              the catalog.
            </p>
          )}
        </div>
      )}
      <div className={styles.actions}>
        <Button
          type="submit"
          variant="primary"
          loading={busy}
          data-testid="apps-studio-create"
        >
          {created
            ? source === "template"
              ? "Retry template"
              : "Retry import"
            : pinned
              ? "Clone as new draft"
              : "Create draft"}
        </Button>
        {created && !busy && (
          <Button type="button" onClick={() => onCreated(created)}>
            Open draft in studio
          </Button>
        )}
      </div>
      {busy && (
        <p role="status" className={styles.muted}>
          {phase === "creating"
            ? "Creating draft…"
            : source === "template"
              ? "Applying template…"
              : "Importing package…"}
        </p>
      )}
    </form>
  );
}

function DiffSummary({ diff }: { diff: DraftDiff }) {
  const permissions = [
    ...diff.permissions.added.map((change) => ({ change, added: true })),
    ...diff.permissions.removed.map((change) => ({ change, added: false })),
  ];
  const counts = { added: 0, modified: 0, removed: 0 };
  for (const file of diff.files) counts[file.status]++;
  return (
    <div className={styles.stack} data-testid="apps-studio-diff-result">
      <p className={styles.muted}>
        {diff.published_revision
          ? `Compared with published revision ${shortRevision(
              diff.published_revision,
            )}.`
          : "Not published yet: everything in this draft is new."}
      </p>
      {diff.requires_review && (
        <div role="note" className={styles.callout}>
          <Icon icon={TriangleAlert} size="sm" tone="warning" />
          <span>
            Capability changes need review. Declared permissions never grant
            access; runtime authorization still comes from separate user grants.
          </span>
        </div>
      )}
      <section aria-label="Permission changes" className={styles.group}>
        <h4>Permission changes</h4>
        {permissions.length ? (
          <ul className={styles.list}>
            {permissions.map(({ change, added }, index) => (
              <li key={index} className={styles.row}>
                <Badge size="xs" tone={added ? "warning" : "muted"}>
                  {added ? "Added" : "Removed"}
                </Badge>
                <span>{describePermission(change.permission)}</span>
                <span className={styles.muted}>
                  {describeScope(change.scope)}
                </span>
              </li>
            ))}
          </ul>
        ) : (
          <p className={styles.muted}>No permission changes.</p>
        )}
      </section>
      <section aria-label="Declaration changes" className={styles.group}>
        <h4>Declarations</h4>
        {diff.declarations.length ? (
          <ul className={styles.list}>
            {diff.declarations.map((item, index) => (
              <li key={index} className={styles.row}>
                <Badge
                  size="xs"
                  tone={item.status === "added" ? "warning" : "muted"}
                >
                  {humanizeIdentifier(item.status)}
                </Badge>
                <span>{humanizeIdentifier(item.kind)}</span>
                <code className={styles.code}>{item.id}</code>
              </li>
            ))}
          </ul>
        ) : (
          <p className={styles.muted}>
            No source, action, tool or dataset changes.
          </p>
        )}
      </section>
      {diff.manifest_fields.length > 0 && (
        <p>
          Manifest fields changed:{" "}
          {diff.manifest_fields.map((field, index) => (
            <span key={field}>
              {index > 0 && ", "}
              <code className={styles.code}>{field}</code>
            </span>
          ))}
        </p>
      )}
      <section aria-label="File changes" className={styles.group}>
        <h4>
          Files · {counts.added} added · {counts.modified} modified ·{" "}
          {counts.removed} removed
        </h4>
        {diff.files.length > 0 && (
          <ul className={styles.list}>
            {diff.files.slice(0, MAX_FILES_SHOWN).map((file) => (
              <li key={file.path} className={styles.row}>
                <Badge size="xs" tone="muted">
                  {humanizeIdentifier(file.status)}
                </Badge>
                <code className={styles.code}>{file.path}</code>
                {file.new_size !== undefined && (
                  <span className={styles.muted}>
                    {formatBytes(file.new_size)}
                  </span>
                )}
              </li>
            ))}
          </ul>
        )}
        {diff.files.length > MAX_FILES_SHOWN && (
          <p className={styles.muted}>
            and {diff.files.length - MAX_FILES_SHOWN} more files.
          </p>
        )}
      </section>
    </div>
  );
}

function ValidationSummary({ validation }: { validation: DraftValidation }) {
  return (
    <div className={styles.stack} data-testid="apps-studio-validation-result">
      <ul className={styles.checks}>
        <CheckRow
          tone={validation.valid ? "pass" : "fail"}
          label={validation.valid ? "Draft is valid" : "Draft has problems"}
          detail={
            validation.problems.length
              ? `${validation.problems.length} ${
                  validation.problems.length === 1 ? "problem" : "problems"
                } reported`
              : "No problems reported"
          }
        />
      </ul>
      {validation.problems.length > 0 && (
        <ul className={styles.list} aria-label="Validation problems">
          {validation.problems.map((problem, index) => (
            <li key={index} className={styles.row}>
              {problem.path && (
                <code className={styles.code}>{problem.path}</code>
              )}
              <span>{problem.message}</span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

const stepResult = (run: SmokeRun, index: number) =>
  run.results.find((result) => result.index === index);
const failedStep = (run: SmokeRun) => run.results.find((result) => !result.ok);
const scriptPassed = (run: SmokeRun) =>
  run.steps.every((_, index) => stepResult(run, index)?.ok === true);

function smokeOutcome(
  run: SmokeRun,
): "running" | "passed" | "failed" | "incomplete" {
  if (run.status === "running") return "running";
  if (
    !run.ready ||
    run.report === undefined ||
    run.errors.length > 0 ||
    run.timedOut ||
    run.buildError !== undefined ||
    !scriptPassed(run)
  )
    return "failed";
  return run.audit?.layoutMeasured === false ? "incomplete" : "passed";
}

function ScriptRow({ run }: { run: SmokeRun }) {
  const running = run.status === "running";
  const passed = run.results.filter((result) => result.ok).length;
  const failed = failedStep(run);
  const complete = scriptPassed(run);
  return (
    <CheckRow
      tone={failed ? "fail" : complete ? "pass" : running ? "pending" : "fail"}
      label="Interaction script"
      detail={
        failed
          ? `Step ${failed.index + 1} of ${run.steps.length} failed.`
          : complete
            ? `All ${run.steps.length} steps passed.`
            : running
              ? `${passed} of ${run.steps.length} steps passed so far…`
              : `Only ${passed} of ${run.steps.length} steps reported before the check ended.`
      }
    >
      <ol className={styles.messages} aria-label="Interaction steps">
        {run.steps.map((step, index) => {
          const result = stepResult(run, index);
          return (
            <li
              key={index}
              data-status={result ? (result.ok ? "passed" : "failed") : "none"}
            >
              <code className={styles.code}>{formatAppStudioStep(step)}</code>
              {" — "}
              {result
                ? result.ok
                  ? `passed in ${result.ms} ms`
                  : `failed after ${result.ms} ms: ${
                      result.detail ?? "no detail reported"
                    } ${STEP_HINT[step.action]}`
                : failed && failed.index < index
                  ? "not run: an earlier step failed"
                  : running
                    ? "waiting"
                    : "no result reported"}
            </li>
          );
        })}
      </ol>
    </CheckRow>
  );
}

function AuditRows({ run }: { run: SmokeRun }) {
  const running = run.status === "running";
  const audit = run.audit;
  const width = VIEWPORT_WIDTH[run.settings.viewport];
  if (!audit)
    return (
      <CheckRow
        tone={running ? "pending" : "fail"}
        label="Structure and accessibility"
        detail={running ? "Waiting…" : "No structure report was received."}
      />
    );
  const total = audit.issues.reduce((sum, issue) => sum + issue.count, 0);
  const overflow = audit.scrollWidth > audit.width + 1;
  return (
    <>
      <CheckRow
        tone={total ? "warn" : "pass"}
        label="Structure and accessibility"
        detail={`${
          total ? `${total} ${total === 1 ? "issue" : "issues"}` : "No issues"
        } · ${audit.headings} headings · ${audit.landmarks} landmarks`}
      >
        {audit.issues.length > 0 && (
          <ul className={styles.messages} aria-label="Accessibility issues">
            {audit.issues.map((issue) => {
              const text = AUDIT_RULE_TEXT[issue.rule];
              return (
                <li key={issue.rule}>
                  {`${issue.count} ${issue.count === 1 ? text.one : text.many}`}
                  {issue.examples.length > 0 &&
                    ` (${issue.examples.join(", ")}${
                      issue.count > issue.examples.length ? ", …" : ""
                    })`}
                  {`. ${text.hint}`}
                </li>
              );
            })}
          </ul>
        )}
      </CheckRow>
      <CheckRow
        tone={!audit.layoutMeasured || overflow ? "warn" : "pass"}
        label="Layout"
        detail={
          !audit.layoutMeasured
            ? "Layout could not be measured. Run the check again with the Checks tab visible."
            : overflow
              ? `Content is ${audit.scrollWidth} px wide in a ${
                  audit.width
                } px viewport, so it scrolls sideways.${
                  width ? "" : " Try the Narrow setting to check small panels."
                }`
              : `Fits the ${audit.width} × ${audit.height} px viewport.`
        }
      />
    </>
  );
}

function SmokeSummary({ run }: { run: SmokeRun }) {
  const running = run.status === "running";
  const report = run.report;
  const outcome = smokeOutcome(run);
  const failed = failedStep(run);
  return (
    <div className={styles.stack} data-testid="apps-studio-smoke-result">
      <p role="status">
        {outcome === "running"
          ? "Smoke check running…"
          : outcome === "passed"
            ? "Smoke check passed."
            : outcome === "incomplete"
              ? "Smoke check incomplete."
              : run.timedOut
                ? `Smoke check failed: it did not finish within ${seconds(
                    run.deadlineMs,
                  )}.`
                : failed
                  ? `Smoke check failed. Interaction step ${
                      failed.index + 1
                    } failed.`
                  : "Smoke check failed."}
      </p>
      <p className={styles.muted} data-testid="apps-studio-smoke-evidence">
        App-reported at {describeSettings(run.settings, run.appearance)}. The
        draft runs in the same sandbox and could alter these results, so treat
        them as evidence from the app, not independent verification.
      </p>
      <ul className={styles.checks}>
        <CheckRow
          tone={run.ready ? "pass" : running ? "pending" : "fail"}
          label="Sandbox started"
          detail={
            run.buildError
              ? run.buildError
              : run.ready
                ? "The app completed the SDK handshake."
                : running
                  ? "Waiting for the SDK handshake…"
                  : "The app never completed the SDK handshake."
          }
        />
        <AuditRows run={run} />
        {run.steps.length > 0 && <ScriptRow run={run} />}
        <CheckRow
          tone={
            report
              ? report.elements > 0 || report.text > 0
                ? "pass"
                : "warn"
              : running
                ? "pending"
                : "fail"
          }
          label="Rendered content"
          detail={
            report
              ? `${report.elements} elements, ${report.text} characters of text`
              : running
                ? "Waiting…"
                : "No render report was received."
          }
        />
        <CheckRow
          tone={
            report
              ? report.controls === 0
                ? "info"
                : "pass"
              : running
                ? "pending"
                : "fail"
          }
          label="Interactions"
          detail={
            report
              ? report.controls === 0
                ? "No buttons, toggles or tabs found to exercise."
                : `Clicked ${report.clicked} of ${report.controls} controls.`
              : running
                ? "Waiting…"
                : "Interactions did not run."
          }
        />
        <CheckRow
          tone={run.errors.length ? "fail" : running ? "pending" : "pass"}
          label="Runtime errors"
          detail={
            run.errors.length
              ? `${run.errors.length} reported`
              : running
                ? "None so far"
                : "None reported"
          }
        >
          {run.errors.length > 0 && (
            <ul className={styles.messages} aria-label="Smoke check errors">
              {run.errors.map((message, index) => (
                <li key={index}>{message}</li>
              ))}
            </ul>
          )}
        </CheckRow>
        <CheckRow
          tone={run.blocked.length ? "info" : running ? "pending" : "pass"}
          label="Host capabilities"
          detail={
            run.blocked.length
              ? `${run.blocked.length} blocked: the preview has no host access`
              : "None requested"
          }
        >
          {run.blocked.length > 0 && (
            <ul className={styles.messages} aria-label="Blocked host requests">
              {run.blocked.map((message, index) => (
                <li key={index}>{message}</li>
              ))}
            </ul>
          )}
        </CheckRow>
      </ul>
    </div>
  );
}

export function AppStudio({
  app,
  latest,
  chatId,
}: {
  app: CatalogApp;
  latest?: CatalogApp;
  chatId?: string;
}) {
  const send = useAppStudioCommand(chatId);
  const copy = useCopyToClipboard();
  const { appearance: hostAppearance } = useAppearance();
  const confirmId = useId();
  const publishHintId = useId();
  const scriptId = useId();
  const scriptHelpId = useId();
  const [settings, setSettings] = useState<PreviewSettings>({
    viewport: "fit",
    theme: "app",
  });
  const forcedAppearance =
    settings.theme === "app" ? undefined : settings.theme;
  const [scriptSource, setScriptSource] = useState("");
  const script = useMemo(
    () => parseAppStudioScript(scriptSource),
    [scriptSource],
  );
  const [draft, setDraft] = useState(() => draftFromCatalog(app));
  const revisionRef = useRef(draft.revision);
  revisionRef.current = draft.revision;
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);
  const [tab, setTab] = useState<StudioTab>("preview");
  const [busy, setBusy] = useState<StudioBusy>();
  const [failure, setFailure] = useState<{
    action: StudioBusy;
    message: string;
    conflict: boolean;
  }>();
  const [notice, setNotice] = useState<string>();
  const [preview, setPreview] = useState<Keyed<AppPreview>>();
  const [previewKey, setPreviewKey] = useState(0);
  const [previewErrors, setPreviewErrors] = useState<string[]>([]);
  const [previewActivity, setPreviewActivity] = useState<string[]>([]);
  const [validation, setValidation] = useState<Keyed<DraftValidation>>();
  const [diff, setDiff] = useState<Keyed<DraftDiff>>();
  const [exported, setExported] = useState<Keyed<ExportedPackage>>();
  const [smoke, setSmoke] = useState<Keyed<SmokeRun>>();
  const smokeSeq = useRef(0);
  const [confirmed, setConfirmed] = useState(false);
  const [incoming, setIncoming] = useState<AppPackageParse>();
  const [pickerKey, setPickerKey] = useState(0);
  const current = <T,>(value?: Keyed<T>) =>
    value && value.revision === draft.revision ? value.value : undefined;
  const pin = (next: StudioDraft) => {
    revisionRef.current = next.revision;
    setDraft(next);
    setConfirmed(false);
    setPreviewErrors([]);
    setPreviewActivity([]);
  };
  const request = async <T,>(
    action: StudioBusy,
    command: AppStudioCommand,
    parse: (value: unknown) => T | null,
    what: string,
    mutation = false,
  ): Promise<T | undefined> => {
    const revision = revisionRef.current;
    setBusy(action);
    setFailure(undefined);
    setNotice(undefined);
    try {
      const value = await send(command);
      if (!alive.current || revisionRef.current !== revision) return undefined;
      const parsed = parse(value);
      if (parsed === null) {
        setFailure({
          action,
          conflict: false,
          message: mutation
            ? `${what} could not be confirmed: the engine response was not recognized. Refresh the catalog before retrying.`
            : `${what} failed: the engine response was not recognized.`,
        });
        return undefined;
      }
      return parsed;
    } catch (error) {
      if (alive.current && revisionRef.current === revision)
        setFailure({ action, ...studioFailure(error, `${what} failed.`) });
      return undefined;
    } finally {
      if (alive.current) setBusy(undefined);
    }
  };
  const target = { app_id: draft.appId, expected_revision: draft.revision };
  const mismatch = (action: StudioBusy, what: string, revision: string) =>
    setFailure({
      action,
      conflict: true,
      message: `${what} answered for revision ${shortRevision(
        revision,
      )}, but the studio is reviewing ${shortRevision(
        draft.revision,
      )}. Load the latest draft and try again.`,
    });
  const loadPreview = async () => {
    const value = await request(
      "preview",
      { action: "preview", ...target },
      parsePreview,
      "Preview",
    );
    if (!value) return undefined;
    if (value.revision !== target.expected_revision) {
      mismatch("preview", "Preview", value.revision);
      return undefined;
    }
    setPreview({ revision: value.revision, value });
    setPreviewErrors([]);
    setPreviewActivity([]);
    setPreviewKey((key) => key + 1);
    return value;
  };
  const loadPreviewRef = useRef(loadPreview);
  loadPreviewRef.current = loadPreview;
  const autoPreviewed = useRef<string>();
  useEffect(() => {
    if (tab !== "preview" || autoPreviewed.current === draft.revision) return;
    autoPreviewed.current = draft.revision;
    void loadPreviewRef.current();
  }, [tab, draft.revision]);
  const validate = async () => {
    const value = await request(
      "validate",
      { action: "validate", ...target },
      (raw) => parseValidation(raw, draft.appId),
      "Validation",
    );
    if (!value) return;
    if (value.revision && value.revision !== target.expected_revision) {
      mismatch("validate", "Validation", value.revision);
      return;
    }
    setValidation({ revision: target.expected_revision, value });
  };
  const review = async () => {
    const value = await request(
      "diff",
      { action: "diff", ...target },
      (raw) => parseDiff(raw, draft.appId),
      "Change review",
    );
    if (!value) return;
    if (value.draft_revision !== target.expected_revision) {
      mismatch("diff", "Change review", value.draft_revision);
      return;
    }
    setConfirmed(false);
    setDiff({ revision: target.expected_revision, value });
  };
  const currentValidation = current(validation);
  const currentDiff = current(diff);
  const currentPreview = current(preview);
  const currentSmoke = current(smoke);
  const smokeStatus = currentSmoke && smokeOutcome(currentSmoke);
  const currentExport = current(exported);
  const alreadyPublished = draft.activeRevision === draft.revision;
  const publishBlocker = alreadyPublished
    ? "This revision is already published."
    : !currentValidation
      ? "Validate this revision first."
      : !currentValidation.valid
        ? "Fix the validation problems before publishing."
        : !currentDiff
          ? "Review the changes for this revision first."
          : !confirmed
            ? "Confirm that you reviewed the changes."
            : undefined;
  const publish = async () => {
    if (publishBlocker) return;
    const revision = target.expected_revision;
    const value = await request(
      "publish",
      { action: "publish", ...target },
      (raw) => parsePublish(raw, draft.appId),
      "Publishing",
      true,
    );
    if (!value) return;
    setDraft((previous) => ({ ...previous, activeRevision: value.revision }));
    setConfirmed(false);
    setNotice(
      value.revision === revision
        ? `Published revision ${shortRevision(
            value.revision,
          )}. Open it from the catalog.`
        : `The engine published revision ${shortRevision(
            value.revision,
          )} instead of ${shortRevision(revision)}. Check the catalog.`,
    );
  };
  const exportPackage = async () => {
    setExported(undefined);
    const parsed = await request(
      "export_package",
      { action: "export_package", ...target },
      (raw) => parseAppPackage(raw),
      "Export",
    );
    if (!parsed) return;
    if (!parsed.ok) {
      setFailure({
        action: "export_package",
        conflict: false,
        message: `Export refused: ${parsed.error}`,
      });
      return;
    }
    setExported({
      revision: target.expected_revision,
      value: { pkg: parsed.package, summary: parsed.summary },
    });
  };
  const importPackage = async () => {
    if (!incoming?.ok) return;
    const record = await request(
      "import_package",
      { action: "import_package", ...target, package: incoming.package },
      (raw) => parseStudioRecord(raw, draft.appId),
      "Import",
      true,
    );
    if (!record) return;
    pin(draftFromRecord(record));
    setIncoming(undefined);
    setPickerKey((key) => key + 1);
    setNotice(
      `Imported the package. The draft is now revision ${shortRevision(
        record.revision,
      )}; validate and review it before publishing.`,
    );
  };
  const startSmoke = async () => {
    if (!script.ok) return;
    const steps = script.steps;
    const runSettings = settings;
    const html = currentPreview?.html ?? (await loadPreview())?.html;
    if (!html || !alive.current) return;
    smokeSeq.current += 1;
    setSmoke({
      revision: revisionRef.current,
      value: {
        id: smokeSeq.current,
        status: "running",
        ready: false,
        errors: [],
        blocked: [],
        timedOut: false,
        steps,
        results: [],
        settings: runSettings,
        appearance:
          runSettings.theme === "app" ? hostAppearance : runSettings.theme,
        deadlineMs: appStudioCheckDeadlineMs(steps),
      },
    });
  };
  const updateSmoke = useCallback(
    (id: number, update: (run: SmokeRun) => SmokeRun) =>
      setSmoke((previous) =>
        previous &&
        previous.value.id === id &&
        previous.value.status === "running"
          ? { ...previous, value: update(previous.value) }
          : previous,
      ),
    [],
  );
  const runningSmoke =
    currentSmoke?.status === "running" ? currentSmoke : undefined;
  const runningSmokeId = runningSmoke?.id;
  const runningDeadline = runningSmoke?.deadlineMs;
  useEffect(() => {
    if (runningSmokeId === undefined || runningDeadline === undefined) return;
    const timer = setTimeout(
      () =>
        updateSmoke(runningSmokeId, (run) => ({
          ...run,
          status: "done",
          timedOut: true,
        })),
      runningDeadline,
    );
    return () => clearTimeout(timer);
  }, [runningSmokeId, runningDeadline, updateSmoke]);
  const latestRevision =
    latest && latest.manifest.app_id === draft.appId
      ? latest.revision
      : undefined;
  const outdated =
    latestRevision !== undefined && latestRevision !== draft.revision;
  const busyAny = busy !== undefined;
  const tabs: { value: StudioTab; label: string }[] = [
    { value: "preview", label: "Preview" },
    { value: "checks", label: "Checks" },
    { value: "publish", label: "Publish" },
    { value: "package", label: "Package" },
  ];
  return (
    <div className={styles.studio} data-testid="apps-studio-panel">
      <div className={styles.summary}>
        <Badge size="xs" tone="muted">
          Draft {shortRevision(draft.revision)}
        </Badge>
        <Badge
          size="xs"
          tone={
            !draft.activeRevision
              ? "muted"
              : alreadyPublished
                ? "success"
                : "warning"
          }
        >
          {!draft.activeRevision
            ? "Not published"
            : alreadyPublished
              ? "Published"
              : `Published ${shortRevision(draft.activeRevision)}`}
        </Badge>
        {draft.activeRevision && !alreadyPublished && (
          <span className={styles.muted}>Unpublished changes</span>
        )}
      </div>
      {outdated && latest && (
        <div role="status" className={styles.callout}>
          <Icon icon={TriangleAlert} size="sm" tone="warning" />
          <span>
            The draft changed outside the studio (now{" "}
            {shortRevision(latest.revision)}). Results below are for{" "}
            {shortRevision(draft.revision)}.
          </span>
          <Button
            size="sm"
            disabled={busyAny}
            onClick={() => {
              pin(draftFromCatalog(latest));
              setFailure(undefined);
              setNotice(undefined);
            }}
          >
            Load latest draft
          </Button>
        </div>
      )}
      {failure && (
        <div role="alert" className={styles.alert}>
          {failure.message}
          {failure.conflict &&
            !outdated &&
            " The catalog has not reported a newer draft yet; refresh it if this persists."}
        </div>
      )}
      {notice && (
        <p role="status" className={styles.notice}>
          {notice}
        </p>
      )}
      <Tabs
        value={tab}
        onValueChange={(next) => {
          const match = tabs.find((item) => item.value === next);
          if (match) setTab(match.value);
        }}
      >
        <Tabs.List
          aria-label="App studio"
          activeIndex={tabs.findIndex((item) => item.value === tab)}
        >
          {tabs.map((item) => (
            <Tabs.Trigger key={item.value} value={item.value}>
              {item.label}
            </Tabs.Trigger>
          ))}
        </Tabs.List>
        <Tabs.Content value="preview" forceMount className={styles.panel}>
          <p className={styles.muted}>
            The draft runs in a scripts-only sandbox with no credentials,
            network or host access. Preview state is discarded when it restarts.
          </p>
          <PreviewSettingsControls value={settings} onChange={setSettings} />
          <div className={styles.actions}>
            <Button
              size="sm"
              leftIcon={RotateCcw}
              loading={busy === "preview"}
              disabled={busyAny}
              data-testid="apps-studio-preview-reload"
              onClick={() => {
                if (currentPreview) {
                  setPreviewErrors([]);
                  setPreviewActivity([]);
                  setPreviewKey((key) => key + 1);
                } else void loadPreview();
              }}
            >
              {currentPreview ? "Restart preview" : "Load preview"}
            </Button>
          </div>
          {currentPreview ? (
            <StudioFrame
              key={`${draft.revision}:${previewKey}:${settings.theme}`}
              appId={draft.appId}
              html={currentPreview.html}
              title={`${draft.name} preview`}
              smoke={false}
              appearance={forcedAppearance}
              width={VIEWPORT_WIDTH[settings.viewport]}
              testId="apps-studio-preview-frame"
              onDiagnostic={(diagnostic) => {
                if (diagnostic.kind === "error")
                  setPreviewErrors((list) =>
                    appendCapped(
                      list,
                      formatDiagnostic(diagnostic),
                      APP_STUDIO_MAX_ERRORS,
                    ),
                  );
              }}
              onActivity={(activity) =>
                setPreviewActivity((list) =>
                  [...list, formatActivity(activity)].slice(-MAX_ACTIVITY),
                )
              }
            />
          ) : (
            busy === "preview" && <p role="status">Loading preview…</p>
          )}
          {previewErrors.length > 0 && (
            <section aria-label="Preview errors" className={styles.group}>
              <h4>Runtime errors</h4>
              <ul className={styles.messages}>
                {previewErrors.map((message, index) => (
                  <li key={index}>{message}</li>
                ))}
              </ul>
            </section>
          )}
          {previewActivity.length > 0 && (
            <section aria-label="Preview activity" className={styles.group}>
              <h4>Activity</h4>
              <ul className={styles.messages}>
                {previewActivity.map((message, index) => (
                  <li key={index}>{message}</li>
                ))}
              </ul>
            </section>
          )}
        </Tabs.Content>
        <Tabs.Content value="checks" forceMount className={styles.panel}>
          <section aria-label="Validation" className={styles.group}>
            <h4>Validation</h4>
            <div className={styles.actions}>
              <Button
                size="sm"
                loading={busy === "validate"}
                disabled={busyAny}
                data-testid="apps-studio-validate"
                onClick={() => void validate()}
              >
                {currentValidation ? "Validate again" : "Validate draft"}
              </Button>
            </div>
            {currentValidation && (
              <ValidationSummary validation={currentValidation} />
            )}
          </section>
          <section aria-label="Smoke check" className={styles.group}>
            <h4>Smoke check</h4>
            <p className={styles.muted}>
              Loads the draft in a fresh sandbox, checks its structure and
              accessibility, runs your interaction script, then clicks up to{" "}
              {APP_STUDIO_SMOKE_DEFAULTS.maxControls} buttons and toggles (links
              are skipped, as is anything inside
              data-refact-smoke=&quot;skip&quot;) and collects errors. Host
              requests are refused. Results are reported by the app&apos;s own
              sandbox.
            </p>
            <PreviewSettingsControls
              value={settings}
              onChange={setSettings}
              disabled={runningSmoke !== undefined}
            />
            <div className={styles.field}>
              <label className={styles.fieldLabel} htmlFor={scriptId}>
                Interaction script (optional)
              </label>
              <FieldTextarea
                id={scriptId}
                className={styles.paste}
                value={scriptSource}
                rows={4}
                spellCheck={false}
                disabled={runningSmoke !== undefined}
                placeholder={
                  'click button#add\nfill input[name="title"] "Ship it"\nexpect text "Ship it" within 2000ms\nexpect count li.row 3'
                }
                aria-invalid={script.ok ? undefined : true}
                aria-describedby={scriptHelpId}
                data-testid="apps-studio-script"
                onChange={setScriptSource}
              />
              {!script.ok && <FieldError>{script.error}</FieldError>}
              <span id={scriptHelpId} className={styles.muted}>
                One step per line: click, fill, expect text, expect visible or
                expect count, with CSS selectors and quoted text. Each step
                waits up to {APP_STUDIO_SCRIPT_LIMITS.defaultTimeoutMs} ms
                unless it ends with “within &lt;ms&gt;ms” (at most{" "}
                {APP_STUDIO_SCRIPT_LIMITS.maxTimeoutMs} ms); the run stops at
                the first failing step.
                {script.ok && script.steps.length > 0
                  ? ` ${script.steps.length} ${
                      script.steps.length === 1 ? "step" : "steps"
                    } ready.`
                  : ""}
              </span>
            </div>
            <div className={styles.actions}>
              <Button
                size="sm"
                leftIcon={Play}
                loading={runningSmoke !== undefined}
                disabled={busyAny || runningSmoke !== undefined || !script.ok}
                data-testid="apps-studio-smoke"
                onClick={() => void startSmoke()}
              >
                {currentSmoke ? "Run again" : "Run smoke check"}
              </Button>
            </div>
            {runningSmoke && currentPreview && (
              <StudioFrame
                key={`smoke:${runningSmoke.id}`}
                appId={draft.appId}
                html={currentPreview.html}
                title={`${draft.name} smoke check`}
                smoke
                script={runningSmoke.steps}
                appearance={
                  runningSmoke.settings.theme === "app"
                    ? undefined
                    : runningSmoke.settings.theme
                }
                width={VIEWPORT_WIDTH[runningSmoke.settings.viewport]}
                testId="apps-studio-smoke-frame"
                onReady={() =>
                  updateSmoke(runningSmoke.id, (run) => ({
                    ...run,
                    ready: true,
                  }))
                }
                onBuildError={(message) =>
                  updateSmoke(runningSmoke.id, (run) => ({
                    ...run,
                    status: "done",
                    buildError: `The preview could not be built: ${message}`,
                  }))
                }
                onDiagnostic={(diagnostic) =>
                  updateSmoke(runningSmoke.id, (run) =>
                    diagnostic.kind === "report"
                      ? { ...run, status: "done", report: diagnostic }
                      : diagnostic.kind === "step"
                        ? diagnostic.index < run.steps.length &&
                          !stepResult(run, diagnostic.index)
                          ? { ...run, results: [...run.results, diagnostic] }
                          : run
                        : diagnostic.kind === "audit"
                          ? run.audit
                            ? run
                            : {
                                ...run,
                                audit: {
                                  ...diagnostic,
                                  layoutMeasured:
                                    tab === "checks" &&
                                    diagnostic.width > 0 &&
                                    diagnostic.height > 0,
                                },
                              }
                          : {
                              ...run,
                              errors: appendCapped(
                                run.errors,
                                formatDiagnostic(diagnostic),
                                APP_STUDIO_MAX_ERRORS,
                              ),
                            },
                  )
                }
                onActivity={(activity) => {
                  if (activity.kind === "blocked")
                    updateSmoke(runningSmoke.id, (run) => ({
                      ...run,
                      blocked: appendCapped(
                        run.blocked,
                        formatActivity(activity),
                        APP_STUDIO_MAX_ERRORS,
                      ),
                    }));
                }}
              />
            )}
            {currentSmoke && <SmokeSummary run={currentSmoke} />}
          </section>
        </Tabs.Content>
        <Tabs.Content value="publish" forceMount className={styles.panel}>
          <ul className={styles.checks} aria-label="Publish checklist">
            <CheckRow
              tone={
                currentValidation
                  ? currentValidation.valid
                    ? "pass"
                    : "fail"
                  : "pending"
              }
              label="Validation"
              detail={
                currentValidation
                  ? currentValidation.valid
                    ? "Valid"
                    : `${currentValidation.problems.length} problems`
                  : "Not run for this revision"
              }
            />
            <CheckRow
              tone={currentDiff ? "pass" : "pending"}
              label="Change review"
              detail={
                currentDiff
                  ? currentDiff.requires_review
                    ? "Loaded: capability changes need review"
                    : "Loaded"
                  : "Not loaded for this revision"
              }
            />
            <CheckRow
              tone={
                !smokeStatus
                  ? "info"
                  : smokeStatus === "passed"
                    ? "pass"
                    : smokeStatus === "running"
                      ? "pending"
                      : "warn"
              }
              label="Smoke check (advisory)"
              detail={
                !smokeStatus
                  ? "Not run"
                  : smokeStatus === "passed"
                    ? "Passed"
                    : smokeStatus === "running"
                      ? "Running"
                      : smokeStatus === "incomplete"
                        ? "Incomplete; see Checks"
                        : "Reported problems; see Checks"
              }
            />
          </ul>
          <div className={styles.actions}>
            <Button
              size="sm"
              loading={busy === "validate"}
              disabled={busyAny}
              onClick={() => void validate()}
            >
              {currentValidation ? "Validate again" : "Validate"}
            </Button>
            <Button
              size="sm"
              loading={busy === "diff"}
              disabled={busyAny}
              data-testid="apps-studio-diff"
              onClick={() => void review()}
            >
              {currentDiff ? "Reload changes" : "Review changes"}
            </Button>
          </div>
          {currentDiff && <DiffSummary diff={currentDiff} />}
          {currentDiff && !alreadyPublished && (
            <label className={styles.confirm} htmlFor={confirmId}>
              <input
                id={confirmId}
                type="checkbox"
                checked={confirmed}
                disabled={busyAny}
                data-testid="apps-studio-confirm"
                onChange={(event) => setConfirmed(event.currentTarget.checked)}
              />
              <span>
                I reviewed the changes and permission requests in revision{" "}
                {shortRevision(draft.revision)}.
              </span>
            </label>
          )}
          <div className={styles.actions}>
            <Button
              variant="primary"
              loading={busy === "publish"}
              disabled={busyAny || publishBlocker !== undefined}
              aria-describedby={publishHintId}
              data-testid="apps-studio-publish"
              onClick={() => void publish()}
            >
              {`Publish revision ${shortRevision(draft.revision)}`}
            </Button>
          </div>
          <p id={publishHintId} className={styles.muted}>
            {publishBlocker ??
              "Publishing makes this revision the one that opens in chats. It does not grant any permission."}
          </p>
        </Tabs.Content>
        <Tabs.Content value="package" forceMount className={styles.panel}>
          <section aria-label="Export package" className={styles.group}>
            <h4>Export</h4>
            <p className={styles.muted}>
              A portable JSON package of this draft&apos;s files. App state and
              grants are never included; the engine refuses credential-like
              files, but check sources for secrets before sharing.
            </p>
            <div className={styles.actions}>
              <Button
                size="sm"
                loading={busy === "export_package"}
                disabled={busyAny}
                data-testid="apps-studio-export"
                onClick={() => void exportPackage()}
              >
                {currentExport ? "Export again" : "Export package"}
              </Button>
            </div>
            {currentExport && (
              <div className={styles.stack} role="status">
                <span>Package ready.</span>
                <PackageSummary summary={currentExport.summary} />
                <div className={styles.actions}>
                  <Button
                    size="sm"
                    leftIcon={Download}
                    data-testid="apps-studio-export-download"
                    onClick={() =>
                      downloadPackage(currentExport.pkg, draft.slug)
                    }
                  >
                    Download JSON
                  </Button>
                  <Button
                    size="sm"
                    leftIcon={Copy}
                    onClick={() => copy(serializeAppPackage(currentExport.pkg))}
                  >
                    Copy JSON
                  </Button>
                </div>
              </div>
            )}
          </section>
          <section aria-label="Import package" className={styles.group}>
            <h4>Import</h4>
            <PackagePicker
              key={pickerKey}
              value={incoming}
              onChange={setIncoming}
              disabled={busyAny}
            />
            {incoming?.ok && (
              <p className={styles.muted}>
                Importing replaces the files of draft{" "}
                {shortRevision(draft.revision)}. The published revision stays
                unchanged until you publish again.
              </p>
            )}
            <div className={styles.actions}>
              <Button
                size="sm"
                loading={busy === "import_package"}
                disabled={busyAny || !incoming?.ok}
                data-testid="apps-studio-import"
                onClick={() => void importPackage()}
              >
                Import into draft
              </Button>
            </div>
          </section>
        </Tabs.Content>
      </Tabs>
    </div>
  );
}
