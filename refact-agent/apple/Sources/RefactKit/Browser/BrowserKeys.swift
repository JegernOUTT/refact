import Foundation

/// A key press in DOM terms: `key` is the KeyboardEvent.key value (a character, or a named key such as
/// "Enter" or "ArrowUp"), `code` the physical key when known.
struct BrowserKeyEvent: Equatable, Sendable {
  var key: String
  var code: String?
  var shift = false
  var control = false
  var option = false
  var command = false
  var isRepeat = false

  /// Wire modifiers in the order the web sends them.
  var modifiers: [String] {
    var result: [String] = []
    if option { result.append("Alt") }
    if control { result.append("Ctrl") }
    if command { result.append("Meta") }
    if shift { result.append("Shift") }
    return result
  }
}

enum BrowserShellCommand: Equatable, Sendable {
  case focusAddress, reload, hardReload, back, forward, newTab, stop, zoomIn, zoomOut, zoomReset
}

enum BrowserClipboardAction: Equatable, Sendable { case copy, cut, paste, pastePlainText }

/// Who handles a key pressed in the page (`routeBrowserKey` for a macOS-style native host).
enum BrowserKeyRoute: Equatable, Sendable {
  /// The app keeps it (window and app shortcuts).
  case host
  /// A browser command: address bar, history, reload, new tab.
  case shell(BrowserShellCommand)
  /// Sent to the page first; the command runs only when the page did not prevent it.
  case pageFirst(BrowserShellCommand?)
  /// A `kind:"key"` input, optionally with editing commands (`selectAll`, `undo`, `redo`).
  case key(commands: [String])
  /// Typed text, sent as `kind:"text"` by the text path.
  case text
  /// Copy, cut or paste through the browser clipboard routes (explicit user action only).
  case clipboard(BrowserClipboardAction)
  /// Lone modifiers and keys the engine does not know.
  case none
}

enum BrowserKeys {
  /// Non-character keys the engine's keyboard layout knows; others are not forwarded.
  static let namedKeys: Set<String> = [
    "ArrowDown", "ArrowLeft", "ArrowRight", "ArrowUp", "AudioVolumeDown", "AudioVolumeMute",
    "AudioVolumeUp", "Backspace", "ContextMenu", "Delete", "End", "Enter", "Escape", "F1", "F2", "F3",
    "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "Home", "Insert", "MediaPlayPause",
    "MediaTrackNext", "MediaTrackPrevious", "PageDown", "PageUp", "Pause", "PrintScreen", "Tab",
  ]

  private static let codeKeys: [String: String] = [
    "Minus": "-", "Equal": "=", "BracketLeft": "[", "BracketRight": "]", "Backslash": "\\",
    "Semicolon": ";", "Quote": "'", "Backquote": "`", "Comma": ",", "Period": ".", "Slash": "/",
    "NumpadAdd": "+", "NumpadSubtract": "-",
  ]

  private static func isPrintableASCII(_ key: String, from: UInt32 = 0x20) -> Bool {
    guard key.unicodeScalars.count == 1, let scalar = key.unicodeScalars.first else { return false }
    return scalar.value >= from && scalar.value <= 0x7e
  }

  /// `pageKeyValue`: ASCII characters and named keys as they are; another character of a chord by its US
  /// physical key; nil when the engine has no such key.
  static func pageKey(_ event: BrowserKeyEvent) -> String? {
    if isPrintableASCII(event.key) || namedKeys.contains(event.key) { return event.key }
    guard let code = event.code else { return nil }
    if code.wholeMatch(of: #/Key[A-Z]/#) != nil {
      let letter = String(code.dropFirst(3))
      return event.shift ? letter : letter.lowercased()
    }
    if code.wholeMatch(of: #/Digit[0-9]/#) != nil { return String(code.dropFirst(5)) }
    return codeKeys[code]
  }

  /// `shortcutKey`: an ASCII character by value, anything else by its physical key.
  static func shortcutKey(_ event: BrowserKeyEvent) -> String {
    if isPrintableASCII(event.key, from: 0x21) { return event.key.lowercased() }
    if let code = event.code {
      if code.wholeMatch(of: #/Key[A-Z]/#) != nil { return code.dropFirst(3).lowercased() }
      if code.wholeMatch(of: #/(Digit|Numpad)[0-9]/#) != nil { return String(code.suffix(1)) }
      if let key = codeKeys[code] { return key }
    }
    return event.key
  }

  /// `browserKeyChord` on macOS: Command is `Mod`, Control keeps its name.
  static func chord(_ event: BrowserKeyEvent) -> String {
    var parts: [String] = []
    if event.command { parts.append("Mod") }
    if event.control { parts.append("Ctrl") }
    if event.option { parts.append("Alt") }
    if event.shift { parts.append("Shift") }
    parts.append(shortcutKey(event))
    return parts.joined(separator: "+")
  }

  private static let hostReserved: Set<String> = [
    "Ctrl+Tab", "Ctrl+Shift+Tab", "Mod+q", "Mod+Shift+{", "Mod+Shift+}", "Mod+Alt+ArrowLeft",
    "Mod+Alt+ArrowRight", "Mod+w", "Mod+Shift+w", "Mod+n", "Mod+Shift+n", "Mod+h", "Mod+m", "Mod+,",
    "Mod+`",
  ]
  private static let shellFirst: [String: BrowserShellCommand?] = [
    "Mod+l": .focusAddress, "F6": .focusAddress, "Mod+r": .reload, "F5": .reload,
    "Mod+Shift+r": .hardReload, "Shift+F5": .hardReload, "Mod+[": .back, "Mod+]": .forward,
    "Mod+t": .newTab, "Mod+Shift+b": nil, "F12": nil, "Mod+Alt+i": nil,
  ]
  private static let pageFirst: [String: BrowserShellCommand?] = [
    "Mod+f": nil, "Mod+g": nil, "Mod+Shift+g": nil, "F3": nil, "Shift+F3": nil,
    "Mod+=": .zoomIn, "Mod++": .zoomIn, "Mod+Shift+=": .zoomIn, "Mod+Shift++": .zoomIn,
    "Mod+-": .zoomOut, "Mod+Shift+-": .zoomOut, "Mod+Shift+_": .zoomOut, "Mod+0": .zoomReset,
    "Mod+d": nil, "Mod+p": nil, "Mod+s": nil,
  ]
  private static let clipboard: [String: BrowserClipboardAction] = [
    "Mod+c": .copy, "Mod+x": .cut, "Mod+v": .paste, "Mod+Shift+v": .pastePlainText,
  ]
  private static let editCommands: [String: String] = [
    "Mod+a": "selectAll", "Mod+z": "undo", "Mod+Shift+z": "redo",
  ]
  private static let loneModifiers: Set<String> = [
    "Shift", "Control", "Alt", "AltGraph", "Meta", "OS", "Super", "Hyper", "Fn", "FnLock", "CapsLock",
    "NumLock", "ScrollLock", "Symbol", "SymbolLock",
  ]

  /// Routes a key pressed while the page has focus. `navigating` lets Escape stop a load first.
  static func route(_ event: BrowserKeyEvent, navigating: Bool = false) -> BrowserKeyRoute {
    let chord = chord(event)
    if hostReserved.contains(chord) { return .host }
    if let command = shellFirst[chord] {
      return command.map(BrowserKeyRoute.shell) ?? .none
    }
    if chord == "Escape" && navigating { return .shell(.stop) }
    if let action = pageFirst[chord] { return .pageFirst(action) }
    if loneModifiers.contains(event.key) || ["Dead", "Process", "Unidentified"].contains(event.key) {
      return .none
    }
    if let action = clipboard[chord] { return .clipboard(action) }
    if let edit = editCommands[chord] { return .key(commands: [edit]) }
    let chorded = event.control || event.command
    if event.key.count == 1 && !namedKeys.contains(event.key) && !chorded
      && !(event.key.unicodeScalars.first?.properties.generalCategory == .control)
    {
      return .text
    }
    return pageKey(event) == nil ? .none : .key(commands: [])
  }

  /// The `/input` key body for `event` (web `keyInput`), or nil when the engine has no such key.
  static func keyInput(_ event: BrowserKeyEvent, commands: [String] = [], reportDefaultPrevented: Bool = false)
    -> JSON?
  {
    guard let key = pageKey(event) else { return nil }
    var body: [String: JSON] = [
      "kind": .string("key"), "key": .string(key),
      "modifiers": .array(event.modifiers.map(JSON.string)),
    ]
    if let code = event.code, !code.isEmpty { body["code"] = .string(String(code.prefix(32))) }
    if event.isRepeat { body["auto_repeat"] = .bool(true) }
    if !commands.isEmpty { body["commands"] = .array(commands.map(JSON.string)) }
    if reportDefaultPrevented { body["report_default_prevented"] = .bool(true) }
    return .object(body)
  }

  /// DOM key values for macOS/iOS function-key characters (NSUpArrowFunctionKey and friends) and ASCII
  /// controls, so the platform layers can share one table.
  static func namedKey(forScalar value: UInt32) -> String? {
    switch value {
    case 0x0D, 0x03: return "Enter"
    case 0x09, 0x19: return "Tab"
    case 0x1B: return "Escape"
    case 0x7F, 0x08: return "Backspace"
    case 0xF700: return "ArrowUp"
    case 0xF701: return "ArrowDown"
    case 0xF702: return "ArrowLeft"
    case 0xF703: return "ArrowRight"
    case 0xF704...0xF70F: return "F\(value - 0xF704 + 1)"
    case 0xF727: return "Insert"
    case 0xF728: return "Delete"
    case 0xF729: return "Home"
    case 0xF72B: return "End"
    case 0xF72C: return "PageUp"
    case 0xF72D: return "PageDown"
    case 0xF72E: return "PrintScreen"
    case 0xF730: return "Pause"
    case 0xF735: return "ContextMenu"
    default: return nil
    }
  }

  /// DOM `code` values for macOS virtual key codes (Carbon kVK_*), letters, digits and common keys.
  static func code(macKeyCode: UInt16) -> String? {
    let letters: [UInt16: String] = [
      0: "A", 11: "B", 8: "C", 2: "D", 14: "E", 3: "F", 5: "G", 4: "H", 34: "I", 38: "J", 40: "K",
      37: "L", 46: "M", 45: "N", 31: "O", 35: "P", 12: "Q", 15: "R", 1: "S", 17: "T", 32: "U", 9: "V",
      13: "W", 7: "X", 16: "Y", 6: "Z",
    ]
    if let letter = letters[macKeyCode] { return "Key\(letter)" }
    let digits: [UInt16: String] = [
      29: "0", 18: "1", 19: "2", 20: "3", 21: "4", 23: "5", 22: "6", 26: "7", 28: "8", 25: "9",
    ]
    if let digit = digits[macKeyCode] { return "Digit\(digit)" }
    let others: [UInt16: String] = [
      36: "Enter", 48: "Tab", 49: "Space", 51: "Backspace", 53: "Escape", 117: "Delete", 115: "Home",
      119: "End", 116: "PageUp", 121: "PageDown", 123: "ArrowLeft", 124: "ArrowRight", 125: "ArrowDown",
      126: "ArrowUp", 27: "Minus", 24: "Equal", 33: "BracketLeft", 30: "BracketRight", 42: "Backslash",
      41: "Semicolon", 39: "Quote", 50: "Backquote", 43: "Comma", 47: "Period", 44: "Slash",
      76: "NumpadEnter",
    ]
    return others[macKeyCode]
  }

  /// DOM key values for USB HID usages of non-character keys (iOS `UIKey.keyCode`).
  static func namedKey(hidUsage: Int) -> String? {
    switch hidUsage {
    case 0x28, 0x58: return "Enter"
    case 0x29: return "Escape"
    case 0x2A: return "Backspace"
    case 0x2B: return "Tab"
    case 0x3A...0x45: return "F\(hidUsage - 0x39)"
    case 0x46: return "PrintScreen"
    case 0x48: return "Pause"
    case 0x49: return "Insert"
    case 0x4A: return "Home"
    case 0x4B: return "PageUp"
    case 0x4C: return "Delete"
    case 0x4D: return "End"
    case 0x4E: return "PageDown"
    case 0x4F: return "ArrowRight"
    case 0x50: return "ArrowLeft"
    case 0x51: return "ArrowDown"
    case 0x52: return "ArrowUp"
    case 0x65: return "ContextMenu"
    default: return nil
    }
  }

  /// DOM `code` values for USB HID keyboard usages (iOS `UIKey.keyCode`).
  static func code(hidUsage: Int) -> String? {
    switch hidUsage {
    case 0x04...0x1D:
      return "Key\(Character(UnicodeScalar(UInt8(65 + hidUsage - 0x04))))"
    case 0x1E...0x26: return "Digit\(hidUsage - 0x1D)"
    case 0x27: return "Digit0"
    case 0x28: return "Enter"
    case 0x29: return "Escape"
    case 0x2A: return "Backspace"
    case 0x2B: return "Tab"
    case 0x2C: return "Space"
    case 0x2D: return "Minus"
    case 0x2E: return "Equal"
    case 0x2F: return "BracketLeft"
    case 0x30: return "BracketRight"
    case 0x31: return "Backslash"
    case 0x33: return "Semicolon"
    case 0x34: return "Quote"
    case 0x35: return "Backquote"
    case 0x36: return "Comma"
    case 0x37: return "Period"
    case 0x38: return "Slash"
    case 0x3A...0x45: return "F\(hidUsage - 0x39)"
    case 0x4A: return "Home"
    case 0x4B: return "PageUp"
    case 0x4C: return "Delete"
    case 0x4D: return "End"
    case 0x4E: return "PageDown"
    case 0x4F: return "ArrowRight"
    case 0x50: return "ArrowLeft"
    case 0x51: return "ArrowDown"
    case 0x52: return "ArrowUp"
    default: return nil
    }
  }
}
