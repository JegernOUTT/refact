import { describe, expect, it } from "vitest";
import {
  browserKeyChord,
  browserKeyPlatform,
  routeBrowserKey,
  shortcutKey,
  type BrowserKeyContext,
  type BrowserKeyEvent,
  type BrowserKeyFocus,
  type BrowserKeyHost,
  type BrowserKeyPlatform,
} from "./keyRouting";

type Mods = {
  alt?: boolean;
  ctrl?: boolean;
  meta?: boolean;
  shift?: boolean;
  altGraph?: boolean;
};

function press(key: string, code: string, mods: Mods = {}): BrowserKeyEvent {
  return {
    key,
    code,
    altKey: mods.alt ?? false,
    ctrlKey: mods.ctrl ?? false,
    metaKey: mods.meta ?? false,
    shiftKey: mods.shift ?? false,
    getModifierState: (name: string) =>
      name === "AltGraph" && mods.altGraph === true,
  };
}

const PLATFORMS: BrowserKeyPlatform[] = ["mac", "windows", "linux"];
const HOSTS: BrowserKeyHost[] = ["web", "vscode", "jetbrains", "ide"];
const FOCUSES: BrowserKeyFocus[] = ["page", "shell"];
const MATRIX = PLATFORMS.flatMap((platform) =>
  HOSTS.flatMap((host) =>
    FOCUSES.map((focus): BrowserKeyContext => ({ platform, host, focus })),
  ),
);
const label = (context: BrowserKeyContext) =>
  `${context.platform}/${context.host}/${context.focus}`;
const mod = (platform: BrowserKeyPlatform, extra: Mods = {}): Mods =>
  platform === "mac" ? { meta: true, ...extra } : { ctrl: true, ...extra };
const at = (
  platform: BrowserKeyPlatform,
  host: BrowserKeyHost = "web",
  focus: BrowserKeyFocus = "page",
): BrowserKeyContext => ({ platform, host, focus });

describe("routeBrowserKey: shell-first keys", () => {
  it.each(MATRIX.map((context) => [label(context), context] as const))(
    "routes address, reload and escape keys to the shell (%s)",
    (_, context) => {
      const { platform } = context;
      const cases: [BrowserKeyEvent, string][] = [
        [press("l", "KeyL", mod(platform)), "focusAddress"],
        [press("F6", "F6"), "focusAddress"],
        [press("r", "KeyR", mod(platform)), "reload"],
        [press("F5", "F5"), "reload"],
        [press("R", "KeyR", mod(platform, { shift: true })), "hardReload"],
        [press("F5", "F5", { shift: true }), "hardReload"],
        [press("F5", "F5", mod(platform)), "hardReload"],
        [press("Escape", "Escape"), "escape"],
      ];
      for (const [event, command] of cases)
        expect(routeBrowserKey(event, context)).toEqual({
          route: "shell",
          command,
        });
    },
  );

  it.each(MATRIX.map((context) => [label(context), context] as const))(
    "routes history keys per platform (%s)",
    (_, context) => {
      const mac = context.platform === "mac";
      const back = mac
        ? press("[", "BracketLeft", { meta: true })
        : press("ArrowLeft", "ArrowLeft", { alt: true });
      const forward = mac
        ? press("]", "BracketRight", { meta: true })
        : press("ArrowRight", "ArrowRight", { alt: true });
      expect(routeBrowserKey(back, context)).toEqual({
        route: "shell",
        command: "back",
      });
      expect(routeBrowserKey(forward, context)).toEqual({
        route: "shell",
        command: "forward",
      });
      const other = mac
        ? press("ArrowLeft", "ArrowLeft", { alt: true })
        : press("[", "BracketLeft", { ctrl: true });
      expect(routeBrowserKey(other, context)).toEqual(
        context.focus === "page"
          ? { route: "page", delivery: "key" }
          : { route: "host" },
      );
    },
  );

  it("keeps Alt+D for the address bar off macOS, where Option+D types a character", () => {
    for (const platform of ["windows", "linux"] as const)
      expect(
        routeBrowserKey(press("d", "KeyD", { alt: true }), at(platform)),
      ).toEqual({ route: "shell", command: "focusAddress" });
    expect(
      routeBrowserKey(press("∂", "KeyD", { alt: true }), at("mac")),
    ).toEqual({ route: "page", delivery: "text" });
  });

  it.each(MATRIX.map((context) => [label(context), context] as const))(
    "reserves DevTools and bookmarks-bar keys for the shell anywhere in the surface (%s)",
    (_, context) => {
      const reserved = [
        press("F12", "F12"),
        press("i", "KeyI", mod(context.platform, { alt: true })),
        press("B", "KeyB", mod(context.platform, { shift: true })),
      ];
      for (const event of reserved)
        expect(routeBrowserKey(event, context)).toEqual({
          route: "shell",
          command: null,
        });
    },
  );

  it.each(MATRIX.map((context) => [label(context), context] as const))(
    "uses Alt tab keys in the web host and Mod tab keys where the host delivers them (%s)",
    (_, context) => {
      const { platform, host, focus } = context;
      const web = host === "web";
      const chord = (extra: Mods = {}) =>
        web ? { alt: true, ...extra } : mod(platform, extra);
      const other = (extra: Mods = {}) =>
        web ? mod(platform, extra) : { alt: true, ...extra };
      const cases: [string, string, Mods, string][] = [
        ["t", "KeyT", {}, "newTab"],
        ["T", "KeyT", { shift: true }, "reopenClosedTab"],
        ["w", "KeyW", {}, "closeTab"],
        ["n", "KeyN", {}, "newWindow"],
      ];
      for (const [key, code, extra, command] of cases) {
        expect(
          routeBrowserKey(press(key, code, chord(extra)), context),
        ).toEqual({ route: "shell", command });
        const decision = routeBrowserKey(
          press(key, code, other(extra)),
          context,
        );
        if (web || focus === "shell")
          expect(decision).toEqual({ route: "host" });
        else expect(decision.route).toBe("page");
      }
    },
  );

  it("matches macOS Option shortcuts by their physical key", () => {
    expect(
      routeBrowserKey(press("†", "KeyT", { alt: true }), at("mac")),
    ).toEqual({ route: "shell", command: "newTab" });
    expect(
      routeBrowserKey(press("∑", "KeyW", { alt: true }), at("mac")),
    ).toEqual({ route: "shell", command: "closeTab" });
  });

  it("opens the context menu from the keyboard only while the page has focus", () => {
    for (const event of [
      press("ContextMenu", "ContextMenu"),
      press("F10", "F10", { shift: true }),
    ]) {
      expect(routeBrowserKey(event, at("linux"))).toEqual({
        route: "shell",
        command: "contextMenu",
      });
      expect(routeBrowserKey(event, at("linux", "web", "shell"))).toEqual({
        route: "host",
      });
    }
  });
});

describe("routeBrowserKey: page-first keys", () => {
  it.each(MATRIX.map((context) => [label(context), context] as const))(
    "asks the page before find and zoom, and acts directly outside it (%s)",
    (_, context) => {
      const { platform, focus } = context;
      const cases: [BrowserKeyEvent, string][] = [
        [press("f", "KeyF", mod(platform)), "find"],
        [press("g", "KeyG", mod(platform)), "findNext"],
        [press("G", "KeyG", mod(platform, { shift: true })), "findPrev"],
        [press("F3", "F3"), "findNext"],
        [press("F3", "F3", { shift: true }), "findPrev"],
        [press("=", "Equal", mod(platform)), "zoomIn"],
        [press("+", "Equal", mod(platform, { shift: true })), "zoomIn"],
        [press("+", "NumpadAdd", mod(platform)), "zoomIn"],
        [press("-", "Minus", mod(platform)), "zoomOut"],
        [press("-", "NumpadSubtract", mod(platform)), "zoomOut"],
        [press("0", "Digit0", mod(platform)), "zoomReset"],
      ];
      for (const [event, command] of cases)
        expect(routeBrowserKey(event, context)).toEqual(
          focus === "page"
            ? { route: "page_first", action: command }
            : { route: "shell", command },
        );
      for (const letter of ["d", "p", "s"])
        expect(
          routeBrowserKey(
            press(letter, `Key${letter.toUpperCase()}`, mod(platform)),
            context,
          ),
        ).toEqual(
          focus === "page"
            ? { route: "page_first", action: null }
            : { route: "host" },
        );
    },
  );

  it.each(MATRIX.map((context) => [label(context), context] as const))(
    "lets the page answer Workspace shortcuts first in the web host only (%s)",
    (_, context) => {
      const { platform, host, focus } = context;
      const shortcuts = [
        press("b", "KeyB", mod(platform)),
        press("j", "KeyJ", mod(platform)),
        ...["1", "2", "3", "4", "5"].map((digit) =>
          press(digit, `Digit${digit}`, mod(platform)),
        ),
        press("b", "KeyB", { ctrl: true }),
      ];
      for (const event of shortcuts) {
        const decision = routeBrowserKey(event, context);
        if (host !== "web")
          expect(decision).toEqual(
            focus === "page"
              ? { route: "page", delivery: "key" }
              : { route: "host" },
          );
        else
          expect(decision).toEqual(
            focus === "page"
              ? { route: "page_first", action: "workspace" }
              : { route: "host" },
          );
      }
    },
  );

  it.each(["page", "shell"] as const)(
    "matches Workspace shortcuts of non-Latin layouts by their physical key (%s focus)",
    (focus) => {
      const context = at("linux", "web", focus);
      for (const [key, code] of [
        ["и", "KeyB"],
        ["о", "KeyJ"],
      ] as const)
        expect(
          routeBrowserKey(press(key, code, { ctrl: true }), context),
        ).toEqual(
          focus === "page"
            ? { route: "page_first", action: "workspace" }
            : { route: "host" },
        );
      expect(
        routeBrowserKey(press("ф", "KeyA", { ctrl: true }), at("linux")),
      ).toEqual({ route: "page", delivery: "key", commands: ["selectAll"] });
    },
  );

  it("treats the Git log shortcut like the other Workspace shortcuts off macOS", () => {
    expect(
      routeBrowserKey(press("9", "Digit9", { alt: true }), at("windows")),
    ).toEqual({ route: "page_first", action: "workspace" });
    expect(
      routeBrowserKey(
        press("9", "Digit9", { alt: true }),
        at("linux", "vscode"),
      ),
    ).toEqual({ route: "page", delivery: "key" });
  });
});

describe("routeBrowserKey: page keys", () => {
  it.each(PLATFORMS)(
    "captures Tab, chords and editing keys (%s)",
    (platform) => {
      const context = at(platform);
      const keys = [
        press("Tab", "Tab"),
        press("Tab", "Tab", { shift: true }),
        press("Enter", "Enter"),
        press("Enter", "Enter", mod(platform)),
        press("k", "KeyK", mod(platform)),
        press("Backspace", "Backspace"),
        press("ArrowUp", "ArrowUp", { alt: true }),
        press("F1", "F1"),
      ];
      for (const event of keys)
        expect(routeBrowserKey(event, context)).toEqual({
          route: "page",
          delivery: "key",
        });
    },
  );

  it("lets Tab leave the page right after Escape", () => {
    const context = { ...at("linux"), afterEscape: true };
    expect(routeBrowserKey(press("Tab", "Tab"), context)).toEqual({
      route: "host",
    });
    expect(
      routeBrowserKey(press("Tab", "Tab", { shift: true }), context),
    ).toEqual({ route: "host" });
    expect(routeBrowserKey(press("a", "KeyA"), context)).toEqual({
      route: "page",
      delivery: "text",
    });
  });

  it.each(PLATFORMS)(
    "sends printable characters, dead keys and IME as text (%s)",
    (platform) => {
      const context = at(platform);
      for (const event of [
        press("a", "KeyA"),
        press("A", "KeyA", { shift: true }),
        press(" ", "Space"),
        press("к", "KeyR"),
        press("Dead", "Quote"),
        press("Process", "KeyA"),
        press("@", "KeyQ", { ctrl: true, alt: true, altGraph: true }),
      ])
        expect(routeBrowserKey(event, context)).toEqual({
          route: "page",
          delivery: "text",
        });
      expect(
        routeBrowserKey(press("Shift", "ShiftLeft", { shift: true }), context),
      ).toEqual({ route: "page", delivery: "none" });
    },
  );

  it("sends Alt+letter as a key off macOS but as Option text on macOS", () => {
    expect(
      routeBrowserKey(press("x", "KeyX", { alt: true }), at("windows")),
    ).toEqual({ route: "page", delivery: "key" });
    expect(
      routeBrowserKey(press("≈", "KeyX", { alt: true }), at("mac")),
    ).toEqual({ route: "page", delivery: "text" });
  });

  it.each(PLATFORMS)("routes clipboard keys to the bridge (%s)", (platform) => {
    const context = at(platform);
    const cases: [BrowserKeyEvent, string][] = [
      [press("c", "KeyC", mod(platform)), "copy"],
      [press("x", "KeyX", mod(platform)), "cut"],
      [press("v", "KeyV", mod(platform)), "paste"],
      [press("V", "KeyV", mod(platform, { shift: true })), "pastePlainText"],
    ];
    if (platform !== "mac")
      cases.push(
        [press("Insert", "Insert", { ctrl: true }), "copy"],
        [press("Delete", "Delete", { shift: true }), "cut"],
        [press("Insert", "Insert", { shift: true }), "paste"],
      );
    for (const [event, clipboard] of cases)
      expect(routeBrowserKey(event, context)).toEqual({
        route: "page",
        delivery: "clipboard",
        clipboard,
      });
    expect(
      routeBrowserKey(
        press("c", "KeyC", mod(platform)),
        at(platform, "web", "shell"),
      ),
    ).toEqual({ route: "host" });
  });

  it.each(PLATFORMS)("adds explicit editing commands (%s)", (platform) => {
    const context = at(platform);
    expect(routeBrowserKey(press("a", "KeyA", mod(platform)), context)).toEqual(
      {
        route: "page",
        delivery: "key",
        commands: ["selectAll"],
      },
    );
    expect(routeBrowserKey(press("z", "KeyZ", mod(platform)), context)).toEqual(
      {
        route: "page",
        delivery: "key",
        commands: ["undo"],
      },
    );
    expect(
      routeBrowserKey(
        press("Z", "KeyZ", mod(platform, { shift: true })),
        context,
      ),
    ).toEqual({ route: "page", delivery: "key", commands: ["redo"] });
    expect(routeBrowserKey(press("y", "KeyY", mod(platform)), context)).toEqual(
      platform === "mac"
        ? { route: "page", delivery: "key" }
        : { route: "page", delivery: "key", commands: ["redo"] },
    );
  });

  it("matches shortcuts of non-Latin layouts by code and Latin layouts by key", () => {
    const linux = at("linux");
    expect(routeBrowserKey(press("к", "KeyR", { ctrl: true }), linux)).toEqual({
      route: "shell",
      command: "reload",
    });
    expect(routeBrowserKey(press("с", "KeyC", { ctrl: true }), linux)).toEqual({
      route: "page",
      delivery: "clipboard",
      clipboard: "copy",
    });
    expect(routeBrowserKey(press("l", "KeyP", { ctrl: true }), linux)).toEqual({
      route: "shell",
      command: "focusAddress",
    });
    expect(
      routeBrowserKey(press("&", "Digit1", { ctrl: true }), linux),
    ).toEqual({
      route: "page",
      delivery: "key",
    });
  });

  it.each(HOSTS)("never captures host-reserved tab switching (%s)", (host) => {
    for (const platform of PLATFORMS) {
      const ctrlTab = press("Tab", "Tab", { ctrl: true });
      expect(routeBrowserKey(ctrlTab, at(platform, host))).toEqual({
        route: "host",
      });
      expect(
        routeBrowserKey(
          press("Tab", "Tab", { ctrl: true, shift: true }),
          at(platform, host),
        ),
      ).toEqual({ route: "host" });
    }
    expect(
      routeBrowserKey(press("F4", "F4", { alt: true }), at("windows", host)),
    ).toEqual({ route: "host" });
    expect(
      routeBrowserKey(press("q", "KeyQ", { meta: true }), at("mac", host)),
    ).toEqual({ route: "host" });
  });
});

describe("key helpers", () => {
  it("names chords with the platform's command modifier", () => {
    expect(
      browserKeyChord(press("R", "KeyR", { meta: true, shift: true }), "mac"),
    ).toBe("Mod+Shift+r");
    expect(browserKeyChord(press("r", "KeyR", { ctrl: true }), "mac")).toBe(
      "Ctrl+r",
    );
    expect(browserKeyChord(press("r", "KeyR", { ctrl: true }), "windows")).toBe(
      "Mod+r",
    );
    expect(browserKeyChord(press("r", "KeyR", { meta: true }), "linux")).toBe(
      "Meta+r",
    );
  });

  it("reads shortcut keys from ASCII values first and physical codes otherwise", () => {
    expect(shortcutKey({ key: "L", code: "KeyP" })).toBe("l");
    expect(shortcutKey({ key: "ф", code: "KeyA" })).toBe("a");
    expect(shortcutKey({ key: "à", code: "Digit0" })).toBe("0");
    expect(shortcutKey({ key: "´", code: "BracketLeft" })).toBe("[");
    expect(shortcutKey({ key: "ArrowLeft", code: "ArrowLeft" })).toBe(
      "ArrowLeft",
    );
  });

  it("detects the platform from the user agent", () => {
    expect(
      browserKeyPlatform(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_4) AppleWebKit/605.1.15",
      ),
    ).toBe("mac");
    expect(
      browserKeyPlatform(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/126",
      ),
    ).toBe("windows");
    expect(
      browserKeyPlatform("Mozilla/5.0 (X11; Linux x86_64) Chrome/126"),
    ).toBe("linux");
  });
});
