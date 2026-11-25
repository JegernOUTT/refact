import { Fragment, useEffect, useMemo, useRef, useState } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../../app/store";
import { buildApiUrlFromState } from "../../../services/refact/apiUrl";
import { Menu } from "../../../components/ui";
import { visibleText } from "../../../components/ChatContent/ToolCard/safeText";
import {
  useAppDispatch,
  useAppSelector,
  useCopyToClipboard,
} from "../../../hooks";
import {
  useRequestPageContextMenuMutation,
  type ContextMenuHit,
} from "../../../services/refact/browserShell/contextMenu";
import {
  browserApi,
  prepareBrowserHeaders,
} from "../../../services/refact/browser";
import { useFetchDownloadMutation } from "../../../services/refact/browserShell/downloads";
import { useBrowserTabOpMutation } from "../../../services/refact/browserShell/tabs";
import {
  BROWSER_SHELL_ROOT,
  browserShellErrorMessage,
} from "../../../services/refact/browserShellApi";
import { browserShellGeneration } from "../../../services/refact/browserShellGeneration";
import { selectBrowserViewOwners } from "../../Workspace/workspaceSlice";
import { openBrowserTabForChat } from "../browserViews";
import { formatBrowserDraftBlock, insertBrowserDraft } from "../draftInsert";
import { selectShellTab } from "./browserShellSlice";
import {
  contextMenuItems,
  validatedContextUrl,
  type ContextMenuItem,
  type EditableActions,
} from "./contextMenuItems";
import {
  useShellCommand,
  useShellCommands,
  useShellSignal,
  type ShellContextMenuRequest,
} from "./shellCommands";
import type { ShellNavigationRunner, ShellTabProps } from "./types";
import styles from "./ContextMenu.module.css";

export type ContextMenuProps = ShellTabProps & {
  run?: ShellNavigationRunner;
  onError?(message?: string): void;
  chatId?: string;
  editableActions?: EditableActions;
  openInNewWindow?: (newTabId: string, chatId: string) => void | Promise<void>;
};

type OpenMenu = {
  x: number;
  y: number;
  hit: ContextMenuHit;
  spatialRevision: string | undefined;
  imageToken: string | undefined;
};

const useAppStore = useStore.withTypes<AppStore>();
const COPY_IMAGE_PATH = `${BROWSER_SHELL_ROOT}clipboard/copy_image`;
const PNG = "image/png";
const COPY_IMAGE_DEADLINE_MS = 10_000;
const MAX_IMAGE_PIXELS = 16 * 1024 * 1024;
const IMAGE_NOTICE = {
  stale:
    "The page changed before the image could be copied; open the menu again",
  tooLarge: "This image is too large to copy",
  unsupported: "This image format cannot be copied",
  load: "Could not load the image to copy it",
  write: "Could not write the image to your clipboard",
} as const;

async function loadImagePng(
  store: AppStore,
  body: {
    runtime_id: string;
    tab_id: string;
    menu_token: string;
    spatial_revision: string;
  },
): Promise<Blob> {
  const state = store.getState();
  const url = buildApiUrlFromState(state, COPY_IMAGE_PATH);
  const generation = browserShellGeneration(state);
  const headers = prepareBrowserHeaders(
    new Headers({ "Content-Type": "application/json" }),
    state.config.apiKey,
  );
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), COPY_IMAGE_DEADLINE_MS);
  try {
    const response = await fetch(url, {
      method: "POST",
      cache: "no-store",
      headers,
      body: JSON.stringify(body),
      signal: controller.signal,
    });
    if (!response.ok) {
      const error: unknown = await response.json().catch(() => undefined);
      const code =
        error && typeof error === "object" && "code" in error
          ? error.code
          : undefined;
      if (code === "tab_busy")
        throw new Error(
          browserShellErrorMessage({ status: response.status, data: error }),
        );
      if (response.status === 409 || response.status === 410)
        throw new Error(IMAGE_NOTICE.stale);
      if (response.status === 413) throw new Error(IMAGE_NOTICE.tooLarge);
      if (response.status === 415) throw new Error(IMAGE_NOTICE.unsupported);
      throw new Error(IMAGE_NOTICE.load);
    }
    const image = await response.blob();
    const png = await asClipboardPng(image);
    const current = store.getState();
    if (
      browserShellGeneration(current) !== generation ||
      buildApiUrlFromState(current, COPY_IMAGE_PATH) !== url ||
      current.config.apiKey !== state.config.apiKey
    )
      throw new Error(IMAGE_NOTICE.stale);
    return png;
  } finally {
    clearTimeout(timer);
  }
}

async function asClipboardPng(image: Blob): Promise<Blob> {
  if (image.type === PNG) return image;
  if (!["image/jpeg", "image/gif", "image/webp"].includes(image.type))
    throw new Error(IMAGE_NOTICE.unsupported);
  let bitmap: ImageBitmap | undefined;
  try {
    bitmap = await createImageBitmap(image);
    if (bitmap.width * bitmap.height > MAX_IMAGE_PIXELS)
      throw new Error(IMAGE_NOTICE.tooLarge);
    const canvas = new OffscreenCanvas(bitmap.width, bitmap.height);
    const context = canvas.getContext("2d");
    if (!context) throw new Error(IMAGE_NOTICE.unsupported);
    context.drawImage(bitmap, 0, 0);
    return await canvas.convertToBlob({ type: PNG });
  } catch (cause) {
    if (cause instanceof Error && cause.message === IMAGE_NOTICE.tooLarge)
      throw cause;
    throw new Error(IMAGE_NOTICE.unsupported);
  } finally {
    bitmap?.close();
  }
}

export function ContextMenu({ runtimeId, tabId, ...props }: ContextMenuProps) {
  if (!runtimeId) return null;
  return (
    <ActiveContextMenu
      key={`${runtimeId}:${tabId}`}
      runtimeId={runtimeId}
      tabId={tabId}
      {...props}
    />
  );
}

function ActiveContextMenu({
  runtimeId,
  tabId,
  run,
  onError,
  chatId,
  editableActions,
  openInNewWindow,
}: Omit<ContextMenuProps, "runtimeId"> & { runtimeId: string }) {
  const dispatch = useAppDispatch();
  const store = useAppStore();
  const bus = useShellCommands();
  const copy = useCopyToClipboard();
  const [menu, setMenu] = useState<OpenMenu>();
  const [requestMenu] = useRequestPageContextMenuMutation();
  const [fetchDownload] = useFetchDownloadMutation();
  const [navigate] = browserApi.useProjectBrowserNavigateMutation();
  const [openTab] = useBrowserTabOpMutation();
  const tab = useAppSelector((state) =>
    selectShellTab(state, runtimeId, tabId),
  );
  const owner = useAppSelector(
    (state) => selectBrowserViewOwners(state)[tabId],
  );
  const draftChatId = chatId ?? owner;
  const request = useRef<ReturnType<typeof requestMenu>>();
  const focus = useRef<HTMLElement | null>(null);
  const reportError = (cause: unknown) =>
    onError?.(visibleText(browserShellErrorMessage(cause)));
  const anchor = useMemo(
    () => ({
      current: {
        getBoundingClientRect: () => new DOMRect(menu?.x ?? 0, menu?.y ?? 0),
      },
    }),
    [menu],
  );

  function close() {
    request.current?.abort();
    request.current = undefined;
    setMenu(undefined);
  }

  useEffect(
    () => () => {
      request.current?.abort();
      request.current = undefined;
    },
    [],
  );
  useShellSignal("navigated", close);
  useShellCommand("escape", () => {
    if (!request.current && !menu) return false;
    close();
    return true;
  });

  useShellCommand(
    "contextMenu",
    (point: ShellContextMenuRequest & { viewer_id?: string }) => {
      close();
      onError?.();
      const {
        x,
        y,
        clientX,
        clientY,
        spatial_revision,
        viewer_id,
        modifiers,
        source,
      } = point;
      const force = source === "pointer" && modifiers.includes("Shift");
      focus.current =
        document.activeElement instanceof HTMLElement
          ? document.activeElement
          : null;
      const pending = requestMenu({
        runtime_id: runtimeId,
        tab_id: tabId,
        x,
        y,
        spatial_revision,
        viewer_id,
        modifiers,
        source,
      });
      request.current = pending;
      void pending
        .unwrap()
        .then((reply) => {
          if (request.current !== pending) return;
          request.current = undefined;
          if (!force && reply.prevented) return;
          const hit = reply.hit ?? {
            frame_url: tab?.url ?? "",
            can_go_back: tab?.can_go_back ?? false,
            can_go_forward: tab?.can_go_forward ?? false,
          };
          setMenu({
            x: clientX,
            y: clientY,
            hit,
            spatialRevision: spatial_revision,
            imageToken: reply.menu_token,
          });
        })
        .catch((cause: unknown) => {
          if (request.current !== pending) return;
          request.current = undefined;
          reportError(cause);
        });
    },
  );

  async function copyImage(opened: OpenMenu) {
    if (!opened.spatialRevision) {
      onError?.(IMAGE_NOTICE.stale);
      return;
    }
    if (!opened.imageToken) {
      onError?.(IMAGE_NOTICE.unsupported);
      return;
    }
    const clipboard = (navigator as { clipboard?: Clipboard }).clipboard;
    if (
      typeof ClipboardItem === "undefined" ||
      typeof clipboard?.write !== "function"
    ) {
      onError?.(IMAGE_NOTICE.write);
      return;
    }
    const png = loadImagePng(store, {
      runtime_id: runtimeId,
      tab_id: tabId,
      menu_token: opened.imageToken,
      spatial_revision: opened.spatialRevision,
    });
    const written = (async () =>
      clipboard.write([new ClipboardItem({ [PNG]: png })]))();
    const [image, write] = await Promise.allSettled([png, written]);
    if (image.status === "rejected") {
      const cause: unknown = image.reason;
      const notice =
        cause instanceof Error &&
        !(cause instanceof TypeError) &&
        cause.name !== "AbortError"
          ? cause.message
          : IMAGE_NOTICE.load;
      onError?.(visibleText(notice));
    } else if (write.status === "rejected") onError?.(IMAGE_NOTICE.write);
  }

  async function select(item: ContextMenuItem) {
    if (item.disabled) return;
    const action = item.action;
    const fence = { runtime_id: runtimeId, tab_id: tabId };
    try {
      switch (action.kind) {
        case "page-command":
          bus.dispatch(action.command);
          break;
        case "source": {
          const url = validatedContextUrl(action.url);
          if (url && run)
            await run(() =>
              navigate({
                tab_id: tabId,
                url: `view-source:${url}`,
                transition: "link",
              }).unwrap(),
            );
          break;
        }
        case "open-tab":
        case "open-window": {
          const url = validatedContextUrl(action.url);
          if (!url) return;
          const body = {
            op: "new",
            url,
            chat_id: draftChatId,
            initiator: "user",
            opener_tab_id: tabId,
          } as const;
          const { new_tab_id } = await openTab(body).unwrap();
          if (!new_tab_id)
            throw new Error("The browser did not return a new tab.");
          if (action.kind === "open-window" && draftChatId && openInNewWindow)
            await openInNewWindow(new_tab_id, draftChatId);
          else
            dispatch(
              openBrowserTabForChat({ tabId: new_tab_id, chatId: draftChatId }),
            );
          break;
        }
        case "save": {
          const url = validatedContextUrl(action.url);
          if (url) await fetchDownload({ ...fence, url }).unwrap();
          break;
        }
        case "copy-address":
          copy(action.text);
          break;
        case "draft":
          if (draftChatId)
            insertBrowserDraft(
              formatBrowserDraftBlock(action.title, visibleText(action.text)),
              draftChatId,
            );
          break;
        case "edit":
          if (
            menu &&
            (action.action === "copy" ||
              action.action === "cut" ||
              action.action === "paste" ||
              action.action === "pastePlainText")
          )
            await editableActions?.run(action.action, {
              spatialRevision: menu.spatialRevision,
            });
          else await editableActions?.run(action.action);
          break;
        case "provider":
          await action.select();
          break;
      }
    } catch (cause) {
      reportError(cause);
    }
  }

  if (!menu) return null;
  const items = contextMenuItems(menu.hit, {
    canInsertDraft: Boolean(draftChatId),
    canOpenWindow: Boolean(draftChatId && openInNewWindow),
    canEdit: Boolean(editableActions),
  });
  if (menu.hit.image) {
    const insertAt = items.findIndex(({ id }) => id === "image-copy");
    items.splice(insertAt, 0, {
      id: "image-copy-bytes",
      label: "Copy image",
      group: "image",
      action: { kind: "provider", select: () => copyImage(menu) },
    });
  }
  return (
    <Menu
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
    >
      <Menu.Anchor virtualRef={anchor} />
      <Menu.Content
        className={styles.content}
        sideOffset={0}
        onCloseAutoFocus={(event) => {
          event.preventDefault();
          if (focus.current?.isConnected)
            focus.current.focus({ preventScroll: true });
        }}
      >
        {items.map((item, index) => (
          <Fragment key={item.id}>
            {index > 0 && items[index - 1].group !== item.group && (
              <Menu.Separator />
            )}
            <Menu.Item
              disabled={
                item.disabled === true ||
                (item.action.kind === "source" && !run)
              }
              onSelect={() => {
                void select(item);
              }}
            >
              <span className="rf-truncate">{visibleText(item.label)}</span>
            </Menu.Item>
          </Fragment>
        ))}
      </Menu.Content>
    </Menu>
  );
}
