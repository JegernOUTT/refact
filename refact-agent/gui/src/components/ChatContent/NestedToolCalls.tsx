import {
  createContext,
  memo,
  useContext,
  useId,
  useMemo,
  useRef,
  useState,
} from "react";
import classNames from "classnames";
import { ChevronRight } from "lucide-react";
import { useRememberedState } from "./ToolCard/useRememberedState";
import { ElapsedTime } from "./TranscriptItem/ElapsedTime";
import { useTranscriptAnchoredToggle } from "./TranscriptItem/useTranscriptAnchoredToggle";
import type {
  DiffChunk,
  DiffMessage,
  PythonCallRecord,
  ToolCall,
  ToolMessage,
} from "../../services/refact/types";
import { useOpenFileInApp } from "../../hooks/useOpenFileInApp";
import { normalizeToolName } from "../../utils/toolNameAliases";
import { EDIT_TOOLS } from "./ChatContentDisplayItems";
import { GroupedDiffs } from "./DiffContent";
import { DiffBlock } from "./ToolCard/DiffBlock";
import {
  diffStatsMeta,
  editToolFilePaths,
  fileListTarget,
} from "./ToolCard/DiffBlockStats";
import {
  execVerb,
  isExecToolName,
  parseProcessArgs,
} from "./ToolCard/execToolModel";
import { describeToolCall, parseToolArgs } from "./ToolCard/genericToolTitle";
import { lookupAgenticFamily } from "../Tools/AgenticTool/agenticFamilies";
import { agentLabel } from "../Tools/AgenticTool/agenticRowShared";
import { isAppToolName } from "./ToolCard/appToolModel";
import { filesTarget, normalizeReadPaths } from "./ToolCard/readToolPaths";
import { Icon } from "../ui";
import { ArgRows, ClampedText } from "./ToolCard/PythonBlocks";
import { visibleText } from "./ToolCard/safeText";
import {
  APPROVAL_LABEL,
  CALL_STATUS,
  CALL_STATUS_TONE,
  diffMessagesFor,
  formatCallDuration,
  orderedArgEntries,
  readPythonArgs,
  summarizePythonArgs,
  splitDisplayPath,
  truncateText,
  type CallStatusKey,
  type ScriptChange,
  type WorkspaceRoots,
} from "./ToolCard/pythonDisplay";
import {
  callModel,
  callTokens,
  compactCount,
  isModelCall,
  readLlmPreview,
  tokensInOut,
} from "./ToolCard/scriptDisplayHelpers";
import {
  ENGINE_CLASS_LABEL,
  EngineChangesContext,
  engineCallClass,
  engineFunction,
  isEngineTool,
} from "./ToolCard/engineChanges";
import {
  PYTHON_NATIVE_RESULT_TOOLS,
  renderDedicatedToolCard,
} from "./renderDedicatedToolCard";
import {
  nativeAgentDialog,
  validNativeReceipt,
} from "./AgentDialog/pythonAgentDialog";
import styles from "./ToolCard/PythonTool.module.css";

export const PythonCodeCallDetails = createContext(false);

/** Long lists keep the newest calls visible; earlier ones expand on demand. */
const VISIBLE_CALLS = 20;

function renderNativeCard(record: PythonCallRecord) {
  const { native, seq } = record;
  if (
    !native ||
    !PYTHON_NATIVE_RESULT_TOOLS.has(native.name) ||
    !validNativeReceipt(record)
  )
    return null;
  const call: ToolCall = {
    id: native.tool_call_id,
    index: seq,
    type: "function",
    function: { name: native.name, arguments: native.arguments },
  };
  const result: ToolMessage = {
    role: "tool",
    tool_call_id: native.tool_call_id,
    content: native.content,
    extra: native.extra ?? undefined,
    tool_failed: record.status !== "ok" || native.tool_failed === true,
  };
  return renderDedicatedToolCard({
    toolCall: call,
    index: seq,
    suppliedResult: result,
    dialogInPreview: nativeAgentDialog(record) !== null,
  });
}

export function NestedToolCalls({
  calls,
  waitingCallIds,
  root,
  limit = VISIBLE_CALLS,
  live = false,
}: {
  calls: readonly PythonCallRecord[];
  waitingCallIds?: ReadonlySet<string>;
  root?: WorkspaceRoots;
  limit?: number;
  live?: boolean;
}) {
  const rows = useMemo(
    () =>
      [...calls]
        .sort((a, b) => a.seq - b.seq)
        .map((record) => ({ record, diffs: diffMessagesFor(record) })),
    [calls],
  );
  const [showAll, setShowAll] = useState(false);
  if (rows.length === 0) return null;
  const hidden = showAll ? 0 : Math.max(0, rows.length - limit);
  return (
    <ol className={styles.calls}>
      {hidden > 0 && (
        <li className={styles.call}>
          <button
            type="button"
            className={styles.linkButton}
            onClick={() => setShowAll(true)}
          >
            Show {hidden} earlier {hidden === 1 ? "call" : "calls"}
          </button>
        </li>
      )}
      {rows.slice(hidden).map(({ record, diffs }) => {
        const card = renderNativeCard(record);
        return card ? (
          <li
            key={record.seq}
            className={styles.call}
            data-nested-call-id={record.call_id}
            data-nested-call-seq={record.seq}
          >
            {card}
          </li>
        ) : (
          <NestedCallRow
            key={record.seq}
            record={record}
            diffs={diffs}
            live={live}
            waiting={waitingCallIds?.has(record.call_id) ?? false}
            root={root}
          />
        );
      })}
    </ol>
  );
}

const CREATE_ACTIONS = new Set(["new", "add", "create"]);
const DELETE_ACTIONS = new Set(["remove", "delete"]);

const COMPACT_SEARCH: Readonly<
  Partial<Record<string, { verb: string; key: string; unit: string }>>
> = {
  search_pattern: { verb: "Search", key: "pattern", unit: "matches" },
  search_symbol_definition: {
    verb: "Find symbol",
    key: "symbols",
    unit: "definitions",
  },
  glob: { verb: "Find files", key: "pattern", unit: "files" },
  tree: { verb: "Tree", key: "path", unit: "lines" },
};

function rowText(value: unknown): string | undefined {
  if (typeof value !== "string") return;
  return (
    truncateText(
      visibleText(value.slice(0, 240).replace(/\s+/g, " ").trim()),
      120,
    ) || undefined
  );
}

const COUNT_SUMMARY =
  /^(?:No (?:agents|matches|files|results|changes)\.?|\d+ (?:agents?|matches?|files?|definitions?|results?|items?|commits?|branches?|process(?:es)?|jobs?|cards?|entries|lines?))$/iu;
const OVERVIEW_STATUS =
  "(?:queued|running|waiting|waiting for approval|paused|completed|finished|failed|cancelled|interrupted|closed)";
const OVERVIEW_SUMMARY = new RegExp(
  `^(?:No agents\\.?|\\d+ ${OVERVIEW_STATUS}(?: · \\d+ ${OVERVIEW_STATUS})*)$`,
  "u",
);
const GIT_COUNTS =
  /\b(?:\d+ changed, \d+ untracked(?:, \d+ conflicted)?(?:, \d+ withheld)?|\d+ files?, \+\d+ [−-]\d+(?: \(truncated\))?(?:, \d+ withheld)?|\d+ (?:commits?|branches?)(?: \(scan stopped early\))?)$/u;
const EXIT_SUMMARY =
  /^exit -?\d+(?: · \d+(?:\.\d+)? (?:ms|s|m))?(?: · \d+ problems?)?$/u;

function firstDetail(...values: unknown[]) {
  for (const value of values) {
    const text = rowText(value);
    if (text) return text;
  }
  return undefined;
}

function compactUrl(value: unknown) {
  if (typeof value !== "string") return undefined;
  try {
    const url = new URL(value);
    if (url.protocol === "http:" || url.protocol === "https:")
      return rowText(url.host + url.pathname);
  } catch {
    return undefined;
  }
  return undefined;
}

function compactGitTarget(args: Record<string, unknown>) {
  const command = firstDetail(args.command, args.subcommand);
  const operation = /^(status|diff|log|show|branches)(?: |$)/u.exec(
    command ?? "",
  )?.[1];
  if (!operation) return undefined;
  return /:\/\/|(?:token|password|authorization|credential|api[_-]?key)\s*[:=]/iu.test(
    command ?? "",
  )
    ? operation
    : command;
}

function compactReadPaths(args: Record<string, unknown>) {
  const paths = args.paths;
  if (typeof paths !== "string" || !paths.startsWith("["))
    return normalizeReadPaths(args);
  try {
    const parsed: unknown = JSON.parse(paths);
    return Array.isArray(parsed) ? normalizeReadPaths({ paths: parsed }) : [];
  } catch {
    return [];
  }
}

function compactCallLabel(record: PythonCallRecord, diffs: DiffChunk[]) {
  if (isModelCall(record)) return { verb: "Model", target: callModel(record) };
  if (isEngineTool(record.tool))
    return { verb: "Engine", target: engineFunction(record.tool) };
  const name =
    normalizeToolName(record.native?.name ?? record.tool) ?? record.tool;
  const rawArgs = record.native?.arguments ?? record.args_preview;
  const args = parseToolArgs(rawArgs);
  const summary = record.status === "ok" ? record.summary.trim() : "";
  const countSummary = COUNT_SUMMARY.test(summary) ? summary : undefined;
  if (name === "git")
    return {
      verb: "Git",
      target: compactGitTarget(args),
      meta: GIT_COUNTS.exec(summary)?.[0],
    };
  if (name === "agent_message") {
    const to = rowText(args.to);
    return {
      verb: "Message",
      target: to && agentLabel(to, () => null),
      meta: summary.startsWith("Message delivered")
        ? "Delivered"
        : summary.startsWith("Message queued for")
          ? "Sent"
          : summary.startsWith("Message NOT queued")
            ? "Not sent"
            : undefined,
    };
  }
  if (name === "agents_overview")
    return {
      verb: "Agents overview",
      target: OVERVIEW_SUMMARY.test(summary) ? rowText(summary) : undefined,
    };
  if (
    EDIT_TOOLS.has(name) ||
    name === "mv" ||
    diffs.length > 0 ||
    record.changed_files?.length
  ) {
    const files = record.changed_files?.length ? record.changed_files : diffs;
    const paths =
      files.length > 0
        ? [...new Set(files.map((file) => file.file_name))]
        : editToolFilePaths(rawArgs);
    let verb = "Edit";
    if (name === "mv") verb = "Move";
    else if (files.length === 0) {
      if (name === "create_textdoc") verb = "Create";
      if (name === "rm") verb = "Delete";
    } else if (files.every((file) => CREATE_ACTIONS.has(file.file_action)))
      verb = "Create";
    else if (files.every((file) => DELETE_ACTIONS.has(file.file_action)))
      verb = "Delete";
    const destination = rowText(args.destination);
    const source = rowText(args.source);
    const target =
      name === "mv" && source && destination
        ? `${fileListTarget([source])} → ${fileListTarget([destination])}`
        : fileListTarget(paths.length ? paths : normalizeReadPaths(args));
    return { verb, target, meta: diffStatsMeta(diffs) };
  }
  if (name === "cat") {
    const paths = compactReadPaths(args);
    return {
      verb: "Read",
      target: filesTarget(paths, "file"),
      meta:
        countSummary ??
        (paths.length > 1 ? `${paths.length} files` : undefined),
    };
  }
  if (isExecToolName(name)) {
    const args = parseProcessArgs(rawArgs);
    return {
      verb: execVerb(name),
      target:
        rowText(args.description) ??
        rowText(args.command) ??
        rowText(args.process_id),
      meta: EXIT_SUMMARY.test(record.summary.trim())
        ? rowText(record.summary)
        : countSummary,
    };
  }
  const search = COMPACT_SEARCH[name];
  if (search) {
    const content = record.native?.content;
    const count =
      record.status === "ok" && typeof content === "string"
        ? content.split("\n").filter((line) => line.trim()).length
        : 0;
    const value =
      args[search.key] ?? (name === "tree" ? args.scope : undefined);
    return {
      verb: search.verb,
      target: rowText(value),
      meta: count > 0 ? `${count} ${search.unit}` : countSummary,
    };
  }
  if (name === "web" || name === "web_search")
    return {
      verb: "Web",
      target: compactUrl(args.url) ?? rowText(args.query),
      meta: countSummary,
    };
  if (name === "chrome") {
    const steps = parseToolArgs(args.request).steps;
    return {
      verb: "Browser",
      target: Array.isArray(steps)
        ? compactUrl(parseToolArgs(steps[0]).url)
        : undefined,
      meta:
        Array.isArray(steps) && steps.length > 0
          ? `${steps.length} ${steps.length === 1 ? "step" : "steps"}`
          : countSummary,
    };
  }
  if (name === "knowledge" || name === "create_knowledge")
    return {
      verb: "Memory",
      target: firstDetail(args.search_key, args.title),
      meta: countSummary,
    };
  const agentic = lookupAgenticFamily(name);
  const label = describeToolCall(name, {
    label: args.label,
    query: args.query,
    tool_name: args.tool_name,
  });
  const target =
    firstDetail(
      args.query,
      args.pattern,
      args.path,
      args.file_path,
      args.project_path,
      args.app_id,
      args.file,
      args.function,
      args.search_key,
      args.symbol,
      args.symbols,
      args.title,
      args.label,
      args.name,
      args.repo,
      args.description,
      args.card_id,
      args.process_id,
      args.chat_id,
      args.trajectory_id,
      args.thread,
      args.slug,
    ) ?? compactUrl(args.url);
  const agentId = rowText(args.agent_id);
  const selector = parseToolArgs(args.selector);
  const action = firstDetail(
    args.action,
    args.kind,
    selector.kind,
    parseToolArgs(args.target).kind,
  );
  if (isAppToolName(name)) {
    const target = firstDetail(args.app_id, args.view_id, args.path);
    return { verb: "App", target, meta: action };
  }
  return {
    verb: agentic?.label ?? label.verb,
    target:
      label.target ??
      (agentId ? agentLabel(agentId, () => null) : target ?? action),
    meta:
      countSummary ??
      (EXIT_SUMMARY.test(record.summary.trim())
        ? rowText(record.summary)
        : undefined),
  };
}

function CompactDiffs({
  diffs,
  roots,
}: {
  diffs: readonly DiffChunk[];
  roots: WorkspaceRoots;
}) {
  const { canOpen, openFile } = useOpenFileInApp();
  return (
    <div className={styles.compactDiffs}>
      {diffs.map((diff, index) => {
        const path = diff.file_name_rename ?? diff.file_name;
        const { name, dir } = splitDisplayPath(path, roots);
        return (
          <DiffBlock
            key={`${path}:${index}`}
            diff={diff}
            fileName={path}
            displayFileName={dir ? `${dir}/${name}` : name}
            onOpenFile={
              canOpen ? () => openFile({ path, line: diff.line2 }) : undefined
            }
          />
        );
      })}
    </div>
  );
}

export function PythonCompactCalls({
  stateKey,
  calls,
  changes,
  roots,
  live,
  waitingCallIds,
}: {
  stateKey?: string;
  calls: readonly PythonCallRecord[];
  changes: readonly ScriptChange[];
  roots: WorkspaceRoots;
  live: boolean;
  waitingCallIds: ReadonlySet<string>;
}) {
  const rows = useMemo(() => [...calls].sort((a, b) => a.seq - b.seq), [calls]);
  const patches = useMemo(
    () => changes.flatMap((change) => change.chunks),
    [changes],
  );
  const [showDiffs, setShowDiffs] = useRememberedState(
    stateKey && `${stateKey}:changes`,
    false,
  );
  const panel = useRef<HTMLDivElement>(null);
  const toggle = useTranscriptAnchoredToggle(panel);
  const panelId = useId();
  const [showAll, setShowAll] = useRememberedState(
    stateKey && `${stateKey}:show-all`,
    false,
  );
  const preview = rows.filter(
    (record, index) =>
      showAll ||
      index >= rows.length - VISIBLE_CALLS ||
      record.diffs.length > 0 ||
      record.status !== "ok" ||
      waitingCallIds.has(record.call_id),
  );
  const hidden = rows.length - preview.length;
  return (
    <>
      {rows.length > 0 && (
        <ol className={styles.compactCalls} aria-label="Script calls">
          {hidden > 0 && (
            <li>
              <button
                type="button"
                className={styles.linkButton}
                data-show-more-calls=""
                onClick={() => setShowAll(true)}
              >
                Show {hidden} more {hidden === 1 ? "call" : "calls"}
              </button>
            </li>
          )}
          {preview.map((record) => (
            <NestedCallRow
              key={record.seq}
              record={record}
              diffs={diffMessagesFor(record)}
              compact
              stateKey={stateKey && `${stateKey}:call:${record.seq}`}
              live={live}
              root={roots}
              waiting={waitingCallIds.has(record.call_id)}
            />
          ))}
        </ol>
      )}
      {patches.length > 0 && (
        <div>
          <button
            type="button"
            className={styles.changesToggle}
            aria-controls={panelId}
            aria-expanded={showDiffs}
            onClick={(event) =>
              toggle.run(event.currentTarget, () => setShowDiffs(!showDiffs))
            }
            onKeyDown={toggle.prepare}
            onPointerDown={toggle.prepare}
          >
            Changes · {diffStatsMeta(patches)}
            <ChevronRight aria-hidden className={styles.chevron} />
          </button>
          {showDiffs && (
            <div ref={panel} id={panelId}>
              <CompactDiffs diffs={patches} roots={roots} />
            </div>
          )}
        </div>
      )}
    </>
  );
}

function CompactCallTitle({
  record,
  chunks,
}: {
  record: PythonCallRecord;
  chunks: DiffChunk[];
}) {
  const label = compactCallLabel(record, chunks);
  const title = [rowText(label.verb) ?? "Tool", rowText(label.target)];
  const meta =
    label.meta && record.duration_ms !== null && EXIT_SUMMARY.test(label.meta)
      ? label.meta.replace(/ · \d+(?:\.\d+)? (?:ms|s|m)\b/u, "")
      : label.meta;
  return (
    <>
      <span
        className={styles.compactCallTitle}
        title={title.filter(Boolean).join(" ")}
      >
        <span className={styles.compactCallVerb}>{title[0]}</span>
        {title[1] && <> {title[1]}</>}
      </span>
      {meta && (
        <span className={styles.compactCallMeta} title={visibleText(meta)}>
          {visibleText(meta)}
        </span>
      )}
    </>
  );
}

const NestedCallRow = memo(function NestedCallRow({
  record,
  diffs,
  waiting,
  root,
  live,
  compact = false,
  stateKey,
}: {
  record: PythonCallRecord;
  diffs: DiffMessage[];
  waiting: boolean;
  root?: WorkspaceRoots;
  live: boolean;
  compact?: boolean;
  stateKey?: string;
}) {
  const [open, setOpen] = useRememberedState(stateKey, false);
  const bodyId = useId();
  const body = useRef<HTMLDivElement>(null);
  const toggle = useTranscriptAnchoredToggle(body);
  const status: CallStatusKey =
    waiting && record.status === "running" ? "waiting" : record.status;
  const view = CALL_STATUS[status];
  const model = isModelCall(record);
  const engine = isEngineTool(record.tool);
  const summary = useMemo(
    () =>
      compact
        ? null
        : model
          ? modelCallSummary(record)
          : engine
            ? engineCallSummary(record)
            : summarizePythonArgs(record.args_preview, root),
    [compact, engine, model, record, root],
  );
  const tokens = model ? callTokens(record) : undefined;
  const args = useMemo(
    () => (open && !model ? readPythonArgs(record.args_preview) : null),
    [model, open, record.args_preview],
  );
  const approval = APPROVAL_LABEL[record.approval];
  return (
    <li
      className={styles.call}
      data-status={status}
      data-nested-call-id={record.call_id}
      data-nested-call-seq={record.seq}
    >
      <button
        type="button"
        className={styles.callRow}
        aria-expanded={open}
        aria-controls={bodyId}
        onClick={(event) =>
          toggle.run(event.currentTarget, () => setOpen(!open))
        }
        onKeyDown={toggle.prepare}
        onPointerDown={toggle.prepare}
      >
        <span className={styles.callTitle}>
          {compact ? (
            <CompactCallTitle record={record} chunks={diffs[0].content} />
          ) : (
            <>
              <span className={styles.callIcon} title={view.label}>
                <Icon
                  icon={view.icon}
                  size="sm"
                  tone={CALL_STATUS_TONE[status]}
                  className={view.className}
                />
              </span>
              {status !== "waiting" && (
                <span className={styles.srOnly}>{view.label}</span>
              )}
              <span className={styles.callName}>{record.tool}</span>
              <span className={styles.callSummary} title={summary ?? undefined}>
                {summary}
              </span>
            </>
          )}
        </span>
        <span className={styles.callTags}>
          {status === "waiting" ? (
            <span className={styles.callWaiting}>
              Waiting for your approval
            </span>
          ) : (
            compact &&
            status !== "ok" && (
              <span className={styles.callStatus}>{view.label}</span>
            )
          )}
          {approval && <span>{approval}</span>}
          {tokens !== undefined && <span>{compactCount(tokens)} tokens</span>}
        </span>
        <span className={styles.callTiming}>
          {record.duration_ms !== null
            ? formatCallDuration(record.duration_ms)
            : live &&
              record.status === "running" && (
                <ElapsedTime started={record.started_at_ms} />
              )}
        </span>
        <ChevronRight aria-hidden className={styles.chevron} />
      </button>
      {open && (
        <div id={bodyId} ref={body} className={styles.callBody}>
          <CallDetails record={record} diffs={diffs} args={args} root={root} />
        </div>
      )}
    </li>
  );
});

const DETAIL_LINES = 8;

/** "gpt-5-mini · Summarise the failing tests in one line…" */
function modelCallSummary(record: PythonCallRecord): string {
  const model = callModel(record);
  const prompt = readLlmPreview(record.args_preview)
    .prompt?.replace(/\s+/g, " ")
    .trim();
  return truncateText([model, prompt].filter(Boolean).join(" · "), 200);
}

/** "label: old → new" or a read's short result, else the arguments. */
function engineCallSummary(record: PythonCallRecord): string {
  const text =
    record.summary.trim() || summarizePythonArgs(record.args_preview);
  return truncateText(visibleText(text.replace(/\s+/g, " ")), 200);
}

/** Function, class in words, result summary and arguments of an engine call. */
function EngineCallDetails({
  record,
  args,
}: {
  record: PythonCallRecord;
  args: ReturnType<typeof readPythonArgs>;
}) {
  const changes = useContext(EngineChangesContext);
  const kind = engineCallClass(record, changes);
  const parsed = useMemo(
    () => args ?? readPythonArgs(record.args_preview),
    [args, record.args_preview],
  );
  const facts: [string, string][] = [["Function", engineFunction(record.tool)]];
  if (kind) facts.push(["Kind", ENGINE_CLASS_LABEL[kind]]);
  if (record.duration_ms !== null)
    facts.push(["Duration", formatCallDuration(record.duration_ms)]);
  facts.push(["Status", CALL_STATUS[record.status].label]);
  const failed = record.status === "failed" || record.status === "denied";
  return (
    <>
      <dl className={styles.args}>
        {facts.map(([key, value]) => (
          <div key={key} className={styles.arg}>
            <dt className={styles.argKey}>{key}</dt>
            <dd className={classNames(styles.argValue, styles.argInline)}>
              {value}
            </dd>
          </div>
        ))}
      </dl>
      {record.summary && (
        <div className={styles.callResult}>
          <span
            className={classNames(
              styles.sectionLabel,
              failed && styles.dangerLabel,
            )}
          >
            {failed ? "Error" : "Result"}
          </span>
          <ClampedText
            text={visibleText(record.summary)}
            lines={DETAIL_LINES}
          />
        </div>
      )}
      {parsed && Object.keys(parsed).length > 0 && (
        <div className={styles.callResult}>
          <span className={styles.sectionLabel}>Arguments</span>
          <ArgRows entries={orderedArgEntries(parsed)} lines={DETAIL_LINES} />
        </div>
      )}
    </>
  );
}

/** Model, tokens, duration, status, the prompt and the answer or error of a model call. */
function ModelCallDetails({ record }: { record: PythonCallRecord }) {
  const preview = useMemo(
    () => readLlmPreview(record.args_preview),
    [record.args_preview],
  );
  const model = callModel(record);
  const tokens = tokensInOut(record);
  const facts: [string, string][] = [];
  if (model) facts.push(["Model", model]);
  if (tokens) facts.push(["Tokens", tokens]);
  if (record.duration_ms !== null)
    facts.push(["Duration", formatCallDuration(record.duration_ms)]);
  facts.push(["Status", CALL_STATUS[record.status].label]);
  if (preview.schema) facts.push(["Output", "Structured (schema)"]);
  const failed = record.status === "failed" || record.status === "denied";
  return (
    <>
      <dl className={styles.args}>
        {facts.map(([key, value]) => (
          <div key={key} className={styles.arg}>
            <dt className={styles.argKey}>{key}</dt>
            <dd className={classNames(styles.argValue, styles.argInline)}>
              {value}
            </dd>
          </div>
        ))}
      </dl>
      {preview.prompt && (
        <div className={styles.callResult}>
          <span className={styles.sectionLabel}>Prompt</span>
          <ClampedText text={preview.prompt} lines={DETAIL_LINES} />
        </div>
      )}
      {record.summary && (
        <div className={styles.callResult}>
          <span
            className={classNames(
              styles.sectionLabel,
              failed && styles.dangerLabel,
            )}
          >
            {failed ? "Error" : "Answer"}
          </span>
          <ClampedText text={record.summary} lines={DETAIL_LINES} />
        </div>
      )}
    </>
  );
}

/** Arguments, result summary and diffs of one call. */
export function CallDetails({
  record,
  diffs,
  args,
  root,
}: {
  record: PythonCallRecord;
  diffs: DiffMessage[];
  args: ReturnType<typeof readPythonArgs>;
  root?: WorkspaceRoots;
}) {
  const previewed = useContext(PythonCodeCallDetails);
  const card = renderNativeCard(record);
  if (card) return card;
  if (isModelCall(record)) return <ModelCallDetails record={record} />;
  if (isEngineTool(record.tool))
    return <EngineCallDetails record={record} args={args} />;
  return (
    <>
      {args ? (
        <ArgRows
          entries={orderedArgEntries(args)}
          root={root}
          lines={DETAIL_LINES}
        />
      ) : (
        record.args_preview.trim() && (
          <ClampedText text={record.args_preview} lines={DETAIL_LINES} />
        )
      )}
      {record.summary && (
        <div className={styles.callResult}>
          <span className={styles.sectionLabel}>
            {record.status === "failed" || record.status === "denied"
              ? "Error"
              : "Result"}
          </span>
          <ClampedText text={record.summary} lines={DETAIL_LINES} />
        </div>
      )}
      {!previewed && diffs[0].content.length > 0 && (
        <div className={styles.diffScroll}>
          <GroupedDiffs diffs={diffs} />
        </div>
      )}
    </>
  );
}
