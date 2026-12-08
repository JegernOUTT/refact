import {
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import {
  ChevronDown,
  ChevronUp,
  ChevronsDownUp,
  ChevronsUpDown,
  GitBranch,
  Layers,
  Route,
} from "lucide-react";
import { Icon, IconButton, Tooltip } from "../../components/ui";
import { SegmentedControl } from "../../components/ui/SegmentedControl/SegmentedControl";
import type { StackManifest, StackMember } from "../../services/refact/review";
import { memberTitle } from "./labels";
import styles from "./ReviewStackNavigator.module.css";

export type ReviewStackNavigatorProps = {
  stack: StackManifest;
  selectedMemberId: string | null;
  onSelect: (memberId: string) => void;
  comparison: "parent" | "cumulative";
  onComparisonChange: (comparison: "parent" | "cumulative") => void;
  activeReviewId?: string;
  actions?: ReactNode;
  status?: ReactNode;
};

const LIST_OPEN_KEY = "refact.review.stackListOpen";

function unavailableReason(stack: StackManifest, member: StackMember) {
  if (!stack.scope_choice.confirmed)
    return "Scope choice pending in owning chat";
  if (
    stack.scope_choice.scope === "single" &&
    stack.scope_choice.selected_member_id !== member.id
  )
    return "outside selected scope";
  if (member.state !== "ready")
    return `${
      member.state === "removed" ? "Historical · removed" : member.state
    }${member.reason ? ` · ${member.reason}` : ""}`;
  return null;
}

function prNumber(member: StackMember) {
  return member.pr_identity ? `#${member.pr_identity.number}` : null;
}

/** Parent links, not array indices, determine fork indentation. Cycle-safe for untrusted input. */
function depthOf(
  member: StackMember,
  members: Map<string, StackMember>,
  firstChild: Map<string, string>,
) {
  const seen = new Set([member.id]);
  let depth = 0;
  let current = member;
  for (
    let parent = members.get(current.parent_member_id ?? "");
    parent && !seen.has(parent.id);
    parent = members.get(current.parent_member_id ?? "")
  ) {
    if (firstChild.get(parent.id) !== current.id) depth += 1;
    seen.add(parent.id);
    current = parent;
  }
  return depth;
}

function storedOpen() {
  try {
    return window.localStorage.getItem(LIST_OPEN_KEY) !== "false";
  } catch {
    return true;
  }
}

function storeOpen(open: boolean) {
  try {
    window.localStorage.setItem(LIST_OPEN_KEY, String(open));
  } catch {
    return;
  }
}

/** Controlled browsing only. No context mutation, acquisition, execution, or scope widening. */
export function ReviewStackNavigator({
  stack,
  selectedMemberId,
  onSelect,
  comparison,
  onComparisonChange,
  activeReviewId,
  actions,
  status,
}: ReviewStackNavigatorProps) {
  const listId = useId();
  const listRef = useRef<HTMLOListElement>(null);
  const [open, setOpen] = useState(storedOpen);
  useLayoutEffect(() => {
    const list = listRef.current;
    const item = list?.querySelector<HTMLElement>("[aria-current='true']");
    if (!list || !item) return;
    const bounds = list.getBoundingClientRect();
    const target = item.getBoundingClientRect();
    if (target.top < bounds.top) list.scrollTop -= bounds.top - target.top;
    else if (target.bottom > bounds.bottom)
      list.scrollTop += target.bottom - bounds.bottom;
  }, [open, selectedMemberId]);
  const members = new Map(stack.members.map((member) => [member.id, member]));
  const firstChild = new Map<string, string>();
  for (const member of stack.members)
    if (member.parent_member_id && !firstChild.has(member.parent_member_id))
      firstChild.set(member.parent_member_id, member.id);
  const selected = selectedMemberId ? members.get(selectedMemberId) : undefined;
  const recorded = stack.members.some(
    (member) => member.reason?.startsWith("entry:recorded_comparisons:"),
  );
  const cumulativeReason =
    stack.scope_choice.scope === "whole"
      ? "Whole stack"
      : "Whole stack comparison is outside selected scope";
  const position =
    stack.members.findIndex((member) => member.id === selectedMemberId) + 1;
  const execution = activeReviewId
    ? stack.members.find((member) => member.review_id === activeReviewId)
    : undefined;
  const available = stack.members.filter(
    (member) => !unavailableReason(stack, member),
  );
  const selectedIndex = available.findIndex(
    (member) => member.id === selectedMemberId,
  );
  const previous = selectedIndex > 0 ? available[selectedIndex - 1] : undefined;
  const next =
    selectedIndex >= 0 && selectedIndex < available.length - 1
      ? available[selectedIndex + 1]
      : undefined;
  const selectMember = (id: string) => {
    const member = members.get(id);
    if (member && !unavailableReason(stack, member)) onSelect(id);
  };
  const parentOf = (member: StackMember) =>
    recorded
      ? member.declared_base_ref
      : member.parent_member_id
        ? members.get(member.parent_member_id)?.branch_ref ??
          member.parent_member_id
        : stack.root_base_ref;
  const metadata = `Root: ${stack.root_base_ref} (${
    stack.root_base_oid ?? "unresolved"
  })${
    selected
      ? `\nBase: ${selected.declared_base_ref} (${
          selected.resolved_base_oid ?? "unresolved"
        })\nHead: ${selected.head_oid ?? "unresolved"}`
      : ""
  }\nSource: ${stack.source.kind}${
    stack.source.reference ? ` · ${stack.source.reference}` : ""
  }`;
  const toggle = () => {
    setOpen((value) => {
      storeOpen(!value);
      return !value;
    });
  };
  const moveFocus = (event: KeyboardEvent<HTMLOListElement>) => {
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
    const buttons = Array.from(
      event.currentTarget.querySelectorAll<HTMLButtonElement>(
        "button:not(:disabled)",
      ),
    );
    if (!buttons.length) return;
    const index = buttons.findIndex(
      (button) => button === document.activeElement,
    );
    event.preventDefault();
    buttons[
      event.key === "ArrowDown"
        ? Math.min(buttons.length - 1, index + 1)
        : Math.max(0, index - 1)
    ].focus();
  };

  return (
    <nav className={styles.root} aria-label="Review stack">
      <div className={styles.header}>
        <Icon icon={GitBranch} size="sm" />
        <span className={styles.title} title={stack.title}>
          {stack.title || "Stack review"}
        </span>
        <span className={styles.metadata} title={metadata}>
          {position > 0
            ? `${position} of ${stack.members.length}`
            : `${stack.members.length} in the stack`}
        </span>
        {execution && execution.id !== selectedMemberId && (
          <span
            className={styles.execution}
            title={`Current execution member: ${execution.branch_ref}`}
            aria-label={`Current execution member: ${execution.branch_ref}`}
          >
            ●
          </span>
        )}
        {!open && selected && (
          <span
            className={styles.collapsedSelection}
            title={`${memberTitle(selected)} · ${selected.branch_ref}`}
          >
            {prNumber(selected) && (
              <span className={styles.number}>{prNumber(selected)}</span>
            )}
            {memberTitle(selected)}
          </span>
        )}
        {status && <span className={styles.status}>{status}</span>}
        <span className={styles.actions}>
          <IconButton
            icon={ChevronUp}
            size="sm"
            variant="ghost"
            aria-label="Previous pull request"
            title={previous ? memberTitle(previous) : undefined}
            disabled={!previous}
            onClick={() => previous && selectMember(previous.id)}
          />
          <IconButton
            icon={ChevronDown}
            size="sm"
            variant="ghost"
            aria-label="Next pull request"
            title={next ? memberTitle(next) : undefined}
            disabled={!next}
            onClick={() => next && selectMember(next.id)}
          />
          {actions}
          {!recorded && (
            <SegmentedControl
              size="sm"
              layout="content"
              aria-label="Stack comparison"
              value={comparison}
              onValueChange={(value) => {
                if (value === "parent" || value === "cumulative")
                  onComparisonChange(value);
              }}
              options={[
                {
                  value: "parent",
                  label: (
                    <Tooltip content="Parent-relative">
                      <span>
                        <Icon icon={Route} size="sm" />
                      </span>
                    </Tooltip>
                  ),
                  iconOnly: true,
                  ariaLabel: "Parent-relative",
                },
                {
                  value: "cumulative",
                  disabled:
                    !stack.scope_choice.confirmed ||
                    stack.scope_choice.scope !== "whole",
                  label: (
                    <Tooltip content={cumulativeReason}>
                      <span title={cumulativeReason}>
                        <Icon icon={Layers} size="sm" />
                      </span>
                    </Tooltip>
                  ),
                  iconOnly: true,
                  ariaLabel: "Whole stack",
                },
              ]}
            />
          )}
          <IconButton
            icon={open ? ChevronsDownUp : ChevronsUpDown}
            size="sm"
            variant="ghost"
            aria-label={open ? "Hide pull requests" : "Show pull requests"}
            aria-expanded={open}
            aria-controls={open ? listId : undefined}
            onClick={toggle}
          />
        </span>
      </div>
      {open && (
        <ol
          ref={listRef}
          id={listId}
          className={styles.list}
          aria-label="Stack pull requests"
          onKeyDown={moveFocus}
        >
          {stack.members.map((member, index) => {
            const parent = parentOf(member);
            const reason = unavailableReason(stack, member);
            const isSelected = member.id === selectedMemberId;
            const isExecution = Boolean(
              activeReviewId && member.review_id === activeReviewId,
            );
            const number = prNumber(member);
            const title = memberTitle(member);
            return (
              <li
                key={member.id}
                className={styles.item}
                style={
                  {
                    "--stack-depth": Math.min(
                      depthOf(member, members, firstChild),
                      6,
                    ),
                  } as CSSProperties
                }
              >
                <button
                  type="button"
                  className={styles.member}
                  data-selected={isSelected}
                  aria-current={isSelected ? "true" : undefined}
                  disabled={Boolean(reason)}
                  aria-label={`${number ? `${number} ` : ""}${title}, ${
                    member.branch_ref
                  }, ${recorded ? "saved base" : "parent"} ${parent}${
                    isExecution ? ", current execution member" : ""
                  }${reason ? `, ${reason}` : ""}`}
                  title={`${title}\n${member.branch_ref} ← ${parent}${
                    reason ? `\n${reason}` : ""
                  }`}
                  onClick={() => selectMember(member.id)}
                >
                  <span className={styles.node} aria-hidden="true" />
                  <span className={styles.number}>
                    {number ?? `${index + 1}.`}
                  </span>
                  <span className={styles.name}>{title}</span>
                  {isExecution && (
                    <span
                      className={styles.execution}
                      aria-hidden="true"
                      title="Current execution member"
                    >
                      ●
                    </span>
                  )}
                  {reason && <span className={styles.state}>{reason}</span>}
                </button>
              </li>
            );
          })}
        </ol>
      )}
    </nav>
  );
}
