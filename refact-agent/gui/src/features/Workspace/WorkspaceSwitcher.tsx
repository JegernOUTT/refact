import { useId, useRef, useState } from "react";
import {
  Check,
  CopyPlus,
  LayoutDashboard,
  Link2,
  Pencil,
  Plus,
  Trash2,
} from "lucide-react";
import {
  Badge,
  Button,
  Dialog,
  Field,
  FieldText,
  IconButton,
  Popover,
  Tooltip,
} from "../../components/ui";
import { useAppDispatch, useAppSelector } from "../../hooks";
import {
  contentRouteHref,
  openLocalWorkspace,
} from "../../utils/contentRoutes";
import { collectTabIds, type PaneNode } from "../ChatPanes/panesTree";
import { selectHost } from "../Config/configSlice";
import {
  createWorkspace,
  DEFAULT_WORKSPACE_ID,
  type NamedWorkspace,
  removeWorkspace,
  renameWorkspace,
  selectActiveWorkspaceId,
  selectNamedWorkspaces,
} from "./namedWorkspaces";
import {
  selectSharedWorkspaceIds,
  selectWorkspaceSyncEnabled,
} from "./sharedWorkspaceStatus";
import { isChatSurface } from "./surfaceKey";
import styles from "./WorkspaceSwitcher.module.css";

function Diagram({ node }: { node?: PaneNode }) {
  if (!node || node.kind === "leaf") return <span className={styles.pane} />;
  return (
    <span className={styles.split} data-direction={node.dir}>
      {node.children.map((child) => (
        <Diagram key={child.id} node={child} />
      ))}
    </span>
  );
}

function WorkspaceButton({
  workspace,
  active,
  onOpen,
}: {
  workspace: NamedWorkspace;
  active: boolean;
  onOpen: () => void;
}) {
  const { name, layout } = workspace;
  const root = layout.activeTabId
    ? layout.groups[layout.activeTabId]?.root
    : undefined;
  const chats = new Set(layout.tabs.filter(isChatSurface));
  for (const group of Object.values(layout.groups)) {
    if (!group) continue;
    for (const key of collectTabIds(group.root)) {
      if (isChatSurface(key)) chats.add(key);
    }
  }
  const label = `${name}, ${chats.size} ${chats.size === 1 ? "chat" : "chats"}`;
  return (
    <Button
      size="md"
      variant="soft"
      className={styles.workspace}
      title={label}
      aria-label={label}
      aria-current={active ? "true" : undefined}
      onClick={onOpen}
    >
      <span className={styles.diagram} aria-hidden="true">
        <Diagram node={root} />
      </span>
      <bdi className="rf-truncate">{name}</bdi>
      <Badge
        className={styles.count}
        size="xs"
        tone={active ? "accent" : "muted"}
      >
        {chats.size}
      </Badge>
    </Button>
  );
}

type Edit =
  | { kind: "create" | "copy" }
  | { kind: "rename" | "remove"; id: string; name: string };

const titles = {
  create: "New workspace",
  copy: "Save layout as",
  rename: "Rename workspace",
  remove: "Remove workspace",
};

function WorkspaceDialog({
  edit,
  onClose,
  restoreFocus,
}: {
  edit: Edit;
  onClose: () => void;
  restoreFocus: () => void;
}) {
  const dispatch = useAppDispatch();
  const workspaces = useAppSelector(selectNamedWorkspaces);
  const savedIds = useAppSelector(selectSharedWorkspaceIds);
  const syncing = useAppSelector(selectWorkspaceSyncEnabled);
  const [value, setValue] = useState(edit.kind === "rename" ? edit.name : "");
  const name = value.trim();
  const duplicate = workspaces.some(
    (item) =>
      (edit.kind !== "rename" || item.id !== edit.id) &&
      item.name.toLowerCase() === name.toLowerCase(),
  );
  const invalid =
    edit.kind !== "remove" && (!name || name.length > 64 || duplicate);
  const formId = useId();
  const inputId = useId();
  const submit = () => {
    if (invalid) return;
    if (edit.kind === "remove") dispatch(removeWorkspace(edit.id));
    else if (edit.kind === "rename")
      dispatch(renameWorkspace({ id: edit.id, name }));
    else
      dispatch(
        openLocalWorkspace(
          createWorkspace({ name, copy: edit.kind === "copy" }),
        ),
      );
    onClose();
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
    >
      <Dialog.Content
        maxWidth="24rem"
        onCloseAutoFocus={(event) => {
          event.preventDefault();
          restoreFocus();
        }}
      >
        <Dialog.Title>{titles[edit.kind]}</Dialog.Title>
        <Dialog.Description className="rf-wrap-anywhere">
          {edit.kind === "remove" ? (
            <>
              Remove “<bdi>{edit.name}</bdi>”
              {savedIds.includes(edit.id) ? " for everyone" : ""}? Your chats
              will stay in history. Unsent drafts move to Default.
            </>
          ) : edit.kind === "copy" ? (
            syncing ? (
              "Default stays private. People with access to the chats and tasks can see and edit the named copy."
            ) : (
              "Keep the same chats and panes in a separate workspace."
            )
          ) : edit.kind === "create" ? (
            "Start with a new chat in its own workspace."
          ) : (
            "Choose a new name for this workspace."
          )}
        </Dialog.Description>
        {edit.kind !== "remove" && (
          <form
            id={formId}
            onSubmit={(event) => {
              event.preventDefault();
              submit();
            }}
          >
            <Field
              label="Workspace name"
              htmlFor={inputId}
              error={duplicate ? "This name is already in use." : undefined}
            >
              <FieldText
                id={inputId}
                value={value}
                maxLength={64}
                onChange={setValue}
                aria-invalid={duplicate}
              />
            </Field>
          </form>
        )}
        <Dialog.Footer>
          <Dialog.Close asChild>
            <Button>Cancel</Button>
          </Dialog.Close>
          {edit.kind === "remove" ? (
            <Button variant="danger" onClick={submit}>
              Remove
            </Button>
          ) : (
            <Button
              type="submit"
              form={formId}
              variant="primary"
              disabled={invalid}
            >
              {edit.kind === "create" ? "Create" : "Save"}
            </Button>
          )}
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog>
  );
}

export function WorkspaceSwitcher({
  placement,
  className,
}: {
  placement: "home" | "rail";
  className?: string;
}) {
  const dispatch = useAppDispatch();
  const workspaces = useAppSelector(selectNamedWorkspaces);
  const activeId = useAppSelector(selectActiveWorkspaceId);
  const host = useAppSelector(selectHost);
  const savedIds = useAppSelector(selectSharedWorkspaceIds);
  const [open, setOpen] = useState(false);
  const [edit, setEdit] = useState<Edit>();
  const [copyResult, setCopyResult] = useState<{
    id: string;
    fallback?: string;
  }>();
  const copyRequest = useRef(0);
  const home = placement === "home";
  const trigger = useRef<HTMLButtonElement>(null);
  const setPopupOpen = (next: boolean) => {
    if (!next) {
      copyRequest.current += 1;
      setCopyResult(undefined);
    }
    setOpen(next);
  };
  const beginEdit = (next: Edit) => {
    setPopupOpen(false);
    setEdit(next);
  };
  const openWorkspace = (id: string) => {
    setPopupOpen(false);
    dispatch(openLocalWorkspace(id));
  };
  const copyLink = async (id: string, href: string) => {
    const request = ++copyRequest.current;
    const url = `${window.location.origin}${href}`;
    setCopyResult(undefined);
    try {
      await navigator.clipboard.writeText(url);
      if (request === copyRequest.current) setCopyResult({ id });
    } catch {
      if (request === copyRequest.current) setCopyResult({ id, fallback: url });
    }
  };
  const copied =
    copyResult && savedIds.includes(copyResult.id) ? copyResult : undefined;
  const content = (
    <section
      aria-label="Workspaces"
      className={home ? styles.home : styles.panel}
    >
      <div className={styles.header}>
        <h2 className={styles.title}>Workspaces</h2>
        {!home && (
          <Button
            size="sm"
            variant="plain"
            leftIcon={Plus}
            onClick={() => beginEdit({ kind: "create" })}
          >
            {titles.create}
          </Button>
        )}
      </div>
      <div className={home ? styles.strip : styles.list}>
        {workspaces.map((workspace) => {
          const { id, name } = workspace;
          const button = (
            <WorkspaceButton
              key={id}
              workspace={workspace}
              active={activeId === id}
              onOpen={() => openWorkspace(id)}
            />
          );
          if (home) return button;
          const href =
            host === "web" && savedIds.includes(id)
              ? contentRouteHref({ type: "workspace", id })
              : "";
          const linkCopied = copied?.id === id && !copied.fallback;
          return (
            <div key={id} className={styles.row}>
              {button}
              {href && (
                <Tooltip
                  content={linkCopied ? "Link copied" : "Copy workspace link"}
                >
                  <IconButton
                    size="sm"
                    icon={linkCopied ? Check : Link2}
                    aria-label={`Copy workspace link for ${name}`}
                    onClick={() => void copyLink(id, href)}
                  />
                </Tooltip>
              )}
              {id !== DEFAULT_WORKSPACE_ID && (
                <>
                  <Tooltip content="Rename workspace">
                    <IconButton
                      size="sm"
                      icon={Pencil}
                      aria-label={`Rename ${name}`}
                      onClick={() => beginEdit({ kind: "rename", id, name })}
                    />
                  </Tooltip>
                  <Tooltip content="Remove workspace">
                    <IconButton
                      size="sm"
                      icon={Trash2}
                      aria-label={`Remove ${name}`}
                      onClick={() => beginEdit({ kind: "remove", id, name })}
                    />
                  </Tooltip>
                </>
              )}
            </div>
          );
        })}
      </div>
      {!home && copied && (
        <div className={styles.copyFeedback}>
          {copied.fallback ? (
            <>
              <span role="alert">
                Clipboard unavailable. Copy the link manually.
              </span>
              <FieldText
                aria-label="Workspace link"
                value={copied.fallback}
                readOnly
                onChange={() => undefined}
                onFocus={(event) => event.currentTarget.select()}
              />
            </>
          ) : (
            <span role="status">Workspace link copied.</span>
          )}
        </div>
      )}
      {home ? (
        <Tooltip content={titles.create}>
          <IconButton
            ref={trigger}
            icon={Plus}
            variant="soft"
            aria-label={titles.create}
            onClick={() => beginEdit({ kind: "create" })}
          />
        </Tooltip>
      ) : (
        <Button
          size="sm"
          variant="plain"
          leftIcon={CopyPlus}
          onClick={() => beginEdit({ kind: "copy" })}
        >
          Save layout as…
        </Button>
      )}
    </section>
  );
  return (
    <>
      {home ? (
        content
      ) : (
        <Popover open={open} onOpenChange={setPopupOpen}>
          <Tooltip
            content={`Workspaces · ${workspaces.find(
              ({ id }) => id === activeId,
            )?.name}`}
          >
            <Popover.Trigger ref={trigger} asChild>
              <IconButton
                className={className}
                size="sm"
                icon={LayoutDashboard}
                aria-label="Workspaces"
                aria-pressed={open}
              />
            </Popover.Trigger>
          </Tooltip>
          <Popover.Content
            side="right"
            align="start"
            maxWidth="20rem"
            onCloseAutoFocus={(event) => {
              if (edit) event.preventDefault();
            }}
          >
            {content}
          </Popover.Content>
        </Popover>
      )}
      {edit && (
        <WorkspaceDialog
          edit={edit}
          onClose={() => setEdit(undefined)}
          restoreFocus={() => trigger.current?.focus()}
        />
      )}
    </>
  );
}
