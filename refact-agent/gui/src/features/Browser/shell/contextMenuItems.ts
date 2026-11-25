import type { ContextMenuHit } from "../../../services/refact/browserShell/contextMenu";

export type EditAction =
  | "undo"
  | "redo"
  | "cut"
  | "copy"
  | "paste"
  | "pastePlainText"
  | "selectAll";
export type MenuClipboardTarget = { spatialRevision: string | undefined };
export type EditableActions = {
  run(action: EditAction, target?: MenuClipboardTarget): void | Promise<void>;
};

type Action =
  | { kind: "open-tab" | "open-window" | "save" | "source"; url: string }
  | { kind: "copy-address"; text: string }
  | { kind: "draft"; title: string; text: string }
  | { kind: "edit"; action: EditAction }
  | { kind: "page-command"; command: "back" | "forward" | "reload" }
  | { kind: "provider"; select(): void | Promise<void> };

type Group = "link" | "image" | "selection" | "editable" | "page" | "provided";
export type ContextMenuItem = {
  id: string;
  label: string;
  group: Group;
  action: Action;
  disabled?: boolean;
};
export type ContextMenuContribution = Pick<
  ContextMenuItem,
  "id" | "label" | "disabled"
> & { select(): void | Promise<void> };
export type ContextMenuOptions = {
  canInsertDraft?: boolean;
  canOpenWindow?: boolean;
  canEdit?: boolean;
  searchUrl?: (query: string) => string;
};
export type ContextMenuProvider = (
  hit: Readonly<ContextMenuHit>,
  options: Readonly<ContextMenuOptions>,
) => readonly ContextMenuContribution[];
const providers = new Set<ContextMenuProvider>();

export function registerContextMenuProvider(provider: ContextMenuProvider) {
  providers.add(provider);
  return () => {
    providers.delete(provider);
  };
}

export function validatedContextUrl(raw: string): string | undefined {
  if (!/^https?:\/\//i.test(raw) || /[\s\\]/u.test(raw)) return;
  try {
    const url = new URL(raw);
    if (!url.username && !url.password && url.hostname) return url.href;
  } catch {
    return;
  }
}

const editable = [
  ["undo", "Undo"],
  ["redo", "Redo"],
  ["cut", "Cut"],
  ["copy", "Copy"],
  ["paste", "Paste"],
  ["pastePlainText", "Paste as plain text"],
  ["selectAll", "Select all"],
] as const;

export function contextMenuItems(
  hit: ContextMenuHit,
  options: ContextMenuOptions = {},
): ContextMenuItem[] {
  const items: ContextMenuItem[] = [];
  const add = (
    group: Group,
    id: string,
    label: string,
    action: Action,
    disabled = false,
  ) => items.push({ group, id, label, action, disabled });

  if (hit.link) {
    const raw = hit.link.url;
    const url = validatedContextUrl(raw);
    add(
      "link",
      "link-tab",
      "Open link in new tab",
      { kind: "open-tab", url: raw },
      !url,
    );
    add(
      "link",
      "link-window",
      "Open link in new window",
      { kind: "open-window", url: raw },
      !url || !options.canOpenWindow,
    );
    add("link", "link-copy", "Copy link address", {
      kind: "copy-address",
      text: raw,
    });
    add("link", "link-save", "Save link as", { kind: "save", url: raw }, !url);
    add(
      "link",
      "link-draft",
      "Add link to chat",
      { kind: "draft", title: "Browser link", text: raw },
      !options.canInsertDraft,
    );
  }
  if (hit.image) {
    const raw = hit.image.src;
    const url = validatedContextUrl(raw);
    add(
      "image",
      "image-open",
      "Open image in new tab",
      { kind: "open-tab", url: raw },
      !url,
    );
    add(
      "image",
      "image-save",
      "Save image as",
      { kind: "save", url: raw },
      !url,
    );
    add("image", "image-copy", "Copy image address", {
      kind: "copy-address",
      text: raw,
    });
    add(
      "image",
      "image-draft",
      "Add image to chat",
      { kind: "draft", title: "Browser image", text: raw },
      !options.canInsertDraft,
    );
  }
  if (hit.editable) {
    for (const [action, label] of editable) {
      const protectedText =
        hit.editable.is_password && (action === "copy" || action === "cut");
      add(
        "editable",
        action,
        label,
        { kind: "edit", action },
        !options.canEdit || protectedText,
      );
    }
  }
  const text = hit.editable?.is_password ? undefined : hit.selection?.text;
  if (text?.trim()) {
    if (!hit.editable)
      add(
        "selection",
        "selection-copy",
        "Copy",
        { kind: "edit", action: "copy" },
        !options.canEdit,
      );
    const search = options.searchUrl?.(text);
    if (search)
      add(
        "selection",
        "selection-search",
        "Search selection",
        { kind: "open-tab", url: search },
        !validatedContextUrl(search),
      );
    add(
      "selection",
      "selection-draft",
      "Add selection to chat",
      { kind: "draft", title: "Browser selection", text },
      !options.canInsertDraft,
    );
  }
  add(
    "page",
    "back",
    "Back",
    { kind: "page-command", command: "back" },
    !hit.can_go_back,
  );
  add(
    "page",
    "forward",
    "Forward",
    { kind: "page-command", command: "forward" },
    !hit.can_go_forward,
  );
  add("page", "reload", "Reload", { kind: "page-command", command: "reload" });
  add(
    "page",
    "source",
    "View source",
    { kind: "source", url: hit.frame_url },
    !validatedContextUrl(hit.frame_url),
  );
  const providerHit = hit.editable?.is_password
    ? { ...hit, selection: undefined }
    : hit;
  for (const provider of providers) {
    for (const item of provider(providerHit, options)) {
      if (!items.some(({ id }) => id === item.id))
        add(
          "provided",
          item.id,
          item.label,
          { kind: "provider", select: () => item.select() },
          item.disabled,
        );
    }
  }
  return items;
}
