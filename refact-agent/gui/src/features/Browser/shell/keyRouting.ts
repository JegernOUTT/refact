import type { ShellCommand } from "./shellCommands";

export type BrowserKeyPlatform = "mac" | "windows" | "linux";
export type BrowserKeyHost = "web" | "ide" | "vscode" | "jetbrains";
/** `page`: the page input sink has focus; `shell`: another control of the browser surface has it. */
export type BrowserKeyFocus = "page" | "shell";
export type BrowserEditCommand =
  | "copy"
  | "cut"
  | "paste"
  | "selectAll"
  | "undo"
  | "redo";
export type BrowserClipboardAction =
  | "copy"
  | "cut"
  | "paste"
  | "pastePlainText";
/** What the shell does for a key: a shell command, or the Workspace shortcut the page declined. */
export type BrowserKeyAction = ShellCommand | "workspace";

export type BrowserKeyEvent = Pick<
  KeyboardEvent,
  "key" | "code" | "altKey" | "ctrlKey" | "metaKey" | "shiftKey"
> & { repeat?: boolean; getModifierState?: (key: string) => boolean };

export type BrowserKeyContext = {
  platform: BrowserKeyPlatform;
  host: BrowserKeyHost;
  focus: BrowserKeyFocus;
  /** The previous key in the page was Escape: Tab then leaves the page. */
  afterEscape?: boolean;
};

/**
 * - `host`: not ours; the event keeps its default handling (focused control, host app).
 * - `shell`: the shell owns the key and the page never sees it (`command: null` = reserved: prevented, no action yet).
 * - `page_first`: the page gets the key with `report_default_prevented`; the shell runs `action` unless the page prevented it.
 * - `page`: the page gets it as a key (`key`), as text from the input sink (`text`), through the clipboard bridge
 *   (`clipboard`) or not at all (`none`: lone modifiers).
 */
export type BrowserKeyDecision =
  | { route: "host" }
  | { route: "shell"; command: ShellCommand | null }
  | { route: "page_first"; action: BrowserKeyAction | null }
  | { route: "page"; delivery: "key"; commands?: BrowserEditCommand[] }
  | { route: "page"; delivery: "text" | "none" }
  | {
      route: "page";
      delivery: "clipboard";
      clipboard: BrowserClipboardAction;
    };

export function browserKeyPlatform(
  userAgent = typeof navigator === "undefined" ? "" : navigator.userAgent,
): BrowserKeyPlatform {
  if (/Mac|iPhone|iPad|iPod/.test(userAgent)) return "mac";
  if (/Windows|Win32|Win64/.test(userAgent)) return "windows";
  return "linux";
}

const CODE_KEYS: Partial<Record<string, string>> = {
  Minus: "-",
  Equal: "=",
  BracketLeft: "[",
  BracketRight: "]",
  Backslash: "\\",
  Semicolon: ";",
  Quote: "'",
  Backquote: "`",
  Comma: ",",
  Period: ".",
  Slash: "/",
  NumpadAdd: "+",
  NumpadSubtract: "-",
};

/**
 * The key a shortcut matches on: an ASCII character by its value (so Dvorak/AZERTY letters stay where the
 * user sees them), anything else by its physical `code` (non-Latin layouts, macOS Option characters).
 */
export function shortcutKey(event: Pick<BrowserKeyEvent, "key" | "code">) {
  const { key, code } = event;
  if (/^[\x21-\x7e]$/.test(key)) return key.toLowerCase();
  if (/^Key[A-Z]$/.test(code)) return code.slice(3).toLowerCase();
  if (/^(Digit|Numpad)[0-9]$/.test(code)) return code.slice(-1);
  return CODE_KEYS[code] ?? key;
}

/** Non-character keys the engine's keyboard layout knows; other ones are not forwarded to the page. */
const PAGE_NAMED_KEYS = new Set([
  "ArrowDown",
  "ArrowLeft",
  "ArrowRight",
  "ArrowUp",
  "AudioVolumeDown",
  "AudioVolumeMute",
  "AudioVolumeUp",
  "Backspace",
  "ContextMenu",
  "Delete",
  "End",
  "Enter",
  "Escape",
  "F1",
  "F2",
  "F3",
  "F4",
  "F5",
  "F6",
  "F7",
  "F8",
  "F9",
  "F10",
  "F11",
  "F12",
  "Home",
  "Insert",
  "MediaPlayPause",
  "MediaTrackNext",
  "MediaTrackPrevious",
  "PageDown",
  "PageUp",
  "Pause",
  "PrintScreen",
  "Tab",
]);

/**
 * The `key` sent to the page: ASCII characters and named keys as they are; any other character of a chord
 * by its physical key on a US layout (shortcuts by `code`); undefined when the engine has no such key.
 */
export function pageKeyValue(
  event: Pick<BrowserKeyEvent, "key" | "code" | "shiftKey">,
): string | undefined {
  const { key, code, shiftKey } = event;
  if (/^[\x20-\x7e]$/.test(key) || PAGE_NAMED_KEYS.has(key)) return key;
  if (/^Key[A-Z]$/.test(code))
    return shiftKey ? code.slice(3) : code.slice(3).toLowerCase();
  if (/^Digit[0-9]$/.test(code)) return code.slice(5);
  return CODE_KEYS[code];
}

const LONE_MODIFIERS = new Set([
  "Shift",
  "Control",
  "Alt",
  "AltGraph",
  "Meta",
  "OS",
  "Super",
  "Hyper",
  "Fn",
  "FnLock",
  "CapsLock",
  "NumLock",
  "ScrollLock",
  "Symbol",
  "SymbolLock",
]);
const NATIVE_TEXT_KEYS = new Set(["Dead", "Process", "Unidentified"]);

function isAltGraph(event: BrowserKeyEvent) {
  return event.getModifierState?.("AltGraph") === true;
}

/** `Mod` is Cmd on macOS and Ctrl elsewhere; the other one keeps its own name (`Ctrl` on macOS, `Meta` elsewhere). */
export function browserKeyChord(
  event: BrowserKeyEvent,
  platform: BrowserKeyPlatform,
) {
  const altGraph = isAltGraph(event);
  const ctrl = event.ctrlKey && !altGraph;
  const alt = event.altKey && !altGraph;
  const mac = platform === "mac";
  const parts: string[] = [];
  if (mac ? event.metaKey : ctrl) parts.push("Mod");
  if (mac ? ctrl : event.metaKey) parts.push(mac ? "Ctrl" : "Meta");
  if (alt) parts.push("Alt");
  if (event.shiftKey) parts.push("Shift");
  parts.push(shortcutKey(event));
  return parts.join("+");
}

/**
 * Keys the host owns. Browsers never deliver their reserved tab/window shortcuts to the web GUI, and IDE hosts
 * keep editor switching; the shell never captures or forwards these.
 */
const HOST_RESERVED: Record<BrowserKeyPlatform, readonly string[]> = {
  mac: [
    "Ctrl+Tab",
    "Ctrl+Shift+Tab",
    "Mod+q",
    "Mod+Shift+{",
    "Mod+Shift+}",
    "Mod+Alt+ArrowLeft",
    "Mod+Alt+ArrowRight",
  ],
  windows: ["Mod+Tab", "Mod+Shift+Tab", "Mod+PageUp", "Mod+PageDown", "Alt+F4"],
  linux: ["Mod+Tab", "Mod+Shift+Tab", "Mod+PageUp", "Mod+PageDown", "Alt+F4"],
};
const WEB_HOST_RESERVED = [
  "Mod+t",
  "Mod+Shift+t",
  "Mod+n",
  "Mod+Shift+n",
  "Mod+w",
  "Mod+Shift+w",
];

const SHELL_FIRST: Record<string, ShellCommand | null> = {
  "Mod+l": "focusAddress",
  F6: "focusAddress",
  "Mod+r": "reload",
  F5: "reload",
  "Mod+Shift+r": "hardReload",
  "Shift+F5": "hardReload",
  "Mod+F5": "hardReload",
  Escape: "escape",
  "Mod+Shift+b": null,
  F12: null,
  "Mod+Alt+i": null,
};
/** Alt+D focuses the address bar off macOS only: macOS Option+D types a character (∂) and stays page text. */
const SHELL_FIRST_BY_PLATFORM: Record<
  BrowserKeyPlatform,
  Record<string, ShellCommand | null>
> = {
  mac: { "Mod+[": "back", "Mod+]": "forward" },
  windows: {
    "Alt+ArrowLeft": "back",
    "Alt+ArrowRight": "forward",
    "Alt+d": "focusAddress",
    "Mod+Shift+i": null,
  },
  linux: {
    "Alt+ArrowLeft": "back",
    "Alt+ArrowRight": "forward",
    "Alt+d": "focusAddress",
    "Mod+Shift+i": null,
  },
};
const TAB_COMMANDS: Partial<Record<string, ShellCommand>> = {
  t: "newTab",
  "Shift+t": "reopenClosedTab",
  n: "newWindow",
  w: "closeTab",
};

const PAGE_FIRST: Partial<Record<string, ShellCommand | null>> = {
  "Mod+f": "find",
  "Mod+g": "findNext",
  "Mod+Shift+g": "findPrev",
  F3: "findNext",
  "Shift+F3": "findPrev",
  "Mod+=": "zoomIn",
  "Mod++": "zoomIn",
  "Mod+Shift+=": "zoomIn",
  "Mod+Shift++": "zoomIn",
  "Mod+-": "zoomOut",
  "Mod+Shift+-": "zoomOut",
  "Mod+Shift+_": "zoomOut",
  "Mod+0": "zoomReset",
  "Mod+d": null,
  "Mod+p": null,
  "Mod+s": null,
};

const CLIPBOARD: Partial<Record<string, BrowserClipboardAction>> = {
  "Mod+c": "copy",
  "Mod+x": "cut",
  "Mod+v": "paste",
  "Mod+Shift+v": "pastePlainText",
};
const CLIPBOARD_PC: Partial<Record<string, BrowserClipboardAction>> = {
  "Mod+Insert": "copy",
  "Shift+Delete": "cut",
  "Shift+Insert": "paste",
};
const EDIT_COMMANDS: Partial<Record<string, BrowserEditCommand>> = {
  "Mod+a": "selectAll",
  "Mod+z": "undo",
  "Mod+Shift+z": "redo",
};

const WORKSPACE_KEYS = new Set(["b", "j", "1", "2", "3", "4", "5"]);

/**
 * Mirrors useWorkspaceShortcuts: Ctrl or Cmd + B/J/1-5, and Alt+9 (Git log); only the web host registers them.
 * Keys are matched by `shortcutKey`, the identity Workspace detection and replay share.
 */
function isWorkspaceShortcut(event: BrowserKeyEvent) {
  if (event.ctrlKey || event.metaKey) {
    return (
      !event.altKey && !event.shiftKey && WORKSPACE_KEYS.has(shortcutKey(event))
    );
  }
  return (
    event.altKey &&
    !event.shiftKey &&
    !isAltGraph(event) &&
    (event.code === "Digit9" || event.key === "9")
  );
}

function shellCommandFor(
  chord: string,
  platform: BrowserKeyPlatform,
  host: BrowserKeyHost,
): ShellCommand | null | undefined {
  if (chord in SHELL_FIRST) return SHELL_FIRST[chord];
  const byPlatform = SHELL_FIRST_BY_PLATFORM[platform];
  if (chord in byPlatform) return byPlatform[chord];
  const prefix = host === "web" ? "Alt+" : "Mod+";
  if (chord.startsWith(prefix)) return TAB_COMMANDS[chord.slice(prefix.length)];
  return undefined;
}

function isPrintable(key: string) {
  return [...key].length === 1;
}

/** D10: who handles a key pressed in (or around) the browser page. Pure; see BrowserKeyDecision. */
export function routeBrowserKey(
  event: BrowserKeyEvent,
  context: BrowserKeyContext,
): BrowserKeyDecision {
  const { platform, host, focus } = context;
  const chord = browserKeyChord(event, platform);
  if (
    HOST_RESERVED[platform].includes(chord) ||
    (host === "web" && WEB_HOST_RESERVED.includes(chord))
  )
    return { route: "host" };

  const command = shellCommandFor(chord, platform, host);
  if (command !== undefined) return { route: "shell", command };
  if (chord === "ContextMenu" || chord === "Shift+F10")
    return focus === "page"
      ? { route: "shell", command: "contextMenu" }
      : { route: "host" };

  const pageFirst = PAGE_FIRST[chord];
  const workspace =
    pageFirst === undefined && host === "web" && isWorkspaceShortcut(event);
  if (pageFirst !== undefined || workspace) {
    const action = workspace ? "workspace" : pageFirst ?? null;
    if (focus === "page") return { route: "page_first", action };
    return action && action !== "workspace"
      ? { route: "shell", command: action }
      : { route: "host" };
  }

  if (focus === "shell") return { route: "host" };
  if (event.key === "Tab" && context.afterEscape) return { route: "host" };
  if (LONE_MODIFIERS.has(event.key)) return { route: "page", delivery: "none" };
  if (NATIVE_TEXT_KEYS.has(event.key))
    return { route: "page", delivery: "text" };

  const clipboard =
    CLIPBOARD[chord] ?? (platform === "mac" ? undefined : CLIPBOARD_PC[chord]);
  if (clipboard) return { route: "page", delivery: "clipboard", clipboard };
  const edit =
    EDIT_COMMANDS[chord] ??
    (platform !== "mac" && chord === "Mod+y" ? "redo" : undefined);
  if (edit) return { route: "page", delivery: "key", commands: [edit] };

  const altGraph = isAltGraph(event);
  const chorded =
    ((event.ctrlKey || event.metaKey) && !altGraph) ||
    (event.altKey && !altGraph && platform !== "mac");
  if (isPrintable(event.key) && !chorded)
    return { route: "page", delivery: "text" };
  return { route: "page", delivery: "key" };
}
