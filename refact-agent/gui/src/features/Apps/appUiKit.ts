/* The in-frame `refactApp.ui` component kit. `appUiKitRuntime` is serialized
   into the sandboxed app document next to the SDK runtime, so it must stay
   self-contained: no imports, module constants or helpers from outside its
   body. Every string reaches the DOM through text nodes or validated
   attributes; nothing is parsed as HTML. */

export type AppUiTone = "neutral" | "info" | "success" | "warning" | "danger";

export type AppUiChild =
  | string
  | number
  | boolean
  | null
  | undefined
  | Node
  | { el: Node };

export type AppUiColumn = {
  key: string;
  label?: string;
  align?: "start" | "end";
  sortable?: boolean;
  format?: (value: unknown, row: unknown) => unknown;
};

export type AppUiTableOptions = {
  columns: (string | AppUiColumn)[];
  rows?: unknown[];
  caption?: string;
  empty?: string;
  maxRows?: number;
  /* Enables paging: rows are shown `pageSize` at a time behind a pager. */
  pageSize?: number;
  onRowClick?: (row: unknown, index: number) => void;
  /* Called after the user changes the sort through a column header. */
  onSortChange?: (key: string | null, direction: AppUiSortDirection) => void;
};

export type AppUiSortDirection = "ascending" | "descending" | "none";

export type AppUiTable = {
  el: HTMLElement;
  update: (rows: unknown[]) => void;
  sortBy: (key: string | null, direction?: AppUiSortDirection) => void;
  setPage: (page: number) => void;
  readonly page: number;
  readonly pageCount: number;
  destroy: () => void;
};

export type AppUiFilterInputOptions = {
  label?: string;
  hideLabel?: boolean;
  placeholder?: string;
  value?: string;
  debounceMs?: number;
  onChange?: (value: string) => void;
};

export type AppUiFilterInput = {
  el: HTMLElement;
  input: HTMLInputElement;
  readonly value: string;
  setValue: (value: string) => void;
  destroy: () => void;
};

export type AppUiStatusOptions = { text?: string; tone?: AppUiTone };

export type AppUiStatus = {
  el: HTMLElement;
  set: (text: string, tone?: AppUiTone) => void;
  busy: (busy: boolean) => void;
  destroy: () => void;
};

export type AppUiTabsOptions = {
  label?: string;
  tabs: { id: string; label?: string }[];
  selected?: string;
  onChange?: (id: string) => void;
};

export type AppUiTabs = {
  el: HTMLElement;
  panel: (id: string) => HTMLElement;
  select: (id: string) => void;
  readonly selected: string;
  destroy: () => void;
};

export type AppUiBarDatum = { label: string; value: number };

export type AppUiBarChartOptions = {
  label?: string;
  data?: AppUiBarDatum[];
  max?: number;
  colorful?: boolean;
  format?: (value: number) => string;
};

export type AppUiBarChart = {
  el: HTMLElement;
  update: (data: AppUiBarDatum[]) => void;
  destroy: () => void;
};

export type AppUiButtonOptions = {
  label: string;
  onClick?: () => void;
  disabled?: boolean;
};

export type AppUiButton = {
  el: HTMLButtonElement;
  setLabel: (label: string) => void;
  setDisabled: (disabled: boolean) => void;
  destroy: () => void;
};

export type AppUiTimelineItem = {
  id?: string;
  title: string;
  detail?: string;
  actor?: string;
  time?: string | number | Date;
  tone?: AppUiTone;
  evidence?: string | string[];
};

export type AppUiTimelineOptions = {
  label?: string;
  items?: AppUiTimelineItem[];
  maxItems?: number;
  order?: "oldest-first" | "newest-first";
  empty?: string;
  live?: boolean;
  formatTime?: (date: Date) => string;
  onSelect?: (item: AppUiTimelineItem) => void;
};

export type AppUiTimeline = {
  el: HTMLElement;
  update: (items: AppUiTimelineItem[]) => void;
  append: (item: AppUiTimelineItem) => void;
  readonly size: number;
  destroy: () => void;
};

export type AppUiLineSeries = { label: string; values: (number | null)[] };

export type AppUiLineChartOptions = {
  label?: string;
  series?: AppUiLineSeries[];
  xLabels?: string[];
  min?: number;
  max?: number;
  height?: number;
  format?: (value: number) => string;
};

export type AppUiLineChart = {
  el: HTMLElement;
  update: (series: AppUiLineSeries[], xLabels?: string[]) => void;
  destroy: () => void;
};

export type AppUiHeatmapData = {
  rows?: string[];
  columns?: string[];
  values: (number | null)[][];
};

export type AppUiHeatmapOptions = Partial<AppUiHeatmapData> & {
  label?: string;
  min?: number;
  max?: number;
  showValues?: boolean;
  format?: (value: number) => string;
};

export type AppUiHeatmap = {
  el: HTMLElement;
  update: (data: AppUiHeatmapData) => void;
  destroy: () => void;
};

export type AppUiDiffInput = {
  before?: string;
  after?: string;
  patch?: string;
};

export type AppUiDiffOptions = AppUiDiffInput & {
  label?: string;
  context?: number;
  maxLines?: number;
};

export type AppUiDiffStats = {
  added: number;
  removed: number;
  truncated: boolean;
  simplified: boolean;
};

export type AppUiDiff = {
  el: HTMLElement;
  update: (input: AppUiDiffInput) => void;
  readonly stats: AppUiDiffStats;
  destroy: () => void;
};

export type AppUiFieldType =
  | "text"
  | "textarea"
  | "number"
  | "integer"
  | "boolean"
  | "select";

export type AppUiFormField = {
  name: string;
  label?: string;
  type?: AppUiFieldType;
  required?: boolean;
  help?: string;
  placeholder?: string;
  value?: unknown;
  min?: number;
  max?: number;
  step?: number;
  minLength?: number;
  maxLength?: number;
  options?: (string | { value: string; label?: string })[];
};

export type AppUiFormSchemaProperty = {
  type?: string;
  title?: string;
  description?: string;
  default?: unknown;
  enum?: unknown[];
  minimum?: number;
  maximum?: number;
  minLength?: number;
  maxLength?: number;
};

export type AppUiFormSchema = {
  properties?: Record<string, AppUiFormSchemaProperty>;
  required?: string[];
};

export type AppUiFormValue = string | number | boolean | null;
export type AppUiFormValues = Record<string, AppUiFormValue>;

export type AppUiFormOptions = {
  label?: string;
  fields?: AppUiFormField[];
  schema?: AppUiFormSchema;
  values?: Record<string, unknown>;
  submitLabel?: string;
  onSubmit?: (values: AppUiFormValues) => unknown;
  onChange?: (values: AppUiFormValues) => void;
};

export type AppUiForm = {
  el: HTMLElement;
  values: () => AppUiFormValues;
  setValues: (values: Record<string, unknown>) => void;
  validate: () => { valid: boolean; errors: Record<string, string> };
  setErrors: (errors: Record<string, string>) => void;
  setBusy: (busy: boolean) => void;
  submit: () => void;
  reset: () => void;
  destroy: () => void;
};

export type AppUiInspectorOptions = {
  label?: string;
  value?: unknown;
  expandDepth?: number;
  maxDepth?: number;
  maxEntries?: number;
};

export type AppUiInspector = {
  el: HTMLElement;
  update: (value: unknown) => void;
  destroy: () => void;
};

export type AppUiKit = {
  text: (value: unknown) => HTMLSpanElement;
  el: (
    tag: string,
    attrs?: Record<string, unknown> | null,
    children?: AppUiChild | AppUiChild[],
  ) => HTMLElement;
  clear: (node: Element) => void;
  filter: <T>(rows: T[], query: string, keys?: string[]) => T[];
  table: (options: AppUiTableOptions) => AppUiTable;
  filterInput: (options?: AppUiFilterInputOptions) => AppUiFilterInput;
  status: (options?: AppUiStatusOptions) => AppUiStatus;
  tabs: (options: AppUiTabsOptions) => AppUiTabs;
  barChart: (options?: AppUiBarChartOptions) => AppUiBarChart;
  button: (options: AppUiButtonOptions) => AppUiButton;
  timeline: (options?: AppUiTimelineOptions) => AppUiTimeline;
  lineChart: (options?: AppUiLineChartOptions) => AppUiLineChart;
  heatmap: (options?: AppUiHeatmapOptions) => AppUiHeatmap;
  diff: (options?: AppUiDiffOptions) => AppUiDiff;
  form: (options: AppUiFormOptions) => AppUiForm;
  inspector: (options?: AppUiInspectorOptions) => AppUiInspector;
};

export const APP_UI_STYLE_ID = "refact-app-ui";

export function appUiKitRuntime(doc: Document): AppUiKit {
  const STYLE_ID = "refact-app-ui";
  const MAX_TEXT = 10_000;
  const MAX_ROWS = 2000;
  const MAX_BARS = 200;
  const TONES = ["neutral", "info", "success", "warning", "danger"];
  const TAGS = [
    "div",
    "span",
    "p",
    "section",
    "article",
    "header",
    "footer",
    "nav",
    "aside",
    "main",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "ul",
    "ol",
    "li",
    "dl",
    "dt",
    "dd",
    "strong",
    "em",
    "b",
    "i",
    "small",
    "code",
    "pre",
    "kbd",
    "mark",
    "label",
    "figure",
    "figcaption",
    "blockquote",
    "hr",
    "br",
    "details",
    "summary",
    "time",
    "abbr",
    "bdi",
  ];
  const ATTR_RE =
    /^(?:id|title|role|lang|dir|hidden|tabindex|for|datetime|aria-[a-z]{1,40}|data-[a-z0-9-]{1,40})$/;
  const CLASS_RE = /^[A-Za-z0-9_ -]{0,200}$/;
  const TAB_ID_RE = /^[A-Za-z0-9_.:-]{1,64}$/;
  const MAX_TIMELINE = 2000;
  const MAX_EVIDENCE = 8;
  const MAX_SERIES = 8;
  const MAX_POINTS = 5000;
  const MAX_HEAT_ROWS = 200;
  const MAX_HEAT_COLS = 100;
  const MAX_DIFF_INPUT = 50_000;
  const MAX_DIFF_CELLS = 4_000_000;
  const MAX_DIFF_ROWS = 10_000;
  const MAX_FIELDS = 100;
  const MAX_OPTIONS = 500;
  const MAX_INSPECT_NODES = 5000;
  const FIELD_RE = /^[A-Za-z_][A-Za-z0-9_.-]{0,63}$/;
  const RESERVED_FIELDS = ["__proto__", "constructor", "prototype"];
  const FIELD_TYPES = [
    "text",
    "textarea",
    "number",
    "integer",
    "boolean",
    "select",
  ];
  const TONE_LABELS: Record<string, string> = {
    info: "Info",
    success: "Success",
    warning: "Warning",
    danger: "Error",
  };
  const SVG_NS = "http://www.w3.org/2000/svg";
  const CSS = [
    ":where(.rf-ui-visually-hidden){position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip:rect(0 0 0 0);white-space:nowrap;border:0}",
    ":where(.rf-ui-table-wrap){max-width:100%;min-width:0;overflow-x:auto;margin:0 0 var(--rf-space-3)}",
    ":where(.rf-ui-table){margin:0;font-variant-numeric:tabular-nums}",
    ":where(.rf-ui-table caption){text-align:start;color:var(--rf-color-muted);font-size:var(--rf-text-1);line-height:var(--rf-line-1);padding:0 0 var(--rf-space-1)}",
    ":where(.rf-ui-table [data-align=end]){text-align:end}",
    ":where(.rf-ui-sort){background:none;border:0;min-height:0;padding:0;font:inherit;color:inherit;cursor:pointer;text-align:inherit}",
    ":where(.rf-ui-table th[aria-sort=ascending] .rf-ui-sort)::after{content:' \\2191'}",
    ":where(.rf-ui-table th[aria-sort=descending] .rf-ui-sort)::after{content:' \\2193'}",
    ":where(.rf-ui-row-action){cursor:pointer}",
    ":where(.rf-ui-row-action:hover,.rf-ui-row-action:focus-visible){background:var(--rf-surface-2)}",
    ":where(.rf-ui-empty){color:var(--rf-color-muted);text-align:center}",
    ":where(.rf-ui-table-more,.rf-ui-chart figcaption){color:var(--rf-color-muted);font-size:var(--rf-text-1);line-height:var(--rf-line-1)}",
    ":where(.rf-ui-table-more){margin:var(--rf-space-1) 0 0}",
    ":where(.rf-ui-field){display:flex;flex-direction:column;gap:var(--rf-space-1);min-width:0;margin:0 0 var(--rf-space-2)}",
    ":where(.rf-ui-field label){color:var(--rf-color-muted);font-size:var(--rf-text-1);line-height:var(--rf-line-1)}",
    ":where(.rf-ui-field input){width:100%}",
    ":where(.rf-ui-status){display:flex;align-items:center;gap:var(--rf-space-2);min-width:0;padding:var(--rf-space-1) var(--rf-space-2);border:var(--rf-hairline) solid var(--rf-border);border-radius:var(--rf-radius-ctl);background:var(--rf-surface-1);font-size:var(--rf-text-1);line-height:var(--rf-line-1)}",
    ":where(.rf-ui-status:empty:not([aria-busy=true])){display:none}",
    ":where(.rf-ui-status[data-tone=info]){border-color:var(--rf-color-info)}",
    ":where(.rf-ui-status[data-tone=success]){border-color:var(--rf-color-success);background:var(--rf-color-success-soft)}",
    ":where(.rf-ui-status[data-tone=warning]){border-color:var(--rf-color-warning);background:var(--rf-color-warning-soft)}",
    ":where(.rf-ui-status[data-tone=danger]){border-color:var(--rf-color-danger);background:var(--rf-color-danger-soft)}",
    ":where(.rf-ui-status[aria-busy=true])::before{content:'';flex:0 0 auto;width:var(--rf-space-2);height:var(--rf-space-2);border-radius:var(--rf-radius-pill);background:var(--rf-color-accent);animation:rf-ui-pulse 1s ease-in-out infinite alternate}",
    "@keyframes rf-ui-pulse{from{opacity:.3}to{opacity:1}}",
    "@media (prefers-reduced-motion:reduce){:where(.rf-ui-status[aria-busy=true])::before{animation:none}}",
    ":where(.rf-ui-tablist){display:flex;gap:var(--rf-space-1);min-width:0;overflow-x:auto;border-bottom:var(--rf-hairline) solid var(--rf-border);margin:0 0 var(--rf-space-2)}",
    ":where(.rf-ui-tab){flex:0 0 auto;min-height:var(--rf-control-h-sm);padding:0 var(--rf-space-2);border:0;border-bottom:2px solid transparent;border-radius:var(--rf-radius-ctl) var(--rf-radius-ctl) 0 0;background:transparent;color:var(--rf-color-muted);white-space:nowrap}",
    ":where(.rf-ui-tab[aria-selected=true]){color:var(--rf-color-fg);border-bottom-color:var(--rf-color-accent)}",
    ":where(.rf-ui-chart){margin:0 0 var(--rf-space-3);min-width:0}",
    ":where(.rf-ui-bars){list-style:none;margin:0;padding:0;display:grid;gap:var(--rf-space-1)}",
    ":where(.rf-ui-bar-row){display:grid;grid-template-columns:minmax(0,1fr) minmax(0,2fr) auto;align-items:center;gap:var(--rf-space-2)}",
    ":where(.rf-ui-bar-label){overflow:hidden;text-overflow:ellipsis;white-space:nowrap}",
    ":where(.rf-ui-bar-track){height:var(--rf-space-2);border-radius:var(--rf-radius-pill);background:var(--rf-surface-2);overflow:hidden}",
    ":where(.rf-ui-bar-fill){display:block;height:100%;border-radius:inherit;background:var(--rf-ui-bar-color,var(--rf-chart-1))}",
    ":where(.rf-ui-bar-value){color:var(--rf-color-muted);font-variant-numeric:tabular-nums}",
    "@media (max-width:320px){:where(.rf-ui-bar-row){grid-template-columns:minmax(0,1fr) auto}:where(.rf-ui-bar-track){grid-row:2;grid-column:1/-1}}",
    ":where(.rf-ui-note){margin:var(--rf-space-1) 0;color:var(--rf-color-muted);font-size:var(--rf-text-1);line-height:var(--rf-line-1)}",
    ":where(.rf-ui-button){padding:0 var(--rf-space-3);cursor:pointer}",
    ":where(.rf-ui-button:disabled){opacity:.55;cursor:default}",
    ":where(.rf-ui-primary){background:var(--rf-color-accent-soft);border-color:var(--rf-color-accent);color:var(--rf-color-fg)}",
    ":where(.rf-ui-pager){display:flex;align-items:center;justify-content:flex-end;flex-wrap:wrap;gap:var(--rf-space-2);margin:var(--rf-space-1) 0 0;font-size:var(--rf-text-1);line-height:var(--rf-line-1)}",
    ":where(.rf-ui-pager[hidden]){display:none}",
    ":where(.rf-ui-pager .rf-ui-button){min-height:var(--rf-control-h-sm)}",
    ":where(.rf-ui-pager-range){color:var(--rf-color-muted);font-variant-numeric:tabular-nums}",
    ":where(.rf-ui-timeline){min-width:0;margin:0 0 var(--rf-space-3)}",
    ":where(.rf-ui-tl-list){list-style:none;margin:0;padding:0}",
    ":where(.rf-ui-tl-item){position:relative;display:grid;grid-template-columns:var(--rf-space-3) minmax(0,1fr);gap:var(--rf-space-2);padding:0 0 var(--rf-space-2)}",
    ":where(.rf-ui-tl-item)::before{content:'';position:absolute;left:calc(var(--rf-space-3) / 2);top:calc(var(--rf-space-1) + var(--rf-space-2) + 2px);bottom:0;width:var(--rf-hairline);background:var(--rf-border)}",
    ":where(.rf-ui-tl-item:last-child)::before{display:none}",
    ":where(.rf-ui-tl-marker){width:var(--rf-space-2);height:var(--rf-space-2);margin:var(--rf-space-1) auto 0;border-radius:var(--rf-radius-pill);background:var(--rf-color-faint)}",
    ":where(.rf-ui-tl-item[data-tone=info] .rf-ui-tl-marker){background:var(--rf-color-info)}",
    ":where(.rf-ui-tl-item[data-tone=success] .rf-ui-tl-marker){background:var(--rf-color-success)}",
    ":where(.rf-ui-tl-item[data-tone=warning] .rf-ui-tl-marker){background:var(--rf-color-warning)}",
    ":where(.rf-ui-tl-item[data-tone=danger] .rf-ui-tl-marker){background:var(--rf-color-danger)}",
    ":where(.rf-ui-tl-body){min-width:0}",
    ":where(.rf-ui-tl-head){display:flex;flex-wrap:wrap;align-items:baseline;gap:0 var(--rf-space-2);min-width:0}",
    ":where(.rf-ui-tl-title){font-weight:var(--rf-weight-medium);overflow-wrap:anywhere}",
    ":where(button.rf-ui-tl-title){min-height:0;padding:0;border:0;background:none;font:inherit;font-weight:var(--rf-weight-medium);color:inherit;text-align:start;cursor:pointer}",
    ":where(button.rf-ui-tl-title:hover){text-decoration:underline}",
    ":where(.rf-ui-tl-meta){display:inline-flex;flex-wrap:wrap;gap:0 var(--rf-space-2);color:var(--rf-color-muted);font-size:var(--rf-text-1);line-height:var(--rf-line-1);font-variant-numeric:tabular-nums}",
    ":where(.rf-ui-tl-detail){margin:var(--rf-space-1) 0 0;white-space:pre-wrap;overflow-wrap:anywhere}",
    ":where(.rf-ui-tl-evidence){list-style:none;display:flex;flex-wrap:wrap;gap:var(--rf-space-1);margin:var(--rf-space-1) 0 0;padding:0;min-width:0}",
    ":where(.rf-ui-tl-evidence li){min-width:0;max-width:100%}",
    ":where(.rf-ui-tl-evidence code){display:block;max-width:100%;padding:0 var(--rf-space-1);border:var(--rf-hairline) solid var(--rf-border);border-radius:var(--rf-radius-chip);background:var(--rf-surface-1);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}",
    ":where(.rf-ui-tl-more){color:var(--rf-color-muted);font-size:var(--rf-text-1)}",
    ":where(.rf-ui-line-plot){display:grid;grid-template-columns:auto minmax(0,1fr);gap:var(--rf-space-1) var(--rf-space-2);min-width:0}",
    ":where(.rf-ui-line-axis){display:flex;flex-direction:column;justify-content:space-between;text-align:end}",
    ":where(.rf-ui-line-axis,.rf-ui-line-x){color:var(--rf-color-muted);font-size:var(--rf-text-1);line-height:var(--rf-line-1);font-variant-numeric:tabular-nums}",
    ":where(.rf-ui-line-svg){display:block;width:100%;min-width:0;overflow:visible;border-bottom:var(--rf-hairline) solid var(--rf-chart-axis);border-left:var(--rf-hairline) solid var(--rf-chart-axis)}",
    ":where(.rf-ui-line-x){grid-column:2;display:flex;justify-content:space-between;gap:var(--rf-space-2);min-width:0}",
    ":where(.rf-ui-grid){stroke:var(--rf-chart-grid);stroke-width:1}",
    ":where(.rf-ui-series){fill:none;stroke:var(--rf-chart-1);stroke-width:2;stroke-linecap:round;stroke-linejoin:round}",
    ":where(.rf-ui-legend){list-style:none;display:flex;flex-wrap:wrap;gap:var(--rf-space-1) var(--rf-space-3);margin:var(--rf-space-1) 0 0;padding:0;font-size:var(--rf-text-1);line-height:var(--rf-line-1)}",
    ":where(.rf-ui-legend li){display:inline-flex;align-items:center;gap:var(--rf-space-1);min-width:0}",
    ":where(.rf-ui-swatch){flex:0 0 auto;width:var(--rf-space-3);height:3px;border-radius:var(--rf-radius-pill);background:var(--rf-chart-1)}",
    ":where(.rf-ui-legend-value){color:var(--rf-color-muted);font-variant-numeric:tabular-nums}",
    ":where(.rf-ui-heatmap th,.rf-ui-heatmap td){padding:var(--rf-space-1);font-size:var(--rf-text-1);line-height:var(--rf-line-1)}",
    ":where(.rf-ui-heatmap th[scope=row]){white-space:nowrap;font-weight:var(--rf-weight-regular)}",
    ":where(.rf-ui-heatmap td){position:relative;min-width:var(--rf-space-5);text-align:center;font-variant-numeric:tabular-nums}",
    ":where(.rf-ui-heat-fill){position:absolute;inset:1px;border-radius:var(--rf-radius-chip);background:var(--rf-chart-1);pointer-events:none}",
    ":where(.rf-ui-heat-value){position:relative}",
    ":where(.rf-ui-heatmap td[data-empty]){color:var(--rf-color-faint)}",
    ":where(.rf-ui-diff){min-width:0;margin:0 0 var(--rf-space-3);border:var(--rf-hairline) solid var(--rf-border);border-radius:var(--rf-radius-card);background:var(--rf-surface-1);overflow:hidden}",
    ":where(.rf-ui-diff-head){display:flex;align-items:baseline;justify-content:space-between;gap:var(--rf-space-2);padding:var(--rf-space-1) var(--rf-space-2);border-bottom:var(--rf-hairline) solid var(--rf-border);font-size:var(--rf-text-1);line-height:var(--rf-line-1)}",
    ":where(.rf-ui-diff-title){min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-family:var(--rf-font-mono)}",
    ":where(.rf-ui-diff-counts){display:inline-flex;gap:var(--rf-space-1);flex:0 0 auto;font-variant-numeric:tabular-nums}",
    ":where(.rf-ui-diff-add-count){color:var(--rf-color-success)}",
    ":where(.rf-ui-diff-del-count){color:var(--rf-color-danger)}",
    ":where(.rf-ui-diff-scroll){max-height:min(70vh,640px);overflow:auto}",
    ":where(.rf-ui-diff-table){width:100%;margin:0;border-collapse:collapse;font-family:var(--rf-font-mono);font-size:var(--rf-text-1);line-height:var(--rf-line-1);tab-size:4}",
    ":where(.rf-ui-diff-table td){padding:0 var(--rf-space-1);border:0;vertical-align:top}",
    ":where(.rf-ui-diff-num){width:1%;min-width:4ch;color:var(--rf-color-faint);text-align:end;user-select:none;font-variant-numeric:tabular-nums}",
    ":where(.rf-ui-diff-sign){width:1%;color:var(--rf-color-muted);user-select:none}",
    ":where(.rf-ui-diff-code){white-space:pre}",
    ":where(.rf-ui-diff-table tr[data-kind=add]){background:var(--rf-color-success-soft)}",
    ":where(.rf-ui-diff-table tr[data-kind=del]){background:var(--rf-color-danger-soft)}",
    ":where(.rf-ui-diff-table tr[data-kind=hunk],.rf-ui-diff-table tr[data-kind=skip]){background:var(--rf-surface-2);color:var(--rf-color-muted)}",
    ":where(.rf-ui-diff-table tr[data-kind=file]){font-weight:var(--rf-weight-medium)}",
    ":where(.rf-ui-diff-table tr[data-kind=meta]){color:var(--rf-color-muted)}",
    ":where(.rf-ui-form){display:grid;gap:var(--rf-space-1);min-width:0;margin:0 0 var(--rf-space-3)}",
    ":where(.rf-ui-form .rf-ui-field){margin:0}",
    ":where(.rf-ui-field select,.rf-ui-field textarea){width:100%}",
    ":where(.rf-ui-field textarea){resize:vertical}",
    ":where(.rf-ui-check){flex-direction:row;flex-wrap:wrap;align-items:center;gap:var(--rf-space-1) var(--rf-space-2)}",
    ":where(.rf-ui-check label){color:var(--rf-color-fg);font-size:inherit;line-height:inherit}",
    ":where(.rf-ui-required){color:var(--rf-color-danger)}",
    ":where(.rf-ui-field-help,.rf-ui-field-error){margin:0;font-size:var(--rf-text-1);line-height:var(--rf-line-1)}",
    ":where(.rf-ui-check .rf-ui-field-help,.rf-ui-check .rf-ui-field-error){flex-basis:100%}",
    ":where(.rf-ui-field-help){color:var(--rf-color-muted)}",
    ":where(.rf-ui-field-error){color:var(--rf-color-danger)}",
    ":where(.rf-ui-field [aria-invalid=true]){border-color:var(--rf-color-danger)}",
    ":where(.rf-ui-form-actions){display:flex;flex-wrap:wrap;align-items:center;gap:var(--rf-space-2);margin:var(--rf-space-1) 0 0}",
    ":where(.rf-ui-inspector){min-width:0;margin:0 0 var(--rf-space-3);font-family:var(--rf-font-mono);font-size:var(--rf-text-1);line-height:var(--rf-line-1);overflow-wrap:anywhere}",
    ":where(.rf-ui-inspect-list){list-style:none;margin:0;padding:0 0 0 var(--rf-space-3)}",
    ":where(.rf-ui-inspect-root){padding:0}",
    ":where(.rf-ui-inspect-row){padding:1px 0}",
    ":where(.rf-ui-inspect-node summary){cursor:pointer}",
    ":where(.rf-ui-inspect-key){color:var(--rf-color-muted)}",
    ":where(.rf-ui-inspect-key)::after{content:': '}",
    ":where(.rf-ui-inspect-preview,.rf-ui-inspect-more){color:var(--rf-color-faint)}",
    ":where(.rf-ui-inspect-value[data-type=number],.rf-ui-inspect-value[data-type=boolean]){color:var(--rf-color-accent)}",
    ":where(.rf-ui-inspect-value[data-type=null],.rf-ui-inspect-value[data-type=function],.rf-ui-inspect-value[data-type=symbol]){color:var(--rf-color-muted)}",
    ":where(.rf-ui-inspect-value[data-type=error]){color:var(--rf-color-danger)}",
  ].join("");
  let SERIES_CSS = "";
  for (let index = 1; index <= MAX_SERIES; index += 1) {
    const n = String(index);
    SERIES_CSS +=
      ":where(.rf-ui-series-" +
      n +
      "){stroke:var(--rf-chart-" +
      n +
      ")}" +
      ":where(.rf-ui-swatch-" +
      n +
      "){background:var(--rf-chart-" +
      n +
      ")}";
  }

  let counter = 0;
  const uid = (prefix: string) => {
    counter += 1;
    return prefix + "-" + String(counter);
  };
  const ensureStyle = () => {
    if (doc.getElementById(STYLE_ID)) return;
    const style = doc.createElement("style");
    style.id = STYLE_ID;
    style.textContent = CSS + SERIES_CSS;
    const head = doc.head;
    const tokens = doc.getElementById("refact-app-theme-tokens");
    if (tokens && tokens.parentNode === head)
      head.insertBefore(style, tokens.nextSibling);
    else head.insertBefore(style, head.firstChild);
  };
  const bound = (value: string) =>
    value.length > MAX_TEXT ? value.slice(0, MAX_TEXT) + "\u2026" : value;
  const textOf = (value: unknown): string => {
    if (value === null || value === undefined) return "";
    if (typeof value === "string") return bound(value);
    if (
      typeof value === "number" ||
      typeof value === "boolean" ||
      typeof value === "bigint"
    )
      return String(value);
    if (typeof value === "symbol" || typeof value === "function") return "";
    try {
      const json = JSON.stringify(value);
      return typeof json === "string" ? bound(json) : "";
    } catch {
      return "[unserializable]";
    }
  };
  const fail = (message: string) => new Error("refactApp.ui: " + message);
  const isNode = (value: unknown): value is Node =>
    typeof value === "object" &&
    value !== null &&
    typeof (value as Node).nodeType === "number" &&
    typeof (value as Node).nodeName === "string";
  const append = (node: Node, children: unknown) => {
    if (children === undefined || children === null || children === false)
      return;
    const list: unknown[] = Array.isArray(children) ? children : [children];
    for (const child of list) {
      if (child === undefined || child === null || child === false) continue;
      if (isNode(child)) node.appendChild(child);
      else if (
        typeof child === "object" &&
        isNode((child as { el?: unknown }).el)
      )
        node.appendChild((child as { el: Node }).el);
      else node.appendChild(doc.createTextNode(textOf(child)));
    }
  };
  const clampInt = (value: unknown, lo: number, hi: number, dflt: number) =>
    typeof value === "number" && Number.isFinite(value)
      ? Math.min(hi, Math.max(lo, Math.floor(value)))
      : dflt;

  const text = (value: unknown) => {
    const node = doc.createElement("span");
    node.textContent = textOf(value);
    return node;
  };

  const el = (
    tag: string,
    attrs?: Record<string, unknown> | null,
    children?: unknown,
  ) => {
    const name = String(tag).toLowerCase();
    if (!TAGS.includes(name)) throw fail("unsupported tag " + name);
    const node = doc.createElement(name);
    if (attrs) {
      for (const key of Object.keys(attrs)) {
        const value = attrs[key];
        if (value === undefined || value === null || value === false) continue;
        if (key === "class" || key === "className") {
          const cls = textOf(value);
          if (!CLASS_RE.test(cls)) throw fail("invalid class name");
          node.className = cls;
          continue;
        }
        if (!ATTR_RE.test(key)) throw fail("unsupported attribute " + key);
        node.setAttribute(
          key,
          value === true ? "" : textOf(value).slice(0, 1000),
        );
      }
    }
    append(node, children);
    return node;
  };

  const clear = (node: Element) => {
    while (node.firstChild) node.removeChild(node.firstChild);
  };

  const filter = <T>(rows: T[], query: string, keys?: string[]): T[] => {
    if (!Array.isArray(rows)) throw fail("filter rows must be an array");
    const needle = textOf(query).trim().toLowerCase();
    if (!needle) return rows.slice();
    return rows.filter((row) => {
      if (row !== null && typeof row === "object" && !Array.isArray(row)) {
        const record = row as Record<string, unknown>;
        const fields = keys ?? Object.keys(record);
        return fields.some((key) =>
          textOf(record[key]).toLowerCase().includes(needle),
        );
      }
      if (Array.isArray(row))
        return row.some((cell) => textOf(cell).toLowerCase().includes(needle));
      return textOf(row).toLowerCase().includes(needle);
    });
  };

  type Column = {
    key: string;
    label: string;
    align: "start" | "end";
    sortable: boolean;
    format: ((value: unknown, row: unknown) => unknown) | null;
  };

  const table = (options: AppUiTableOptions) => {
    ensureStyle();
    const opts = options;
    if (!Array.isArray(opts.columns) || opts.columns.length === 0)
      throw fail("table columns are required");
    const columns: Column[] = opts.columns.map((column) =>
      typeof column === "string"
        ? {
            key: column,
            label: column,
            align: "start",
            sortable: true,
            format: null,
          }
        : {
            key: textOf(column.key),
            label: textOf(column.label ?? column.key),
            align: column.align === "end" ? "end" : "start",
            sortable: column.sortable !== false,
            format: typeof column.format === "function" ? column.format : null,
          },
    );
    const maxRows = clampInt(opts.maxRows, 1, MAX_ROWS, 500);
    const pageSize =
      opts.pageSize === undefined
        ? 0
        : clampInt(opts.pageSize, 1, MAX_ROWS, 50);
    let page = 0;
    let pageCount = 1;
    const wrap = doc.createElement("div");
    wrap.className = "rf-ui-table-wrap";
    wrap.setAttribute("role", "region");
    wrap.setAttribute("aria-label", textOf(opts.caption) || "Table");
    wrap.tabIndex = 0;
    const tableEl = doc.createElement("table");
    tableEl.className = "rf-ui-table";
    if (opts.caption !== undefined) {
      const caption = doc.createElement("caption");
      caption.textContent = textOf(opts.caption);
      tableEl.appendChild(caption);
    }
    const head = doc.createElement("thead");
    const headRow = doc.createElement("tr");
    const headers: HTMLTableCellElement[] = [];
    let sort: { index: number; dir: 1 | -1 } | null = null;
    let rows: unknown[] = [];
    const tbody = doc.createElement("tbody");
    const more = doc.createElement("p");
    more.className = "rf-ui-table-more";
    more.hidden = true;
    const pager = doc.createElement("nav");
    pager.className = "rf-ui-pager";
    pager.setAttribute(
      "aria-label",
      (textOf(opts.caption) || "Table") + " pagination",
    );
    pager.hidden = true;
    const pagerButton = (label: string) => {
      const node = doc.createElement("button");
      node.type = "button";
      node.className = "rf-ui-button";
      node.textContent = label;
      return node;
    };
    const prev = pagerButton("Previous");
    const range = doc.createElement("span");
    range.className = "rf-ui-pager-range";
    range.setAttribute("role", "status");
    const next = pagerButton("Next");
    pager.appendChild(prev);
    pager.appendChild(range);
    pager.appendChild(next);
    const cellValue = (row: unknown, index: number) => {
      const column = columns[index];
      const raw = Array.isArray(row)
        ? (row as unknown[])[index]
        : row !== null && typeof row === "object"
          ? (row as Record<string, unknown>)[column.key]
          : index === 0
            ? row
            : undefined;
      return column.format ? column.format(raw, row) : raw;
    };
    const compare = (a: unknown, b: unknown) => {
      if (typeof a === "number" && typeof b === "number") return a - b;
      if (a === undefined || a === null)
        return b === undefined || b === null ? 0 : 1;
      if (b === undefined || b === null) return -1;
      return textOf(a).localeCompare(textOf(b), undefined, {
        numeric: true,
        sensitivity: "base",
      });
    };
    const render = () => {
      clear(tbody);
      const order = rows.map((row, index) => ({ row, index }));
      const active = sort;
      if (active)
        order.sort(
          (x, y) =>
            active.dir *
              compare(
                cellValue(x.row, active.index),
                cellValue(y.row, active.index),
              ) || x.index - y.index,
        );
      headers.forEach((th, index) => {
        if (!columns[index].sortable) return;
        th.setAttribute(
          "aria-sort",
          active?.index === index
            ? active.dir === 1
              ? "ascending"
              : "descending"
            : "none",
        );
      });
      if (order.length === 0) {
        const tr = doc.createElement("tr");
        const td = doc.createElement("td");
        td.className = "rf-ui-empty";
        td.colSpan = columns.length;
        td.textContent = textOf(opts.empty) || "No rows";
        tr.appendChild(td);
        tbody.appendChild(tr);
      }
      pageCount = pageSize
        ? Math.max(1, Math.ceil(order.length / pageSize))
        : 1;
      page = Math.min(page, pageCount - 1);
      const start = page * pageSize;
      const visible = pageSize
        ? order.slice(start, start + pageSize)
        : order.slice(0, maxRows);
      for (const { row, index } of visible) {
        const tr = doc.createElement("tr");
        const onRowClick = opts.onRowClick;
        if (typeof onRowClick === "function") {
          tr.className = "rf-ui-row-action";
          tr.tabIndex = 0;
          tr.addEventListener("click", () => onRowClick(row, index));
          tr.addEventListener("keydown", (event) => {
            if (event.key !== "Enter" && event.key !== " ") return;
            event.preventDefault();
            onRowClick(row, index);
          });
        }
        columns.forEach((column, columnIndex) => {
          const td = doc.createElement("td");
          if (column.align === "end") td.setAttribute("data-align", "end");
          td.textContent = textOf(cellValue(row, columnIndex));
          tr.appendChild(td);
        });
        tbody.appendChild(tr);
      }
      more.hidden = pageSize > 0 || order.length <= maxRows;
      pager.hidden = pageSize === 0 || order.length <= pageSize;
      prev.disabled = page === 0;
      next.disabled = page >= pageCount - 1;
      range.textContent =
        pageSize === 0 || order.length === 0
          ? ""
          : "Rows " +
            String(start + 1) +
            "\u2013" +
            String(start + visible.length) +
            " of " +
            String(order.length);
      more.textContent = more.hidden
        ? ""
        : "Showing " +
          String(maxRows) +
          " of " +
          String(order.length) +
          " rows";
    };
    columns.forEach((column, index) => {
      const th = doc.createElement("th");
      th.scope = "col";
      if (column.align === "end") th.setAttribute("data-align", "end");
      if (column.sortable) {
        const button = doc.createElement("button");
        button.type = "button";
        button.className = "rf-ui-sort";
        button.textContent = column.label;
        button.addEventListener("click", () => {
          const nextSort: { index: number; dir: 1 | -1 } =
            sort?.index === index
              ? { index, dir: sort.dir === 1 ? -1 : 1 }
              : { index, dir: 1 };
          sort = nextSort;
          page = 0;
          render();
          opts.onSortChange?.(
            column.key,
            nextSort.dir === 1 ? "ascending" : "descending",
          );
        });
        th.appendChild(button);
      } else th.textContent = column.label;
      headers.push(th);
      headRow.appendChild(th);
    });
    head.appendChild(headRow);
    tableEl.appendChild(head);
    tableEl.appendChild(tbody);
    wrap.appendChild(tableEl);
    wrap.appendChild(more);
    wrap.appendChild(pager);
    prev.addEventListener("click", () => {
      if (page === 0) return;
      page -= 1;
      render();
    });
    next.addEventListener("click", () => {
      if (page >= pageCount - 1) return;
      page += 1;
      render();
    });
    const update = (nextRows: unknown[]) => {
      if (!Array.isArray(nextRows)) throw fail("table rows must be an array");
      rows = nextRows.slice();
      render();
    };
    // Programmatic sorting does not call onSortChange, so apps can mirror
    // persisted state without feedback loops.
    const sortBy = (key: string | null, direction?: AppUiSortDirection) => {
      if (key === null || direction === "none") sort = null;
      else {
        const index = columns.findIndex((column) => column.key === key);
        if (index < 0) throw fail("unknown column " + textOf(key));
        if (!columns[index].sortable)
          throw fail("column " + textOf(key) + " is not sortable");
        sort = { index, dir: direction === "descending" ? -1 : 1 };
      }
      page = 0;
      render();
    };
    update(opts.rows ?? []);
    return {
      el: wrap,
      update,
      sortBy,
      setPage: (value: number) => {
        page = clampInt(value, 0, pageCount - 1, 0);
        render();
      },
      get page() {
        return page;
      },
      get pageCount() {
        return pageCount;
      },
      destroy: () => wrap.remove(),
    };
  };

  const filterInput = (options: AppUiFilterInputOptions = {}) => {
    ensureStyle();
    const id = uid("rf-ui-filter");
    const wrap = doc.createElement("div");
    wrap.className = "rf-ui-field";
    const label = doc.createElement("label");
    label.htmlFor = id;
    label.textContent = textOf(options.label) || "Filter";
    if (options.hideLabel) label.className = "rf-ui-visually-hidden";
    const input = doc.createElement("input");
    input.type = "search";
    input.id = id;
    input.autocomplete = "off";
    input.spellcheck = false;
    input.maxLength = 500;
    if (options.placeholder !== undefined)
      input.placeholder = textOf(options.placeholder);
    input.value = textOf(options.value).slice(0, 500);
    const delay = clampInt(options.debounceMs, 0, 2000, 150);
    let timer: ReturnType<typeof setTimeout> | undefined;
    const fire = () => {
      timer = undefined;
      options.onChange?.(input.value);
    };
    input.addEventListener("input", () => {
      if (timer !== undefined) clearTimeout(timer);
      if (delay === 0) fire();
      else timer = setTimeout(fire, delay);
    });
    input.addEventListener("keydown", (event) => {
      if (event.key !== "Escape" || input.value === "") return;
      event.preventDefault();
      input.value = "";
      if (timer !== undefined) clearTimeout(timer);
      fire();
    });
    wrap.appendChild(label);
    wrap.appendChild(input);
    return {
      el: wrap,
      input,
      get value() {
        return input.value;
      },
      setValue: (value: string) => {
        input.value = textOf(value).slice(0, 500);
      },
      destroy: () => {
        if (timer !== undefined) clearTimeout(timer);
        timer = undefined;
        wrap.remove();
      },
    };
  };

  const status = (options: AppUiStatusOptions = {}) => {
    ensureStyle();
    // One live region for its whole life: swapping roles on an existing node
    // is announced unreliably, so urgency is expressed through aria-live.
    const node = doc.createElement("div");
    node.className = "rf-ui-status";
    node.setAttribute("role", "status");
    node.setAttribute("aria-atomic", "true");
    node.setAttribute("aria-busy", "false");
    const set = (value: string, tone?: AppUiTone) => {
      const next = tone && TONES.includes(tone) ? tone : "neutral";
      node.setAttribute(
        "aria-live",
        next === "danger" ? "assertive" : "polite",
      );
      node.setAttribute("data-tone", next);
      node.textContent = textOf(value);
    };
    set(options.text ?? "", options.tone);
    return {
      el: node,
      set,
      busy: (busy: boolean) =>
        node.setAttribute("aria-busy", busy ? "true" : "false"),
      destroy: () => node.remove(),
    };
  };

  const tabs = (options: AppUiTabsOptions) => {
    ensureStyle();
    if (!Array.isArray(options.tabs) || options.tabs.length === 0)
      throw fail("tabs are required");
    const ids: string[] = [];
    for (const tab of options.tabs) {
      const id = textOf(tab.id);
      if (!TAB_ID_RE.test(id) || ids.includes(id)) throw fail("invalid tab id");
      ids.push(id);
    }
    const base = uid("rf-ui-tabs");
    const root = doc.createElement("div");
    root.className = "rf-ui-tabs";
    const list = doc.createElement("div");
    list.className = "rf-ui-tablist";
    list.setAttribute("role", "tablist");
    list.setAttribute("aria-label", textOf(options.label) || "Tabs");
    root.appendChild(list);
    const buttons: HTMLButtonElement[] = [];
    const panels: HTMLElement[] = [];
    let selected =
      options.selected !== undefined && ids.includes(options.selected)
        ? ids.indexOf(options.selected)
        : 0;
    const apply = () => {
      buttons.forEach((button, index) => {
        const active = index === selected;
        button.setAttribute("aria-selected", active ? "true" : "false");
        button.tabIndex = active ? 0 : -1;
        panels[index].hidden = !active;
      });
    };
    const choose = (index: number, focus: boolean) => {
      const changed = index !== selected;
      selected = index;
      apply();
      if (focus) buttons[index].focus();
      if (changed) options.onChange?.(ids[index]);
    };
    options.tabs.forEach((tab, index) => {
      const button = doc.createElement("button");
      button.type = "button";
      button.className = "rf-ui-tab";
      button.id = base + "-tab-" + String(index);
      button.setAttribute("role", "tab");
      button.setAttribute("aria-controls", base + "-panel-" + String(index));
      button.textContent = textOf(tab.label ?? tab.id);
      button.addEventListener("click", () => choose(index, false));
      const panel = doc.createElement("div");
      panel.className = "rf-ui-tabpanel";
      panel.id = base + "-panel-" + String(index);
      panel.setAttribute("role", "tabpanel");
      panel.setAttribute("aria-labelledby", button.id);
      panel.tabIndex = 0;
      buttons.push(button);
      panels.push(panel);
      list.appendChild(button);
      root.appendChild(panel);
    });
    list.addEventListener("keydown", (event) => {
      const last = buttons.length - 1;
      const current = buttons.indexOf(event.target as HTMLButtonElement);
      if (current < 0) return;
      let next = -1;
      if (event.key === "ArrowRight") next = current === last ? 0 : current + 1;
      else if (event.key === "ArrowLeft")
        next = current === 0 ? last : current - 1;
      else if (event.key === "Home") next = 0;
      else if (event.key === "End") next = last;
      if (next < 0) return;
      event.preventDefault();
      choose(next, true);
    });
    apply();
    return {
      el: root,
      panel: (id: string) => {
        const index = ids.indexOf(id);
        if (index < 0) throw fail("unknown tab " + textOf(id));
        return panels[index];
      },
      select: (id: string) => {
        const index = ids.indexOf(id);
        if (index < 0) throw fail("unknown tab " + textOf(id));
        choose(index, false);
      },
      get selected() {
        return ids[selected];
      },
      destroy: () => root.remove(),
    };
  };

  const barChart = (options: AppUiBarChartOptions = {}) => {
    ensureStyle();
    const figure = doc.createElement("figure");
    figure.className = "rf-ui-chart";
    const caption = doc.createElement("figcaption");
    caption.id = uid("rf-ui-chart");
    caption.textContent = textOf(options.label) || "Chart";
    const list = doc.createElement("ul");
    list.className = "rf-ui-bars";
    list.setAttribute("aria-labelledby", caption.id);
    figure.appendChild(caption);
    figure.appendChild(list);
    const format =
      typeof options.format === "function"
        ? options.format
        : (value: number) => String(Math.round(value * 100) / 100);
    // Untyped app code calls this too: entries are read defensively.
    const update = (data: readonly unknown[]) => {
      if (!Array.isArray(data)) throw fail("chart data must be an array");
      clear(list);
      const items = data.slice(0, MAX_BARS).map((datum: unknown) => {
        const entry =
          datum !== null && typeof datum === "object"
            ? (datum as Partial<AppUiBarDatum>)
            : null;
        const raw = entry ? entry.value : undefined;
        return {
          label: textOf(entry ? entry.label : datum),
          value: typeof raw === "number" && Number.isFinite(raw) ? raw : null,
        };
      });
      const peak =
        typeof options.max === "number" &&
        Number.isFinite(options.max) &&
        options.max > 0
          ? options.max
          : items.reduce((acc, item) => Math.max(acc, item.value ?? 0), 0);
      items.forEach((item, index) => {
        const row = doc.createElement("li");
        row.className = "rf-ui-bar-row";
        const label = doc.createElement("span");
        label.className = "rf-ui-bar-label";
        label.textContent = item.label;
        label.title = item.label;
        const track = doc.createElement("span");
        track.className = "rf-ui-bar-track";
        track.setAttribute("aria-hidden", "true");
        const fill = doc.createElement("span");
        fill.className = "rf-ui-bar-fill";
        const ratio =
          peak > 0 && item.value !== null
            ? Math.max(0, Math.min(1, item.value / peak))
            : 0;
        fill.style.width = String(Math.round(ratio * 1000) / 10) + "%";
        if (options.colorful)
          fill.style.setProperty(
            "--rf-ui-bar-color",
            "var(--rf-chart-" + String((index % 8) + 1) + ")",
          );
        track.appendChild(fill);
        const value = doc.createElement("span");
        value.className = "rf-ui-bar-value";
        value.textContent =
          item.value === null ? "\u2014" : textOf(format(item.value));
        row.appendChild(label);
        row.appendChild(track);
        row.appendChild(value);
        list.appendChild(row);
      });
    };
    update(options.data ?? []);
    return { el: figure, update, destroy: () => figure.remove() };
  };

  const button = (options: AppUiButtonOptions) => {
    const node = doc.createElement("button");
    node.type = "button";
    node.className = "rf-ui-button";
    node.textContent = textOf(options.label);
    node.disabled = options.disabled === true;
    const onClick = options.onClick;
    if (typeof onClick === "function")
      node.addEventListener("click", () => onClick());
    return {
      el: node,
      setLabel: (label: string) => {
        node.textContent = textOf(label);
      },
      setDisabled: (disabled: boolean) => {
        node.disabled = disabled;
      },
      destroy: () => node.remove(),
    };
  };

  const clip = (value: unknown, max: number) => {
    const out = textOf(value);
    return out.length > max ? out.slice(0, max) + "\u2026" : out;
  };
  const finite = (value: unknown): value is number =>
    typeof value === "number" && Number.isFinite(value);
  const isDate = (value: unknown): value is Date =>
    Object.prototype.toString.call(value) === "[object Date]";
  const make = <K extends keyof HTMLElementTagNameMap>(
    tag: K,
    className?: string,
    content?: unknown,
  ): HTMLElementTagNameMap[K] => {
    const node = doc.createElement(tag);
    if (className) node.className = className;
    if (content !== undefined) node.textContent = textOf(content);
    return node;
  };
  const hiddenText = (value: string) =>
    make("span", "rf-ui-visually-hidden", value);
  const numberFormat = (format: unknown) =>
    typeof format === "function"
      ? (value: number) => clip((format as (v: number) => unknown)(value), 40)
      : (value: number) => String(Math.round(value * 100) / 100);

  const timeline = (options: AppUiTimelineOptions = {}) => {
    ensureStyle();
    const maxItems = clampInt(options.maxItems, 1, MAX_TIMELINE, 200);
    const newestFirst = options.order === "newest-first";
    const root = make("section", "rf-ui-timeline");
    root.setAttribute("aria-label", textOf(options.label) || "Timeline");
    const list = make("ol", "rf-ui-tl-list");
    if (options.live === true) {
      list.setAttribute("aria-live", "polite");
      list.setAttribute("aria-relevant", "additions");
    }
    const note = make("p", "rf-ui-note");
    note.hidden = true;
    const empty = make(
      "p",
      "rf-ui-note",
      textOf(options.empty) || "No events yet",
    );
    if (newestFirst) {
      root.appendChild(empty);
      root.appendChild(list);
      root.appendChild(note);
    } else {
      root.appendChild(note);
      root.appendChild(empty);
      root.appendChild(list);
    }
    const formatTime = (date: Date) => {
      if (typeof options.formatTime === "function")
        return clip(options.formatTime(date), 100);
      try {
        return date.toLocaleTimeString(undefined, {
          hour: "2-digit",
          minute: "2-digit",
          second: "2-digit",
        });
      } catch {
        return date.toISOString();
      }
    };
    const toDate = (value: unknown) => {
      const date = isDate(value)
        ? new Date(value.getTime())
        : finite(value)
          ? new Date(value)
          : typeof value === "string" && /^\d{4}-\d{2}-\d{2}/.test(value)
            ? new Date(value)
            : null;
      return date && Number.isFinite(date.getTime()) ? date : null;
    };
    let nodes: HTMLElement[] = [];
    let dropped = 0;
    // Untyped app code calls this too: entries are read defensively.
    const build = (raw: unknown) => {
      const item: Partial<AppUiTimelineItem> =
        raw !== null && typeof raw === "object"
          ? (raw as Partial<AppUiTimelineItem>)
          : { title: textOf(raw) };
      const tone =
        typeof item.tone === "string" && TONES.includes(item.tone)
          ? item.tone
          : "neutral";
      const li = make("li", "rf-ui-tl-item");
      li.setAttribute("data-tone", tone);
      const id = textOf(item.id);
      if (TAB_ID_RE.test(id)) li.setAttribute("data-id", id);
      const marker = make("span", "rf-ui-tl-marker");
      marker.setAttribute("aria-hidden", "true");
      const body = make("div", "rf-ui-tl-body");
      const head = make("div", "rf-ui-tl-head");
      const onSelect = options.onSelect;
      const title =
        typeof onSelect === "function"
          ? make("button", "rf-ui-tl-title")
          : make("span", "rf-ui-tl-title");
      if (tone !== "neutral")
        title.appendChild(hiddenText(TONE_LABELS[tone] + ": "));
      title.appendChild(
        doc.createTextNode(clip(item.title, 500) || "Untitled event"),
      );
      if (typeof onSelect === "function") {
        (title as HTMLButtonElement).type = "button";
        title.addEventListener("click", () =>
          onSelect(raw as AppUiTimelineItem),
        );
      }
      head.appendChild(title);
      const actor = clip(item.actor, 120);
      const rawTime: unknown = item.time;
      const hasTime = rawTime !== undefined && rawTime !== null;
      if (actor || hasTime) {
        const meta = make("span", "rf-ui-tl-meta");
        if (actor) meta.appendChild(make("span", "rf-ui-tl-actor", actor));
        const date = hasTime ? toDate(item.time) : null;
        if (date) {
          const time = make("time", "", formatTime(date));
          time.setAttribute("datetime", date.toISOString());
          meta.appendChild(time);
        } else if (hasTime)
          meta.appendChild(make("span", "", clip(item.time, 100)));
        head.appendChild(meta);
      }
      body.appendChild(head);
      const detail = clip(item.detail, 4000);
      if (detail) body.appendChild(make("p", "rf-ui-tl-detail", detail));
      const rawEvidence: unknown = item.evidence;
      const evidence: unknown[] = Array.isArray(rawEvidence)
        ? rawEvidence
        : rawEvidence !== undefined && rawEvidence !== null
          ? [rawEvidence]
          : [];
      if (evidence.length > 0) {
        const refs = make("ul", "rf-ui-tl-evidence");
        refs.setAttribute("aria-label", "Evidence");
        for (const ref of evidence.slice(0, MAX_EVIDENCE)) {
          const entry = make("li");
          const refText = clip(ref, 300);
          const code = make("code", "", refText);
          code.title = refText;
          entry.appendChild(code);
          refs.appendChild(entry);
        }
        if (evidence.length > MAX_EVIDENCE)
          refs.appendChild(
            make(
              "li",
              "rf-ui-tl-more",
              "+" + String(evidence.length - MAX_EVIDENCE) + " more",
            ),
          );
        body.appendChild(refs);
      }
      li.appendChild(marker);
      li.appendChild(body);
      return li;
    };
    const sync = () => {
      empty.hidden = nodes.length > 0;
      note.hidden = dropped === 0;
      note.textContent =
        dropped === 0
          ? ""
          : String(dropped) +
            (dropped === 1 ? " earlier event" : " earlier events") +
            " not shown";
    };
    const place = (node: HTMLElement) => {
      if (newestFirst) list.insertBefore(node, list.firstChild);
      else list.appendChild(node);
    };
    const update = (items: readonly unknown[]) => {
      if (!Array.isArray(items)) throw fail("timeline items must be an array");
      clear(list);
      dropped = Math.max(0, items.length - maxItems);
      nodes = items.slice(dropped).map(build);
      for (const node of nodes) place(node);
      sync();
    };
    const append = (item: unknown) => {
      const node = build(item);
      nodes.push(node);
      place(node);
      while (nodes.length > maxItems) {
        nodes.shift()?.remove();
        dropped += 1;
      }
      sync();
    };
    update(options.items ?? []);
    return {
      el: root,
      update,
      append,
      get size() {
        return nodes.length;
      },
      destroy: () => root.remove(),
    };
  };

  const svgNode = (name: string, attrs: Record<string, string>) => {
    const node = doc.createElementNS(SVG_NS, name);
    for (const key of Object.keys(attrs)) node.setAttribute(key, attrs[key]);
    return node;
  };

  const lineChart = (options: AppUiLineChartOptions = {}) => {
    ensureStyle();
    const W = 1000;
    const H = 300;
    const fmt = numberFormat(options.format);
    const figure = make("figure", "rf-ui-chart rf-ui-line");
    const caption = make("figcaption", "", textOf(options.label) || "Chart");
    caption.id = uid("rf-ui-chart");
    const summary = make("p", "rf-ui-visually-hidden");
    summary.id = uid("rf-ui-chart-summary");
    const plot = make("div", "rf-ui-line-plot");
    const axis = make("div", "rf-ui-line-axis");
    axis.setAttribute("aria-hidden", "true");
    const top = make("span");
    const bottom = make("span");
    axis.appendChild(top);
    axis.appendChild(bottom);
    const canvas = svgNode("svg", {
      viewBox: "0 0 " + String(W) + " " + String(H),
      preserveAspectRatio: "none",
      class: "rf-ui-line-svg",
      role: "img",
      focusable: "false",
      "aria-labelledby": caption.id + " " + summary.id,
    }) as SVGSVGElement;
    canvas.style.height = String(clampInt(options.height, 60, 600, 160)) + "px";
    const xAxis = make("div", "rf-ui-line-x");
    xAxis.setAttribute("aria-hidden", "true");
    const legend = make("ul", "rf-ui-legend");
    legend.setAttribute("aria-label", "Series");
    plot.appendChild(axis);
    plot.appendChild(canvas);
    plot.appendChild(xAxis);
    figure.appendChild(caption);
    figure.appendChild(summary);
    figure.appendChild(plot);
    figure.appendChild(legend);
    let xLabels: unknown = options.xLabels;
    const round = (value: number) => String(Math.round(value * 10) / 10);
    // Untyped app code calls this too: series are read defensively.
    const update = (series: readonly unknown[], nextXLabels?: unknown) => {
      if (!Array.isArray(series)) throw fail("chart series must be an array");
      if (nextXLabels !== undefined) xLabels = nextXLabels;
      clear(canvas);
      clear(legend);
      clear(xAxis);
      const list = series.slice(0, MAX_SERIES).map((entry: unknown, index) => {
        const item: Partial<AppUiLineSeries> =
          entry !== null && typeof entry === "object"
            ? (entry as Partial<AppUiLineSeries>)
            : {};
        const values: (number | null)[] = Array.isArray(item.values)
          ? item.values
              .slice(0, MAX_POINTS)
              .map((value: unknown) => (finite(value) ? value : null))
          : [];
        return {
          label: clip(item.label, 200) || "Series " + String(index + 1),
          values,
        };
      });
      let lo = Infinity;
      let hi = -Infinity;
      let points = 0;
      for (const item of list) {
        points = Math.max(points, item.values.length);
        for (const value of item.values)
          if (value !== null) {
            lo = Math.min(lo, value);
            hi = Math.max(hi, value);
          }
      }
      if (lo > hi) {
        lo = 0;
        hi = 1;
      }
      if (finite(options.min)) lo = options.min;
      if (finite(options.max)) hi = options.max;
      if (hi === lo) {
        lo -= 1;
        hi += 1;
      } else if (hi < lo) hi = lo + 1;
      const xAt = (index: number) =>
        points > 1 ? (index * W) / (points - 1) : W / 2;
      const yAt = (value: number) =>
        H - ((Math.min(hi, Math.max(lo, value)) - lo) / (hi - lo)) * H;
      for (const fraction of [0.25, 0.5, 0.75])
        canvas.appendChild(
          svgNode("line", {
            x1: "0",
            x2: String(W),
            y1: round(H * fraction),
            y2: round(H * fraction),
            class: "rf-ui-grid",
            "vector-effect": "non-scaling-stroke",
          }),
        );
      list.forEach((item, index) => {
        const cls = "rf-ui-series rf-ui-series-" + String(index + 1);
        let run: string[] = [];
        const flush = () => {
          // A lone point is drawn as a zero-length round-capped segment.
          if (run.length === 1) run.push(run[0]);
          if (run.length > 0)
            canvas.appendChild(
              svgNode("polyline", {
                points: run.join(" "),
                class: cls,
                "vector-effect": "non-scaling-stroke",
              }),
            );
          run = [];
        };
        item.values.forEach((value, at) => {
          if (value === null) flush();
          else run.push(round(xAt(at)) + "," + round(yAt(value)));
        });
        flush();
        const present = item.values.filter(
          (value): value is number => value !== null,
        );
        const entry = make("li");
        const swatch = make(
          "span",
          "rf-ui-swatch rf-ui-swatch-" + String(index + 1),
        );
        swatch.setAttribute("aria-hidden", "true");
        entry.appendChild(swatch);
        entry.appendChild(make("span", "rf-ui-legend-label", item.label));
        if (present.length > 0) {
          const min = present.reduce((acc, value) => Math.min(acc, value));
          const max = present.reduce((acc, value) => Math.max(acc, value));
          entry.appendChild(hiddenText(", latest "));
          entry.appendChild(
            make(
              "span",
              "rf-ui-legend-value",
              fmt(present[present.length - 1]),
            ),
          );
          entry.appendChild(
            hiddenText(", min " + fmt(min) + ", max " + fmt(max)),
          );
        } else entry.appendChild(make("span", "rf-ui-legend-value", "no data"));
        legend.appendChild(entry);
      });
      top.textContent = fmt(hi);
      bottom.textContent = fmt(lo);
      const xs = Array.isArray(xLabels) ? (xLabels as unknown[]) : [];
      const first = xs.length > 0 && points > 0 ? clip(xs[0], 60) : "";
      const lastIndex = Math.min(xs.length, points) - 1;
      const last = lastIndex > 0 ? clip(xs[lastIndex], 60) : "";
      if (first) xAxis.appendChild(make("span", "", first));
      if (last) xAxis.appendChild(make("span", "", last));
      summary.textContent =
        points === 0
          ? "No data"
          : String(list.length) +
            " series, " +
            String(points) +
            (points === 1 ? " point" : " points") +
            ", range " +
            fmt(lo) +
            " to " +
            fmt(hi) +
            (first && last ? ", from " + first + " to " + last : "");
    };
    update(options.series ?? []);
    return { el: figure, update, destroy: () => figure.remove() };
  };

  const heatmap = (options: AppUiHeatmapOptions = {}) => {
    ensureStyle();
    const fmt = numberFormat(options.format);
    const title = textOf(options.label) || "Heatmap";
    const wrap = make("div", "rf-ui-table-wrap");
    wrap.setAttribute("role", "region");
    wrap.setAttribute("aria-label", title);
    wrap.tabIndex = 0;
    const tableEl = make("table", "rf-ui-table rf-ui-heatmap");
    const thead = make("thead");
    const tbody = make("tbody");
    tableEl.appendChild(make("caption", "", title));
    tableEl.appendChild(thead);
    tableEl.appendChild(tbody);
    const note = make("p", "rf-ui-note");
    wrap.appendChild(tableEl);
    wrap.appendChild(note);
    // Untyped app code calls this too: data is read defensively.
    const update = (data: unknown) => {
      const input: Partial<AppUiHeatmapData> =
        data !== null && typeof data === "object"
          ? (data as Partial<AppUiHeatmapData>)
          : {};
      const all: unknown = input.values;
      if (!Array.isArray(all)) throw fail("heatmap values must be an array");
      clear(thead);
      clear(tbody);
      const grid = all
        .slice(0, MAX_HEAT_ROWS)
        .map((row: unknown) =>
          Array.isArray(row)
            ? row
                .slice(0, MAX_HEAT_COLS)
                .map((value: unknown) => (finite(value) ? value : null))
            : [],
        );
      const cols = grid.reduce((acc, row) => Math.max(acc, row.length), 0);
      const allCols = all.reduce(
        (acc: number, row: unknown) =>
          Math.max(acc, Array.isArray(row) ? row.length : 0),
        0,
      );
      const rowNames: unknown[] = Array.isArray(input.rows) ? input.rows : [];
      const colNames: unknown[] = Array.isArray(input.columns)
        ? input.columns
        : [];
      let lo = Infinity;
      let hi = -Infinity;
      for (const row of grid)
        for (const value of row)
          if (value !== null) {
            lo = Math.min(lo, value);
            hi = Math.max(hi, value);
          }
      if (finite(options.min)) lo = options.min;
      if (finite(options.max)) hi = options.max;
      const span = hi > lo ? hi - lo : 0;
      const colName = (index: number) =>
        clip(colNames[index] ?? String(index + 1), 80);
      const headRow = make("tr");
      headRow.appendChild(make("td"));
      for (let col = 0; col < cols; col += 1) {
        const th = make("th", "", colName(col));
        th.scope = "col";
        headRow.appendChild(th);
      }
      thead.appendChild(headRow);
      grid.forEach((row, rowIndex) => {
        const tr = make("tr");
        const rowName = clip(rowNames[rowIndex] ?? String(rowIndex + 1), 80);
        const th = make("th", "", rowName);
        th.scope = "row";
        tr.appendChild(th);
        for (let col = 0; col < cols; col += 1) {
          const value = col < row.length ? row[col] : null;
          const valueText = value === null ? "\u2014" : fmt(value);
          const td = make("td");
          td.title = rowName + " \u00b7 " + colName(col) + ": " + valueText;
          if (value === null) td.setAttribute("data-empty", "");
          else {
            const ratio =
              span > 0 ? Math.max(0, Math.min(1, (value - lo) / span)) : 1;
            const fill = make("span", "rf-ui-heat-fill");
            fill.setAttribute("aria-hidden", "true");
            fill.style.opacity = String(
              Math.round((0.08 + 0.92 * ratio) * 100) / 100,
            );
            td.appendChild(fill);
          }
          td.appendChild(
            make(
              "span",
              options.showValues === true
                ? "rf-ui-heat-value"
                : "rf-ui-heat-value rf-ui-visually-hidden",
              valueText,
            ),
          );
          tr.appendChild(td);
        }
        tbody.appendChild(tr);
      });
      const parts: string[] = [];
      if (grid.length === 0 || cols === 0) parts.push("No data");
      else if (lo <= hi) parts.push("Scale " + fmt(lo) + " to " + fmt(hi));
      if (all.length > grid.length)
        parts.push(
          "showing " +
            String(grid.length) +
            " of " +
            String(all.length) +
            " rows",
        );
      if (allCols > cols)
        parts.push(
          "showing " + String(cols) + " of " + String(allCols) + " columns",
        );
      note.textContent = parts.join("; ");
    };
    update({
      rows: options.rows,
      columns: options.columns,
      values: options.values ?? [],
    });
    return { el: wrap, update, destroy: () => wrap.remove() };
  };

  type DiffRow = {
    kind: "ctx" | "add" | "del" | "hunk" | "file" | "meta" | "skip";
    old: number | null;
    now: number | null;
    text: string;
  };

  const splitLines = (source: string) => {
    if (source === "") return [];
    const lines = source.replace(/\r\n?/g, "\n").split("\n");
    if (lines[lines.length - 1] === "") lines.pop();
    return lines;
  };

  const lineDiff = (a: string[], b: string[]) => {
    const rows: DiffRow[] = [];
    let pre = 0;
    while (pre < a.length && pre < b.length && a[pre] === b[pre]) pre += 1;
    let suf = 0;
    while (
      suf < a.length - pre &&
      suf < b.length - pre &&
      a[a.length - 1 - suf] === b[b.length - 1 - suf]
    )
      suf += 1;
    for (let k = 0; k < pre; k += 1)
      rows.push({ kind: "ctx", old: k + 1, now: k + 1, text: a[k] });
    const n = a.length - pre - suf;
    const m = b.length - pre - suf;
    const del = (i: number) =>
      rows.push({ kind: "del", old: pre + i + 1, now: null, text: a[pre + i] });
    const add = (j: number) =>
      rows.push({ kind: "add", old: null, now: pre + j + 1, text: b[pre + j] });
    const simplified = n * m > MAX_DIFF_CELLS;
    if (simplified) {
      for (let i = 0; i < n; i += 1) del(i);
      for (let j = 0; j < m; j += 1) add(j);
    } else {
      // Longest-common-subsequence table over the changed middle only.
      const w = m + 1;
      const lcs = new Uint32Array((n + 1) * w);
      for (let i = n - 1; i >= 0; i -= 1)
        for (let j = m - 1; j >= 0; j -= 1)
          lcs[i * w + j] =
            a[pre + i] === b[pre + j]
              ? lcs[(i + 1) * w + j + 1] + 1
              : Math.max(lcs[(i + 1) * w + j], lcs[i * w + j + 1]);
      let i = 0;
      let j = 0;
      while (i < n && j < m) {
        if (a[pre + i] === b[pre + j]) {
          rows.push({
            kind: "ctx",
            old: pre + i + 1,
            now: pre + j + 1,
            text: a[pre + i],
          });
          i += 1;
          j += 1;
        } else if (lcs[(i + 1) * w + j] >= lcs[i * w + j + 1]) {
          del(i);
          i += 1;
        } else {
          add(j);
          j += 1;
        }
      }
      for (; i < n; i += 1) del(i);
      for (; j < m; j += 1) add(j);
    }
    for (let k = 0; k < suf; k += 1)
      rows.push({
        kind: "ctx",
        old: a.length - suf + k + 1,
        now: b.length - suf + k + 1,
        text: a[a.length - suf + k],
      });
    return { rows, simplified };
  };

  const collapse = (rows: DiffRow[], context: number) => {
    const keep: boolean[] = rows.map(() => false);
    let last = -Infinity;
    rows.forEach((row, k) => {
      if (row.kind !== "ctx") last = k;
      if (k - last <= context) keep[k] = true;
    });
    last = Infinity;
    for (let k = rows.length - 1; k >= 0; k -= 1) {
      if (rows[k].kind !== "ctx") last = k;
      if (last - k <= context) keep[k] = true;
    }
    const out: DiffRow[] = [];
    let hidden = 0;
    const flush = () => {
      if (hidden > 0)
        out.push({
          kind: "skip",
          old: null,
          now: null,
          text:
            String(hidden) +
            (hidden === 1 ? " unchanged line" : " unchanged lines"),
        });
      hidden = 0;
    };
    rows.forEach((row, k) => {
      if (keep[k]) {
        flush();
        out.push(row);
      } else hidden += 1;
    });
    flush();
    return out;
  };

  const HUNK_RE = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/;
  const FILE_RE =
    /^(?:diff |index |--- |\+\+\+ |new file|deleted file|similarity |rename |old mode|new mode|Binary files)/;

  const parsePatch = (lines: string[]) => {
    const rows: DiffRow[] = [];
    let oldNo = 0;
    let newNo = 0;
    let oldLeft = 0;
    let newLeft = 0;
    for (const line of lines) {
      const head = line.charAt(0);
      if (oldLeft > 0 || newLeft > 0) {
        if (head === "+") {
          rows.push({
            kind: "add",
            old: null,
            now: newNo,
            text: line.slice(1),
          });
          newNo += 1;
          newLeft -= 1;
          continue;
        }
        if (head === "-") {
          rows.push({
            kind: "del",
            old: oldNo,
            now: null,
            text: line.slice(1),
          });
          oldNo += 1;
          oldLeft -= 1;
          continue;
        }
        if (head === " " || line === "") {
          rows.push({
            kind: "ctx",
            old: oldNo,
            now: newNo,
            text: line.slice(1),
          });
          oldNo += 1;
          newNo += 1;
          oldLeft -= 1;
          newLeft -= 1;
          continue;
        }
        if (head !== "\\") {
          oldLeft = 0;
          newLeft = 0;
        }
      }
      const hunk = HUNK_RE.exec(line);
      if (hunk) {
        oldNo = Number(hunk[1]);
        oldLeft = hunk[2] ? Number(hunk[2]) : 1;
        newNo = Number(hunk[3]);
        newLeft = hunk[4] ? Number(hunk[4]) : 1;
        rows.push({ kind: "hunk", old: null, now: null, text: line });
      } else if (FILE_RE.test(line))
        rows.push({ kind: "file", old: null, now: null, text: line });
      // Loose snippets without hunk headers still get +/- styling.
      else if (head === "+")
        rows.push({ kind: "add", old: null, now: null, text: line.slice(1) });
      else if (head === "-")
        rows.push({ kind: "del", old: null, now: null, text: line.slice(1) });
      else rows.push({ kind: "meta", old: null, now: null, text: line });
    }
    return rows;
  };

  const diff = (options: AppUiDiffOptions = {}) => {
    ensureStyle();
    const context = clampInt(options.context, 0, 1000, 3);
    const maxLines = clampInt(options.maxLines, 1, MAX_DIFF_ROWS, 2000);
    const title = textOf(options.label) || "Diff";
    const root = make("section", "rf-ui-diff");
    root.setAttribute("aria-label", title);
    const head = make("div", "rf-ui-diff-head");
    const name = make("span", "rf-ui-diff-title", title);
    name.title = title;
    const counts = make("span", "rf-ui-diff-counts");
    head.appendChild(name);
    head.appendChild(counts);
    const scroll = make("div", "rf-ui-diff-scroll");
    scroll.tabIndex = 0;
    scroll.setAttribute("role", "region");
    scroll.setAttribute("aria-label", title + " lines");
    const tableEl = make("table", "rf-ui-diff-table");
    tableEl.appendChild(make("caption", "rf-ui-visually-hidden", title));
    const thead = make("thead");
    const headRow = make("tr");
    for (const label of ["Old line", "New line", "Change", "Text"]) {
      const th = make("th", "rf-ui-visually-hidden", label);
      th.scope = "col";
      headRow.appendChild(th);
    }
    thead.appendChild(headRow);
    const tbody = make("tbody");
    tableEl.appendChild(thead);
    tableEl.appendChild(tbody);
    scroll.appendChild(tableEl);
    const note = make("p", "rf-ui-note");
    note.hidden = true;
    root.appendChild(head);
    root.appendChild(scroll);
    root.appendChild(note);
    let stats: AppUiDiffStats = {
      added: 0,
      removed: 0,
      truncated: false,
      simplified: false,
    };
    const renderRow = (row: DiffRow) => {
      const tr = make("tr");
      tr.setAttribute("data-kind", row.kind);
      if (row.kind !== "ctx" && row.kind !== "add" && row.kind !== "del") {
        const td = make(
          "td",
          "rf-ui-diff-code",
          row.kind === "skip" ? "\u22ef " + row.text : row.text,
        );
        td.colSpan = 4;
        tr.appendChild(td);
        return tr;
      }
      tr.appendChild(
        make("td", "rf-ui-diff-num", row.old === null ? "" : String(row.old)),
      );
      tr.appendChild(
        make("td", "rf-ui-diff-num", row.now === null ? "" : String(row.now)),
      );
      const sign = make("td", "rf-ui-diff-sign");
      if (row.kind !== "ctx") {
        const mark = make("span", "", row.kind === "add" ? "+" : "\u2212");
        mark.setAttribute("aria-hidden", "true");
        sign.appendChild(mark);
        sign.appendChild(hiddenText(row.kind === "add" ? "Added" : "Removed"));
      }
      tr.appendChild(sign);
      tr.appendChild(make("td", "rf-ui-diff-code", row.text));
      return tr;
    };
    // Untyped app code calls this too: input is read defensively.
    const update = (input: unknown) => {
      if (input === null || typeof input !== "object")
        throw fail("diff input must be an object");
      const source = input as Record<string, unknown>;
      const textField = (key: string) => {
        const value = source[key];
        if (value === undefined || value === null) return "";
        if (typeof value !== "string")
          throw fail("diff " + key + " must be a string");
        return value;
      };
      const isPatch = source.patch !== undefined && source.patch !== null;
      const inputs = (isPatch ? ["patch"] : ["before", "after"]).map((key) =>
        splitLines(textField(key)),
      );
      const truncated = inputs.some((lines) => lines.length > MAX_DIFF_INPUT);
      const [first, second] = inputs.map((lines) =>
        lines.slice(0, MAX_DIFF_INPUT),
      );
      let simplified = false;
      let rows: DiffRow[];
      if (isPatch) rows = parsePatch(first);
      else {
        const result = lineDiff(first, second);
        rows = result.rows;
        simplified = result.simplified;
      }

      let added = 0;
      let removed = 0;
      for (const row of rows)
        if (row.kind === "add") added += 1;
        else if (row.kind === "del") removed += 1;
      if (!isPatch) rows = added + removed === 0 ? [] : collapse(rows, context);
      const hiddenRows = Math.max(0, rows.length - maxLines);
      if (hiddenRows > 0) rows = rows.slice(0, maxLines);
      clear(tbody);
      for (const row of rows) tbody.appendChild(renderRow(row));
      clear(counts);
      counts.appendChild(
        make("span", "rf-ui-diff-add-count", "+" + String(added)),
      );
      counts.appendChild(hiddenText(" added,"));
      counts.appendChild(
        make("span", "rf-ui-diff-del-count", "\u2212" + String(removed)),
      );
      counts.appendChild(hiddenText(" removed"));
      const parts: string[] = [];
      if (rows.length === 0) parts.push("No differences");
      if (simplified) parts.push("Large change shown as a full replacement");
      if (truncated)
        parts.push("Input limited to " + String(MAX_DIFF_INPUT) + " lines");
      if (hiddenRows > 0)
        parts.push(
          String(hiddenRows) +
            (hiddenRows === 1 ? " more line" : " more lines") +
            " not shown",
        );
      note.textContent = parts.join("; ");
      note.hidden = parts.length === 0;
      stats = {
        added,
        removed,
        truncated: truncated || hiddenRows > 0,
        simplified,
      };
    };
    update({
      before: options.before,
      after: options.after,
      patch: options.patch,
    });
    return {
      el: root,
      update,
      get stats() {
        return Object.assign({}, stats);
      },
      destroy: () => root.remove(),
    };
  };

  type FormField = {
    name: string;
    type: string;
    required: boolean;
    min: number | null;
    max: number | null;
    minLength: number;
    maxLength: number;
    choices: string[];
    initial: unknown;
    helpId: string;
    input: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement;
    error: HTMLElement;
  };

  const schemaFields = (schema: unknown) => {
    const specs: AppUiFormField[] = [];
    if (schema === null || typeof schema !== "object") return specs;
    const source = schema as { properties?: unknown; required?: unknown };
    const props: Record<string, unknown> =
      source.properties !== null && typeof source.properties === "object"
        ? (source.properties as Record<string, unknown>)
        : {};
    const required: unknown[] = Array.isArray(source.required)
      ? source.required
      : [];
    for (const name of Object.keys(props)) {
      const raw = props[name];
      const prop: AppUiFormSchemaProperty =
        raw !== null && typeof raw === "object"
          ? (raw as AppUiFormSchemaProperty)
          : {};
      const kind = textOf(prop.type);
      if (kind === "object" || kind === "array")
        throw fail("unsupported schema type " + kind + " for " + name);
      const choices = Array.isArray(prop.enum)
        ? prop.enum.map((value) => textOf(value))
        : undefined;
      specs.push({
        name,
        label: prop.title,
        help: prop.description,
        value: prop.default,
        type: choices
          ? "select"
          : kind === "integer" || kind === "number" || kind === "boolean"
            ? kind
            : "text",
        required: required.includes(name),
        min: prop.minimum,
        max: prop.maximum,
        minLength: prop.minLength,
        maxLength: prop.maxLength,
        options: choices,
      });
    }
    return specs;
  };

  // Untyped app code calls this too: options are read defensively.
  const form = (options: unknown) => {
    ensureStyle();
    const opts: AppUiFormOptions =
      options !== null && typeof options === "object"
        ? (options as AppUiFormOptions)
        : {};
    const specs: unknown[] = Array.isArray(opts.fields)
      ? opts.fields
      : schemaFields(opts.schema);
    if (specs.length === 0) throw fail("form fields are required");
    if (specs.length > MAX_FIELDS) throw fail("form has too many fields");
    const initialValues: Record<string, unknown> = opts.values ?? {};
    const root = make("div", "rf-ui-form");
    root.setAttribute("role", "form");
    root.setAttribute("aria-label", textOf(opts.label) || "Form");
    const fields: FormField[] = [];
    for (const rawSpec of specs) {
      const spec: AppUiFormField =
        rawSpec !== null && typeof rawSpec === "object"
          ? (rawSpec as AppUiFormField)
          : { name: "" };
      const name = textOf(spec.name);
      if (
        !FIELD_RE.test(name) ||
        RESERVED_FIELDS.includes(name) ||
        fields.some((field) => field.name === name)
      )
        throw fail("invalid field name " + name);
      const type = spec.type === undefined ? "text" : textOf(spec.type);
      if (!FIELD_TYPES.includes(type))
        throw fail("unsupported field type " + type);
      const id = uid("rf-ui-field");
      const wrap = make(
        "div",
        type === "boolean" ? "rf-ui-field rf-ui-check" : "rf-ui-field",
      );
      wrap.setAttribute("data-field", name);
      const label = make("label", "", clip(spec.label, 200) || name);
      label.htmlFor = id;
      const required = spec.required === true;
      if (required) {
        const star = make("span", "rf-ui-required", " *");
        star.setAttribute("aria-hidden", "true");
        label.appendChild(star);
      }
      const choices: string[] = [];
      const maxLength = clampInt(spec.maxLength, 1, MAX_TEXT, MAX_TEXT);
      let input: HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement;
      if (type === "textarea") {
        const area = make("textarea");
        area.rows = 4;
        area.maxLength = maxLength;
        input = area;
      } else if (type === "select") {
        const select = make("select");
        const blank = make(
          "option",
          "",
          clip(spec.placeholder, 200) || "Select\u2026",
        );
        blank.value = "";
        select.appendChild(blank);
        const list: unknown[] = Array.isArray(spec.options) ? spec.options : [];
        for (const choice of list.slice(0, MAX_OPTIONS)) {
          const entry =
            choice !== null && typeof choice === "object"
              ? (choice as { value?: unknown; label?: unknown })
              : { value: choice };
          const value = textOf(entry.value).slice(0, 500);
          if (choices.includes(value)) continue;
          choices.push(value);
          const option = make("option", "", clip(entry.label ?? value, 200));
          option.value = value;
          select.appendChild(option);
        }
        input = select;
      } else {
        const field = make("input");
        const numeric = type === "number" || type === "integer";
        field.type =
          type === "boolean" ? "checkbox" : numeric ? "number" : "text";
        if (numeric) {
          field.setAttribute(
            "inputmode",
            type === "integer" ? "numeric" : "decimal",
          );
          if (finite(spec.min)) field.min = String(spec.min);
          if (finite(spec.max)) field.max = String(spec.max);
          field.step =
            finite(spec.step) && spec.step > 0
              ? String(spec.step)
              : type === "integer"
                ? "1"
                : "any";
        } else if (type === "text") {
          field.autocomplete = "off";
          field.maxLength = maxLength;
        }
        input = field;
      }
      if (
        (type === "text" ||
          type === "textarea" ||
          type === "number" ||
          type === "integer") &&
        spec.placeholder !== undefined
      )
        (input as HTMLInputElement).placeholder = clip(spec.placeholder, 200);
      input.id = id;
      input.name = name;
      if (required) {
        input.required = true;
        input.setAttribute("aria-required", "true");
      }
      let helpId = "";
      const helpText = clip(spec.help, 1000);
      const help = helpText ? make("p", "rf-ui-field-help", helpText) : null;
      if (help) {
        helpId = id + "-help";
        help.id = helpId;
        input.setAttribute("aria-describedby", helpId);
      }
      const error = make("p", "rf-ui-field-error");
      error.id = id + "-error";
      error.hidden = true;
      if (type === "boolean") {
        wrap.appendChild(input);
        wrap.appendChild(label);
      } else {
        wrap.appendChild(label);
        wrap.appendChild(input);
      }
      if (help) wrap.appendChild(help);
      wrap.appendChild(error);
      root.appendChild(wrap);
      fields.push({
        name,
        type,
        required,
        min: finite(spec.min) ? spec.min : null,
        max: finite(spec.max) ? spec.max : null,
        minLength: clampInt(spec.minLength, 0, MAX_TEXT, 0),
        maxLength,
        choices,
        initial: Object.prototype.hasOwnProperty.call(initialValues, name)
          ? initialValues[name]
          : spec.value,
        helpId,
        input,
        error,
      });
    }
    const actions = make("div", "rf-ui-form-actions");
    const submitButton = make(
      "button",
      "rf-ui-button rf-ui-primary",
      clip(opts.submitLabel, 100) || "Submit",
    );
    submitButton.type = "button";
    const formStatus = status();
    actions.appendChild(submitButton);
    actions.appendChild(formStatus.el);
    root.appendChild(actions);
    let busy = false;

    const write = (field: FormField, value: unknown) => {
      if (field.type === "boolean")
        (field.input as HTMLInputElement).checked = value === true;
      else if (field.type === "number" || field.type === "integer")
        field.input.value = finite(value) ? String(value) : "";
      else
        field.input.value =
          value === undefined || value === null
            ? ""
            : textOf(value).slice(0, field.maxLength);
    };
    const read = (field: FormField): AppUiFormValue => {
      if (field.type === "boolean")
        return (field.input as HTMLInputElement).checked;
      const raw = field.input.value;
      if (field.type !== "number" && field.type !== "integer") return raw;
      const trimmed = raw.trim();
      const parsed = Number(trimmed);
      return trimmed !== "" && Number.isFinite(parsed) ? parsed : null;
    };
    const values = () => {
      const out: AppUiFormValues = {};
      for (const field of fields) out[field.name] = read(field);
      return out;
    };
    const check = (field: FormField) => {
      const raw = field.input.value;
      if (field.type === "boolean")
        return field.required && !(field.input as HTMLInputElement).checked
          ? "Required"
          : "";
      if (field.type === "number" || field.type === "integer") {
        const trimmed = raw.trim();
        const bad = (field.input as HTMLInputElement).validity.badInput;
        if (trimmed === "" && !bad) return field.required ? "Required" : "";
        const parsed = Number(trimmed);
        if (bad || !Number.isFinite(parsed)) return "Enter a number";
        if (field.type === "integer" && !Number.isInteger(parsed))
          return "Enter a whole number";
        if (field.min !== null && parsed < field.min)
          return "Must be at least " + String(field.min);
        if (field.max !== null && parsed > field.max)
          return "Must be at most " + String(field.max);
        return "";
      }
      if (raw.trim() === "") return field.required ? "Required" : "";
      if (field.type === "select")
        return field.choices.includes(raw) ? "" : "Choose one of the options";
      if (raw.length < field.minLength)
        return "Use at least " + String(field.minLength) + " characters";
      if (raw.length > field.maxLength)
        return "Use at most " + String(field.maxLength) + " characters";
      return "";
    };
    const showError = (field: FormField, message: string) => {
      field.error.textContent = message;
      field.error.hidden = !message;
      if (message) field.input.setAttribute("aria-invalid", "true");
      else field.input.removeAttribute("aria-invalid");
      const ids: string[] = [];
      if (field.helpId) ids.push(field.helpId);
      if (message) ids.push(field.error.id);
      if (ids.length > 0)
        field.input.setAttribute("aria-describedby", ids.join(" "));
      else field.input.removeAttribute("aria-describedby");
    };
    const validate = () => {
      const errors: Record<string, string> = {};
      for (const field of fields) {
        const message = check(field);
        showError(field, message);
        if (message) errors[field.name] = message;
      }
      return { valid: Object.keys(errors).length === 0, errors };
    };
    const setBusy = (value: unknown) => {
      busy = value === true;
      submitButton.disabled = busy;
      root.setAttribute("aria-busy", busy ? "true" : "false");
      formStatus.busy(busy);
    };
    const errorText = (error: unknown) => {
      const message =
        error !== null &&
        typeof error === "object" &&
        typeof (error as { message?: unknown }).message === "string"
          ? (error as { message: string }).message
          : error;
      return clip(message, 500) || "Submit failed";
    };
    const submit = () => {
      if (busy) return;
      const result = validate();
      const invalid = fields.filter((field) => field.name in result.errors);
      if (invalid.length > 0) {
        formStatus.set(
          invalid.length === 1
            ? "Fix 1 field"
            : "Fix " + String(invalid.length) + " fields",
          "danger",
        );
        invalid[0].input.focus();
        return;
      }
      formStatus.set("");
      const handler = opts.onSubmit;
      if (typeof handler !== "function") return;
      let outcome: unknown;
      try {
        outcome = handler(values());
      } catch (error) {
        formStatus.set(errorText(error), "danger");
        return;
      }
      if (
        outcome !== null &&
        typeof outcome === "object" &&
        typeof (outcome as { then?: unknown }).then === "function"
      ) {
        setBusy(true);
        void (outcome as PromiseLike<unknown>).then(
          () => setBusy(false),
          (error: unknown) => {
            setBusy(false);
            formStatus.set(errorText(error), "danger");
          },
        );
      }
    };
    for (const field of fields) {
      write(field, field.initial);
      const changeEvent =
        field.type === "boolean" || field.type === "select"
          ? "change"
          : "input";
      field.input.addEventListener(changeEvent, () => {
        if (!field.error.hidden) showError(field, "");
        opts.onChange?.(values());
      });
      if (
        field.type !== "textarea" &&
        field.type !== "select" &&
        field.type !== "boolean"
      )
        field.input.addEventListener("keydown", (event) => {
          if ((event as KeyboardEvent).key !== "Enter") return;
          event.preventDefault();
          submit();
        });
    }
    submitButton.addEventListener("click", submit);
    return {
      el: root,
      values,
      setValues: (next: unknown) => {
        if (next === null || typeof next !== "object")
          throw fail("form values must be an object");
        const source = next as Record<string, unknown>;
        for (const field of fields)
          if (Object.prototype.hasOwnProperty.call(source, field.name))
            write(field, source[field.name]);
      },
      validate,
      // Replaces every field error, e.g. with server-side validation results;
      // keys that match no field are shown in the form status.
      setErrors: (errors: unknown) => {
        if (errors === null || typeof errors !== "object")
          throw fail("form errors must be an object");
        const source = errors as Record<string, unknown>;
        let count = 0;
        for (const field of fields) {
          const message = Object.prototype.hasOwnProperty.call(
            source,
            field.name,
          )
            ? clip(source[field.name], 500)
            : "";
          if (message) count += 1;
          showError(field, message);
        }
        const extra = Object.keys(source)
          .filter((key) => !fields.some((field) => field.name === key))
          .map((key) => clip(source[key], 500))
          .filter(Boolean);
        formStatus.set(
          extra.length > 0
            ? extra.join(" ")
            : count > 0
              ? "Fix the highlighted fields"
              : "",
          extra.length > 0 || count > 0 ? "danger" : "neutral",
        );
      },
      setBusy,
      submit,
      reset: () => {
        for (const field of fields) {
          write(field, field.initial);
          showError(field, "");
        }
        formStatus.set("");
      },
      destroy: () => root.remove(),
    };
  };

  const inspector = (options: AppUiInspectorOptions = {}) => {
    ensureStyle();
    const expandDepth = clampInt(options.expandDepth, 0, 20, 1);
    const maxDepth = clampInt(options.maxDepth, 1, 20, 8);
    const maxEntries = clampInt(options.maxEntries, 1, 2000, 200);
    const root = make("div", "rf-ui-inspector");
    root.setAttribute("role", "group");
    root.setAttribute("aria-label", textOf(options.label) || "Inspector");
    const UNREADABLE = {};
    let budget = 0;
    const tagOf = (value: unknown) =>
      Object.prototype.toString.call(value).slice(8, -1);
    const describe = (value: unknown) => {
      if (value === UNREADABLE) return { text: "[unreadable]", type: "error" };
      if (value === null || value === undefined)
        return { text: String(value), type: "null" };
      if (typeof value === "string")
        return {
          text: JSON.stringify(
            value.length > 2000 ? value.slice(0, 2000) + "\u2026" : value,
          ),
          type: "string",
        };
      if (typeof value === "number" || typeof value === "boolean")
        return { text: String(value), type: typeof value };
      if (typeof value === "bigint")
        return { text: String(value) + "n", type: "number" };
      if (typeof value === "function")
        return { text: "\u0192()", type: "function" };
      if (typeof value === "symbol") return { text: "Symbol", type: "symbol" };
      if (isDate(value))
        return {
          text: Number.isFinite(value.getTime())
            ? value.toISOString()
            : "Invalid Date",
          type: "date",
        };
      if (isNode(value))
        return {
          text: "[" + clip(value.nodeName, 40) + " node]",
          type: "node",
        };
      return { text: "", type: "object" };
    };
    const entriesOf = (value: object) => {
      const items: [string, unknown][] = [];
      const tag = tagOf(value);
      if (Array.isArray(value)) {
        const list = value as unknown[];
        for (let i = 0; i < Math.min(list.length, maxEntries); i += 1)
          items.push([String(i), list[i]]);
        return { total: list.length, items };
      }
      if (tag === "Map" || tag === "Set") {
        let total = 0;
        for (const entry of value as Iterable<unknown>) {
          if (items.length < maxEntries)
            items.push(
              tag === "Map"
                ? [clip((entry as unknown[])[0], 200), (entry as unknown[])[1]]
                : [String(total), entry],
            );
          total += 1;
        }
        return { total, items };
      }
      const keys = Object.keys(value);
      for (const key of keys.slice(0, maxEntries)) {
        let item: unknown;
        try {
          item = (value as Record<string, unknown>)[key];
        } catch {
          item = UNREADABLE;
        }
        items.push([clip(key, 200), item]);
      }
      return { total: keys.length, items };
    };
    const leaf = (key: string | null, text: string, type: string) => {
      const li = make("li", "rf-ui-inspect-row");
      if (key !== null) li.appendChild(make("span", "rf-ui-inspect-key", key));
      const node = make("span", "rf-ui-inspect-value", text);
      node.setAttribute("data-type", type);
      li.appendChild(node);
      return li;
    };
    const render = (
      key: string | null,
      value: unknown,
      depth: number,
      ancestors: unknown[],
    ): HTMLElement => {
      budget += 1;
      if (
        value === null ||
        typeof value !== "object" ||
        value === UNREADABLE ||
        isDate(value) ||
        isNode(value)
      ) {
        const info = describe(value);
        return leaf(key, info.text, info.type);
      }
      if (ancestors.includes(value)) return leaf(key, "[circular]", "error");
      let listing: { total: number; items: [string, unknown][] };
      try {
        listing = entriesOf(value);
      } catch {
        return leaf(key, "[unreadable]", "error");
      }
      const tag = Array.isArray(value) ? "Array" : tagOf(value);
      const total = listing.total;
      const preview =
        tag === "Object"
          ? "{" + String(total) + (total === 1 ? " key}" : " keys}")
          : tag + "(" + String(total) + ")";
      if (total === 0 || depth >= maxDepth || budget >= MAX_INSPECT_NODES)
        return leaf(key, total === 0 ? preview : preview + " \u2026", "object");
      const li = make("li", "rf-ui-inspect-row");
      const details = make("details", "rf-ui-inspect-node");
      details.open = depth < expandDepth;
      const summary = make("summary");
      if (key !== null)
        summary.appendChild(make("span", "rf-ui-inspect-key", key));
      summary.appendChild(make("span", "rf-ui-inspect-preview", preview));
      const list = make("ul", "rf-ui-inspect-list");
      const chain = ancestors.concat([value]);
      let shown = 0;
      for (const [childKey, childValue] of listing.items) {
        if (budget >= MAX_INSPECT_NODES) break;
        list.appendChild(render(childKey, childValue, depth + 1, chain));
        shown += 1;
      }
      if (total > shown)
        list.appendChild(
          make(
            "li",
            "rf-ui-inspect-more",
            "\u2026 " + String(total - shown) + " more",
          ),
        );
      details.appendChild(summary);
      details.appendChild(list);
      li.appendChild(details);
      return li;
    };
    const update = (value: unknown) => {
      clear(root);
      budget = 0;
      const list = make("ul", "rf-ui-inspect-list rf-ui-inspect-root");
      list.appendChild(render(null, value, 0, []));
      root.appendChild(list);
    };
    update(options.value);
    return { el: root, update, destroy: () => root.remove() };
  };

  return Object.freeze({
    text,
    el,
    clear,
    filter,
    table,
    filterInput,
    status,
    tabs,
    barChart,
    button,
    timeline,
    lineChart,
    heatmap,
    diff,
    form,
    inspector,
  });
}
