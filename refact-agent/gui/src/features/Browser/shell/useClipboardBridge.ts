import { useMemo, useRef } from "react";
import { useStore } from "react-redux";
import type { AppStore } from "../../../app/store";
import {
  isProjectBrowserStaleFrame,
  isProjectBrowserTabGone,
  type ProjectBrowserInputFence,
  type ProjectBrowserKeyInput,
} from "../../../services/refact/browser";
import {
  boundedClipboardPaste,
  clipboardRequest,
  parseClipboardCopy,
  parseClipboardPaste,
  type ClipboardCopyResponse,
  type ClipboardTarget,
} from "../../../services/refact/browserShell/clipboard";
import {
  browserShellError,
  browserShellErrorMessage,
  isShellNotImplemented,
} from "../../../services/refact/browserShellApi";
import type {
  EditAction,
  EditableActions,
  MenuClipboardTarget,
} from "./contextMenuItems";
import type { BrowserKeyPlatform } from "./keyRouting";

const useAppStore = useStore.withTypes<AppStore>();

/**
 * The page a user gesture targeted, captured synchronously in its handler: the runtime and tab, the input
 * generation and lifetime, the engine endpoint, the document shown and its frame's spatial revision (the
 * engine's document fence for clipboard requests). `signal` aborts when it goes stale.
 */
export type BrowserInputScope = {
  fence: ProjectBrowserInputFence;
  epoch: number;
  owner: number;
  endpoint: string;
  document: string;
  spatialRevision: string | undefined;
  signal: AbortSignal;
};

export type BrowserInputScopes = {
  capture(): BrowserInputScope | undefined;
  /** The page, its document and the engine are still the ones the gesture targeted. */
  current(scope: BrowserInputScope): boolean;
  /** Runs `task` after the page input queued before it, fenced on `scope`; undefined when it was dropped. */
  schedule<T>(
    scope: BrowserInputScope,
    task: () => Promise<T>,
  ): Promise<T | undefined>;
};

export type BrowserClipboardBridge = {
  /** Copies (or cuts) the page selection to the user's clipboard; call it inside the user's gesture. */
  copy(action: "copy" | "cut", target?: MenuClipboardTarget): void;
  /** Pastes what the user pasted (the paste event's data) into the page; call it inside the paste event. */
  paste(data: { text: string; html?: string }): Promise<void>;
  /** Pastes from the user's clipboard after an explicit command (context menu); never called otherwise. */
  pasteFromClipboard(
    plain: boolean,
    target?: MenuClipboardTarget,
  ): Promise<void>;
};

export const CLIPBOARD_NOTICES = {
  copyFailed: "Could not copy to your clipboard",
  cutFailed:
    "Could not copy the cut text to your clipboard; undo in the page to restore it",
  copiedPlain: "Copied as plain text",
  copyTimeout: "The page did not answer the copy",
  copyPageChanged: "The page changed before the copy; copy again",
  pageChanged: "The page changed before the paste; paste again",
  pasteReduced: "Only part of the clipboard was pasted",
  pasteTimeout:
    "The page did not answer the paste in time; it was not sent again",
  pasteUnsupported: "Pasting isn't supported by this engine version",
} as const;

const clipboardTarget = (
  scope: BrowserInputScope,
  menu?: MenuClipboardTarget,
): ClipboardTarget | undefined => {
  const revision = menu ? menu.spatialRevision : scope.spatialRevision;
  return revision ? { ...scope.fence, spatial_revision: revision } : undefined;
};

type ClipboardFailure = { error: unknown; timedOut: boolean };

function copyFailure({ error, timedOut }: ClipboardFailure) {
  if (timedOut) return CLIPBOARD_NOTICES.copyTimeout;
  if (isProjectBrowserStaleFrame(error))
    return CLIPBOARD_NOTICES.copyPageChanged;
  return browserShellErrorMessage(error);
}

function pasteFailure({ error, timedOut }: ClipboardFailure) {
  if (timedOut) return CLIPBOARD_NOTICES.pasteTimeout;
  if (isProjectBrowserStaleFrame(error)) return CLIPBOARD_NOTICES.pageChanged;
  if (isShellNotImplemented(error) || browserShellError(error).status === 404)
    return CLIPBOARD_NOTICES.pasteUnsupported;
  return browserShellErrorMessage(error);
}

function needsGestureClipboardWrite(userAgent: string) {
  return (
    userAgent.includes("AppleWebKit") &&
    !/Chrome|Chromium|Edg|OPR|Electron/.test(userAgent)
  );
}

function copyWithSelection(text: string) {
  const previous =
    document.activeElement instanceof HTMLElement
      ? document.activeElement
      : null;
  const field = document.createElement("textarea");
  field.value = text;
  field.setAttribute("readonly", "");
  document.body.appendChild(field);
  field.select();
  const copied = document.execCommand("copy");
  field.remove();
  previous?.focus({ preventScroll: true });
  return copied;
}

const textBlob = (text: string, type: string) => new Blob([text], { type });

const userClipboard = () => (navigator as { clipboard?: Clipboard }).clipboard;

/** Writes the copied data to the user's clipboard while the user's activation is still valid. */
function writeUserClipboard(
  copied: Promise<ClipboardCopyResponse | undefined>,
  action: "copy" | "cut",
  report: (message: string) => void,
) {
  const clipboard = userClipboard();
  const items =
    typeof ClipboardItem !== "undefined" &&
    typeof clipboard?.write === "function";
  const failed =
    action === "cut"
      ? CLIPBOARD_NOTICES.cutFailed
      : CLIPBOARD_NOTICES.copyFailed;
  if (clipboard && items && needsGestureClipboardWrite(navigator.userAgent)) {
    const text = copied.then((answer) => {
      if (!answer?.text) throw new Error("Nothing was copied");
      return textBlob(answer.text, "text/plain");
    });
    void text.catch(() => undefined);
    const written = clipboard.write([
      new ClipboardItem({ "text/plain": text }),
    ]);
    void Promise.allSettled([written, copied]).then(([write, answer]) => {
      const data = answer.status === "fulfilled" ? answer.value : undefined;
      if (!data?.text) return;
      if (write.status === "rejected") report(failed);
      else if (data.html) report(CLIPBOARD_NOTICES.copiedPlain);
    });
    return;
  }
  void copied.then(async (data) => {
    if (!data?.text) return;
    try {
      if (clipboard && items && data.html)
        await clipboard.write([
          new ClipboardItem({
            "text/plain": textBlob(data.text, "text/plain"),
            "text/html": textBlob(data.html, "text/html"),
          }),
        ]);
      else if (typeof clipboard?.writeText === "function")
        await clipboard.writeText(data.text);
      else if (!copyWithSelection(data.text)) report(failed);
    } catch {
      if (!copyWithSelection(data.text)) report(failed);
    }
  });
}

async function readUserClipboard(
  plain: boolean,
): Promise<{ text: string; html?: string }> {
  const clipboard = userClipboard();
  if (!plain && typeof clipboard?.read === "function") {
    let text = "";
    let html: string | undefined;
    for (const item of await clipboard.read()) {
      if (!text && item.types.includes("text/plain"))
        text = await (await item.getType("text/plain")).text();
      if (html === undefined && item.types.includes("text/html"))
        html = await (await item.getType("text/html")).text();
    }
    return { text, ...(html ? { html } : {}) };
  }
  if (typeof clipboard?.readText === "function")
    return { text: await clipboard.readText() };
  throw new Error("The clipboard cannot be read here");
}

export const pasteShortcutHint = (platform: BrowserKeyPlatform) =>
  `Press ${platform === "mac" ? "⌘V" : "Ctrl+V"} to paste into the page`;

/**
 * Bridges the user's clipboard and the page: copy/cut ask the page (`clipboard/copy`) and write the answer to the
 * user's clipboard; paste sends the user's data to `clipboard/paste`. Each call is fenced on the page the gesture
 * targeted (the engine checks its frame's spatial revision) and runs in order with the queued page input; a page
 * that changed meanwhile gets nothing.
 */
export function useClipboardBridge({
  scopes,
  platform,
  onError,
}: {
  scopes: BrowserInputScopes;
  platform: BrowserKeyPlatform;
  onError: (message: string) => void;
}): BrowserClipboardBridge {
  const store = useAppStore();
  const latest = useRef({ scopes, platform, onError, store });
  latest.current = { scopes, platform, onError, store };

  return useMemo(() => {
    const deliverPaste = async (
      scope: BrowserInputScope,
      data: { text: string; html?: string },
      menu?: MenuClipboardTarget,
    ) => {
      const { scopes: queue, onError: report, store: app } = latest.current;
      if (!data.text && !data.html) return;
      const target = clipboardTarget(scope, menu);
      if (!target) {
        report(CLIPBOARD_NOTICES.pageChanged);
        return;
      }
      const { request, reduced } = boundedClipboardPaste(
        target,
        data.text,
        data.html,
      );
      if (!request) {
        report(CLIPBOARD_NOTICES.pasteReduced);
        return;
      }
      await queue.schedule(scope, async () => {
        if (!queue.current(scope)) {
          report(CLIPBOARD_NOTICES.pageChanged);
          return;
        }
        const result = await clipboardRequest(
          app,
          "clipboard/paste",
          request,
          parseClipboardPaste,
          { signal: scope.signal },
        );
        if (result.ok) {
          if (reduced) report(CLIPBOARD_NOTICES.pasteReduced);
          return;
        }
        if (isProjectBrowserTabGone(result.error)) throw result.error;
        if (!result.cancelled) report(pasteFailure(result));
      });
    };
    return {
      copy(action, menu) {
        const { scopes: queue, onError: report, store: app } = latest.current;
        const scope = queue.capture();
        if (!scope) return;
        const target = clipboardTarget(scope, menu);
        if (!target) {
          report(CLIPBOARD_NOTICES.copyPageChanged);
          return;
        }
        writeUserClipboard(
          queue.schedule(scope, async () => {
            if (!queue.current(scope)) return undefined;
            const result = await clipboardRequest(
              app,
              "clipboard/copy",
              { ...target, action },
              parseClipboardCopy,
              { signal: scope.signal },
            );
            if (!result.ok) {
              if (isProjectBrowserTabGone(result.error)) throw result.error;
              if (!result.cancelled) report(copyFailure(result));
              return undefined;
            }
            return queue.current(scope) ? result.data : undefined;
          }),
          action,
          report,
        );
      },
      async paste(data) {
        const scope = latest.current.scopes.capture();
        if (scope) await deliverPaste(scope, data);
      },
      async pasteFromClipboard(plain, menu) {
        const scope = latest.current.scopes.capture();
        if (!scope) return;
        if (!clipboardTarget(scope, menu)) {
          latest.current.onError(CLIPBOARD_NOTICES.pageChanged);
          return;
        }
        let data: { text: string; html?: string };
        try {
          data = await readUserClipboard(plain);
        } catch {
          latest.current.onError(pasteShortcutHint(latest.current.platform));
          return;
        }
        if (!latest.current.scopes.current(scope)) {
          latest.current.onError(CLIPBOARD_NOTICES.pageChanged);
          return;
        }
        await deliverPaste(scope, data, menu);
      },
    };
  }, []);
}

const EDIT_KEYS: Record<
  "undo" | "redo" | "selectAll",
  Pick<ProjectBrowserKeyInput, "key" | "code" | "commands"> & {
    shift: boolean;
  }
> = {
  undo: { key: "z", code: "KeyZ", commands: ["undo"], shift: false },
  redo: { key: "Z", code: "KeyZ", commands: ["redo"], shift: true },
  selectAll: { key: "a", code: "KeyA", commands: ["selectAll"], shift: false },
};

/** The key a context-menu edit command sends: the platform's shortcut plus the explicit editing command. */
export function editKeyInput(
  action: keyof typeof EDIT_KEYS,
  platform: BrowserKeyPlatform,
): ProjectBrowserKeyInput {
  const { shift, ...key } = EDIT_KEYS[action];
  return {
    kind: "key",
    ...key,
    modifiers: [
      platform === "mac" ? "Meta" : "Ctrl",
      ...(shift ? ["Shift" as const] : []),
    ],
  };
}

/** EditableActions for the page context menu: editing keys with explicit commands, clipboard via the bridge. */
export function useEditableActions({
  fence,
  clipboard,
  platform,
  sendInput,
}: {
  fence: ProjectBrowserInputFence | undefined;
  clipboard: BrowserClipboardBridge;
  platform: BrowserKeyPlatform;
  sendInput: (
    request: ProjectBrowserKeyInput & ProjectBrowserInputFence,
  ) => unknown;
}): EditableActions {
  const latest = useRef({ fence, clipboard, platform, sendInput });
  latest.current = { fence, clipboard, platform, sendInput };
  return useMemo(
    () => ({
      async run(action: EditAction, menu?: MenuClipboardTarget) {
        const current = latest.current;
        switch (action) {
          case "copy":
          case "cut":
            if (menu) current.clipboard.copy(action, menu);
            else current.clipboard.copy(action);
            return;
          case "paste":
          case "pastePlainText":
            if (menu)
              await current.clipboard.pasteFromClipboard(
                action === "pastePlainText",
                menu,
              );
            else
              await current.clipboard.pasteFromClipboard(
                action === "pastePlainText",
              );
            return;
          case "undo":
          case "redo":
          case "selectAll":
            if (current.fence)
              await current.sendInput({
                ...current.fence,
                ...editKeyInput(action, current.platform),
              });
        }
      },
    }),
    [],
  );
}
