import {
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  Activity,
  ArrowDownToLine,
  Bot,
  Check,
  ChevronDown,
  ChevronUp,
  CornerUpLeft,
  Ellipsis,
  ExternalLink,
  Info,
  ListTree,
  MessagesSquare,
  Search,
  SquareTerminal,
  Users,
  X,
} from "lucide-react";
import { useAppSelector } from "../../hooks/useAppSelector";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { ThreadInfo } from "../Buttons/ThreadInfoButton";
import { ChatSharing } from "../../features/Sharing/NamedAccess/NamedAccess";
import { useInternalNavigation } from "../../hooks/useInternalNavigation";
import {
  selectActiveBackgroundAgents,
  selectIsCompanionChat,
  selectBackgroundAgentsByThread,
  selectThreadConfirmationById,
  selectChatActivityById,
  selectCurrentThreadId,
  selectPythonApprovals,
  selectRuntimeById,
  toolResultsByIdByThreadSelector,
} from "../../features/Chat/Thread/selectors";
import {
  activeSessionChanged,
  isFinishedStatus,
  selectTerminalSessions,
  setTerminalWorkbenchOpen,
} from "../../features/Workspace/TerminalPanel/terminalSlice";
import { selectFocusedWorkspaceChatId } from "../../features/Workspace/workspaceSlice";
import { CHAT_ACTIVITY } from "../../utils/chatActivity";
import {
  Avatar,
  Button,
  Dialog,
  FieldText,
  Icon,
  IconButton,
  Menu,
  Select,
} from "../ui";
import { selectFoldedEventIndexById } from "./foldedEventSelectors";
import { visibleText } from "./ToolCard/safeText";
import {
  destinations,
  filters,
  formatIteration,
  iterationBounds,
  trajectoryIndex,
  type Destination,
  type Filter,
  type Location,
  type TrajectoryRow,
} from "./trajectoryIndex";
import type { TrajectoryNavigation } from "./useTrajectoryNavigation";
import type { TranscriptPresentation } from "./transcriptPresentation";
import { TranscriptPresentationMenu } from "./TranscriptPresentationMenu";
import styles from "./TrajectoryBar.module.css";

const PANELS = {
  find: "Find or jump",
  people: "Participants",
  info: "Thread info",
  agents: "Active agents",
  terminals: "Active terminals",
  iteration: "Current work",
};
type Panel = keyof typeof PANELS;
type Props = {
  chatId: string;
  rows: TrajectoryRow[];
  nav: TrajectoryNavigation;
  terminalAvailable: boolean;
  partial: boolean;
  presentation?: {
    value: TranscriptPresentation;
    onChange: (mode: TranscriptPresentation) => void;
  };
  /** Extra header controls, e.g. the collaboration Team entry. */
  actions?: ReactNode;
};
const RESULT_PAGE = 60;

function Iteration({
  chatId,
  bounds,
  open,
}: {
  chatId: string;
  bounds: ReturnType<typeof iterationBounds>;
  open: () => void;
}) {
  const activity = useAppSelector((state) =>
    selectChatActivityById(state, chatId),
  );
  const approval = useAppSelector(
    (state) => selectPythonApprovals(state, chatId).length > 0,
  );
  const status = CHAT_ACTIVITY[approval ? "needs_approval" : activity];
  const ticking =
    status.status === "in_progress" ||
    (status.status === "needs_attention" && activity !== "interrupted");
  const [now, setNow] = useState(Date.now);
  const [stop, setStop] = useState<number>();
  const previous = useRef({ key: bounds.request?.memberKey, ticking });
  useEffect(() => {
    const key = bounds.request?.memberKey;
    if (key !== previous.current.key || ticking) setStop(undefined);
    else if (previous.current.ticking) setStop(Date.now());
    previous.current = { key, ticking };
    if (!ticking) return;
    setNow(Date.now());
    const id = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, [ticking, bounds.request?.memberKey]);
  const end = ticking ? now : stop ?? bounds.last;
  const elapsed =
    bounds.start !== undefined && end !== undefined && end >= bounds.start
      ? formatIteration(end - bounds.start)
      : undefined;
  const split = elapsed?.indexOf(" ") ?? -1;
  const text =
    status.status === "in_progress"
      ? "Working"
      : activity === "interrupted"
        ? "Interrupted"
        : status.label;
  const title = [
    status.label,
    elapsed,
    bounds.approximate && elapsed
      ? "Since first recorded operation"
      : !ticking && !stop && elapsed
        ? "Through last recorded activity"
        : "",
  ]
    .filter(Boolean)
    .join(" · ");
  return (
    <Button
      size="sm"
      variant="plain"
      className={styles.iteration}
      title={title}
      aria-label={`Current work: ${title}`}
      aria-haspopup="dialog"
      onClick={open}
    >
      <Icon
        icon={
          ticking && status.status === "in_progress" ? Activity : status.icon
        }
        size="sm"
        tone={status.tone}
      />
      <span className={elapsed ? styles.state : styles.noTime}>{text}</span>
      {elapsed && (
        <span className={styles.duration}>
          {bounds.approximate ? "≥ " : ""}
          {split < 0 ? (
            elapsed
          ) : (
            <>
              {elapsed.slice(0, split)}
              <span className={styles.precision}>{elapsed.slice(split)}</span>
            </>
          )}
        </span>
      )}
    </Button>
  );
}

function sectionIndex(nav: TrajectoryNavigation, sections: Destination[]) {
  const here = nav.current();
  const hit = nav.root.current?.querySelector<HTMLElement>(
    "[data-trajectory-highlight]",
  );
  if (
    hit &&
    hit.getBoundingClientRect().bottom >
      (hit.closest("[data-virtuoso-scroller]")?.getBoundingClientRect().top ??
        0) &&
    hit.getBoundingClientRect().top < window.innerHeight
  ) {
    const key = hit.closest<HTMLElement>("[data-chat-scroll-anchor-key]")
      ?.dataset.chatScrollAnchorKey;
    const member =
      hit.closest<HTMLElement>("[data-member-key]")?.dataset.memberKey;
    const tool = hit.closest<HTMLElement>("[data-trajectory-tool]")?.dataset
      .trajectoryTool;
    const match = sections.findIndex(
      ({ location }) =>
        location.rowKey === key &&
        (!member || location.memberKey === member) &&
        location.toolId === tool &&
        location.nested?.id === hit.dataset.nestedCallId &&
        (location.nested === undefined ||
          String(location.nested.seq) === hit.dataset.nestedCallSeq),
    );
    if (match >= 0) return match;
  }
  if (here.latest) return sections.length - 1;
  const index = here.location?.messageIndex;
  if (index === undefined) return 0;
  const next = sections.findIndex(
    (entry) => entry.location.messageIndex > index,
  );
  return next < 0 ? sections.length - 1 : Math.max(0, next - 1);
}
function Picker({
  entries,
  nav,
  visit,
  latest,
  partial,
}: {
  entries: Destination[];
  nav: TrajectoryNavigation;
  visit: (location: Location) => void;
  latest: () => void;
  partial: boolean;
}) {
  const [query, setQuery] = useState("");
  const [chosen, setFilter] = useState<Filter>();
  const filter = nav.trace
    ? "all"
    : chosen ?? (query.trim() ? "all" : "sections");
  const [active, setActive] = useState(0);
  const [limit, setLimit] = useState(RESULT_PAGE);
  const id = useId();
  const results = useMemo(
    () => destinations(entries, filter, query),
    [entries, filter, query],
  );
  const sections = useMemo(
    () => entries.filter((entry) => entry.section),
    [entries],
  );
  const [initial] = useState(() => sectionIndex(nav, sections));
  const current = Math.min(Math.max(0, initial), sections.length - 1);
  const selected = Math.max(0, Math.min(active, results.length - 1));
  const selectedRow = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    selectedRow.current?.scrollIntoView({ block: "nearest" });
  }, [selected]);
  const selectResult = (location: Location) =>
    visit(
      query.trim()
        ? { ...location, query: query.trim().toLowerCase() }
        : location,
    );
  const change = () => {
    setActive(0);
    setLimit(RESULT_PAGE);
  };
  const step = (offset: number) => {
    const next = sections.at(current + offset);
    if (next) visit(next.location);
  };
  return (
    <>
      <div className={styles.search}>
        <FieldText
          aria-label="Search the conversation"
          placeholder="Search the conversation"
          type="search"
          role="combobox"
          aria-expanded
          aria-controls={id}
          aria-activedescendant={
            results.length ? `${id}-${selected}` : undefined
          }
          value={query}
          onChange={(value) => {
            setQuery(value);
            change();
          }}
          onKeyDown={(event) => {
            if (event.nativeEvent.isComposing) return;
            if (event.key === "Enter" && results.length > 0) {
              event.preventDefault();
              selectResult(results[selected].location);
            }
            if (event.key === "ArrowDown" || event.key === "ArrowUp") {
              event.preventDefault();
              const next = Math.max(
                0,
                Math.min(
                  results.length - 1,
                  selected + (event.key === "ArrowDown" ? 1 : -1),
                ),
              );
              setActive(next);
              if (next >= limit) setLimit(limit + RESULT_PAGE);
            }
          }}
        />
        {!nav.trace && (
          <Select
            value={filter}
            onValueChange={(value) => {
              if (Object.prototype.hasOwnProperty.call(filters, value)) {
                setFilter(value as Filter);
                change();
              }
            }}
          >
            <Select.Trigger
              aria-label="Filter destinations"
              className={styles.filter}
            />
            <Select.Content>
              {Object.entries(filters).map(([value, label]) => (
                <Select.Item key={value} value={value}>
                  {label}
                </Select.Item>
              ))}
            </Select.Content>
          </Select>
        )}
      </div>
      <div className={styles.stepper}>
        <IconButton
          icon={ChevronUp}
          aria-label="Previous section"
          title="Previous section ([)"
          variant="ghost"
          size="sm"
          disabled={current <= 0}
          onClick={() => step(-1)}
        />
        <span>
          {current + 1}/{sections.length}
        </span>
        <IconButton
          icon={ChevronDown}
          aria-label="Next section"
          title="Next section (])"
          variant="ghost"
          size="sm"
          disabled={current >= sections.length - 1}
          onClick={() => step(1)}
        />
        <span className={styles.fill}>{sections[current]?.label}</span>
        <IconButton
          icon={ArrowDownToLine}
          aria-label="Jump to latest"
          title="Jump to latest"
          variant="ghost"
          size="sm"
          onClick={latest}
        />
      </div>
      <div
        role="listbox"
        id={id}
        aria-label="Destinations"
        className={styles.destinations}
      >
        {results.slice(0, limit).map(({ label, text, location }, index) => (
          <button
            key={`${location.rowKey}:${index}`}
            id={`${id}-${index}`}
            type="button"
            role="option"
            tabIndex={-1}
            ref={index === selected ? selectedRow : undefined}
            aria-selected={index === selected}
            className={styles.result}
            onClick={() => selectResult(location)}
          >
            <span>{visibleText(label.slice(0, 160))}</span>
            <span>{visibleText(text.trim().slice(0, 240))}</span>
          </button>
        ))}
      </div>
      {!results.length && <p role="status">No matches in loaded messages</p>}
      {limit < results.length && (
        <Button
          size="sm"
          variant="plain"
          onClick={() => setLimit(limit + RESULT_PAGE)}
        >
          Show more
        </Button>
      )}
      {partial && (
        <div className={styles.hint}>
          Searching loaded messages. Scroll up to load earlier history.
        </div>
      )}
    </>
  );
}

export function TrajectoryBar({
  chatId,
  rows,
  nav,
  terminalAvailable,
  partial,
  presentation,
  actions,
}: Props) {
  const [panel, setPanel] = useState<Panel>();
  const companion = useAppSelector((state) =>
    selectIsCompanionChat(state, chatId),
  );
  const trigger = useRef<HTMLElement | null>(null);
  const find = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLButtonElement>(null);
  const dispatch = useAppDispatch();
  const navigation = useInternalNavigation({ scope: chatId });
  const agents = useAppSelector((state) =>
    selectActiveBackgroundAgents(state, chatId),
  );
  const sessions = useAppSelector((state) =>
    selectTerminalSessions(state, terminalAvailable ? chatId : null),
  );
  const terminals = sessions.filter(
    (session) => !isFinishedStatus(session.status),
  );
  const results = useAppSelector((state) =>
    toolResultsByIdByThreadSelector(state, chatId),
  );
  const live = useAppSelector(
    (state) => selectRuntimeById(state, chatId)?.pythonRuns,
  );
  const approvals = useAppSelector((state) =>
    selectPythonApprovals(state, chatId),
  );
  const pauses = useAppSelector(
    (state) => selectThreadConfirmationById(state, chatId).pause_reasons,
  );
  const background = useAppSelector((state) =>
    selectBackgroundAgentsByThread(state, chatId),
  );
  const folded = useAppSelector(
    (state) =>
      selectFoldedEventIndexById(state, chatId).processEventByToolCallId,
  );
  const focused = useAppSelector(
    (state) =>
      selectFocusedWorkspaceChatId(state) ?? selectCurrentThreadId(state),
  );
  const bounds = useMemo(
    () => iterationBounds(nav.trace ? [] : rows, results, live),
    [nav.trace, rows, results, live],
  );
  const buildIndex = useCallback(
    () =>
      trajectoryIndex(rows, chatId, results, {
        live,
        approvals,
        pauses,
        folded,
        agents: background,
      }),
    [rows, chatId, results, live, approvals, pauses, folded, background],
  );
  const index = useMemo(
    () => (panel === "find" || panel === "people" ? buildIndex() : undefined),
    [panel, buildIndex],
  );
  const open = useCallback((next: Panel, node?: HTMLElement | null) => {
    trigger.current =
      node ??
      (document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null);
    setPanel(next);
  }, []);
  const close = () => setPanel(undefined);
  const visit = (location: Location) => {
    trigger.current = null;
    close();
    nav.jumpTo(location);
  };
  const latest = () => {
    close();
    nav.latest();
  };
  useEffect(() => {
    if (panel) return;
    const onKey = (event: KeyboardEvent) => {
      if (
        event.defaultPrevented ||
        event.isComposing ||
        event.metaKey ||
        event.altKey ||
        event.ctrlKey ||
        event.shiftKey ||
        !["/", "[", "]"].includes(event.key)
      )
        return;
      const target = event.target;
      if (
        target instanceof Element &&
        target.closest(
          'input,textarea,select,[contenteditable]:not([contenteditable="false"]),[role="textbox"],[role="dialog"],[role="menu"],.cm-editor,.xterm',
        )
      )
        return;
      const inside =
        target instanceof Node && nav.root.current?.contains(target);
      if (
        !inside &&
        target instanceof Element &&
        target.closest('[data-element="ChatContent"]')
      )
        return;
      if (
        !inside &&
        (focused !== chatId || !nav.root.current?.getClientRects().length)
      )
        return;
      if (
        document.querySelector(
          '[role="dialog"][data-state="open"],[role="menu"][data-state="open"]',
        )
      )
        return;
      event.preventDefault();
      if (event.key === "/") {
        open("find", find.current);
        return;
      }
      const sections = buildIndex().entries.filter((entry) => entry.section);
      const targetIndex =
        sectionIndex(nav, sections) + (event.key === "[" ? -1 : 1);
      const next = targetIndex < 0 ? undefined : sections.at(targetIndex);
      if (next) nav.jumpTo(next.location);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [panel, open, nav, focused, chatId, buildIndex]);
  return (
    <>
      <header aria-label="Chat activity" className={styles.bar}>
        <div className={styles.cluster}>
          {nav.trace ? (
            <span>Trace</span>
          ) : (
            <Iteration
              chatId={chatId}
              bounds={bounds}
              open={() => open("iteration")}
            />
          )}
          <span className={styles.divider} />
          <Button
            variant="plain"
            size="sm"
            leftIcon={Bot}
            title="Active agents"
            aria-label={`Active agents: ${agents.length}`}
            aria-haspopup="dialog"
            onClick={() => open("agents")}
          >
            {agents.length}
          </Button>
          {terminalAvailable && (
            <Button
              variant="plain"
              size="sm"
              leftIcon={SquareTerminal}
              title="Active terminals"
              aria-label={`Active terminals: ${terminals.length}`}
              aria-haspopup="dialog"
              onClick={() => open("terminals")}
            >
              {terminals.length}
            </Button>
          )}
        </div>
        <div className={styles.cluster}>
          {nav.back && (
            <IconButton
              size="sm"
              variant="ghost"
              aria-label="Return to previous location"
              title="Back"
              icon={CornerUpLeft}
              onClick={nav.back}
            />
          )}
          <Button
            ref={find}
            size="sm"
            className={styles.find}
            variant="plain"
            aria-label="Find or jump"
            aria-keyshortcuts="/"
            title="Find or jump (/)"
            aria-haspopup="dialog"
            leftIcon={Search}
            onClick={() => open("find", find.current)}
          >
            <span>Find or jump</span>
            <kbd>/</kbd>
          </Button>
          {presentation && !nav.trace && (
            <TranscriptPresentationMenu
              value={presentation.value}
              onChange={presentation.onChange}
            />
          )}
          {!nav.trace && actions}
          <ChatSharing chatId={chatId} inline />
          <Menu modal={false}>
            <Menu.Trigger asChild>
              <IconButton
                size="sm"
                ref={menu}
                variant="ghost"
                aria-label="Chat options"
                title="Chat options"
                icon={Ellipsis}
              />
            </Menu.Trigger>
            <Menu.Content
              align="end"
              onCloseAutoFocus={(event) => {
                if (trigger.current === menu.current) event.preventDefault();
              }}
            >
              <Menu.Item onSelect={() => nav.switchView(false)}>
                <Icon icon={MessagesSquare} size="sm" /> Conversation{" "}
                {!nav.trace && (
                  <Icon icon={Check} size="sm" aria-label="Selected" />
                )}
              </Menu.Item>
              <Menu.Item onSelect={() => nav.switchView(true)}>
                <Icon icon={ListTree} size="sm" /> Trace{" "}
                {nav.trace && (
                  <Icon icon={Check} size="sm" aria-label="Selected" />
                )}
              </Menu.Item>
              <Menu.Separator />
              <Menu.Item onSelect={() => open("people", menu.current)}>
                <Icon icon={Users} size="sm" /> Participants
              </Menu.Item>
              {!companion && (
                <Menu.Item onSelect={() => open("info", menu.current)}>
                  <Icon icon={Info} size="sm" /> Thread info
                </Menu.Item>
              )}
            </Menu.Content>
          </Menu>
        </div>
      </header>
      <Dialog
        open={Boolean(panel)}
        onOpenChange={(value) => {
          if (!value) close();
        }}
      >
        <Dialog.Content
          maxWidth={panel === "find" ? "38rem" : "28rem"}
          aria-describedby={undefined}
          onOpenAutoFocus={(event) => {
            const input =
              event.currentTarget instanceof HTMLElement
                ? event.currentTarget.querySelector("input")
                : null;
            if (input) {
              event.preventDefault();
              input.focus();
            }
          }}
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            trigger.current?.focus({ preventScroll: true });
            trigger.current = null;
          }}
        >
          <Dialog.Title className={styles.title}>
            {panel && PANELS[panel]}
            <Dialog.Close asChild>
              <IconButton
                size="sm"
                variant="ghost"
                icon={X}
                aria-label="Close"
                title="Close"
              />
            </Dialog.Close>
          </Dialog.Title>
          {panel === "info" && !companion && <ThreadInfo chatId={chatId} />}
          {panel === "find" && index && (
            <Picker
              entries={index.entries}
              nav={nav}
              visit={visit}
              latest={latest}
              partial={partial}
            />
          )}
          {panel === "iteration" && (
            <div className={styles.stack}>
              {bounds.start !== undefined && (
                <span>
                  {bounds.approximate ? "First recorded operation" : "Request"}{" "}
                  · {new Date(bounds.start).toLocaleString()}
                </span>
              )}
              {bounds.request && (
                <Button
                  size="sm"
                  variant="plain"
                  leftIcon={ChevronUp}
                  onClick={() => {
                    visit(bounds.request);
                  }}
                >
                  Jump to request
                </Button>
              )}
              <Button
                size="sm"
                variant="plain"
                leftIcon={ArrowDownToLine}
                onClick={latest}
              >
                Jump to latest
              </Button>
            </div>
          )}
          {panel === "people" && index && (
            <div className={styles.stack}>
              {!index.people.length && "No recorded participants"}
              {index.people.map((person) => (
                <button
                  type="button"
                  className={styles.detail}
                  key={`${person.kind}:${person.id}`}
                  onClick={() => visit(person.location)}
                >
                  <Avatar
                    size="xs"
                    name={person.name}
                    kind={person.kind}
                    decorative
                  />
                  <bdi className={styles.fill}>{person.name}</bdi>
                  <span>
                    {person.kind === "person"
                      ? "User"
                      : person.id === chatId
                        ? "Lead agent"
                        : "Agent"}
                  </span>
                </button>
              ))}
            </div>
          )}
          {panel === "agents" && (
            <div className={styles.stack}>
              {navigation.showProgress && (
                <div role="status">Opening linked target...</div>
              )}
              {!agents.length && "No active agents"}
              {agents.map((agent) => (
                <button
                  type="button"
                  className={styles.detail}
                  key={agent.agent_id}
                  disabled={!agent.child_chat_id || navigation.pending}
                  onClick={() => {
                    if (agent.child_chat_id)
                      void navigation
                        .navigateKnownAgent(agent.child_chat_id, chatId)
                        .then((opened) => {
                          if (opened) close();
                        });
                  }}
                >
                  <Icon icon={Bot} size="sm" />
                  <span className={styles.fill}>
                    {visibleText(agent.title)}
                    <small>
                      {visibleText(
                        agent.current_tool ?? agent.progress ?? agent.status,
                      )}
                    </small>
                  </span>
                  {agent.child_chat_id && (
                    <Icon icon={ExternalLink} size="sm" />
                  )}
                </button>
              ))}
              {navigation.error && <div role="alert">{navigation.error}</div>}
            </div>
          )}
          {panel === "terminals" && (
            <div className={styles.stack}>
              {!terminals.length && "No active terminals"}
              {terminals.map((session) => (
                <button
                  type="button"
                  className={styles.detail}
                  key={session.process_id}
                  onClick={() => {
                    dispatch(
                      activeSessionChanged({
                        chatId,
                        processId: session.process_id,
                      }),
                    );
                    dispatch(setTerminalWorkbenchOpen({ chatId, open: true }));
                    close();
                  }}
                >
                  <Icon icon={SquareTerminal} size="sm" />
                  <span className={styles.fill}>
                    {visibleText(session.label)}
                  </span>
                  <span>{session.status}</span>
                </button>
              ))}
            </div>
          )}
        </Dialog.Content>
      </Dialog>
    </>
  );
}
